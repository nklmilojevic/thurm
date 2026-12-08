import Foundation
import Observation

/// Status of a single item in a native Thurm todo checklist.
enum TodoStatus: String, Codable, Sendable, Equatable {
    case pending
    case active
    case done
}

struct TodoItem: Identifiable, Codable, Sendable, Equatable {
    let id: UInt64
    var text: String
    var status: TodoStatus
}

struct TodoGroup: Sendable, Equatable {
    var title: String
    /// Optional 0.0...1.0 override; `nil` computes automatically from items (`done = 1`, `active = 0.5`).
    var progress: Double?
    var items: [TodoItem]

    var progressFraction: Double {
        if let p = progress, p.isFinite {
            return min(1, max(0, p))
        }
        guard !items.isEmpty else { return 0 }
        var score = 0.0
        for item in items {
            switch item.status {
            case .done: score += 1.0
            case .active: score += 0.5
            case .pending: break
            }
        }
        return min(1, max(0, score / Double(items.count)))
    }
}

/// Identifies a checklist on a daemon: either bound to a pane or shared by name.
enum TodoListKey: Hashable, Sendable, Equatable {
    case pane(UInt64)
    case named(String)

    var storageKey: String {
        switch self {
        case .pane(let id): return "pane:\(id)"
        case .named(let name): return "named:\(name)"
        }
    }

    var displayLabel: String {
        switch self {
        case .pane(let id): return "Pane \(id)"
        case .named(let name): return name
        }
    }

    var jsonObject: [String: Any] {
        switch self {
        case .pane(let id): return ["pane": id]
        case .named(let name): return ["named": name]
        }
    }

    static func decode(_ raw: Any?) -> TodoListKey? {
        guard let d = raw as? [String: Any] else { return nil }
        if let id = jsonUInt64(d["pane"]) {
            return .pane(id)
        }
        if let name = jsonString(d["named"]), !name.isEmpty {
            return .named(name)
        }
        return nil
    }
}

struct TodoSummary: Equatable, Sendable {
    let done: Int
    let active: Int
    let total: Int
    let progress: Double
    let activeText: String?

    var isAllDone: Bool { total > 0 && done == total }
}

struct TodoList: Sendable, Equatable {
    let list: TodoListKey
    var groups: [TodoGroup]
    var nextID: UInt64
    var rev: UInt64
    var updatedAtMs: UInt64

    var isEmpty: Bool { groups.isEmpty }

    var summary: TodoSummary {
        var done = 0
        var active = 0
        var total = 0
        var activeText: String?
        for g in groups {
            for item in g.items {
                total += 1
                switch item.status {
                case .done: done += 1
                case .active:
                    active += 1
                    if activeText == nil { activeText = item.text }
                case .pending: break
                }
            }
        }
        let progress: Double
        if total == 0 {
            if groups.isEmpty {
                progress = 0
            } else {
                progress = min(1, max(0, groups.reduce(0.0) { $0 + $1.progressFraction } / Double(groups.count)))
            }
        } else {
            progress = min(1, max(0, (Double(done) + 0.5 * Double(active)) / Double(total)))
        }
        return TodoSummary(done: done, active: active, total: total, progress: progress, activeText: activeText)
    }

    static func decode(_ raw: Any?) -> TodoList? {
        guard let d = raw as? [String: Any],
              let key = TodoListKey.decode(d["list"]) else { return nil }
        let rawGroups = d["groups"] as? [[String: Any]] ?? []
        var groups: [TodoGroup] = []
        groups.reserveCapacity(rawGroups.count)
        for rg in rawGroups {
            let title = jsonString(rg["title"]) ?? ""
            let progress = jsonDouble(rg["progress"]).flatMap { $0.isFinite ? min(1, max(0, $0)) : nil }
            let rawItems = rg["items"] as? [[String: Any]] ?? []
            var items: [TodoItem] = []
            items.reserveCapacity(rawItems.count)
            for ri in rawItems {
                guard let id = jsonUInt64(ri["id"]),
                      let text = jsonString(ri["text"]) else { continue }
                let status = jsonString(ri["status"]).flatMap(TodoStatus.init(rawValue:)) ?? .pending
                items.append(TodoItem(id: id, text: text, status: status))
            }
            groups.append(TodoGroup(title: title, progress: progress, items: items))
        }
        let nextID = jsonUInt64(d["next_id"]) ?? 1
        let rev = jsonUInt64(d["rev"]) ?? 0
        let updatedAtMs = jsonUInt64(d["updated_at_ms"]) ?? 0
        return TodoList(list: key, groups: groups, nextID: nextID, rev: rev, updatedAtMs: updatedAtMs)
    }
}

