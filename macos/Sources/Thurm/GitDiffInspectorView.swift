import AppKit
import SwiftUI

/// Per-window state for the scoped Git Diff inspector tab.
@MainActor
final class GitDiffInspectorState: ObservableObject {
    @Published var focusedPane: PaneKey
    @Published var scope: GitDiffScope = .working
    @Published var diff: GitDiff? = nil
    @Published var loadedScope: GitDiffScope = .working
    @Published var loading: Bool = false
    @Published var error: String? = nil
    @Published var commits: [GitCommitInfo] = []
    @Published var commitsLoading: Bool = false
    @Published var commitsError: String? = nil
    @Published var expandedFiles: Set<String> = []
    @Published var statusNotice: String? = nil

    private(set) var loadGeneration: UInt64 = 0
    private(set) var commitsGeneration: UInt64 = 0
    private var lastLoadedKey: String = ""
    private var lastLoadedScopeKey: String = ""
    private var lastCommitsRepoKey: String = ""
    private var userCollapsedFiles: Set<String> = []
    private var userExpandedFiles: Set<String> = []

    // MARK: Transport & Capability Hooks (overridable in tests)

    var isConnected: @MainActor (HostId) -> Bool = { Core.shared.isConnected($0) }
    var supportsGitDiff: @MainActor (HostId) -> Bool = { Core.shared.supportsGitDiff(host: $0) }
    var supportsGitDiffScopes: @MainActor (HostId) -> Bool = { Core.shared.supportsGitDiffScopes(host: $0) }
    var fetchDiff: @MainActor (
        _ pane: PaneKey,
        _ scope: GitDiffScope,
        _ completion: @escaping @MainActor @Sendable (Result<GitDiff, Error>) -> Void
    ) -> Void = { pane, scope, completion in
        Core.shared.fetchGitDiffAsync(pane, scope: scope, completion: completion)
    }
    var fetchCommits: @MainActor (
        _ pane: PaneKey,
        _ limit: Int,
        _ completion: @escaping @MainActor @Sendable (Result<[GitCommitInfo], Error>) -> Void
    ) -> Void = { pane, limit, completion in
        Core.shared.fetchGitCommitsAsync(pane, limit: limit, completion: completion)
    }

    init(focusedPane: PaneKey) {
        self.focusedPane = focusedPane
    }

    var canUseScopes: Bool {
        isConnected(focusedPane.host) && supportsGitDiffScopes(focusedPane.host)
    }

    var effectiveScope: GitDiffScope {
        canUseScopes ? scope : .working
    }

    var allFilesExpanded: Bool {
        guard let files = diff?.files, !files.isEmpty else { return false }
        return files.allSatisfy { expandedFiles.contains($0.id) }
    }

    nonisolated static func makeReloadKey(
        connected: Bool,
        pane: PaneKey,
        paneInfo: PaneInfo?,
        scope: GitDiffScope,
        supportsDiff: Bool,
        supportsScopes: Bool
    ) -> String {
        let effectiveScope = supportsScopes ? scope : .working
        let isCommit: Bool
        if case .commit = effectiveScope { isCommit = true } else { isCommit = false }
        let g = paneInfo?.git
        let branch = isCommit ? "" : (g?.branch ?? "")
        let added = isCommit ? "" : String(g?.added ?? 0)
        let removed = isCommit ? "" : String(g?.removed ?? 0)
        return "\(connected)|\(pane.host)|\(pane.id)|\(g?.root ?? "")|\(paneInfo?.cwd ?? "")|\(branch)|\(added)|\(removed)|\(effectiveScope.cacheKey)|\(supportsDiff)|\(supportsScopes)"
    }

    func currentReloadKey(paneInfo: PaneInfo?) -> String {
        let host = focusedPane.host
        let connected = isConnected(host)
        return Self.makeReloadKey(
            connected: connected,
            pane: focusedPane,
            paneInfo: paneInfo,
            scope: scope,
            supportsDiff: connected && supportsGitDiff(host),
            supportsScopes: connected && supportsGitDiffScopes(host)
        )
    }

    func setFocusedPane(_ pane: PaneKey, paneInfo: PaneInfo?, reloadIfActive: Bool) {
        guard focusedPane != pane else { return }
        focusedPane = pane
        // Reset per-pane scope, in-flight state, expansion, and commit cache so the new pane gets clean defaults.
        scope = .working
        loadedScope = .working
        lastLoadedScopeKey = ""
        loading = false
        commitsLoading = false
        loadGeneration &+= 1
        commitsGeneration &+= 1
        diff = nil
        error = nil
        commits = []
        commitsError = nil
        lastCommitsRepoKey = ""
        expandedFiles.removeAll()
        userCollapsedFiles.removeAll()
        userExpandedFiles.removeAll()
        lastLoadedKey = ""
        if reloadIfActive {
            reloadIfNeeded(paneInfo: paneInfo, force: true)
        }
    }

    func selectScope(_ newScope: GitDiffScope, paneInfo: PaneInfo?) {
        scope = newScope
        reloadIfNeeded(paneInfo: paneInfo, force: true)
    }

    func reloadIfNeeded(paneInfo: PaneInfo?, force: Bool = false) {
        let key = currentReloadKey(paneInfo: paneInfo)
        if !force && key == lastLoadedKey {
            return
        }
        lastLoadedKey = key

        let host = focusedPane.host
        guard isConnected(host) else {
            loadGeneration &+= 1
            loading = false
            error = "\(host) is not connected."
            return
        }
        guard supportsGitDiff(host) else {
            loadGeneration &+= 1
            loading = false
            diff = nil
            error = nil
            return
        }

        let targetPane = focusedPane
        let targetScope = effectiveScope
        if !canUseScopes && scope != .working {
            scope = .working
        }

        loadGeneration &+= 1
        let gen = loadGeneration
        loading = true
        error = nil

        fetchDiff(targetPane, targetScope) { [weak self] result in
            guard let self, self.loadGeneration == gen, self.focusedPane == targetPane else { return }
            self.loading = false
            switch result {
            case .success(let newDiff):
                let scopeChanged = self.lastLoadedScopeKey != targetScope.cacheKey
                self.lastLoadedScopeKey = targetScope.cacheKey
                self.loadedScope = targetScope
                self.diff = newDiff
                self.error = nil
                self.reconcileExpandedFiles(for: newDiff.files, resetUserOverrides: scopeChanged)
            case .failure(let err):
                self.error = err.localizedDescription
            }
        }
    }

