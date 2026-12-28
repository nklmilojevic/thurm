import SwiftUI

enum ChatInspection: String, CaseIterable, Identifiable {
    case changes = "Changes"
    case plan = "Plan"
    case activity = "Activity"

    var id: Self { self }
    var symbol: String {
        switch self {
        case .changes: "doc.badge.plus"
        case .plan: "checklist"
        case .activity: "waveform.path.ecg"
        }
    }
}

struct AgentChatWorkspaceBar: View {
    let pane: PaneKey
    let state: AgentPaneLiveState
    let chrome: ChromePalette
    let connected: Bool
    @Binding var inspection: ChatInspection?
    let onTerminal: () -> Void

    private var status: String {
        if !connected { return "Offline" }
        if state.acpState?.pendingPermissionId != nil || state.agentStatus == .needsInput { return "Needs you" }
        if state.acpState?.stopping == true { return "Stopping" }
        if state.isWorking || state.acpState?.turnActive == true { return "Working" }
        if state.agentStatus == .error { return "Failed" }
        return state.agentStatus == .done ? "Finished" : "Ready"
    }

    var body: some View {
        HStack(spacing: 10) {
            Text(state.agentName).fontWeight(.medium).lineLimit(1)
            Text(status)
                .foregroundStyle(Color(nsColor: connected ? chrome.accent : chrome.warning))
                .fixedSize()
            Spacer(minLength: 0)
            ViewThatFits(in: .horizontal) {
                controls(labels: true)
                controls(labels: false)
                Menu {
                    ForEach(ChatInspection.allCases) { detail in
                        Button(detail.rawValue) { inspection = detail }
                    }
                    Button("Terminal", action: onTerminal)
                } label: {
                    Image(systemName: "sidebar.right")
                }
                .menuStyle(.borderlessButton)
                .accessibilityLabel("Chat details and terminal")
                .fixedSize()
            }
            .layoutPriority(-1)
        }
        .font(.system(size: 12))
        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
        .padding(.horizontal, 14)
        .frame(height: 40)
        .overlay(alignment: .bottom) { Divider() }
    }

    private func controls(labels: Bool) -> some View {
        HStack(spacing: 12) {
            ForEach(ChatInspection.allCases) { detail in
                Button {
                    inspection = inspection == detail ? nil : detail
                } label: {
                    HStack(spacing: 5) {
                        Image(systemName: detail.symbol)
                        if labels { Text(detail.rawValue) }
                    }
                    .frame(minWidth: 22, minHeight: 24)
                    .contentShape(Rectangle())
                }
                .accessibilityLabel(detail.rawValue)
                .accessibilityAddTraits(inspection == detail ? .isSelected : [])
                .help(detail.rawValue)
                .foregroundStyle(Color(nsColor: inspection == detail ? chrome.accent : chrome.contentSecondary))
            }
            Divider().frame(height: 14)
            Button(action: onTerminal) {
                HStack(spacing: 5) {
                    Image(systemName: "terminal")
                    if labels { Text("Terminal") }
                }
                .frame(minWidth: 22, minHeight: 24)
            }
            .accessibilityLabel("Terminal")
            .help("Return to Terminal (⇧⌘M)")
        }
        .buttonStyle(.plain)
        .fixedSize()
    }
}

extension AgentChatActivityGroup {
    func expansionKey(in expanded: Set<UInt64>) -> UInt64? {
        guard !expanded.isEmpty else { return nil }
        return steps.first(where: { expanded.contains($0.seq) })?.seq
    }

    func toggleExpansion(in expanded: inout Set<UInt64>) {
        if let key = expansionKey(in: expanded) {
            expanded.remove(key)
        } else {
            expanded.insert(firstSeq)
        }
    }
}

@MainActor
struct AgentChatActivityState {
    let tool: AgentLiveToolState
    private(set) var groupID: String?
    var showsWorkingRow: Bool { tool.isLiveWorking && groupID == nil }

