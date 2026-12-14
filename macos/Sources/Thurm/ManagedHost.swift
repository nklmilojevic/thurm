import Foundation

struct ManagedQueue: Equatable {
    struct Entry: Decodable, Identifiable, Equatable {
        let id, text: String
    }
    let revision: UInt64
    let paused: Bool
    let entries: [Entry]
    let threadId: String
    let turn: String?

    init?(_ page: ManagedPage) {
        guard let revision = page.queueRevision, let paused = page.queuePaused,
              let entries = page.queue else { return nil }
        self.revision = revision
        self.paused = paused
        self.entries = entries
        threadId = page.thread.id
        turn = page.thread.observedTurn
    }

    enum Action {
        case add(String), edit(String, String), remove(String), pause, resume
    }

    func request(_ action: Action) -> ManagedRequest {
        var fields: [String: Any] = ["thread_id": threadId, "queue_revision": revision]
        switch action {
        case .add(let text):
            fields["action"] = "add"
            fields["expected_turn_id"] = turn
            fields["text"] = text
        case .edit(let id, let text):
            fields["action"] = "edit"
            fields["id"] = id
            fields["text"] = text
        case .remove(let id):
            fields["action"] = "remove"
            fields["id"] = id
        case .pause:
            fields["action"] = "pause"
        case .resume:
            fields["action"] = "resume"
            fields["expected_turn_id"] = turn
        }
        return ManagedRequest("queue", fields)
    }
}

struct ManagedScope: Equatable {
    let provider: String
    let threadId: String?
    let cwd: String?
    let refresh: UUID
}

struct ManagedDiscovery: Decodable {
    struct Model: Decodable, Identifiable {
        let id: String
        let efforts: [String]
    }
    struct Action: Decodable {
        let name, description: String
    }
    let models: [Model]
    let permission: String
    let skills, commands: [Action]

    func suggestions(_ text: String) -> [Action] {
        let word = text.suffix(from: text.lastIndex(where: \.isWhitespace).map { text.index(after: $0) } ?? text.startIndex)
        guard text.last?.isWhitespace == false, let marker = word.first,
              marker == "/" || marker == "$" else { return [] }
        let actions = marker == "/" ? commands : skills
        return actions.filter { $0.name.hasPrefix(word.dropFirst()) }.prefix(8).map {
            Action(name: String(marker) + $0.name, description: $0.description)
        }
    }
}

struct ManagedImage: Equatable {
    let name, data: String
}

struct ManagedChanges: Decodable {
    struct File: Decodable {
        let path, patch: String
    }
    let files: [File]
    let truncated: Bool
    let revision: String
}

enum ManagedShortcut: String, CaseIterable {
    case plan, model, review, fork, delegate

    var title: String {
        switch self {
        case .plan: "Enable plan mode"
        case .model: "Choose model"
        case .review: "Prepare review"
        case .fork: "Prepare fork"
        case .delegate: "Prepare delegation"
        }
    }

    static func matches(_ draft: String, plan: Bool, inThread: Bool, handoff: Bool) -> [Self] {
        guard draft.first == "/" else { return [] }
        return allCases.filter { shortcut in
            guard ("/" + shortcut.rawValue).hasPrefix(draft) else { return false }
            switch shortcut {
            case .plan: return plan
            case .model: return !inThread
            default: return inThread && handoff
            }
        }
    }
}

extension ManagedChat {
    var shortcuts: [ManagedShortcut] {
        ManagedShortcut.matches(draft.text, plan: provider?.supports("plan") == true,
                                inThread: thread != nil, handoff: catalog?.providers.contains {
                                    $0.available && $0.supports("handoff")
                                } == true)
    }

    func activate(_ shortcut: ManagedShortcut) -> ManagedTransfer? {
        guard shortcuts.contains(shortcut), !busy, !canRetry, queued == nil else { return nil }
        draft.text = ""
        if shortcut == .plan { draft.plan = true }
        guard let thread, ManagedTransfer.modes.contains(shortcut.rawValue) else { return nil }
        preview = nil
        return ManagedTransfer(source: thread, mode: shortcut.rawValue, seq: thread.seq)
    }
}