    func loadCommits(paneInfo: PaneInfo?, force: Bool = false) {
        let host = focusedPane.host
        guard isConnected(host), supportsGitDiffScopes(host) else {
            commitsError = "Commit history requires a connected host supporting git-diff-scopes."
            return
        }
        let repoKey = "\(focusedPane.host)|\(focusedPane.id)|\(paneInfo?.git?.root ?? paneInfo?.cwd ?? "")"
        if !force && repoKey == lastCommitsRepoKey && !commits.isEmpty {
            return
        }

        let targetPane = focusedPane
        commitsGeneration &+= 1
        let gen = commitsGeneration
        commitsLoading = true
        commitsError = nil

        fetchCommits(targetPane, 25) { [weak self] result in
            guard let self, self.commitsGeneration == gen, self.focusedPane == targetPane else { return }
            self.commitsLoading = false
            switch result {
            case .success(let list):
                self.commits = list
                self.commitsError = nil
                self.lastCommitsRepoKey = repoKey
            case .failure(let err):
                self.commitsError = err.localizedDescription
            }
        }
    }

    func toggleFileExpanded(_ path: String) {
        if expandedFiles.contains(path) {
            expandedFiles.remove(path)
            userExpandedFiles.remove(path)
            userCollapsedFiles.insert(path)
        } else {
            expandedFiles.insert(path)
            userCollapsedFiles.remove(path)
            userExpandedFiles.insert(path)
        }
    }

    func toggleExpandAll() {
        guard let files = diff?.files, !files.isEmpty else { return }
        if allFilesExpanded {
            expandedFiles.removeAll()
            userExpandedFiles.removeAll()
            userCollapsedFiles = Set(files.map(\.id))
        } else {
            let allIDs = Set(files.map(\.id))
            expandedFiles = allIDs
            userCollapsedFiles.removeAll()
            userExpandedFiles = allIDs
        }
    }

    private func reconcileExpandedFiles(for files: [GitDiffFile], resetUserOverrides: Bool) {
        if resetUserOverrides {
            userCollapsedFiles.removeAll()
            userExpandedFiles.removeAll()
        }
        let validIDs = Set(files.map(\.id))
        userCollapsedFiles.formIntersection(validIDs)
        userExpandedFiles.formIntersection(validIDs)

        let autoExpandLimit = files.count <= 5 ? files.count : 2
        var nextExpanded: Set<String> = []
        for (idx, file) in files.enumerated() {
            if userCollapsedFiles.contains(file.id) {
                continue
            }
            if userExpandedFiles.contains(file.id) || idx < autoExpandLimit {
                nextExpanded.insert(file.id)
            }
        }
        expandedFiles = nextExpanded
    }

    nonisolated static func emptyPatchMessage(for file: GitDiffFile) -> String? {
        if file.binary {
            return "Binary file changed."
        }
        if file.patch.isEmpty && file.truncated {
            return "Diff omitted (file too large)."
        }
        if file.patch.isEmpty {
            return "No text changes to display."
        }
        return nil
    }
}

/// Extension hooks for M3 quick actions and inline diff-to-agent review comments.
@MainActor
struct GitDiffInspectorHooks {
    var onReviewFile: ((GitDiffFile, GitDiff) -> Void)? = nil
    var onReviewHunk: ((GitDiffFile, DiffLine.HunkHeaderInfo, GitDiff) -> Void)? = nil
    var onOpenInNeovim: ((GitDiffFile, GitDiff) -> Void)? = nil
    var onOpenInLeaf: ((GitDiffFile, GitDiff) -> Void)? = nil
    var onQuickLook: ((GitDiffFile, GitDiff) -> Void)? = nil
    var canOpenInNeovim: ((GitDiffFile, GitDiff) -> Bool)? = nil
    var leafActionTitle: ((GitDiffFile, GitDiff) -> String?)? = nil
    var canQuickLook: ((GitDiffFile, GitDiff) -> Bool)? = nil
    var selectedFilePath: String? = nil
    var selectedLineIndices: ClosedRange<Int>? = nil
    var onTapDiffLine: ((GitDiffFile, [DiffLine], Int, Bool) -> Void)? = nil
    var inlineComposerView: ((GitDiffFile) -> AnyView)? = nil
}

// MARK: - Main Inspector View

struct GitDiffInspectorView: View {
    @ObservedObject var state: GitDiffInspectorState
    @ObservedObject private var promptQueue = AgentPromptQueue.shared
    @ObservedObject private var streamStore = AgentStreamStore.shared
    @ObservedObject private var todoStore = TodoStore.shared
    @StateObject private var reviewCoordinator = GitDiffReviewCoordinator()

    var hooks: GitDiffInspectorHooks = GitDiffInspectorHooks()

    @State private var commitPopoverPresented = false
    @State private var copiedFilePath: String? = nil

    private var chrome: ChromePalette {
        _ = todoStore.themeRevision
        return SessionManager.shared.config.chrome
    }

    private var chromeColors: ChromeColors {
        _ = todoStore.themeRevision
        let theme = SessionManager.shared.config.theme
        return ChromeColors(
            background: theme.background,
            foreground: theme.foreground,
            cursor: theme.cursor,
            palette: theme.palette,
            isDark: theme.isDark,
            p3: themeColorsAreDisplayP3
        )
    }

    private var paneInfo: PaneInfo? {
        _ = streamStore.paneInfoRevision[state.focusedPane]
        return SessionManager.shared.panes[state.focusedPane]
    }

    private var reloadKey: String {
        state.currentReloadKey(paneInfo: paneInfo)
    }

    private var queueState: AgentPromptQueue.PaneQueueState {
        promptQueue.state(for: state.focusedPane)
    }

