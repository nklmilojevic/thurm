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

struct AgentChatInspector: View {
    let selection: ChatInspection
    let pane: PaneKey
    @ObservedObject var stream: PaneAgentStream
    let state: AgentPaneLiveState
    let chrome: ChromePalette
    let onQuickLook: (String) -> Void
    let onDiff: ((String) -> Void)?
    let close: () -> Void

    @State private var expanded: Set<String> = []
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
                        if activity.isEmpty { Text("No tool activity yet.") }
                        ForEach(activity) { group in
                            AgentMacActivityRailView(
                                pane: pane, group: group, isLive: state.isWorking && activity.last?.id == group.id,
                                isExpanded: expanded.contains(group.id), expandedThinking: $thinking, expandedTools: $tools,
                                gitRoot: state.gitRoot, cwd: state.cwd, chrome: chrome, typography: typography,
                                onToggleExpand: {
                                    if !expanded.insert(group.id).inserted { expanded.remove(group.id) }
                                },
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
        let paths = Set(groups.flatMap { $0.editedFilePaths(gitRoot: state.gitRoot, cwd: state.cwd) }).sorted()
        return VStack(alignment: .leading, spacing: 14) {
            Text(paths.isEmpty ? "No edits in loaded history." : "Edited in loaded history")
                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
            ForEach(paths, id: \.self) { path in
                AgentMacFileActionRow(pane: pane, path: path, chrome: chrome,
                                      onQuickLook: { onQuickLook(path) },
                                      onOpenDiff: onDiff.map { open in { open(path) } })
                if let onDiff {
                    Button("Review diff") { onDiff(path) }
                        .buttonStyle(.link)
                        .accessibilityLabel("Review diff for \(path)")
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
