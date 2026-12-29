import AppKit
import Foundation
import SwiftUI

/// One step rendered inside the inline Plan Card (`ProposedPlanCard` style).
struct AgentPlanStep: Identifiable, Equatable, Sendable {
    let id: String
    let text: String
    let status: TodoStatus
    let groupTitle: String?
    /// Backing `TodoStore` item ID when sourced from `TodoStore` (enables interactive toggle).
    let todoItemID: UInt64?

    init(
        id: String,
        text: String,
        status: TodoStatus,
        groupTitle: String? = nil,
        todoItemID: UInt64? = nil
    ) {
        self.id = id
        self.text = text
        self.status = status
        self.groupTitle = groupTitle
        self.todoItemID = todoItemID
    }
    var accessibilityStatusLabel: String {
        switch status {
        case .pending: return "Pending"
        case .active: return "In progress"
        case .done: return "Completed"
        }
    }
}

/// Preserves checklist group boundaries inside `AgentPlanCardModel`.
struct AgentPlanGroup: Identifiable, Equatable, Sendable {
    let id: String
    let title: String?
    let steps: [AgentPlanStep]
}

/// Immutable snapshot driving `AgentMacInlinePlanCardView`.
struct AgentPlanCardModel: Equatable, Sendable {
    enum Source: Equatable, Sendable {
        case todoStore
        case transcriptPlan
    }

    let title: String
    let groups: [AgentPlanGroup]
    let source: Source

    var steps: [AgentPlanStep] { groups.flatMap(\.steps) }
    var totalCount: Int { steps.count }
    var completedCount: Int { steps.filter { $0.status == .done }.count }
    var activeStep: AgentPlanStep? { steps.first(where: { $0.status == .active }) }
    var isAllDone: Bool { totalCount > 0 && completedCount == totalCount }

    init(title: String, groups: [AgentPlanGroup], source: Source) {
        self.title = title
        self.groups = groups
        self.source = source
    }

    init(title: String, steps: [AgentPlanStep], source: Source) {
        self.title = title
        self.groups = steps.isEmpty ? [] : [AgentPlanGroup(id: "group-0", title: nil, steps: steps)]
        self.source = source
    }

    var progressFraction: Double {
        guard totalCount > 0 else { return 0 }
        let score = steps.reduce(0.0) { acc, step in
            switch step.status {
            case .done: return acc + 1.0
            case .active: return acc + 0.5
            case .pending: return acc
            }
        }
        return min(1, max(0, score / Double(totalCount)))
    }

    var summaryLabel: String {
        if isAllDone {
            return "\(completedCount)/\(totalCount) completed"
        }
        if activeStep != nil {
            return "\(completedCount)/\(totalCount) done · In progress"
        }
        return "\(completedCount)/\(totalCount) done"
    }

    /// Resolves the active plan for a pane, preferring live `TodoStore` checklists and falling
    /// back to pre-parsed transcript plan steps cached on `PaneAgentStream`.
    nonisolated static func resolve(
        todoList: TodoList?,
        cachedTranscriptPlan: [AgentPlanStep]?
    ) -> AgentPlanCardModel? {
        if let fromTodos = resolveTodoList(todoList) {
            return fromTodos
        }
        if let parsed = cachedTranscriptPlan, !parsed.isEmpty {
            return AgentPlanCardModel(
                title: "Plan",
                groups: [AgentPlanGroup(id: "transcript-0", title: nil, steps: parsed)],
                source: .transcriptPlan
            )
        }
        return nil
    }

    /// Resolves the active plan for a pane, preferring live `TodoStore` checklists and falling
    /// back to structured plan steps parsed from the latest agent plan tool call in the stream.
    nonisolated static func resolve(
        todoList: TodoList?,
        streamItems: [AgentItem]
    ) -> AgentPlanCardModel? {
        if let fromTodos = resolveTodoList(todoList) {
            return fromTodos
        }
        return resolve(todoList: nil, cachedTranscriptPlan: parseLatestTranscriptPlan(in: streamItems))
    }

    nonisolated private static func resolveTodoList(_ todoList: TodoList?) -> AgentPlanCardModel? {
        guard let todoList, !todoList.isEmpty else { return nil }
        var groups: [AgentPlanGroup] = []
        for (groupIndex, group) in todoList.groups.enumerated() {
            let rawTitle = group.title.trimmingCharacters(in: .whitespacesAndNewlines)
            let normalizedTitle = rawTitle.isEmpty ? nil : rawTitle
            let steps = group.items.map { item in
                AgentPlanStep(
                    id: "todo-\(item.id)",
                    text: item.text,
                    status: item.status,
                    groupTitle: normalizedTitle,
                    todoItemID: item.id
                )
            }
            if !steps.isEmpty {
                groups.append(AgentPlanGroup(
                    id: "todo-group-\(groupIndex)",
                    title: normalizedTitle,
                    steps: steps
                ))
            }
        }
        guard !groups.isEmpty else { return nil }
        let singleTitle = groups.count == 1 ? (groups[0].title ?? "") : ""
        let title = singleTitle.isEmpty ? "Plan" : singleTitle
        // Avoid duplicating the heading when a single group's title is already the card title.
        let normalizedGroups: [AgentPlanGroup] = groups.count == 1 && !singleTitle.isEmpty
            ? [AgentPlanGroup(id: groups[0].id, title: nil, steps: groups[0].steps)]
            : groups
        return AgentPlanCardModel(title: title, groups: normalizedGroups, source: .todoStore)
    }