/// Smart-case space-separated fuzzy subsequence matcher (matches rexpad's find UX).
enum TodoFuzzyMatch {
    /// Returns matched character indices in `text` if every space-separated term matches `text`
    /// as an ordered subsequence; `nil` otherwise. Case-insensitive unless the term contains an
    /// uppercase letter.
    static func matchIndices(query: String, in text: String) -> Set<Int>? {
        let terms = query.split(whereSeparator: \.isWhitespace).map(String.init)
        guard !terms.isEmpty else { return [] }
        let chars = Array(text)
        let lowerChars = Array(text.lowercased())
        var matched = Set<Int>()
        for term in terms {
            let caseSensitive = term.contains { $0.isUppercase }
            let needle = Array(caseSensitive ? term : term.lowercased())
            let haystack = caseSensitive ? chars : lowerChars
            var hi = 0
            var positions: [Int] = []
            positions.reserveCapacity(needle.count)
            for ch in needle {
                while hi < haystack.count && haystack[hi] != ch {
                    hi += 1
                }
                guard hi < haystack.count else { return nil }
                positions.append(hi)
                hi += 1
            }
            for p in positions { matched.insert(p) }
        }
        return matched
    }
}

/// Central reactive store for daemon-backed todo checklists across the local host and all remotes.
@MainActor
@Observable
final class TodoStore {
    static let shared = TodoStore()
    static let themeDidChangeNotification = Notification.Name("ThurmTodoStoreThemeDidChange")

    /// Checklists indexed by `(host, listKey)`.
    private(set) var listsByHost: [HostId: [TodoListKey: TodoList]] = [:]
    /// Monotonic tick bumped on theme/config changes so SwiftUI inspector refreshes colors.
    private(set) var themeRevision: UInt64 = 0

    private init() {}

    func bumpTheme() {
        themeRevision &+= 1
        NotificationCenter.default.post(name: Self.themeDidChangeNotification, object: self)
    }

    func list(host: HostId, key: TodoListKey) -> TodoList? {
        listsByHost[host]?[key]
    }

    func summary(for pane: PaneKey) -> TodoSummary? {
        guard let list = listsByHost[pane.host]?[.pane(pane.id)], !list.isEmpty else { return nil }
        return list.summary
    }

    /// Best summary across all panes in a tab (for the tab sidebar badge).
    func summary(for panes: [PaneKey]) -> TodoSummary? {
        for p in panes {
            if let s = summary(for: p), s.total > 0 {
                return s
            }
        }
        return nil
    }

    /// Sorted named lists currently present on `host`.
    func namedLists(on host: HostId) -> [TodoList] {
        guard let map = listsByHost[host] else { return [] }
        return map.values
            .filter {
                if case .named = $0.list { return !$0.isEmpty }
                return false
            }
            .sorted { $0.list.displayLabel.localizedCaseInsensitiveCompare($1.list.displayLabel) == .orderedAscending }
    }

    /// Fetch every non-empty checklist from `host`'s daemon if it advertises `todo`.
    func syncAll(host: HostId) {
        guard Core.shared.hasCapability(host, "todo") else { return }
        Core.shared.requestAsync(object: "TodoListAll", host: host, timeout: 10) { [weak self] resp in
            guard let self,
                  let v = JSON.variant(resp), v.name == "TodoLists",
                  let raw = v.payload as? [Any] else { return }
            var map: [TodoListKey: TodoList] = [:]
            for entry in raw {
                if let list = TodoList.decode(entry), !list.isEmpty {
                    map[list.list] = list
                }
            }
            self.listsByHost[host] = map
            self.notifyChrome()
        }
    }

