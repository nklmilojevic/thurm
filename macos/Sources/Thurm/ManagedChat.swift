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
    let seq, pane: UInt64
    var active: Bool { status == "running" || status == "waiting" }
}

struct ManagedEvent: Decodable, Identifiable, Equatable {
    struct Details: Decodable, Equatable {
        let decisionId: String?
        let choices: [String]?
    }
    let seq: UInt64
    let sessionId, turnId: String
    var kind, text: String
    let data: Details?
    var id: UInt64 { seq }
    var end: UInt64 { lastSeq ?? seq }
    var lastSeq: UInt64?
    private enum CodingKeys: String, CodingKey { case seq, sessionId, turnId, kind, text, data }
}

struct ManagedPage: Decodable {
    let thread: ManagedThread
    let events: [ManagedEvent]
    let more, reset: Bool
}

struct ManagedCatalog: Decodable {
    let threads: [ManagedThread]
    let providers: [ManagedProvider]
    let persistent: Bool
}

struct ManagedPreview: Decodable {
    let previewId, content, cwd: String
    let omissions: [String]
}

struct ManagedFailure: LocalizedError {
    let errorDescription: String?
    init(_ message: String) { errorDescription = message }
}

struct ManagedRequest {
    let payload: String
    var envelope: [String: [String: String]] { ["ManagedChat": ["payload": payload]] }

    init(_ op: String, _ fields: [String: Any] = [:]) {
        var body = fields
        body["op"] = op
        if !["list", "page", "unsubscribe", "tasks", "result"].contains(op) {
            body["operation_id"] = UUID().uuidString
            body["issued_at_ms"] = Int64(Date().timeIntervalSince1970 * 1000)
        }
        payload = JSON.encode(body)
    }

    static func unwrap(_ response: Any?) throws -> String {
        let object = response as? [String: Any]
        if let error = (object?["error"] ?? object?["Error"]) as? String {
            // The FFI flattens transport failures and daemon rejections into the same field.
            if error.contains("did not answer in time") || error.contains("connection to thurmd lost")
                || error.contains("answer could not be read") || error.contains("same operation ID")
                || error.localizedCaseInsensitiveContains("timed out") {
                throw DeliveryUnknown()
            }
            throw ManagedFailure(error)
        }
        guard let wrapper = object?["ManagedChat"] as? [String: Any],
              let json = wrapper["payload"] as? String else { throw DeliveryUnknown() }
        return json
    }

    static func decode<T: Decodable>(_ json: String, as type: T.Type) throws -> T {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        guard let reply = try? decoder.decode(T.self, from: Data(json.utf8)) else {
            throw DeliveryUnknown()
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

    mutating func apply(_ page: ManagedPage) throws {
        if page.reset { self = Self() }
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
        return rows.last { $0.kind == "question" || $0.kind == "approval" }
    }
}

struct ManagedDraft: Equatable {
    var text = ""
    var plan = false
    var effort = ""
    var image: String?
    var filename: String?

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
    private(set) var queued: ManagedDraft?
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
            guard core.isConnected(pane.host), core.hasCapability(pane.host, "managed-chat-v1") else {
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
        guard queued == nil else { return }
        let key = thread?.id ?? ""
        let destination = next?.id ?? ""
        if key != destination {
            draftOrder.removeAll { $0 == key || $0 == destination }
            if draft != ManagedDraft() {
                drafts[key] = draft
                draftOrder.append(key)
            }
            if draftOrder.count > 32 { drafts[draftOrder.removeFirst()] = nil }
            draft = drafts.removeValue(forKey: destination) ?? ManagedDraft()
        }
        thread = next
        history = ManagedHistory()
        answered = nil
        tasks = []
        preview = nil
        result = nil
        discardError()
        revision &+= 1
        refresh = UUID()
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
                    if page.more && !page.events.isEmpty { continue }
                    if queued != nil, !page.thread.active, !busy {
                        if page.thread.status == "completed" && thread.active && !page.reset &&
                            thread.provider == page.thread.provider && !canRetry && provider?.available == true {
                            restoreQueued()
                            send()
                        } else {
                            restoreQueued()
                        }
                    }
                }
                offline = nil
                untilRefresh -= 1
            } catch {
                guard token == refresh, !Task.isCancelled else { break }
                restoreQueued()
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
        let status, text: String?
    }

    func discardError() { retryAction = nil; failure = nil }
    func retry() { retryAction?() }

    private func perform<T: Decodable>(_ request: ManagedRequest, as type: T.Type,
                                        success: @escaping (T) -> Void) {
        guard !busy else { return }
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
                failure = error.localizedDescription
                if error is DeliveryUnknown || error is CancellationError {
                    retryAction = { [weak self] in self?.perform(request, as: type, success: success) }
                }
            }
        }
    }

    func restoreQueued() {
        guard let queued else { return }
        draft = queued
        self.queued = nil
    }

    func send(steer: Bool = false) {
        guard !busy, !canRetry, queued == nil else { return }
        if steer && (provider?.supports("steer") != true || draft.image != nil) { return }
        guard draft.text.utf8.count <= 32768 else { failure = "Message exceeds 32 KiB."; return }
        guard !draft.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        if thread != nil && !steer && provider?.supports("resume_session") == false {
            failure = "Use Hand off → Continue to start a new session."
            return
        }
        if thread?.active == true && !steer {
            queued = draft
            draft = ManagedDraft()
            return
        }
        guard let provider, provider.available else { return }
        let sent = draft
        var fields: [String: Any] = ["text": sent.text]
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

    func control(_ op: String, fields: [String: Any] = [:]) {
        guard let thread else { return }
        guard !canRetry else { return }
        var payload = fields
        if op != "cancel" { payload["thread_id"] = thread.id }
        perform(ManagedRequest(op, payload), as: Outcome.self) { [weak self] _ in
            if op == "respond" { self?.answered = fields["decision_id"] as? String }
            if op == "interrupt" { self?.restoreQueued() }
            if op == "delete" {
                self?.draft = ManagedDraft()
                self?.select(nil)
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

    func showResult(_ id: String) {
        perform(ManagedRequest("result", ["task_id": id]), as: Outcome.self) { [weak self] in
            self?.result = [$0.status, $0.text].compactMap { $0 }.joined(separator: "\n")
        }
    }
}
