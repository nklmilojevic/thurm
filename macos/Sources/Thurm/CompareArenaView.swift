import AppKit
import SwiftUI

// MARK: - Compare Arena Models

struct ArenaCandidateSummary: Identifiable, Equatable, Sendable {
    var id: String { task.id }
    let index: Int
    let task: TaskRecord
    let diffResult: TaskDiffResult?
    let error: String?
    let isLoading: Bool
    let agentStatus: AgentStatus?

    var displayPreset: String {
        let p = task.preset?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return p.isEmpty ? "Shell" : p
    }

    var commitCount: Int {
        guard let diffResult else { return 0 }
        return max(Int(diffResult.ahead), diffResult.commits.count)
    }

    var totalAdded: UInt32 {
        diffResult?.diff.files.reduce(0) { $0 &+ $1.added } ?? 0
    }

    var totalRemoved: UInt32 {
        diffResult?.diff.files.reduce(0) { $0 &+ $1.removed } ?? 0
    }

    var changedFileCount: Int {
        diffResult?.diff.files.count ?? 0
    }

    var statusLabel: String {
        if task.status == .merged { return "Merged" }
        if task.status == .failed { return "Failed" }
        if let agentStatus {
            switch agentStatus {
            case .working: return "Working"
            case .needsInput: return "Needs Input"
            case .done: return "Done"
            case .error: return "Error"
            case .idle: return "Idle"
            }
        }
        return task.status.label
    }
}

struct ArenaUnifiedFileEntry: Identifiable, Equatable, Sendable {
    var id: String { path }
    let path: String
    /// Keyed by `TaskRecord.id`.
    let candidateDeltas: [String: GitDiffFile]

    var candidateCount: Int { candidateDeltas.count }
    var isMultiCandidate: Bool { candidateCount > 1 }
    var totalAdded: UInt32 { candidateDeltas.values.reduce(0) { $0 &+ $1.added } }
    var totalRemoved: UInt32 { candidateDeltas.values.reduce(0) { $0 &+ $1.removed } }

    var filename: String { (path as NSString).lastPathComponent }
    var directory: String? {
        let dir = (path as NSString).deletingLastPathComponent
        return dir.isEmpty || dir == "." ? nil : dir
    }
}

// MARK: - Compare Arena View Model

@MainActor
final class CompareArenaModel: ObservableObject {
    struct Transport: Sendable {
        var loadTasks: @MainActor @Sendable (_ group: String) async -> [TaskRecord]
        var loadDiff: @MainActor @Sendable (_ taskID: String) async throws -> TaskDiffResult
        var mergeTask: @MainActor @Sendable (
            _ taskID: String,
            _ strategy: MergeStrategy,
            _ targetBranch: String?,
            _ force: Bool
        ) async throws -> TaskMergeOutcome
        var cleanupTask: @MainActor @Sendable (
            _ taskID: String,
            _ force: Bool,
            _ runTeardown: Bool
        ) async throws -> TaskCleanupOutcome
        var paneInfo: @MainActor @Sendable (_ pane: PaneKey) -> PaneInfo?
        var focusPane: @MainActor @Sendable (_ pane: PaneKey) -> Void

        static let live = Transport(
            loadTasks: { group in
                _ = try? await TasksStore.shared.listTasks()
                return TasksStore.shared.tasks(inCompareGroup: group)
            },
            loadDiff: { taskID in
                try await TasksStore.shared.diff(id: taskID)
            },
            mergeTask: { taskID, strategy, targetBranch, force in
                try await TasksStore.shared.merge(
                    id: taskID,
                    strategy: strategy,
                    targetBranch: targetBranch,
                    force: force
                )
            },
            cleanupTask: { taskID, force, runTeardown in
                try await TasksStore.shared.cleanup(
                    id: taskID,
                    force: force,
                    runTeardown: runTeardown,
                    deferOnOffline: false
                )
            },
            paneInfo: { pane in
                SessionManager.shared.panes[pane]
            },
            focusPane: { pane in
                SessionManager.shared.focusPane(pane, activate: true)
            }
        )
    }

    let group: String
    private let transport: Transport
    var onStateChanged: (() -> Void)?

    @Published private(set) var candidates: [TaskRecord] = []
    @Published private(set) var diffsByTaskID: [String: TaskDiffResult] = [:]
    @Published private(set) var loadingTaskIDs: Set<String> = []
    @Published private(set) var errorsByTaskID: [String: String] = [:]

    @Published var selectedFilePath: String?
    @Published var fileFilter: String = ""
    @Published var showMultiCandidateOnly: Bool = false