    init(stream: PaneAgentStream, pane: AgentPaneLiveState) {
        let run = stream.activeToolRun
        tool = AgentLiveToolState.resolve(
            agentStatus: pane.agentStatus, activeToolRun: run,
            suppressedThroughToolSeq: pane.suppressedThroughToolSeq,
            gitRoot: pane.gitRoot, cwd: pane.cwd
        )
        guard tool.isLiveWorking else { return }
        for item in stream.displayItems.reversed() {
            if case .user = item { return }
            guard case .activity(let group) = item else { continue }
            if tool.activeToolLabel != nil {
                if group.inFlightTool?.seq != run?.seq { continue }
            } else {
                guard stream.displayItems.last?.id == item.id, case .thinking = group.steps.last,
                      !group.hasInFlightTool else { return }
            }
            groupID = group.id
            return
        }
    }
}

struct AgentChatChange: Identifiable, Equatable {
    let path: String
    let diff: String?
    var id: String { path }

    static func files(in groups: [AgentChatActivityGroup]) -> [Self] {
        var files: [String: Self] = [:]
        for group in groups {
            for run in group.toolRuns {
                for change in changes(for: run) {
                    files[change.path] = change
                }
            }
        }
        return files.values.sorted { $0.path < $1.path }
    }

    static func changes(for run: AgentToolRun) -> [Self] {
        guard run.isDiff || AgentChatActivityGroup.category(for: run.name) == .edit else { return [] }
        for text in [run.detail, run.output].compactMap({ $0 }) {
            let sections = sections(in: text)
            if !sections.isEmpty { return sections }
        }
        let path = run.summary.trimmingCharacters(in: .whitespacesAndNewlines)
        guard NvimOpenPathValidator.isValidPath(path), !path.contains("://"), !path.hasSuffix("/"),
              !["edit", "write", "patch", "apply_patch"].contains(path.lowercased()),
              !path.prefix(while: { $0 != "/" }).contains(where: \.isWhitespace) else { return [] }
        return [Self(path: path, diff: run.isDiff ? run.detail ?? run.output : nil)]
    }

    private static func sections(in text: String) -> [Self] {
        let lines = text.split(separator: "\n", omittingEmptySubsequences: false)
        let prefixes = ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
        var headers: [(index: Int, path: String)] = []
        for (i, line) in lines.enumerated() {
            if let prefix = prefixes.first(where: { line.hasPrefix($0) }) {
                headers.append((i, String(line.dropFirst(prefix.count))))
            } else if line.hasPrefix("--- "), i + 1 < lines.count, lines[i + 1].hasPrefix("+++ ") {
                let old = line.dropFirst(4).prefix { $0 != "\t" }
                let new = lines[i + 1].dropFirst(4).prefix { $0 != "\t" }
                let git = (old.hasPrefix("a/") || old == "/dev/null") &&
                    (new.hasPrefix("b/") || new == "/dev/null")
                let path = new == "/dev/null" ? old : new
                headers.append((i, String(path.dropFirst(git ? 2 : 0))))
            }
        }
        return headers.indices.compactMap { i in
            let header = headers[i]
            guard NvimOpenPathValidator.isValidPath(header.path), header.path != "/dev/null" else { return nil }
            let end = i + 1 < headers.count ? headers[i + 1].index : lines.endIndex
            return Self(path: header.path, diff: lines[header.index..<end].joined(separator: "\n"))
        }
    }
}

struct AgentChatInspector: View {
    let selection: ChatInspection
    let pane: PaneKey
    @ObservedObject var stream: PaneAgentStream
    let state: AgentPaneLiveState
    let chrome: ChromePalette
    let onQuickLook: (String) -> Void
    let onDiff: ((String) -> Void)?
    let close: () -> Void

    @State private var expanded: Set<UInt64> = []
    @State private var thinking: Set<UInt64> = []
    @State private var tools: Set<String> = []

