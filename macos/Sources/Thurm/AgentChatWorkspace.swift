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
    enum ID: Hashable {
        case file(String)
        case summary(String)
    }

    enum DiffSource {
        case transcript
        case acp
    }

    struct WorkingRevision: Equatable {
        let seq: UInt64
        let callID: String
        var successfulWrites: [UInt64] = []
    }

    let path: String
    let diff: String?
    var summaryOnly = false
    private(set) var workingRevision: WorkingRevision?
    var id: ID { summaryOnly ? .summary(path) : .file(path) }
    var actionPath: String? { summaryOnly ? nil : path }

    // Remote paths must be compared lexically without resolving links on this Mac.
    private static func pathKey(_ path: String) -> String {
        let parts = path.split(separator: "/").filter { $0 != "." }
        return (path.hasPrefix("/") ? "/" : "") + parts.joined(separator: "/")
    }

    private func targetKey(relativeTo root: String) -> String? {
        guard let path = actionPath else { return nil }
        if path.hasPrefix("/") { return Self.pathKey(path) }
        return try? Self.pathKey(DiffPathSecurity.joinRoot(root, relativePath: path))
    }

    func workingPatch(in diff: GitDiff, cwd: String?) -> String {
        guard actionPath != nil else { return "No verified file path." }
        guard let target = targetKey(relativeTo: cwd ?? diff.root), let file = diff.files.first(where: {
            guard let full = try? DiffPathSecurity.joinRoot(diff.root, relativePath: $0.path) else { return false }
            return Self.pathKey(full) == target
        }) else {
            return diff.truncated ? "File unavailable in truncated diff." : "No working tree diff for this file."
        }
        if file.binary { return "Binary file." }
        if file.patch.isEmpty { return "No patch available for this file." }
        return file.truncated ? file.patch + "\n… [truncated]" : file.patch
    }

    static func files(
        in groups: [AgentChatActivityGroup], source: DiffSource = .transcript, cwd: String? = nil
    ) -> [Self] {
        var files: [ID: Self] = [:]
        var successes: [String: [UInt64]] = [:]
        for group in groups {
            for run in group.toolRuns {
                for var change in changes(for: run, source: source) {
                    if change.actionPath != nil, change.diff == nil {
                        change.workingRevision = WorkingRevision(seq: run.seq, callID: run.callId)
                        if run.completed && !run.isError, let key = change.targetKey(relativeTo: cwd ?? "") {
                            successes[key, default: []].append(run.seq)
                        }
                    }
                    files[change.id] = change
                }
            }
        }
        // Keep the original row IDs and share completions across spellings of the same Git target.
        for (id, change) in files where change.workingRevision != nil {
            if let key = change.targetKey(relativeTo: cwd ?? ""), let sequences = successes[key] {
                files[id]?.workingRevision?.successfulWrites = sequences
            }
        }
        return files.values.sorted {
            if $0.path == $1.path { return !$0.summaryOnly && $1.summaryOnly }
            return $0.path < $1.path
        }
    }

    static func changes(for run: AgentToolRun, source: DiffSource = .transcript) -> [Self] {
        if source == .acp, run.isDiff {
            return acpSections(in: run.detail ?? "")
        }
        guard run.isDiff || AgentChatActivityGroup.category(for: run.name) == .edit else { return [] }
        let name = run.name.lowercased()
        let edit = ["edit", "edit_file", "multiedit"].contains(name)
        let write = ["write", "write_file"].contains(name)
        // A headerless Edit contains only removals followed by additions. Even paired
        // a/ and b/ prefixes are source text in that format.
        if run.isDiff, let detail = run.detail, !edit || !isEditBody(detail) {
            let files = sections(in: detail)
            if !files.isEmpty { return files }
        }

        // Write detail is file content, never tool input.
        let path: String
        let summaryOnly: Bool
        if !write, !run.isDiff, let detail = run.detail,
           let input = try? JSONSerialization.jsonObject(with: Data(detail.utf8)) as? [String: Any],
           let target = ["TargetFile", "file_path", "filePath", "path", "Path", "notebook_path"]
            .compactMap({ input[$0] as? String }).first {
            path = target
            summaryOnly = false
        } else {
            guard write || edit else { return [] }
            summaryOnly = true
            // The daemon collapses whitespace and ellipsizes summaries. Never open a guessed path.
            path = run.summary
            guard !path.contains(where: \.isWhitespace), !path.contains("…"), !path.hasSuffix("..."),
                  !["edit", "write", "patch", "apply_patch", "tool", name].contains(path.lowercased()) else { return [] }
        }
        guard valid(path) else { return [] }
        let patch = run.isDiff && run.detail?.isEmpty == false ? run.detail : nil
        return [Self(path: path, diff: patch, summaryOnly: summaryOnly)]
    }

    // The ACP translator emits a repeated path, signed lines and a blank line between files.
    // An additions-only section can also be a truncated transcript Edit, so only parse this
    // format when the pane and stream agree on the active ACP session.
    private static func acpSections(in detail: String) -> [Self] {
        // A blank line alone can precede the daemon's truncation notice.
        let parts = detail.replacingOccurrences(of: "\r\n", with: "\n").components(separatedBy: "\n\n--- ")
        return parts.indices.compactMap { index in
            let section = (index == 0 ? "" : "--- ") + parts[index] + (index + 1 < parts.count ? "\n" : "")
            let lines = section.split(separator: "\n", maxSplits: 2, omittingEmptySubsequences: false)
            guard lines.count == 3, lines[0].hasPrefix("--- "), lines[1].hasPrefix("+++ ") else { return nil }
            let path = String(lines[0].dropFirst(4))
            guard valid(path), lines[1].dropFirst(4).utf8.elementsEqual(path.utf8) else { return nil }
            return Self(path: path, diff: section)
        }
    }

    private static func isEditBody(_ detail: String) -> Bool {
        // An Edit preview can end exactly on a newline. Require positive evidence
        // of a section, since a truncated prefix can look just like two headers.
        guard detail.hasPrefix("--- ") else { return false }
        var adding = false
        for line in detail.utf8.split(separator: UInt8(ascii: "\n")) {
            if line.starts(with: "@@ ".utf8) { return false }
            if line.first == UInt8(ascii: "+") { adding = true }
            if adding, line.first == UInt8(ascii: "-") { return false }
        }
        return true
    }

    private static func valid(_ path: String) -> Bool {
        NvimOpenPathValidator.isValidPath(path) && path != "/dev/null" && !path.contains("://") &&
            !path.hasSuffix("/") && path != "." && path != ".."
    }

    private static func sections(in text: String) -> [Self] {
        let lines = text.replacingOccurrences(of: "\r\n", with: "\n")
            .split(separator: "\n", omittingEmptySubsequences: false)
        let prefixes = ["*** Update File: ", "*** Add File: ", "*** Delete File: "]
        let patch = lines.first == "*** Begin Patch" || prefixes.contains { lines.first?.hasPrefix($0) == true }
        var headers: [(index: Int, path: String)] = []
        var removed = 0
        var added = 0
        var boundary = true
        var gitStart: Int?
        for (i, line) in lines.enumerated() {
            if patch {
                if let prefix = prefixes.first(where: { line.hasPrefix($0) }) {
                    headers.append((i, String(line.dropFirst(prefix.count))))
                } else if line.hasPrefix("*** Move to: "), !headers.isEmpty {
                    headers[headers.count - 1].path = String(line.dropFirst("*** Move to: ".count))
                }
                continue
            }
            if removed > 0 || added > 0 {
                if line.first == "-" || line.first == " " { removed -= 1 }
                if line.first == "+" || line.first == " " { added -= 1 }
                boundary = removed == 0 && added == 0
                continue
            }
            if line.hasPrefix("@@ "), let counts = hunkCounts(line) {
                (removed, added) = counts
                boundary = false
                continue
            }
            if line.hasPrefix("diff --git ") {
                gitStart = i
                boundary = true
                continue
            }
            if line.isEmpty {
                boundary = true
                continue
            }
            if line.hasPrefix("\\ No newline") { continue }
            guard boundary else { continue }
            if gitStart != nil && !line.hasPrefix("--- ") {
                continue
            }
            boundary = false
            guard line.hasPrefix("--- "), i + 1 < lines.count, lines[i + 1].hasPrefix("+++ ") else { continue }
            let old = line.dropFirst(4).prefix { $0 != "\t" }
            let new = lines[i + 1].dropFirst(4).prefix { $0 != "\t" }
            let git = old != new && (old.hasPrefix("a/") || old == "/dev/null") &&
                (new.hasPrefix("b/") || new == "/dev/null")
            // ACP repeats the path. A headerless Edit can itself start with "--- " and "+++ ".
            guard i + 2 < lines.count, !old.isEmpty, !new.isEmpty,
                  old == new || git || lines[i + 2].hasPrefix("@@ ") else { continue }
            let path = new == "/dev/null" ? old : new
            headers.append((gitStart ?? i, String(path.dropFirst(git ? 2 : 0))))
            gitStart = nil
        }
        return headers.indices.compactMap { i in
            let header = headers[i]
            guard valid(header.path) else { return nil }
            let end = i + 1 < headers.count ? headers[i + 1].index : lines.endIndex
            return Self(path: header.path, diff: lines[header.index..<end].joined(separator: "\n"))
        }
    }

    private static func hunkCounts(_ line: Substring) -> (Int, Int)? {
        let fields = line.split(separator: " ", maxSplits: 3)
        guard fields.count == 4, fields[1].first == "-", fields[2].first == "+", fields[3].hasPrefix("@@") else { return nil }
        func count(_ range: Substring) -> Int? {
            let parts = range.split(separator: ",", maxSplits: 1)
            return parts.count == 1 ? 1 : Int(parts[1])
        }
        guard let old = count(fields[1]), let new = count(fields[2]), old >= 0, new >= 0 else { return nil }
        return (old, new)
    }
}