    @Published var winnerSelectionExpanded: Bool
    @Published var selectedWinnerTaskID: String?
    @Published var mergeStrategy: MergeStrategy = .merge
    @Published var targetBranch: String = ""
    @Published var forceMerge: Bool = false
    @Published var cleanupWinnerAfterMerge: Bool = true
    @Published var cleanupLosersAfterMerge: Bool = true
    @Published var forceCleanupLosers: Bool = false

    @Published private(set) var isMerging: Bool = false
    @Published private(set) var mergeOutcome: TaskMergeOutcome?
    @Published private(set) var mergeError: String?
    @Published private(set) var cleanupWarnings: [String] = []

    private var reloadGeneration: UInt64 = 0

    init(
        group: String,
        initialCandidates: [TaskRecord] = [],
        focusWinnerSelection: Bool = false,
        transport: Transport = .live
    ) {
        self.group = group
        self.candidates = initialCandidates
        self.selectedWinnerTaskID = initialCandidates.first?.id
        self.winnerSelectionExpanded = focusWinnerSelection
        self.transport = transport
    }

    var candidateSummaries: [ArenaCandidateSummary] {
        candidates.enumerated().map { idx, task in
            let info = task.paneKey.flatMap { transport.paneInfo($0) }
            return ArenaCandidateSummary(
                index: idx,
                task: task,
                diffResult: diffsByTaskID[task.id],
                error: errorsByTaskID[task.id],
                isLoading: loadingTaskIDs.contains(task.id),
                agentStatus: info?.agent?.status
            )
        }
    }

    var unifiedFiles: [ArenaUnifiedFileEntry] {
        var byPath: [String: [String: GitDiffFile]] = [:]
        for task in candidates {
            guard let files = diffsByTaskID[task.id]?.gitDiff.files else { continue }
            for file in files {
                byPath[file.path, default: [:]][task.id] = file
            }
        }
        return byPath.map { path, deltas in
            ArenaUnifiedFileEntry(path: path, candidateDeltas: deltas)
        }
        .sorted { lhs, rhs in
            if lhs.isMultiCandidate != rhs.isMultiCandidate {
                return lhs.isMultiCandidate && !rhs.isMultiCandidate
            }
            if lhs.candidateCount != rhs.candidateCount {
                return lhs.candidateCount > rhs.candidateCount
            }
            return lhs.path.localizedStandardCompare(rhs.path) == .orderedAscending
        }
    }

    var filteredUnifiedFiles: [ArenaUnifiedFileEntry] {
        let query = fileFilter.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return unifiedFiles.filter { entry in
            if showMultiCandidateOnly && !entry.isMultiCandidate {
                return false
            }
            if !query.isEmpty && !entry.path.lowercased().contains(query) {
                return false
            }
            return true
        }
    }

    var multiCandidateFileCount: Int {
        unifiedFiles.filter(\.isMultiCandidate).count
    }

    var canMergeWinner: Bool {
        guard !isMerging,
              let winnerID = selectedWinnerTaskID,
              candidates.contains(where: { $0.id == winnerID }) else { return false }
        return true
    }

    func reloadAll() async {
        reloadGeneration &+= 1
        let gen = reloadGeneration

        let loaded = await transport.loadTasks(group)
        guard gen == reloadGeneration else { return }
        if !loaded.isEmpty {
            candidates = loaded
        }
        if let currentWinner = selectedWinnerTaskID,
           candidates.contains(where: { $0.id == currentWinner }) {
            // Keep existing selection.
        } else {
            selectedWinnerTaskID = candidates.first?.id
        }

        let currentIDs = Set(candidates.map(\.id))
        diffsByTaskID = diffsByTaskID.filter { currentIDs.contains($0.key) }
        errorsByTaskID = errorsByTaskID.filter { currentIDs.contains($0.key) }
        loadingTaskIDs = currentIDs

        await withTaskGroup(of: (String, Result<TaskDiffResult, Error>).self) { groupTask in
            for task in candidates {
                let id = task.id
                let loader = transport.loadDiff
                groupTask.addTask {
                    do {
                        let diff = try await loader(id)
                        return (id, .success(diff))
                    } catch {
                        return (id, .failure(error))
                    }
                }
            }

            for await (taskID, result) in groupTask {
                guard gen == reloadGeneration else { return }
                loadingTaskIDs.remove(taskID)
                switch result {
                case .success(let diff):
                    diffsByTaskID[taskID] = diff
                    errorsByTaskID.removeValue(forKey: taskID)
                case .failure(let error):
                    errorsByTaskID[taskID] = error.localizedDescription
                }
            }
        }

        guard gen == reloadGeneration else { return }
        ensureSelectedFile()
        onStateChanged?()
    }