    /// Scans backward for the most recent plan/todo tool call (`TodoWrite`, `update_plan`,
    /// `update_steps`, `write_todos`, etc.) and extracts checkbox or JSON plan steps.
    /// Returns `[]` (stopping scan) when the latest plan tool explicitly cleared its array.
    nonisolated static func parseLatestTranscriptPlan(in items: [AgentItem]) -> [AgentPlanStep]? {
        for item in items.reversed() {
            switch item.kind {
            case .toolCall(_, let name, let summary, let detail, _):
                let lowerName = name.lowercased()
                let isPlanTool = lowerName.contains("todo")
                    || lowerName.contains("plan")
                    || lowerName == "update_steps"
                guard isPlanTool else { continue }
                let raw = detail ?? summary
                if let parsed = parseSteps(from: raw) {
                    return parsed
                }
            default:
                continue
            }
        }
        return nil
    }

    nonisolated static func parseSteps(from raw: String) -> [AgentPlanStep]? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }

        // 1. Try JSON payload (`{"todos": [...]}` / `{"steps": [...]}` / `{"plan": [...]}` / `[...]`).
        if let data = trimmed.data(using: .utf8),
           let json = try? JSONSerialization.jsonObject(with: data) {
            let list: [Any]?
            if let arr = json as? [Any] {
                list = arr
            } else if let dict = json as? [String: Any] {
                list = (dict["todos"] as? [Any])
                    ?? (dict["steps"] as? [Any])
                    ?? (dict["plan"] as? [Any])
                    ?? (dict["items"] as? [Any])
            } else {
                list = nil
            }
            if let list {
                if list.isEmpty {
                    return []
                }
                guard let entries = list as? [[String: Any]] else { return nil }
                var out: [AgentPlanStep] = []
                for (idx, entry) in entries.enumerated() {
                    let text = (jsonString(entry["content"])
                        ?? jsonString(entry["description"])
                        ?? jsonString(entry["title"])
                        ?? jsonString(entry["step"])
                        ?? jsonString(entry["text"])
                        ?? "")
                        .trimmingCharacters(in: .whitespacesAndNewlines)
                    guard !text.isEmpty else { continue }
                    let rawStatus = (jsonString(entry["status"]) ?? "").lowercased()
                    let status: TodoStatus
                    switch rawStatus {
                    case "done", "completed", "complete":
                        status = .done
                    case "active", "in_progress", "in-progress", "working":
                        status = .active
                    default:
                        status = .pending
                    }
                    out.append(AgentPlanStep(id: "plan-\(idx)", text: text, status: status))
                }
                if !out.isEmpty { return out }
            }
        }

        // 2. Fallback: Markdown checklist lines (`- [x]`, `- [~]`, `- [/]`, `- [ ]`).
        var out: [AgentPlanStep] = []
        let lines = trimmed.split(whereSeparator: \.isNewline)
        for (idx, rawLine) in lines.enumerated() {
            let line = rawLine.trimmingCharacters(in: .whitespaces)
            let status: TodoStatus
            let body: Substring
            if line.hasPrefix("- [x] ") || line.hasPrefix("- [X] ") || line.hasPrefix("* [x] ") || line.hasPrefix("* [X] ") {
                status = .done
                body = line.dropFirst(6)
            } else if line.hasPrefix("- [~] ") || line.hasPrefix("* [~] ") || line.hasPrefix("- [/] ") || line.hasPrefix("* [/] ") {
                status = .active
                body = line.dropFirst(6)
            } else if line.hasPrefix("- [ ] ") || line.hasPrefix("* [ ] ") {
                status = .pending
                body = line.dropFirst(6)
            } else {
                continue
            }
            let text = String(body).trimmingCharacters(in: .whitespaces)
            guard !text.isEmpty else { continue }
            out.append(AgentPlanStep(id: "md-plan-\(idx)", text: text, status: status))
        }
        return out.isEmpty ? nil : out
    }
}

/// Scoped reactive wrapper observing `TodoStore.shared` for one pane so checklist updates
/// re-render ONLY the Plan Card without invalidating `AgentChatTimelineView` or thrashing scroll.
struct AgentMacInlinePlanSection: View {
    let pane: PaneKey
    let cachedTranscriptPlan: [AgentPlanStep]?
    let chrome: ChromePalette
    let typography: AgentChatTypography