    var body: some View {
        VStack(spacing: 0) {
            subHeaderBar
            scopeBar
            Divider().overlay(Color(nsColor: chrome.divider))
            queueAndErrorBanners
            contentArea
            if hooks.inlineComposerView == nil, let target = reviewCoordinator.activeTarget {
                Divider().overlay(Color(nsColor: chrome.divider))
                DiffInlineReviewComposer(
                    target: target,
                    commentDraft: $reviewCoordinator.commentDraft,
                    focusToken: reviewCoordinator.composerFocusToken,
                    agent: paneInfo?.agent,
                    queueState: queueState,
                    isSubmitting: reviewCoordinator.isSubmitting,
                    composerError: reviewCoordinator.composerError,
                    chrome: chrome,
                    onSubmit: {
                        reviewCoordinator.submitReview(
                            pane: state.focusedPane,
                            agentName: paneInfo?.agent?.name,
                            diffState: state
                        )
                    },
                    onCancel: {
                        reviewCoordinator.resetSelection(clearDraft: true)
                    }
                )
            }
        }
        .background(
            DiffQuickLookAnchorRepresentable(coordinator: reviewCoordinator.quickLookCoordinator)
                .frame(width: 0, height: 0)
        )
        .background(Color(nsColor: chrome.surface))
        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
        .frame(minWidth: 250, maxWidth: .infinity, maxHeight: .infinity)
        .onAppear {
            state.reloadIfNeeded(paneInfo: paneInfo, force: state.diff == nil && state.error == nil)
        }
        .onDisappear {
            reviewCoordinator.teardown()
        }
        .onChange(of: reloadKey) { _, _ in
            state.reloadIfNeeded(paneInfo: paneInfo, force: false)
        }
        .onChange(of: state.focusedPane) { _, _ in
            reviewCoordinator.resetSelection(clearDraft: true)
            reviewCoordinator.cancelRemoteTransfer()
            reviewCoordinator.actionError = nil
        }
        .onChange(of: state.scope) { _, _ in
            reviewCoordinator.resetSelection(clearDraft: true)
        }
        .onChange(of: state.diff) { _, newDiff in
            reviewCoordinator.reconcileWithDiff(newDiff)
        }
    }

    // MARK: Sub-Header & Scope Bar

    private var subHeaderBar: some View {
        HStack(spacing: 8) {
            let branchName = state.diff?.branch ?? paneInfo?.git?.branch ?? ""
            if !branchName.isEmpty {
                HStack(spacing: 4) {
                    Image(systemName: "arrow.triangle.branch")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.info))
                    Text(branchName)
                        .font(.system(size: 11.5, weight: .semibold, design: .monospaced))
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                .padding(.horizontal, 7)
                .padding(.vertical, 3)
                .background(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .fill(Color(nsColor: chrome.control))
                )
            } else {
                Text("Repository Diff")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    .lineLimit(1)
            }

            if let diff = state.diff, !diff.files.isEmpty {
                HStack(spacing: 5) {
                    Text("\(diff.files.count)f")
                        .font(.system(size: 10.5, weight: .medium).monospacedDigit())
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    if diff.totalAdded > 0 {
                        Text("+\(diff.totalAdded)")
                            .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                            .foregroundStyle(Color(nsColor: chrome.success))
                    }
                    if diff.totalRemoved > 0 {
                        Text("-\(diff.totalRemoved)")
                            .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                            .foregroundStyle(Color(nsColor: chrome.danger))
                    }
                }
            }

            Spacer(minLength: 4)

            if state.loading {
                ProgressView()
                    .controlSize(.small)
                    .scaleEffect(0.75)
            }

            if let files = state.diff?.files, !files.isEmpty {
                Button {
                    state.toggleExpandAll()
                } label: {
                    Image(systemName: state.allFilesExpanded ? "rectangle.compress.vertical" : "rectangle.expand.vertical")
                        .font(.system(size: 11, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .frame(width: 22, height: 22)
                }
                .buttonStyle(.plain)
                .help(state.allFilesExpanded ? "Collapse All Files" : "Expand All Files")
            }

            Button {
                state.reloadIfNeeded(paneInfo: paneInfo, force: true)
            } label: {
                Image(systemName: "arrow.clockwise")
                    .font(.system(size: 11, weight: .medium))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    .frame(width: 22, height: 22)
            }
            .buttonStyle(.plain)
            .help("Refresh Diff")
        }
        .padding(.horizontal, 12)
        .padding(.top, 8)
        .padding(.bottom, 6)
    }

    private var scopeBar: some View {
        let scopesSupported = state.canUseScopes
        return HStack(spacing: 4) {
            scopePill(title: "Working", selected: state.effectiveScope == .working, enabled: true) {
                state.selectScope(.working, paneInfo: paneInfo)
            }
            scopePill(title: "Staged", selected: state.effectiveScope == .staged, enabled: scopesSupported) {
                state.selectScope(.staged, paneInfo: paneInfo)
            }
            .help(scopesSupported ? "Staged changes" : "Requires newer thurmd (git-diff-scopes)")

            scopePill(title: "Unstaged", selected: state.effectiveScope == .unstaged, enabled: scopesSupported) {
                state.selectScope(.unstaged, paneInfo: paneInfo)
            }
            .help(scopesSupported ? "Unstaged working tree changes" : "Requires newer thurmd (git-diff-scopes)")

            let isCommitScope: Bool = {
                if case .commit = state.effectiveScope { return true }
                return false
            }()
            let commitTitle: String = {
                if case .commit(let rev) = state.effectiveScope {
                    return (rev?.isEmpty == false) ? String(rev!.prefix(7)) : "HEAD"
                }
                return "Commit"
            }()

            Button {
                guard scopesSupported else { return }
                commitPopoverPresented.toggle()
                if commitPopoverPresented {
                    state.loadCommits(paneInfo: paneInfo, force: false)
                }
            } label: {
                HStack(spacing: 3) {
                    Text(commitTitle)
                        .lineLimit(1)
                    Image(systemName: "chevron.down")
                        .font(.system(size: 8.5, weight: .semibold))
                }
                .font(.system(size: 11, weight: isCommitScope ? .semibold : .medium))
                .foregroundStyle(
                    Color(nsColor: !scopesSupported
                        ? chrome.contentDisabled
                        : (isCommitScope ? chrome.contentPrimary : chrome.contentSecondary))
                )
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .background(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .fill(Color(nsColor: isCommitScope ? chrome.selected : chrome.control))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .strokeBorder(Color(nsColor: isCommitScope ? chrome.selectedStroke : .clear), lineWidth: 0.75)
                )
            }
            .buttonStyle(.plain)
            .disabled(!scopesSupported)
            .help(scopesSupported ? "Inspect a single commit" : "Requires newer thurmd (git-diff-scopes)")
            .popover(isPresented: $commitPopoverPresented, arrowEdge: .bottom) {
                commitPickerPopover
            }

            Spacer(minLength: 0)
        }
        .padding(.horizontal, 10)
        .padding(.bottom, 8)
    }

    private func scopePill(
        title: String,
        selected: Bool,
        enabled: Bool,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            Text(title)
                .font(.system(size: 11, weight: selected ? .semibold : .medium))
                .foregroundStyle(
                    Color(nsColor: !enabled
                        ? chrome.contentDisabled
                        : (selected ? chrome.contentPrimary : chrome.contentSecondary))
                )
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .background(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .fill(Color(nsColor: selected ? chrome.selected : chrome.control))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .strokeBorder(Color(nsColor: selected ? chrome.selectedStroke : .clear), lineWidth: 0.75)
                )
        }
        .buttonStyle(.plain)
        .disabled(!enabled)
    }

