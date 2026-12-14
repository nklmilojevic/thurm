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
}

/// Immutable snapshot driving `AgentMacInlinePlanCardView`.
struct AgentPlanCardModel: Equatable, Sendable {
    enum Source: Equatable, Sendable {
        case todoStore
        case transcriptPlan
    }

    let title: String
    let steps: [AgentPlanStep]
    let source: Source

    var totalCount: Int { steps.count }
    var completedCount: Int { steps.filter { $0.status == .done }.count }
    var activeStep: AgentPlanStep? { steps.first(where: { $0.status == .active }) }
    var isAllDone: Bool { totalCount > 0 && completedCount == totalCount }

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
    /// back to structured plan steps parsed from the latest agent plan tool call in the stream.
    nonisolated static func resolve(
        todoList: TodoList?,
        streamItems: [AgentItem]
    ) -> AgentPlanCardModel? {
        if let todoList, !todoList.isEmpty {
            var steps: [AgentPlanStep] = []
            for group in todoList.groups {
                let groupTitle = group.title.trimmingCharacters(in: .whitespacesAndNewlines)
                for item in group.items {
                    steps.append(AgentPlanStep(
                        id: "todo-\(item.id)",
                        text: item.text,
                        status: item.status,
                        groupTitle: groupTitle.isEmpty ? nil : groupTitle,
                        todoItemID: item.id
                    ))
                }
            }
            if !steps.isEmpty {
                let singleTitle = todoList.groups.count == 1
                    ? todoList.groups[0].title.trimmingCharacters(in: .whitespacesAndNewlines)
                    : ""
                let title = singleTitle.isEmpty ? "Plan" : singleTitle
                return AgentPlanCardModel(title: title, steps: steps, source: .todoStore)
            }
        }

        if let parsed = parseLatestTranscriptPlan(in: streamItems), !parsed.isEmpty {
            return AgentPlanCardModel(title: "Plan", steps: parsed, source: .transcriptPlan)
        }
        return nil
    }

    /// Scans backward for the most recent plan/todo tool call (`TodoWrite`, `update_plan`,
    /// `write_todos`, `TaskUpdate`, etc.) and extracts checkbox or JSON plan steps.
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
                if let parsed = parseSteps(from: raw), !parsed.isEmpty {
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
            let list: [[String: Any]]?
            if let arr = json as? [[String: Any]] {
                list = arr
            } else if let dict = json as? [String: Any] {
                list = (dict["todos"] as? [[String: Any]])
                    ?? (dict["steps"] as? [[String: Any]])
                    ?? (dict["plan"] as? [[String: Any]])
                    ?? (dict["items"] as? [[String: Any]])
            } else {
                list = nil
            }
            if let list, !list.isEmpty {
                var out: [AgentPlanStep] = []
                for (idx, entry) in list.enumerated() {
                    let text = (jsonString(entry["content"])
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

        // 2. Fallback: Markdown checklist lines (`- [x]`, `- [~]`, `- [ ]`).
        var out: [AgentPlanStep] = []
        let lines = trimmed.split(separator: "\n", omittingEmptySubsequences: true)
        for (idx, rawLine) in lines.enumerated() {
            let line = rawLine.trimmingCharacters(in: .whitespaces)
            let status: TodoStatus
            let body: Substring
            if line.hasPrefix("- [x] ") || line.hasPrefix("- [X] ") || line.hasPrefix("* [x] ") || line.hasPrefix("* [X] ") {
                status = .done
                body = line.dropFirst(6)
            } else if line.hasPrefix("- [~] ") || line.hasPrefix("* [~] ") || line.hasPrefix("- [/] ") {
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
    let streamItems: [AgentItem]
    let chrome: ChromePalette
    let typography: AgentChatTypography

    var body: some View {
        let todoList = TodoStore.shared.list(host: pane.host, key: .pane(pane.id))
        if let model = AgentPlanCardModel.resolve(todoList: todoList, streamItems: streamItems) {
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
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(model.steps) { step in
                        stepRow(step)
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
        } else {
            rowContent
        }
    }
}