    /// Apply a live `Event::TodoChanged` payload from `host`.
    func applyEvent(_ payload: Any?, host: HostId) {
        guard let d = payload as? [String: Any],
              let key = TodoListKey.decode(d["list"]) else { return }
        if let state = TodoList.decode(d["state"]), !state.isEmpty {
            applyUpdatedList(state, host: host)
        } else {
            var hostMap = listsByHost[host] ?? [:]
            hostMap.removeValue(forKey: key)
            listsByHost[host] = hostMap
            notifyChrome()
        }
    }

    /// Store an incoming non-empty list unless the existing entry already has a strictly higher `rev`.
    func applyUpdatedList(_ updated: TodoList, host: HostId) {
        var hostMap = listsByHost[host] ?? [:]
        if let existing = hostMap[updated.list], existing.rev > updated.rev {
            return
        }
        hostMap[updated.list] = updated
        listsByHost[host] = hostMap
        notifyChrome()
    }

    func clearHost(_ host: HostId) {
        guard listsByHost.removeValue(forKey: host) != nil else { return }
        notifyChrome()
    }

    // MARK: - Interactive mutations (non-blocking RPCs)

    func toggleItem(host: HostId, list: TodoListKey, id: UInt64) {
        mutate(host: host, list: list, op: ["toggle_item": ["id": id]])
    }

    func setStatus(host: HostId, list: TodoListKey, ids: [UInt64], status: TodoStatus) {
        mutate(host: host, list: list, op: ["set_status": ["ids": ids, "status": status.rawValue]])
    }

    func nextItem(host: HostId, list: TodoListKey) {
        mutate(host: host, list: list, op: "next")
    }

    func addItem(host: HostId, list: TodoListKey, group: String?, text: String) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        var params: [String: Any] = ["text": trimmed]
        if let group, !group.isEmpty { params["group"] = group }
        mutate(host: host, list: list, op: ["add_item": params])
    }

    func addGroup(host: HostId, list: TodoListKey, title: String) {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        mutate(host: host, list: list, op: ["add_group": ["title": trimmed]])
    }

    func editItem(host: HostId, list: TodoListKey, id: UInt64, text: String) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        mutate(host: host, list: list, op: ["edit_item": ["id": id, "text": trimmed]])
    }

    func removeItem(host: HostId, list: TodoListKey, id: UInt64) {
        mutate(host: host, list: list, op: ["remove_items": ["ids": [id]]])
    }

    func clearList(host: HostId, list: TodoListKey) {
        Core.shared.requestAsync(
            object: ["TodoClear": ["list": list.jsonObject]],
            host: host,
            timeout: 10
        ) { [weak self] resp in
            guard let self, let v = JSON.variant(resp), v.name == "Ok" else { return }
            self.listsByHost[host]?.removeValue(forKey: list)
            self.notifyChrome()
        }
    }

    private func mutate(host: HostId, list: TodoListKey, op: Any) {
        Core.shared.requestAsync(
            object: ["TodoMutate": ["list": list.jsonObject, "op": op]],
            host: host,
            timeout: 10
        ) { [weak self] resp in
            guard let self,
                  let v = JSON.variant(resp), v.name == "TodoMutated",
                  let d = v.payload as? [String: Any],
                  let updated = TodoList.decode(d["list"]) else { return }
            if updated.isEmpty {
                var hostMap = self.listsByHost[host] ?? [:]
                hostMap.removeValue(forKey: list)
                self.listsByHost[host] = hostMap
                self.notifyChrome()
            } else {
                self.applyUpdatedList(updated, host: host)
            }
        }
    }

    private func notifyChrome() {
        for controller in SessionManager.shared.controllers {
            controller.content.refreshHeaders()
        }
        SessionManager.shared.refreshSidebars()
    }
}