    func applyDiffForTesting(_ diff: TaskDiffResult) {
        if !candidates.contains(where: { $0.id == diff.task.id }) {
            candidates.append(diff.task)
        }
        diffsByTaskID[diff.task.id] = diff
        errorsByTaskID.removeValue(forKey: diff.task.id)
        loadingTaskIDs.remove(diff.task.id)
        if selectedWinnerTaskID == nil {
            selectedWinnerTaskID = diff.task.id
        }
        ensureSelectedFile()
    }

    func focusCandidatePane(_ summary: ArenaCandidateSummary) {
        guard let pane = summary.task.paneKey else { return }
        transport.focusPane(pane)
    }

    func selectWinner(_ taskID: String) {
        selectedWinnerTaskID = taskID
        winnerSelectionExpanded = true
        mergeError = nil
    }

    @discardableResult
    func mergeWinnerAndCleanup() async -> TaskMergeOutcome? {
        guard let winnerID = selectedWinnerTaskID,
              let winner = candidates.first(where: { $0.id == winnerID }),
              !isMerging else {
            return nil
        }

        isMerging = true
        mergeError = nil
        mergeOutcome = nil
        cleanupWarnings = []
        defer { isMerging = false }

        let target = targetBranch.trimmingCharacters(in: .whitespacesAndNewlines)
        let normalizedTarget = target.isEmpty ? nil : target

        let outcome: TaskMergeOutcome
        do {
            outcome = try await transport.mergeTask(winnerID, mergeStrategy, normalizedTarget, forceMerge)
        } catch {
            mergeError = error.localizedDescription
            return nil
        }

        guard outcome.merged else {
            mergeOutcome = outcome
            mergeError = outcome.message
            return outcome
        }

        mergeOutcome = outcome
        if let idx = candidates.firstIndex(where: { $0.id == winnerID }) {
            candidates[idx].status = .merged
        }

        var cleanedIDs: Set<String> = []
        if cleanupWinnerAfterMerge {
            do {
                _ = try await transport.cleanupTask(winnerID, forceMerge, true)
                cleanedIDs.insert(winnerID)
            } catch {
                cleanupWarnings.append("Kept winner \(winner.slug): \(error.localizedDescription)")
            }
        }

        if cleanupLosersAfterMerge {
            let losers = candidates.filter { $0.id != winnerID }
            for loser in losers {
                do {
                    _ = try await transport.cleanupTask(loser.id, forceCleanupLosers, true)
                    cleanedIDs.insert(loser.id)
                } catch {
                    let loserLabel = (loser.preset?.isEmpty == false) ? loser.preset! : loser.slug
                    cleanupWarnings.append("Kept \(loserLabel) (\(loser.slug)): \(error.localizedDescription)")
                }
            }
        }

        if !cleanedIDs.isEmpty {
            candidates.removeAll { cleanedIDs.contains($0.id) }
            for id in cleanedIDs {
                diffsByTaskID.removeValue(forKey: id)
                errorsByTaskID.removeValue(forKey: id)
            }
            if let currentWinner = selectedWinnerTaskID, !candidates.contains(where: { $0.id == currentWinner }) {
                selectedWinnerTaskID = candidates.first?.id
            }
            ensureSelectedFile()
        }

        onStateChanged?()
        return outcome
    }

    private func ensureSelectedFile() {
        let all = unifiedFiles
        if let current = selectedFilePath, all.contains(where: { $0.path == current }) {
            return
        }
        selectedFilePath = all.first?.path
    }
}

// MARK: - SwiftUI Compare Arena Sheet

@MainActor
struct CompareArenaView: View {
    @ObservedObject var model: CompareArenaModel
    let onClose: () -> Void

    @Environment(\.settingsTheme) private var theme

    private var chrome: ChromePalette {
        SessionManager.shared.config.chrome
    }

    private var chromeColors: ChromeColors {
        let t = SessionManager.shared.config.theme
        return ChromeColors(
            background: t.background,
            foreground: t.foreground,
            cursor: t.cursor,
            palette: t.palette,
            isDark: t.isDark,
            p3: SessionManager.shared.config.displayP3
        )
    }

    var body: some View {
        VStack(spacing: 0) {
            topHeaderBar
            ThemedHairline()

            HSplitView {
                fileSidebar
                    .frame(minWidth: 210, idealWidth: 250, maxWidth: 320)

                candidateColumnsArea
                    .frame(minWidth: 520, maxWidth: .infinity, maxHeight: .infinity)
            }

            if model.winnerSelectionExpanded {
                ThemedHairline()
                winnerMergePanel
            }

            ThemedHairline()
            footerBar
        }
        .frame(minWidth: 840, idealWidth: 1080, minHeight: 540, idealHeight: 740)
        .background(theme.windowBackground)
        .foregroundStyle(theme.primaryText)
        .task {
            await model.reloadAll()
        }
    }