    var body: some View {
        let todoList = TodoStore.shared.list(host: pane.host, key: .pane(pane.id))
        if let model = AgentPlanCardModel.resolve(todoList: todoList, cachedTranscriptPlan: cachedTranscriptPlan) {
            AgentMacInlinePlanCardView(
                model: model,
                chrome: chrome,
                typography: typography,
                onToggleTodoItem: model.source == .todoStore ? { id in
                    TodoStore.shared.toggleItem(host: pane.host, list: .pane(pane.id), id: id)
                } : nil
            )
        }
    }
}

/// Bordered T3-style inline Plan Card (`ProposedPlanCard` cadence) showing completed count,
/// checkmarks, and highlighted active step inside the timeline.
struct AgentMacInlinePlanCardView: View {
    let model: AgentPlanCardModel
    let chrome: ChromePalette
    let typography: AgentChatTypography
    let onToggleTodoItem: ((UInt64) -> Void)?

    @State private var isExpanded = true

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Button {
                withAnimation(.easeInOut(duration: 0.16)) {
                    isExpanded.toggle()
                }
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: model.isAllDone ? "checkmark.circle.fill" : "list.bullet.clipboard")
                        .font(.system(size: typography.activity, weight: .semibold))
                        .foregroundStyle(Color(nsColor: model.isAllDone ? chrome.success : chrome.accent))

                    Text(model.title)
                        .font(.system(size: typography.activity, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .lineLimit(1)

                    Spacer(minLength: 8)

                    Text(model.summaryLabel)
                        .font(.system(size: typography.metadata, weight: .medium).monospacedDigit())
                        .foregroundStyle(Color(nsColor: model.isAllDone ? chrome.success : chrome.contentSecondary))

                    Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                        .font(.system(size: typography.scaled(9.5), weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            GeometryReader { geo in
                ZStack(alignment: .leading) {
                    Capsule()
                        .fill(Color(nsColor: chrome.control))
                    Capsule()
                        .fill(Color(nsColor: model.isAllDone ? chrome.success : chrome.accent))
                        .frame(width: max(0, geo.size.width * model.progressFraction))
                }
            }
            .frame(height: 3)

            if isExpanded {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(model.groups) { group in
                        VStack(alignment: .leading, spacing: 4) {
                            if let groupTitle = group.title, !groupTitle.isEmpty {
                                Text(groupTitle)
                                    .font(.system(size: typography.metadata, weight: .semibold))
                                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                                    .padding(.horizontal, 8)
                                    .padding(.top, 2)
                            }
                            ForEach(group.steps) { step in
                                stepRow(step)
                            }
                        }
                    }
                }
                .padding(.top, 2)
            } else if let active = model.activeStep {
                stepRow(active)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 11, style: .continuous)
                .fill(Color(nsColor: chrome.surface))
        )
        .overlay {
            RoundedRectangle(cornerRadius: 11, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
        }
    }

    @ViewBuilder
    private func stepRow(_ step: AgentPlanStep) -> some View {
        let isActive = step.status == .active
        let isDone = step.status == .done
        let rowContent = HStack(alignment: .firstTextBaseline, spacing: 8) {
            Group {
                if isDone {
                    Image(systemName: "checkmark.circle.fill")
                        .foregroundStyle(Color(nsColor: chrome.success))
                } else if isActive {
                    Image(systemName: "record.circle")
                        .foregroundStyle(Color(nsColor: chrome.accent))
                } else {
                    Image(systemName: "circle")
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
            }
            .font(.system(size: typography.caption, weight: .semibold))
            .accessibilityHidden(true)

            Text(step.text)
                .font(.system(size: typography.activity, weight: isActive ? .semibold : .regular))
                .foregroundStyle(Color(nsColor: isDone
                    ? chrome.contentTertiary
                    : (isActive ? chrome.contentPrimary : chrome.contentSecondary)))
                .strikethrough(isDone, color: Color(nsColor: chrome.contentTertiary))
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
        .background(
            RoundedRectangle(cornerRadius: 7, style: .continuous)
                .fill(isActive ? Color(nsColor: chrome.accent).opacity(chrome.isDark ? 0.14 : 0.09) : Color.clear)
        )
        .overlay {
            if isActive {
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .strokeBorder(Color(nsColor: chrome.accent).opacity(0.35), lineWidth: 0.5)
            }
        }

        if let todoID = step.todoItemID, let onToggleTodoItem {
            Button {
                onToggleTodoItem(todoID)
            } label: {
                rowContent
            }
            .buttonStyle(.plain)
            .accessibilityLabel(step.text)
            .accessibilityValue(step.accessibilityStatusLabel)
        } else {
            rowContent
                .accessibilityElement(children: .ignore)
                .accessibilityLabel(step.text)
                .accessibilityValue(step.accessibilityStatusLabel)
        }
    }
}