    private var commitPickerPopover: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 6) {
                Text("Select Commit")
                    .font(.system(size: 12, weight: .semibold))
                Spacer()
                if state.commitsLoading {
                    ProgressView().controlSize(.small).scaleEffect(0.7)
                }
                Button {
                    state.loadCommits(paneInfo: paneInfo, force: true)
                } label: {
                    Image(systemName: "arrow.clockwise")
                        .font(.system(size: 11))
                }
                .buttonStyle(.plain)
                .help("Reload Commits")
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)

            Divider()

            ScrollView {
                LazyVStack(alignment: .leading, spacing: 2) {
                    Button {
                        commitPopoverPresented = false
                        state.selectScope(.commit(rev: nil), paneInfo: paneInfo)
                    } label: {
                        HStack(spacing: 8) {
                            Text("HEAD")
                                .font(.system(size: 11, weight: .semibold, design: .monospaced))
                                .foregroundStyle(Color(nsColor: chrome.accent))
                            Text("Latest Commit")
                                .font(.system(size: 11.5, weight: .medium))
                                .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                            Spacer()
                        }
                        .padding(.horizontal, 10)
                        .padding(.vertical, 6)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)

                    if let commitsErr = state.commitsError {
                        VStack(alignment: .leading, spacing: 6) {
                            Text(commitsErr)
                                .font(.system(size: 11))
                                .foregroundStyle(Color(nsColor: chrome.danger))
                            Button("Retry") {
                                state.loadCommits(paneInfo: paneInfo, force: true)
                            }
                            .controlSize(.mini)
                        }
                        .padding(10)
                    } else {
                        ForEach(state.commits) { commit in
                            Button {
                                commitPopoverPresented = false
                                state.selectScope(.commit(rev: commit.oid), paneInfo: paneInfo)
                            } label: {
                                VStack(alignment: .leading, spacing: 2) {
                                    HStack(spacing: 6) {
                                        Text(commit.shortOid)
                                            .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                                            .foregroundStyle(Color(nsColor: chrome.info))
                                        Text(commit.summary.isEmpty ? "(no commit message)" : commit.summary)
                                            .font(.system(size: 11.5, weight: .medium))
                                            .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                                            .lineLimit(1)
                                            .truncationMode(.tail)
                                    }
                                    HStack(spacing: 6) {
                                        if !commit.author.isEmpty {
                                            Text(commit.author)
                                                .lineLimit(1)
                                        }
                                        let rel = commit.relativeTimestamp()
                                        if !rel.isEmpty {
                                            Text("· \(rel)")
                                        }
                                    }
                                    .font(.system(size: 10))
                                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                                }
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .padding(.horizontal, 10)
                                .padding(.vertical, 5)
                                .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
                .padding(.vertical, 4)
            }
            .frame(width: 310, height: 280)
        }
        .background(Color(nsColor: chrome.surfaceRaised))
        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
    }

    // MARK: Banners (Refresh Errors, Truncation, Agent Prompt Queue & Recovery)

    @ViewBuilder
    private var queueAndErrorBanners: some View {
        if let err = state.error, state.diff != nil {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .font(.system(size: 11))
                    .foregroundStyle(Color(nsColor: chrome.danger))
                Text(err)
                    .font(.system(size: 11))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                    .lineLimit(2)
                Spacer(minLength: 4)
                Button("Retry") {
                    state.reloadIfNeeded(paneInfo: paneInfo, force: true)
                }
                .font(.system(size: 11, weight: .medium))
                .buttonStyle(.plain)
                .foregroundStyle(Color(nsColor: chrome.accent))
                Button {
                    state.error = nil
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 10))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(Color(nsColor: chrome.danger).opacity(chrome.isDark ? 0.16 : 0.10))
        }

        if let diff = state.diff, diff.truncated, !diff.files.isEmpty {
            HStack(spacing: 6) {
                Image(systemName: "info.circle")
                    .font(.system(size: 11))
                    .foregroundStyle(Color(nsColor: chrome.warning))
                Text("Diff output was truncated at daemon size limits.")
                    .font(.system(size: 11))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(Color(nsColor: chrome.warning).opacity(chrome.isDark ? 0.12 : 0.08))
        }

        if let notice = state.statusNotice {
            HStack(spacing: 6) {
                Image(systemName: "checkmark.circle.fill")
                    .font(.system(size: 11))
                    .foregroundStyle(Color(nsColor: chrome.success))
                Text(notice)
                    .font(.system(size: 11))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                    .lineLimit(2)
                Spacer(minLength: 4)
                Button {
                    state.statusNotice = nil
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 10))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(Color(nsColor: chrome.success).opacity(chrome.isDark ? 0.14 : 0.09))
        }

        if let transferText = reviewCoordinator.transferProgressText {
            HStack(spacing: 8) {
                ProgressView()
                    .controlSize(.small)
                    .scaleEffect(0.65)
                Text(transferText)
                    .font(.system(size: 11))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                    .lineLimit(1)
                    .truncationMode(.middle)
                Spacer(minLength: 4)
                Button("Cancel") {
                    reviewCoordinator.cancelRemoteTransfer()
                }
                .font(.system(size: 10.5, weight: .semibold))
                .buttonStyle(.plain)
                .foregroundStyle(Color(nsColor: chrome.accent))
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(Color(nsColor: chrome.info).opacity(chrome.isDark ? 0.14 : 0.09))
        }

        if let actionError = reviewCoordinator.actionError {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .font(.system(size: 11))
                    .foregroundStyle(Color(nsColor: chrome.danger))
                Text(actionError)
                    .font(.system(size: 11))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                    .lineLimit(2)
                Spacer(minLength: 4)
                Button {
                    reviewCoordinator.actionError = nil
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 10))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(Color(nsColor: chrome.danger).opacity(chrome.isDark ? 0.16 : 0.10))
        }

        if let failed = queueState.failedPrompt {
            failedPromptRecoveryBanner(failed)
        }

        if !queueState.queued.isEmpty || queueState.isSending {
            queuedPromptsBanner
        }
    }

    private func failedPromptRecoveryBanner(_ failed: AgentPromptQueue.FailedReviewPrompt) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Image(systemName: "exclamationmark.circle.fill")
                    .font(.system(size: 11))
                    .foregroundStyle(Color(nsColor: chrome.danger))
                Text("Failed to send review (\(failed.item.locationLabel))")
                    .font(.system(size: 11, weight: .semibold))
                    .lineLimit(1)
                Spacer()
            }
            Text(failed.errorMessage)
                .font(.system(size: 10.5))
                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                .fixedSize(horizontal: false, vertical: true)
            HStack(spacing: 8) {
                if failed.kind == .bracketedPaste {
                    Button("Send Single-Line") {
                        promptQueue.retryFailedPrompt(for: state.focusedPane, singleLine: true)
                    }
                    .font(.system(size: 11, weight: .semibold))
                    .buttonStyle(.plain)
                    .foregroundStyle(Color(nsColor: chrome.accent))
                } else {
                    Button("Retry") {
                        promptQueue.retryFailedPrompt(for: state.focusedPane, singleLine: false)
                    }
                    .font(.system(size: 11, weight: .semibold))
                    .buttonStyle(.plain)
                    .foregroundStyle(Color(nsColor: chrome.accent))
                }
                Button(failed.kind == .bracketedPaste ? "Copy Full Review" : "Copy") {
                    PasteboardCache.shared.writeString(failed.item.promptText)
                }
                .font(.system(size: 11, weight: .medium))
                .buttonStyle(.plain)
                .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                Button("Discard") {
                    promptQueue.discardFailedPrompt(for: state.focusedPane)
                }
                .font(.system(size: 11, weight: .medium))
                .buttonStyle(.plain)
                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                Spacer()
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 7)
        .background(Color(nsColor: chrome.danger).opacity(chrome.isDark ? 0.16 : 0.10))
        .overlay(
            Rectangle()
                .frame(height: 0.5)
                .foregroundStyle(Color(nsColor: chrome.divider)),
            alignment: .bottom
        )
    }

    private var queuedPromptsBanner: some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(spacing: 6) {
                if queueState.isSending {
                    ProgressView().controlSize(.small).scaleEffect(0.65)
                    Text("Sending review to \(queueState.lastAgentName ?? "agent")…")
                        .font(.system(size: 11, weight: .medium))
                } else {
                    Image(systemName: "clock")
                        .font(.system(size: 10.5))
                        .foregroundStyle(Color(nsColor: chrome.info))
                    Text("\(queueState.queued.count) queued review\(queueState.queued.count == 1 ? "" : "s")")
                        .font(.system(size: 11, weight: .semibold))
                }
                Spacer()
                if !queueState.queued.isEmpty {
                    Button("Send Now") {
                        promptQueue.sendNextNow(for: state.focusedPane)
                    }
                    .font(.system(size: 10.5, weight: .semibold))
                    .buttonStyle(.plain)
                    .foregroundStyle(Color(nsColor: queueState.isSending ? chrome.contentDisabled : chrome.accent))
                    .disabled(queueState.isSending)

                    Button("Clear") {
                        promptQueue.clearQueue(for: state.focusedPane)
                    }
                    .font(.system(size: 10.5, weight: .medium))
                    .buttonStyle(.plain)
                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
            }

            ForEach(queueState.queued) { item in
                HStack(spacing: 6) {
                    Text(item.locationLabel)
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer()
                    Button {
                        promptQueue.removeQueuedItem(id: item.id, for: state.focusedPane)
                    } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 9.5, weight: .medium))
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    }
                    .buttonStyle(.plain)
                    .help("Remove queued review")
                }
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .background(Color(nsColor: chrome.info).opacity(chrome.isDark ? 0.12 : 0.08))
        .overlay(
            Rectangle()
                .frame(height: 0.5)
                .foregroundStyle(Color(nsColor: chrome.divider)),
            alignment: .bottom
        )
    }

    // MARK: Content Area

    @ViewBuilder
    private var contentArea: some View {
        let host = state.focusedPane.host
        if !state.isConnected(host) {
            emptyState(
                symbol: "bolt.slash",
                title: "Host Disconnected",
                message: "Connect to \(host) to inspect git diffs."
            )
        } else if !state.supportsGitDiff(host) {
            emptyState(
                symbol: "arrow.triangle.2.circlepath",
                title: "Update Host Thurm",
                message: "Update Thurm on \(host) to inspect repository diffs here."
            )
        } else if let diff = state.diff {
            if diff.files.isEmpty && diff.truncated {
                emptyState(
                    symbol: "exclamationmark.shield",
                    title: "Diff Blocked by Filter Policy",
                    message: "Repository contains local git filter or diff driver settings that were skipped for safety, or exceeded daemon limits."
                )
            } else if diff.files.isEmpty {
                emptyState(
                    symbol: "checkmark.circle",
                    title: state.loadedScope.emptyTitle,
                    message: state.loadedScope.emptyMessage(branch: diff.branch)
                )
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 10) {
                        ForEach(diff.files) { file in
                            fileCard(file: file, diff: diff)
                        }
                    }
                    .padding(10)
                }
            }
        } else if let err = state.error {
            emptyState(
                symbol: "exclamationmark.triangle",
                title: "Diff Unavailable",
                message: err,
                retryAction: { state.reloadIfNeeded(paneInfo: paneInfo, force: true) }
            )
        } else {
            VStack(spacing: 10) {
                Spacer()
                ProgressView()
                    .controlSize(.small)
                Text("Loading diff…")
                    .font(.system(size: 12))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                Spacer()
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private func emptyState(
        symbol: String,
        title: String,
        message: String,
        retryAction: (() -> Void)? = nil
    ) -> some View {
        VStack(spacing: 10) {
            Spacer()
            Image(systemName: symbol)
                .font(.system(size: 24, weight: .light))
                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
            Text(title)
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
            Text(message)
                .font(.system(size: 11.5))
                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                .multilineTextAlignment(.center)
                .padding(.horizontal, 18)
            if let retryAction {
                Button("Retry", action: retryAction)
                    .controlSize(.small)
            }
            Spacer()
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    @ViewBuilder
    private func fileCard(file: GitDiffFile, diff: GitDiff) -> some View {
        let isExpanded = state.expandedFiles.contains(file.id)
        let colors = chromeColors
        let lines = isExpanded ? DiffLineCache.shared.lines(for: file.patch) : []
        let activeFilePath = hooks.selectedFilePath ?? reviewCoordinator.selectedFilePath
        let activeLineRange = (activeFilePath == file.path)
            ? (hooks.selectedLineIndices ?? reviewCoordinator.selectedLineIndices)
            : nil
        let hasRangeAnchor = (activeFilePath == file.path) && (reviewCoordinator.selectionAnchorIndex != nil || activeLineRange != nil)

        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 6) {
                Button {
                    state.toggleFileExpanded(file.id)
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                            .font(.system(size: 9.5, weight: .semibold))
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                            .frame(width: 12)

                        Text(file.status.badge)
                            .font(.system(size: 10, weight: .bold, design: .monospaced))
                            .foregroundStyle(file.status.color(colors))
                            .frame(width: 15, height: 15)
                            .background(
                                RoundedRectangle(cornerRadius: 4, style: .continuous)
                                    .fill(file.status.color(colors).opacity(0.16))
                            )

                        VStack(alignment: .leading, spacing: 1) {
                            Text(file.filename)
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                                .lineLimit(1)
                                .truncationMode(.middle)
                            if let oldPath = file.oldPath, !oldPath.isEmpty {
                                Text("\(oldPath) → \(file.path)")
                                    .font(.system(size: 10, design: .monospaced))
                                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                            } else if let dir = file.directory {
                                Text(dir)
                                    .font(.system(size: 10, design: .monospaced))
                                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                                    .lineLimit(1)
                                    .truncationMode(.head)
                            }
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)

                if file.binary {
                    Text("BIN")
                        .font(.system(size: 10, weight: .semibold, design: .monospaced))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                } else {
                    HStack(spacing: 4) {
                        if file.added > 0 {
                            Text("+\(file.added)")
                                .foregroundStyle(Color(nsColor: chrome.success))
                        }
                        if file.removed > 0 {
                            Text("-\(file.removed)")
                                .foregroundStyle(Color(nsColor: chrome.danger))
                        }
                    }
                    .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                }

                fileTrailingButtons(file: file, diff: diff)
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 7)
            .background(Color(nsColor: chrome.surfaceRaised))
            .contextMenu {
                fileContextMenu(file: file, diff: diff)
            }

            if isExpanded {
                Divider().overlay(Color(nsColor: chrome.divider))
                if let emptyMessage = GitDiffInspectorState.emptyPatchMessage(for: file) {
                    Text(emptyMessage)
                        .font(.system(size: 11.5))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        .padding(.horizontal, 10)
                        .padding(.vertical, 10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                } else {
                    MacUnifiedDiffView(
                        lines: lines,
                        filePath: file.path,
                        chrome: chrome,
                        chromeColors: colors,
                        selectedLineIndices: activeLineRange,
                        hasRangeAnchor: hasRangeAnchor,
                        onReviewHunk: { hunkInfo in
                            if let handler = hooks.onReviewHunk {
                                handler(file, hunkInfo, diff)
                            } else {
                                reviewCoordinator.beginHunkReview(file: file, hunk: hunkInfo)
                            }
                        },
                        onTapLine: { lineIndex, isShift in
                            if let handler = hooks.onTapDiffLine {
                                handler(file, lines, lineIndex, isShift)
                            } else {
                                reviewCoordinator.tapLine(file: file, lines: lines, index: lineIndex, extendRange: isShift)
                            }
                        }
                    )
                }

                if let composer = hooks.inlineComposerView?(file) {
                    Divider().overlay(Color(nsColor: chrome.divider))
                    composer
                }
            }
        }
        .background(Color(nsColor: chrome.canvas))
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.75)
        )
    }

    @ViewBuilder
    private func fileTrailingButtons(file: GitDiffFile, diff: GitDiff) -> some View {
        let nvimMode = GitDiffQuickActions.neovimOpenMode(for: state.focusedPane)
        let nvimEnabled = hooks.canOpenInNeovim?(file, diff)
            ?? GitDiffQuickActions.canOpenInNeovim(file: file, pane: state.focusedPane)

        HStack(spacing: 2) {
            Button {
                if let onReviewFile = hooks.onReviewFile {
                    onReviewFile(file, diff)
                } else {
                    reviewCoordinator.beginFileReview(file: file, diffState: state)
                }
            } label: {
                Image(systemName: "bubble.left")
                    .font(.system(size: 10.5))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    .frame(width: 20, height: 20)
            }
            .buttonStyle(.plain)
            .help("Review File with Agent")

            if nvimEnabled {
                Button {
                    if let onOpenInNeovim = hooks.onOpenInNeovim {
                        onOpenInNeovim(file, diff)
                    } else {
                        reviewCoordinator.openInNeovim(file: file, diff: diff, pane: state.focusedPane, paneInfo: paneInfo)
                    }
                } label: {
                    Image(systemName: nvimMode.systemImage)
                        .font(.system(size: 10.5))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .frame(width: 20, height: 20)
                }
                .buttonStyle(.plain)
                .help(nvimMode.menuTitle)
            }

            Button {
                if GitDiffQuickActions.copyRelativePath(file: file) {
                    copiedFilePath = file.path
                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.2) {
                        if copiedFilePath == file.path { copiedFilePath = nil }
                    }
                }
            } label: {
                Image(systemName: copiedFilePath == file.path ? "checkmark" : "doc.on.doc")
                    .font(.system(size: 10))
                    .foregroundStyle(Color(nsColor: copiedFilePath == file.path ? chrome.success : chrome.contentTertiary))
                    .frame(width: 20, height: 20)
            }
            .buttonStyle(.plain)
            .help("Copy Relative Path")
        }
    }

    @ViewBuilder
    private func fileContextMenu(file: GitDiffFile, diff: GitDiff) -> some View {
        let nvimMode = GitDiffQuickActions.neovimOpenMode(for: state.focusedPane)
        let nvimEnabled = hooks.canOpenInNeovim?(file, diff)
            ?? GitDiffQuickActions.canOpenInNeovim(file: file, pane: state.focusedPane)
        let leafTitle = hooks.leafActionTitle?(file, diff)
            ?? GitDiffQuickActions.leafMenuTitle(file: file, diff: diff, pane: state.focusedPane, paneCwd: paneInfo?.cwd)
        let quickLookEnabled = hooks.canQuickLook?(file, diff)
            ?? GitDiffQuickActions.canQuickLook(file: file, diff: diff, pane: state.focusedPane, paneCwd: paneInfo?.cwd)

        Button("Review File with Agent") {
            if let onReviewFile = hooks.onReviewFile {
                onReviewFile(file, diff)
            } else {
                reviewCoordinator.beginFileReview(file: file, diffState: state)
            }
        }
        if nvimEnabled {
            Button(nvimMode.menuTitle) {
                if let onOpenInNeovim = hooks.onOpenInNeovim {
                    onOpenInNeovim(file, diff)
                } else {
                    reviewCoordinator.openInNeovim(file: file, diff: diff, pane: state.focusedPane, paneInfo: paneInfo)
                }
            }
        }
        if let leafTitle {
            Button(leafTitle) {
                if let onOpenInLeaf = hooks.onOpenInLeaf {
                    onOpenInLeaf(file, diff)
                } else {
                    reviewCoordinator.openInLeaf(file: file, diff: diff, pane: state.focusedPane, paneInfo: paneInfo)
                }
            }
        }
        if quickLookEnabled {
            Button("Quick Look") {
                if let onQuickLook = hooks.onQuickLook {
                    onQuickLook(file, diff)
                } else {
                    reviewCoordinator.quickLook(file: file, diff: diff, pane: state.focusedPane, paneInfo: paneInfo)
                }
            }
        }
        Divider()
        Button("Copy Path") {
            _ = GitDiffQuickActions.copyRelativePath(file: file)
        }
        Button("Copy Full Path") {
            _ = GitDiffQuickActions.copyFullPath(file: file, diff: diff, paneCwd: paneInfo?.cwd)
        }
    }
}