    // MARK: Top Header

    private var topHeaderBar: some View {
        HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 8) {
                    Image(systemName: "square.split.2x1")
                        .foregroundStyle(theme.accent)
                    Text("Compare Arena")
                        .font(.system(size: 16, weight: .semibold))
                        .foregroundStyle(theme.primaryText)
                    Text(model.group)
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(theme.secondaryText)
                        .padding(.horizontal, 7)
                        .padding(.vertical, 2)
                        .background(Capsule().fill(theme.controlFill))
                }
                Text("\(model.candidates.count) candidates · \(model.unifiedFiles.count) changed file(s) · \(model.multiCandidateFileCount) shared")
                    .font(.system(size: 12))
                    .foregroundStyle(theme.secondaryText)
            }

            Spacer()

            Button {
                Task { await model.reloadAll() }
            } label: {
                Label("Refresh", systemImage: "arrow.clockwise")
                    .font(.system(size: 12, weight: .medium))
            }
            .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
            .disabled(!model.loadingTaskIDs.isEmpty)

            Button(model.winnerSelectionExpanded ? "Hide Winner Panel" : "Select Winner & Merge…") {
                model.winnerSelectionExpanded.toggle()
            }
            .buttonStyle(ThemedPillButtonStyle(variant: .prominent))
            .disabled(model.candidates.isEmpty)
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 12)
    }

    // MARK: Left File Sidebar

    private var fileSidebar: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                Image(systemName: "magnifyingglass")
                    .font(.system(size: 11))
                    .foregroundStyle(theme.tertiaryText)
                TextField(
                    "",
                    text: $model.fileFilter,
                    prompt: Text("Filter files…").foregroundColor(theme.tertiaryText)
                )
                .textFieldStyle(.plain)
                .font(.system(size: 12))
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 5)
            .background(RoundedRectangle(cornerRadius: 6, style: .continuous).fill(theme.inputBackground))
            .overlay(RoundedRectangle(cornerRadius: 6, style: .continuous).strokeBorder(theme.inputBorder, lineWidth: 0.75))

            if model.multiCandidateFileCount > 0 {
                Toggle("Multi-candidate only (\(model.multiCandidateFileCount))", isOn: $model.showMultiCandidateOnly)
                    .font(.system(size: 11.5))
                    .toggleStyle(.checkbox)
            }

            ThemedHairline()

            if model.filteredUnifiedFiles.isEmpty {
                VStack(spacing: 6) {
                    Spacer()
                    Text(model.loadingTaskIDs.isEmpty ? "No changed files" : "Loading diffs…")
                        .font(.system(size: 12))
                        .foregroundStyle(theme.secondaryText)
                    Spacer()
                }
                .frame(maxWidth: .infinity)
            } else {
                List(model.filteredUnifiedFiles, selection: $model.selectedFilePath) { entry in
                    fileSidebarRow(entry)
                        .tag(entry.path)
                        .listRowInsets(EdgeInsets(top: 4, leading: 6, bottom: 4, trailing: 6))
                }
                .listStyle(.sidebar)
                .scrollContentBackground(.hidden)
            }
        }
        .padding(10)
        .background(theme.sidebarBackground)
    }

    private func fileSidebarRow(_ entry: ArenaUnifiedFileEntry) -> some View {
        let isSelected = model.selectedFilePath == entry.path
        return HStack(spacing: 6) {
            VStack(alignment: .leading, spacing: 2) {
                Text(entry.filename)
                    .font(.system(size: 12, weight: entry.isMultiCandidate ? .semibold : .regular, design: .monospaced))
                    .foregroundStyle(isSelected ? theme.accentOnSoft : theme.primaryText)
                    .lineLimit(1)
                if let dir = entry.directory {
                    Text(dir)
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(theme.tertiaryText)
                        .lineLimit(1)
                        .truncationMode(.head)
                }
            }
            Spacer(minLength: 4)
            if entry.isMultiCandidate {
                Text("\(entry.candidateCount)/\(max(entry.candidateCount, model.candidates.count))")
                    .font(.system(size: 10, weight: .semibold, design: .monospaced))
                    .foregroundStyle(theme.accentOnSoft)
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1.5)
                    .background(Capsule().fill(theme.accentSoft))
            }
            HStack(spacing: 3) {
                if entry.totalAdded > 0 {
                    Text("+\(entry.totalAdded)")
                        .foregroundStyle(theme.success)
                }
                if entry.totalRemoved > 0 {
                    Text("-\(entry.totalRemoved)")
                        .foregroundStyle(theme.danger)
                }
            }
            .font(.system(size: 10.5, design: .monospaced))
        }
        .contentShape(Rectangle())
        .onTapGesture {
            model.selectedFilePath = entry.path
        }
    }

    // MARK: Side-by-Side Candidate Columns

    private var candidateColumnsArea: some View {
        let summaries = model.candidateSummaries
        let selectedPath = model.selectedFilePath

        return VStack(spacing: 0) {
            // Fixed candidate header columns
            HStack(alignment: .top, spacing: 1) {
                ForEach(summaries) { summary in
                    candidateHeaderCard(summary)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
            .background(theme.cardBorder)

            ThemedHairline()

            if summaries.isEmpty {
                VStack(spacing: 8) {
                    Spacer()
                    Text("No active candidates in this Compare Arena group.")
                        .font(.system(size: 13))
                        .foregroundStyle(theme.secondaryText)
                    Spacer()
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if let selectedPath {
                // Single vertical ScrollView ensures synchronized vertical scrolling across all 2-3 columns.
                ScrollView(.vertical) {
                    HStack(alignment: .top, spacing: 1) {
                        ForEach(summaries) { summary in
                            candidateDiffColumn(summary: summary, filePath: selectedPath)
                                .frame(maxWidth: .infinity, alignment: .topLeading)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .topLeading)
                }
                .background(Color(nsColor: chrome.canvas))
            } else {
                VStack(spacing: 8) {
                    Spacer()
                    Text(model.loadingTaskIDs.isEmpty ? "Select a changed file to compare diffs." : "Loading candidate diffs…")
                        .font(.system(size: 13))
                        .foregroundStyle(theme.secondaryText)
                    Spacer()
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
    }

    private func candidateHeaderCard(_ summary: ArenaCandidateSummary) -> some View {
        let isWinner = model.selectedWinnerTaskID == summary.id
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Text("#\(summary.index + 1)")
                    .font(.system(size: 10.5, weight: .bold, design: .monospaced))
                    .foregroundStyle(theme.accentOnSoft)
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1.5)
                    .background(Capsule().fill(theme.accentSoft))

                Text(summary.displayPreset)
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(theme.primaryText)

                statusBadge(for: summary)

                Spacer()

                if summary.isLoading {
                    ProgressView().controlSize(.small)
                }
            }

            HStack(spacing: 8) {
                Text(summary.task.branch)
                    .font(.system(size: 11, design: .monospaced))
                    .foregroundStyle(theme.secondaryText)
                    .lineLimit(1)
                    .truncationMode(.middle)

                Spacer()

                Text("\(summary.commitCount) commit\(summary.commitCount == 1 ? "" : "s")")
                    .font(.system(size: 11))
                    .foregroundStyle(theme.secondaryText)

                HStack(spacing: 4) {
                    Text("+\(summary.totalAdded)")
                        .foregroundStyle(theme.success)
                    Text("-\(summary.totalRemoved)")
                        .foregroundStyle(theme.danger)
                }
                .font(.system(size: 11, weight: .medium, design: .monospaced))

                if summary.diffResult?.dirty == true {
                    Text("dirty")
                        .font(.system(size: 10, weight: .medium))
                        .foregroundStyle(theme.warningOnSoft)
                        .padding(.horizontal, 5)
                        .padding(.vertical, 1)
                        .background(Capsule().fill(theme.warningSoft))
                }
            }

            if let err = summary.error {
                Text(err)
                    .font(.system(size: 11))
                    .foregroundStyle(theme.danger)
                    .lineLimit(2)
            }

            HStack(spacing: 6) {
                if summary.task.paneKey != nil {
                    Button("Focus Pane") {
                        model.focusCandidatePane(summary)
                    }
                    .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
                }
                Spacer()
                Button(isWinner ? "Selected Winner" : "Choose Winner") {
                    model.selectWinner(summary.id)
                }
                .buttonStyle(ThemedPillButtonStyle(variant: isWinner ? .prominent : .secondary))
            }
        }
        .padding(10)
        .background(isWinner ? theme.accentSoft.opacity(0.35) : theme.cardBackground)
    }

    private func statusBadge(for summary: ArenaCandidateSummary) -> some View {
        let color: Color = {
            if summary.task.status == .merged { return theme.success }
            if summary.task.status == .failed { return theme.danger }
            switch summary.agentStatus {
            case .working: return theme.info
            case .needsInput: return theme.warning
            case .done: return theme.success
            case .error: return theme.danger
            case .idle, .none: return theme.secondaryText
            }
        }()
        return HStack(spacing: 4) {
            Circle()
                .fill(color)
                .frame(width: 6, height: 6)
            Text(summary.statusLabel)
                .font(.system(size: 10.5, weight: .medium))
                .foregroundStyle(theme.secondaryText)
        }
        .padding(.horizontal, 6)
        .padding(.vertical, 2)
        .background(Capsule().fill(theme.controlFill))
    }

    @ViewBuilder
    private func candidateDiffColumn(summary: ArenaCandidateSummary, filePath: String) -> some View {
        let file = summary.diffResult?.gitDiff.files.first(where: { $0.path == filePath })
        if let file {
            VStack(alignment: .leading, spacing: 0) {
                HStack(spacing: 6) {
                    Text(file.status.badge)
                        .font(.system(size: 10.5, weight: .bold, design: .monospaced))
                        .foregroundStyle(file.status.color(chromeColors))
                    Text(file.path)
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(theme.secondaryText)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer()
                    Text("+\(file.added) -\(file.removed)")
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(theme.tertiaryText)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(theme.sidebarBackground)

                ThemedHairline()

                if file.binary {
                    Text("Binary file changed")
                        .font(.system(size: 12))
                        .foregroundStyle(theme.secondaryText)
                        .padding(16)
                        .frame(maxWidth: .infinity, alignment: .leading)
                } else if file.patch.isEmpty {
                    Text("\(file.status.label) (no textual diff hunks)")
                        .font(.system(size: 12))
                        .foregroundStyle(theme.secondaryText)
                        .padding(16)
                        .frame(maxWidth: .infinity, alignment: .leading)
                } else {
                    ArenaSynchronizedDiffBody(
                        lines: DiffLine.parse(file.patch),
                        filePath: file.path,
                        chrome: chrome,
                        chromeColors: chromeColors
                    )
                }
            }
            .background(Color(nsColor: chrome.canvas))
        } else {
            VStack(alignment: .leading, spacing: 6) {
                Text("No changes to \(filePath)")
                    .font(.system(size: 12))
                    .foregroundStyle(theme.tertiaryText)
                    .padding(16)
                Spacer(minLength: 0)
            }
            .frame(maxWidth: .infinity, minHeight: 160, alignment: .topLeading)
            .background(Color(nsColor: chrome.canvas).opacity(0.65))
        }
    }

    // MARK: Winner Selection & Merge Panel

    private var winnerMergePanel: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 10) {
                Text("Winner")
                    .font(.system(size: 12.5, weight: .semibold))
                    .frame(width: 72, alignment: .leading)

                HStack(spacing: 6) {
                    ForEach(model.candidateSummaries) { summary in
                        let isSelected = model.selectedWinnerTaskID == summary.id
                        Button {
                            model.selectedWinnerTaskID = summary.id
                        } label: {
                            HStack(spacing: 5) {
                                Image(systemName: isSelected ? "checkmark.circle.fill" : "circle")
                                    .font(.system(size: 11))
                                Text("#\(summary.index + 1) \(summary.displayPreset) (\(summary.task.slug))")
                                    .font(.system(size: 12, weight: isSelected ? .semibold : .regular))
                            }
                            .padding(.horizontal, 10)
                            .padding(.vertical, 4)
                            .foregroundStyle(isSelected ? theme.accentOnSoft : theme.primaryText)
                            .background(Capsule().fill(isSelected ? theme.accentSoft : theme.controlFill))
                            .overlay(Capsule().strokeBorder(isSelected ? theme.accent : theme.cardBorder, lineWidth: 0.75))
                        }
                        .buttonStyle(.plain)
                    }
                }
                Spacer()
            }

            HStack(spacing: 12) {
                Text("Strategy")
                    .font(.system(size: 12.5, weight: .semibold))
                    .frame(width: 72, alignment: .leading)

                ThemedPopupPicker(title: model.mergeStrategy.label) {
                    ForEach(MergeStrategy.allCases) { strategy in
                        Button(strategy.label) {
                            model.mergeStrategy = strategy
                        }
                    }
                }

                Text("Target Branch")
                    .font(.system(size: 12, weight: .medium))
                    .foregroundStyle(theme.secondaryText)

                TextField(
                    "",
                    text: $model.targetBranch,
                    prompt: Text("Current branch (default)").foregroundColor(theme.tertiaryText)
                )
                .textFieldStyle(.plain)
                .font(.system(size: 12, design: .monospaced))
                .frame(width: 180)
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .background(RoundedRectangle(cornerRadius: 6, style: .continuous).fill(theme.inputBackground))
                .overlay(RoundedRectangle(cornerRadius: 6, style: .continuous).strokeBorder(theme.inputBorder, lineWidth: 0.75))

                Spacer()
            }

            HStack(spacing: 16) {
                Toggle("Clean up winner worktree", isOn: $model.cleanupWinnerAfterMerge)
                    .toggleStyle(.checkbox)
                Toggle("Clean up losing worktrees", isOn: $model.cleanupLosersAfterMerge)
                    .toggleStyle(.checkbox)
                if model.cleanupLosersAfterMerge {
                    Toggle("Force-remove dirty/unmerged losers", isOn: $model.forceCleanupLosers)
                        .toggleStyle(.checkbox)
                }
                Spacer()
                Button(model.isMerging ? "Merging…" : "Merge Winner") {
                    Task { _ = await model.mergeWinnerAndCleanup() }
                }
                .buttonStyle(ThemedPillButtonStyle(variant: .prominent))
                .disabled(!model.canMergeWinner)
            }
            .font(.system(size: 12))

            if let outcome = model.mergeOutcome, outcome.merged {
                Text(outcome.message)
                    .font(.system(size: 12))
                    .foregroundStyle(theme.success)
            }
            if let err = model.mergeError {
                Text(err)
                    .font(.system(size: 12))
                    .foregroundStyle(theme.danger)
            }
            if !model.cleanupWarnings.isEmpty {
                Text(model.cleanupWarnings.joined(separator: " · "))
                    .font(.system(size: 11.5))
                    .foregroundStyle(theme.warning)
            }
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 12)
        .background(theme.cardBackground)
    }

    // MARK: Footer

    private var footerBar: some View {
        HStack {
            Text("Syntax-highlighted side-by-side comparison · \(model.candidates.count) candidate(s)")
                .font(.system(size: 11.5))
                .foregroundStyle(theme.secondaryText)
            Spacer()
            Button("Close") {
                onClose()
            }
            .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
            .keyboardShortcut(.cancelAction)
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 10)
    }
}

// MARK: - Syntax-Highlighted Diff Column Body (Synchronized Vertically by Parent ScrollView)

private struct ArenaSynchronizedDiffBody: View {
    let lines: [DiffLine]
    let filePath: String
    let chrome: ChromePalette
    let chromeColors: ChromeColors

    private let totalCodeBytes: Int
    private let contentHash: Int
    private let hasLineNumbers: Bool
    private let gutterDigits: Int

    @State private var asyncTokens: KeyedHighlightState<[Int: [SyntaxHighlighter.Token]]>? = nil

    init(lines: [DiffLine], filePath: String, chrome: ChromePalette, chromeColors: ChromeColors) {
        self.lines = lines
        self.filePath = filePath
        self.chrome = chrome
        self.chromeColors = chromeColors

        var bytes = 0
        var maxLineNum = 0
        var anyLineNum = false
        var hasher = Hasher()
        for line in lines {
            bytes += line.text.utf8.count
            hasher.combine(line.id)
            hasher.combine(line.text)
            if let o = line.oldLine {
                anyLineNum = true
                maxLineNum = max(maxLineNum, o)
            }
            if let n = line.newLine {
                anyLineNum = true
                maxLineNum = max(maxLineNum, n)
            }
        }
        self.totalCodeBytes = bytes
        self.contentHash = hasher.finalize()
        self.hasLineNumbers = anyLineNum
        self.gutterDigits = max(2, String(maxLineNum).count)
    }

    private var language: SyntaxHighlighter.Language {
        SyntaxHighlighter.Language.detect(forPath: filePath)
    }

    private var isLargeBlock: Bool {
        totalCodeBytes > SyntaxHighlighter.asyncHighlightThresholdBytes
    }

    private var taskKey: String {
        MacUnifiedDiffView.makeTaskKey(
            language: language,
            lineCount: lines.count,
            totalCodeBytes: totalCodeBytes,
            contentHash: contentHash
        )
    }

    var body: some View {
        let lang = language
        let palette = SyntaxHighlighter.Palette(chrome: chromeColors, background: chromeColors.canvas)
        let gutterWidth = CGFloat(gutterDigits) * 7.0 + 4

        ScrollView(.horizontal, showsIndicators: true) {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(lines) { line in
                    let tokens = MacUnifiedDiffView.resolvedTokens(
                        for: line,
                        language: lang,
                        isLargeBlock: isLargeBlock,
                        taskKey: taskKey,
                        asyncState: asyncTokens
                    )
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        if hasLineNumbers {
                            HStack(spacing: 3) {
                                Text(line.oldLine.map(String.init) ?? "")
                                    .frame(width: gutterWidth, alignment: .trailing)
                                Text(line.newLine.map(String.init) ?? "")
                                    .frame(width: gutterWidth, alignment: .trailing)
                            }
                            .font(.system(size: 10, design: .monospaced).monospacedDigit())
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        }

                        if let tokens {
                            let split = line.splitMarkerAndCode
                            Text(renderedCode(marker: split.marker, tokens: tokens, kind: line.kind, palette: palette))
                                .font(.system(size: 11, design: .monospaced))
                        } else {
                            Text(line.text.isEmpty ? " " : line.text)
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(foregroundColor(for: line.kind))
                        }
                    }
                    .padding(.horizontal, 8)
                    .padding(.vertical, 1.5)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(backgroundColor(for: line.kind))
                }
            }
            .textSelection(.enabled)
            .padding(.vertical, 4)
        }
        .task(id: taskKey) {
            asyncTokens = nil
            guard lang != .plain, isLargeBlock else { return }
            let key = taskKey
            let snapshot = lines
            let precomputed = await Task.detached(priority: .utility) {
                var result: [Int: [SyntaxHighlighter.Token]] = [:]
                result.reserveCapacity(snapshot.count)
                for line in snapshot where line.kind == .added || line.kind == .removed || line.kind == .context {
                    let code = line.splitMarkerAndCode.code
                    guard !code.isEmpty else { continue }
                    result[line.id] = SyntaxHighlightCache.shared.tokens(for: code, language: lang)
                }
                return result
            }.value
            guard !Task.isCancelled, key == taskKey else { return }
            asyncTokens = KeyedHighlightState(key: key, value: precomputed)
        }
    }

    private func renderedCode(
        marker: String,
        tokens: [SyntaxHighlighter.Token],
        kind: DiffLine.Kind,
        palette: SyntaxHighlighter.Palette
    ) -> AttributedString {
        var result = AttributedString()
        if !marker.isEmpty {
            var markerAttr = AttributedString(marker)
            markerAttr[AttributeScopes.SwiftUIAttributes.ForegroundColorAttribute.self] = foregroundColor(for: kind)
            result.append(markerAttr)
        }
        result.append(SyntaxHighlighter.attributedString(tokens: tokens, palette: palette))
        return result
    }

    private func foregroundColor(for kind: DiffLine.Kind) -> Color {
        switch kind {
        case .added: return Color(nsColor: chrome.success)
        case .removed: return Color(nsColor: chrome.danger)
        case .hunk: return Color(nsColor: chrome.info)
        case .meta: return Color(nsColor: chrome.contentTertiary)
        case .context: return Color(nsColor: chrome.contentPrimary)
        }
    }

    private func backgroundColor(for kind: DiffLine.Kind) -> Color {
        switch kind {
        case .added: return Color(nsColor: chrome.success).opacity(0.12)
        case .removed: return Color(nsColor: chrome.danger).opacity(0.12)
        case .hunk: return Color(nsColor: chrome.info).opacity(0.08)
        case .meta, .context: return .clear
        }
    }
}