typealias AgentChatDiffLoader = @MainActor @Sendable (PaneKey) async throws -> GitDiff

private struct AgentChatDiffReview: View {
    let pane: PaneKey
    let file: AgentChatChange
    let cwd: String?
    let fontSize: CGFloat
    let fetch: AgentChatDiffLoader
    @Binding var fetchedRoot: String?
    @State private var expanded = false
    @State private var workingPatch: String?

    var body: some View {
        DisclosureGroup("Review diff", isExpanded: $expanded) {
            if file.diff == nil {
                Text("Current working tree").font(.caption).foregroundStyle(.secondary)
            }
            Text(verbatim: file.diff ?? workingPatch ?? "Loading diff…")
                .font(.system(size: fontSize, design: .monospaced))
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .accessibilityLabel("Review diff for \(file.path)")
        .task(id: expanded ? file.workingRevision : nil) {
            workingPatch = nil
            guard expanded, file.workingRevision != nil else { return }
            do {
                let diff = try await fetch(pane)
                guard !Task.isCancelled else { return }
                if cwd == nil, fetchedRoot != diff.root { fetchedRoot = diff.root }
                workingPatch = file.workingPatch(in: diff, cwd: cwd)
            } catch {
                guard !Task.isCancelled else { return }
                workingPatch = error.localizedDescription
            }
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
    let fetchWorkingDiff: AgentChatDiffLoader
    let close: () -> Void

    @State private var expanded: Set<UInt64> = []
    @State private var thinking: Set<UInt64> = []
    @State private var tools: Set<String> = []
    @State private var fetchedRoot: String?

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

    private var diffSource: AgentChatChange.DiffSource {
        guard let acp = state.acpState, !acp.closed, acp.pane == pane.id,
              let session = acp.sessionId, !session.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              session == stream.sessionId, !acp.agent.isEmpty, acp.agent == stream.agentKind else {
            return .transcript
        }
        return .acp
    }

    private var changes: some View {
        // Without a pane directory, workingPatch resolves relative paths against the fetched Git root.
        let files = AgentChatChange.files(in: groups, source: diffSource, cwd: state.cwd ?? fetchedRoot)
        return VStack(alignment: .leading, spacing: 14) {
            Text(files.isEmpty ? "No edits in loaded history." : "Edited in loaded history")
                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
            ForEach(files) { file in
                if let path = file.actionPath {
                    AgentMacFileActionRow(pane: pane, path: path, chrome: chrome,
                                          onQuickLook: { onQuickLook(path) },
                                          onOpenDiff: onDiff.map { open in { open(path) } })
                } else {
                    Label {
                        Text(verbatim: file.path)
                    } icon: {
                        Image(systemName: "doc.text")
                    }
                    .font(.system(size: typography.caption, design: .monospaced))
                    .help("Only a tool summary was recorded for this edit.")
                }
                if let onDiff, let path = file.actionPath {
                    Button("Review diff") { onDiff(path) }
                        .buttonStyle(.link)
                        .accessibilityLabel("Review diff for \(file.path)")
                } else if file.diff != nil || file.workingRevision != nil {
                    AgentChatDiffReview(pane: pane, file: file, cwd: state.cwd,
                                        fontSize: typography.caption, fetch: fetchWorkingDiff, fetchedRoot: $fetchedRoot)
                        .id(state.cwd)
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