// MARK: - Syntax-Highlighted Unified Diff View

struct MacUnifiedDiffView: View {
    let lines: [DiffLine]
    let filePath: String?
    let chrome: ChromePalette
    let chromeColors: ChromeColors
    var showLineNumbers: Bool = true
    var selectedLineIndices: ClosedRange<Int>? = nil
    var hasRangeAnchor: Bool = false
    var onReviewHunk: ((DiffLine.HunkHeaderInfo) -> Void)? = nil
    var onTapLine: ((Int, Bool) -> Void)? = nil

    private let totalCodeBytes: Int
    private let contentHash: Int
    private let hasLineNumbers: Bool
    private let gutterDigits: Int

    @State private var asyncTokens: KeyedHighlightState<[Int: [SyntaxHighlighter.Token]]>? = nil

    init(
        lines: [DiffLine],
        filePath: String?,
        chrome: ChromePalette,
        chromeColors: ChromeColors,
        showLineNumbers: Bool = true,
        selectedLineIndices: ClosedRange<Int>? = nil,
        hasRangeAnchor: Bool = false,
        onReviewHunk: ((DiffLine.HunkHeaderInfo) -> Void)? = nil,
        onTapLine: ((Int, Bool) -> Void)? = nil
    ) {
        self.lines = lines
        self.filePath = filePath
        self.chrome = chrome
        self.chromeColors = chromeColors
        self.showLineNumbers = showLineNumbers
        self.selectedLineIndices = selectedLineIndices
        self.hasRangeAnchor = hasRangeAnchor
        self.onReviewHunk = onReviewHunk
        self.onTapLine = onTapLine

        var bytes = 0
        var maxLineNum = 0
        var anyLineNum = false
        var hasher = Hasher()
        for line in lines {
            bytes += line.text.utf8.count
            hasher.combine(line.id)
            hasher.combine(line.text)
            if let oldLine = line.oldLine {
                anyLineNum = true
                maxLineNum = max(maxLineNum, oldLine)
            }
            if let newLine = line.newLine {
                anyLineNum = true
                maxLineNum = max(maxLineNum, newLine)
            }
        }
        self.totalCodeBytes = bytes
        self.contentHash = hasher.finalize()
        self.hasLineNumbers = anyLineNum
        self.gutterDigits = max(2, String(maxLineNum).count)
    }