// MARK: - Sheet Presenter

@MainActor
final class CompareArenaPresenter {
    static let shared = CompareArenaPresenter()

    private var activeSheetWindow: NSWindow?
    private weak var hostWindow: NSWindow?

    private init() {}

    func present(
        group: String,
        focusWinnerSelection: Bool = false,
        over parentWindow: NSWindow? = nil
    ) {
        dismiss()
        let sm = SessionManager.shared
        let window = parentWindow ?? sm.currentRegularController?.window ?? sm.currentController?.window
        let initialCandidates = TasksStore.shared.tasks(inCompareGroup: group)
        let model = CompareArenaModel(
            group: group,
            initialCandidates: initialCandidates,
            focusWinnerSelection: focusWinnerSelection
        )
        model.onStateChanged = {
            for c in SessionManager.shared.liveControllers {
                c.syncArenaBar()
            }
        }

        let theme = SettingsTheme.from(theme: sm.config.theme, displayP3: sm.config.displayP3)
        let rootView = CompareArenaView(model: model) { [weak self] in
            self?.dismiss()
        }
        .environment(\.settingsTheme, theme)
        .preferredColorScheme(theme.colorScheme)

        let hosting = NSHostingController(rootView: rootView)
        let sheetWindow = NSWindow(contentViewController: hosting)
        sheetWindow.styleMask = [.titled, .closable, .resizable]
        sheetWindow.title = "Compare Arena · \(group)"
        sheetWindow.isReleasedWhenClosed = false
        sheetWindow.minSize = NSSize(width: 840, height: 540)
        sheetWindow.setContentSize(NSSize(width: 1080, height: 740))
        theme.apply(to: sheetWindow)

        activeSheetWindow = sheetWindow
        hostWindow = window

        if let window {
            window.beginSheet(sheetWindow) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.activeSheetWindow = nil
                    self?.hostWindow = nil
                }
            }
        } else {
            sheetWindow.center()
            sheetWindow.makeKeyAndOrderFront(nil)
            NSApp.activate()
        }
    }

    func dismiss() {
        guard let sheet = activeSheetWindow else { return }
        if let host = hostWindow {
            host.endSheet(sheet)
        } else {
            sheet.close()
        }
        activeSheetWindow = nil
        hostWindow = nil
    }
}