    private var typography: AgentChatTypography {
        AgentChatTypography(baseSize: SessionManager.shared.effectiveFontSize)
    }

    private var groups: [AgentChatActivityGroup] {
        stream.displayItems.compactMap { item in
            if case .activity(let group) = item { return group }
            return nil
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Label(selection.rawValue, systemImage: selection.symbol).fontWeight(.medium)
                Spacer()
                Button(action: close) { Image(systemName: "xmark.circle.fill") }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Close details")
                    .keyboardShortcut(.cancelAction)
            }
            .padding(14)
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 14) {
                    switch selection {
                    case .changes:
                        changes
                    case .plan:
                        let todos = TodoStore.shared.list(host: pane.host, key: .pane(pane.id))
                        if AgentPlanCardModel.resolve(todoList: todos, cachedTranscriptPlan: stream.cachedTranscriptPlan) != nil {
                            AgentMacInlinePlanSection(pane: pane, cachedTranscriptPlan: stream.cachedTranscriptPlan,
                                                      chrome: chrome, typography: typography)
                        } else {
                            Text("No plan for this conversation.")
                        }
                    case .activity:
                        let activity = groups
                        let live = AgentChatActivityState(stream: stream, pane: state)
                        if activity.isEmpty { Text("No tool activity yet.") }
                        ForEach(activity) { group in
                            AgentMacActivityRailView(
                                pane: pane, group: group, isLive: live.groupID == group.id,
                                isExpanded: group.expansionKey(in: expanded) != nil,
                                expandedThinking: $thinking, expandedTools: $tools,
                                gitRoot: state.gitRoot, cwd: state.cwd, chrome: chrome, typography: typography,
                                onToggleExpand: { group.toggleExpansion(in: &expanded) },
                                onQuickLookPath: onQuickLook, onOpenFileDiff: onDiff
                            )
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(14)
            }
            .id(selection)
        }
        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
        .background(Color(nsColor: chrome.canvas))
        .overlay(alignment: .leading) { Divider() }
    }

    private var changes: some View {
        let files = AgentChatChange.files(in: groups)
        return VStack(alignment: .leading, spacing: 14) {
            Text(files.isEmpty ? "No edits in loaded history." : "Edited in loaded history")
                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
            ForEach(files) { file in
                AgentMacFileActionRow(pane: pane, path: file.path, chrome: chrome,
                                      onQuickLook: { onQuickLook(file.path) },
                                      onOpenDiff: onDiff.map { open in { open(file.path) } })
                if let onDiff {
                    Button("Review diff") { onDiff(file.path) }
                        .buttonStyle(.link)
                        .accessibilityLabel("Review diff for \(file.path)")
                } else if let diff = file.diff, !diff.isEmpty {
                    DisclosureGroup("Review diff") {
                        Text(verbatim: diff)
                            .font(.system(size: typography.caption, design: .monospaced))
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .accessibilityLabel("Review diff for \(file.path)")
                }
                Divider()
            }
        }
    }
}

struct AgentToolOutput: View {
    let run: AgentToolRun
    let chrome: ChromePalette
    let typography: AgentChatTypography

    var body: some View {
        let parts = [run.detail, run.output == run.detail ? nil : run.output].compactMap { $0 }.filter { !$0.isEmpty }
        if !parts.isEmpty {
            DisclosureGroup(run.isError ? "Failure output" : "Show output") {
                ScrollView {
                    Text(verbatim: parts.joined(separator: "\n"))
                        .font(.system(size: typography.caption, design: .monospaced))
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(8)
                }
                .frame(maxHeight: 220)
                .background(Color(nsColor: chrome.surface), in: RoundedRectangle(cornerRadius: 8))
                if run.truncated { Text("Output truncated by agent") }
            }
            .font(.system(size: typography.caption))
            .foregroundStyle(Color(nsColor: run.isError ? chrome.danger : chrome.contentSecondary))
        }
    }
}