    private var language: SyntaxHighlighter.Language {
        filePath.map(SyntaxHighlighter.Language.detect(forPath:)) ?? .plain
    }

    private var isLargeBlock: Bool {
        totalCodeBytes > SyntaxHighlighter.asyncHighlightThresholdBytes
    }

    private var taskKey: String {
        Self.makeTaskKey(
            language: language,
            lineCount: lines.count,
            totalCodeBytes: totalCodeBytes,
            contentHash: contentHash
        )
    }

    nonisolated static func makeTaskKey(
        language: SyntaxHighlighter.Language,
        lineCount: Int,
        totalCodeBytes: Int,
        contentHash: Int
    ) -> String {
        "\(language.rawValue)/\(lineCount)/\(totalCodeBytes)/\(contentHash)"
    }

    nonisolated static func resolvedTokens(
        for line: DiffLine,
        language: SyntaxHighlighter.Language,
        isLargeBlock: Bool,
        taskKey: String,
        asyncState: KeyedHighlightState<[Int: [SyntaxHighlighter.Token]]>?,
        cache: SyntaxHighlightCache = .shared
    ) -> [SyntaxHighlighter.Token]? {
        guard language != .plain,
              line.kind == .added || line.kind == .removed || line.kind == .context else {
            return nil
        }
        let code = line.splitMarkerAndCode.code
        guard !code.isEmpty else { return nil }
        if isLargeBlock {
            return asyncState?.value(for: taskKey)?[line.id]
        }
        return cache.tokens(for: code, language: language)
    }

    var body: some View {
        let lang = language
        let palette = SyntaxHighlighter.Palette(chrome: chromeColors, background: chromeColors.canvas)
        let displayGutter = showLineNumbers && hasLineNumbers
        let gutterWidth = CGFloat(gutterDigits) * 7.0 + 4

        ScrollView(.horizontal, showsIndicators: true) {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(Array(lines.enumerated()), id: \.element.id) { index, line in
                    let hunkInfo = (line.kind == .hunk && onReviewHunk != nil)
                        ? DiffLine.hunkInfo(in: lines, startingAt: index)
                        : nil
                    let tokens = Self.resolvedTokens(
                        for: line,
                        language: lang,
                        isLargeBlock: isLargeBlock,
                        taskKey: taskKey,
                        asyncState: asyncTokens
                    )
                    let isSelected = line.isSelectable && (selectedLineIndices?.contains(index) ?? false)

                    MacDiffLineRow(
                        line: line,
                        tokens: tokens,
                        palette: palette,
                        chrome: chrome,
                        showLineNumbers: displayGutter,
                        gutterWidth: gutterWidth,
                        foregroundColor: foregroundColor(for: line.kind),
                        backgroundColor: isSelected
                            ? Color(nsColor: chrome.accent).opacity(chrome.isDark ? 0.24 : 0.16)
                            : backgroundColor(for: line.kind),
                        hasRangeAnchor: hasRangeAnchor,
                        onReviewHunk: hunkInfo.flatMap { info in
                            onReviewHunk.map { handler in { handler(info) } }
                        },
                        onTapLine: (line.isSelectable && onTapLine != nil)
                            ? { extendRange in
                                onTapLine?(index, extendRange)
                            }
                            : nil
                    )
                }
            }
            .textSelection(.enabled)
            .padding(.vertical, 4)
        }
        .background(Color(nsColor: chrome.canvas))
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

private struct MacDiffLineRow: View {
    let line: DiffLine
    let tokens: [SyntaxHighlighter.Token]?
    let palette: SyntaxHighlighter.Palette
    let chrome: ChromePalette
    let showLineNumbers: Bool
    let gutterWidth: CGFloat
    let foregroundColor: Color
    let backgroundColor: Color
    let hasRangeAnchor: Bool
    let onReviewHunk: (() -> Void)?
    let onTapLine: ((Bool) -> Void)?

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            if showLineNumbers {
                HStack(spacing: 3) {
                    Text(line.oldLine.map(String.init) ?? "")
                        .frame(width: gutterWidth, alignment: .trailing)
                    Text(line.newLine.map(String.init) ?? "")
                        .frame(width: gutterWidth, alignment: .trailing)
                }
                .font(.system(size: 10, design: .monospaced).monospacedDigit())
                .allowsTightening(false)
                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                .contentShape(Rectangle())
                .onTapGesture {
                    onTapLine?(NSEvent.modifierFlags.contains(.shift))
                }
            }

            if line.kind == .hunk, let onReviewHunk {
                Text(line.text.isEmpty ? " " : line.text)
                    .font(.system(size: 11, design: .monospaced))
                    .foregroundStyle(foregroundColor)
                Button(action: onReviewHunk) {
                    Label("Review Hunk", systemImage: "bubble.left")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.accent))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(
                            Capsule().fill(Color(nsColor: chrome.accent).opacity(0.14))
                        )
                }
                .buttonStyle(.plain)
            } else if let tokens {
                let split = line.splitMarkerAndCode
                Text(renderedCodeText(marker: split.marker, tokens: tokens))
                    .font(.system(size: 11, design: .monospaced))
            } else {
                Text(line.text.isEmpty ? " " : line.text)
                    .font(.system(size: 11, design: .monospaced))
                    .foregroundStyle(foregroundColor)
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 1.5)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(backgroundColor)
        .contentShape(Rectangle())
        .onTapGesture {
            onTapLine?(NSEvent.modifierFlags.contains(.shift))
        }
        .contextMenu {
            if let onTapLine, line.isSelectable {
                Button("Select Line for Review") {
                    onTapLine(false)
                }
                Button("Select Range Start") {
                    onTapLine(false)
                }
                if hasRangeAnchor {
                    Button("Select Range End") {
                        onTapLine(true)
                    }
                }
            }
        }
    }

    private func renderedCodeText(marker: String, tokens: [SyntaxHighlighter.Token]) -> AttributedString {
        var result = AttributedString()
        if !marker.isEmpty {
            var markerAttr = AttributedString(marker)
            markerAttr[AttributeScopes.SwiftUIAttributes.ForegroundColorAttribute.self] = foregroundColor
            result.append(markerAttr)
        }
        result.append(SyntaxHighlighter.attributedString(tokens: tokens, palette: palette))
        return result
    }
}
