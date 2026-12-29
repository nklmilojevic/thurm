import AppKit
import Combine
import Observation
import SwiftUI

/// Per-window state for the scoped Git Diff inspector tab.
@MainActor
@Observable
final class GitDiffInspectorState {
    enum HostAvailability: Equatable, Sendable {
        case disconnected
        case unsupported
        case ready
    }

    nonisolated static let autoExpandMaxPatchBytes = 128 * 1024
    nonisolated static let autoExpandMaxChangedLines: UInt32 = 2_000

    var focusedPane: PaneKey
    var scope: GitDiffScope = .working
    var diff: GitDiff? = nil
    private(set) var diffRevision: UInt64 = 0
    var loadedScope: GitDiffScope = .working
    var loading: Bool = false
    var error: String? = nil
    var commits: [GitCommitInfo] = []
    var commitsLoading: Bool = false
    var commitsError: String? = nil
    var expandedFiles: Set<String> = []
    var statusNotice: String? = nil
    private(set) var hostAvailability: HostAvailability = .ready
    private(set) var scopesSupported: Bool = false

    let reviewCoordinator: GitDiffReviewCoordinator
    @ObservationIgnored var scrollOffsets: [String: CGPoint] = [:]

    @ObservationIgnored var isActive: Bool = true {
        didSet {
            if !isActive {
                cancelScheduledReload()
            }
        }
    }

    @ObservationIgnored private(set) var loadGeneration: UInt64 = 0
    @ObservationIgnored private(set) var commitsGeneration: UInt64 = 0
    @ObservationIgnored private var lastLoadedKey: String = ""
    @ObservationIgnored private var lastLoadedScopeKey: String = ""
    @ObservationIgnored private var lastCommitsRepoKey: String = ""
    @ObservationIgnored private var userCollapsedFiles: Set<String> = []
    @ObservationIgnored private var userExpandedFiles: Set<String> = []
    @ObservationIgnored private var scheduledReloadTask: Task<Void, Never>? = nil

    // MARK: Transport & Capability Hooks (overridable in tests)

    @ObservationIgnored var isConnected: @MainActor (HostId) -> Bool = { Core.shared.isConnected($0) } {
        didSet { syncHostAvailability() }
    }
    @ObservationIgnored var supportsGitDiff: @MainActor (HostId) -> Bool = { Core.shared.supportsGitDiff(host: $0) } {
        didSet { syncHostAvailability() }
    }
    @ObservationIgnored var supportsGitDiffScopes: @MainActor (HostId) -> Bool = { Core.shared.supportsGitDiffScopes(host: $0) } {
        didSet { syncHostAvailability() }
    }
    @ObservationIgnored var fetchDiff: @MainActor (
        _ pane: PaneKey,
        _ scope: GitDiffScope,
        _ completion: @escaping @MainActor @Sendable (Result<GitDiff, Error>) -> Void
    ) -> Void = { pane, scope, completion in
        Core.shared.fetchGitDiffAsync(pane, scope: scope, completion: completion)
    }
    @ObservationIgnored var fetchCommits: @MainActor (
        _ pane: PaneKey,
        _ limit: Int,
        _ completion: @escaping @MainActor @Sendable (Result<[GitCommitInfo], Error>) -> Void
    ) -> Void = { pane, limit, completion in
        Core.shared.fetchGitCommitsAsync(pane, limit: limit, completion: completion)
    }

    init(
        focusedPane: PaneKey,
        reviewCoordinator: GitDiffReviewCoordinator = GitDiffReviewCoordinator()
    ) {
        self.focusedPane = focusedPane
        self.reviewCoordinator = reviewCoordinator
        syncHostAvailability()
    }

    func syncHostAvailability() {
        let host = focusedPane.host
        let connected = isConnected(host)
        let nextAvailability: HostAvailability
        if !connected {
            nextAvailability = .disconnected
        } else if !supportsGitDiff(host) {
            nextAvailability = .unsupported
        } else {
            nextAvailability = .ready
        }
        if hostAvailability != nextAvailability {
            hostAvailability = nextAvailability
        }
        let nextScopes = connected && supportsGitDiffScopes(host)
        if scopesSupported != nextScopes {
            scopesSupported = nextScopes
        }
    }

    var canUseScopes: Bool {
        _ = scopesSupported
        return isConnected(focusedPane.host) && supportsGitDiffScopes(focusedPane.host)
    }

    var effectiveScope: GitDiffScope {
        canUseScopes ? scope : .working
    }

    var allFilesExpanded: Bool {
        guard let files = diff?.files, !files.isEmpty else { return false }
        return files.allSatisfy { expandedFiles.contains($0.id) }
    }

    nonisolated static func shouldSkipAutoExpand(_ file: GitDiffFile) -> Bool {
        if file.patch.utf8.count > autoExpandMaxPatchBytes {
            return true
        }
        let totalChanged = UInt64(file.added) + UInt64(file.removed)
        return totalChanged > UInt64(autoExpandMaxChangedLines)
    }

    func scrollOffset(for fileID: String) -> CGPoint? {
        scrollOffsets[fileID]
    }

    func setScrollOffset(_ offset: CGPoint, for fileID: String) {
        if let existing = scrollOffsets[fileID],
           abs(existing.x - offset.x) < 0.5,
           abs(existing.y - offset.y) < 0.5 {
            return
        }
        scrollOffsets[fileID] = offset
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

    func cancelScheduledReload() {
        scheduledReloadTask?.cancel()
        scheduledReloadTask = nil
    }

    func handleHostAvailabilityChanged(paneInfo: PaneInfo?) {
        let previousAvailability = hostAvailability
        let previousScopes = scopesSupported
        syncHostAvailability()
        guard hostAvailability != previousAvailability || scopesSupported != previousScopes else {
            return
        }
        if isActive {
            reloadIfNeeded(paneInfo: paneInfo, force: false)
        } else {
            cancelScheduledReload()
        }
    }

    func scheduleReloadIfActive(paneInfo: PaneInfo?, delayNs: UInt64 = 150_000_000) {
        syncHostAvailability()
        guard isActive else {
            cancelScheduledReload()
            return
        }
        let targetPane = focusedPane
        let key = currentReloadKey(paneInfo: paneInfo)
        guard key != lastLoadedKey else { return }

        cancelScheduledReload()
        scheduledReloadTask = Task { @MainActor [weak self] in
            if delayNs > 0 {
                try? await Task.sleep(nanoseconds: delayNs)
            }
            guard let self,
                  !Task.isCancelled,
                  self.isActive,
                  self.focusedPane == targetPane else {
                return
            }
            self.scheduledReloadTask = nil
            let latestInfo = SessionManager.shared.panes[targetPane] ?? paneInfo
            self.reloadIfNeeded(paneInfo: latestInfo, force: false)
        }
    }

    func setFocusedPane(_ pane: PaneKey, paneInfo: PaneInfo?, reloadIfActive: Bool) {
        guard focusedPane != pane else { return }
        cancelScheduledReload()
        focusedPane = pane
        syncHostAvailability()
        // Reset per-pane scope, in-flight state, expansion, scroll offsets, and commit cache.
        scope = .working
        loadedScope = .working
        lastLoadedScopeKey = ""
        loading = false
        commitsLoading = false
        loadGeneration &+= 1
        commitsGeneration &+= 1
        diff = nil
        diffRevision &+= 1
        error = nil
        commits = []
        commitsError = nil
        lastCommitsRepoKey = ""
        expandedFiles.removeAll()
        userCollapsedFiles.removeAll()
        userExpandedFiles.removeAll()
        scrollOffsets.removeAll()
        lastLoadedKey = ""
        reviewCoordinator.resetSelection(clearDraft: true)
        reviewCoordinator.cancelRemoteTransfer()
        reviewCoordinator.actionError = nil
        if reloadIfActive {
            reloadIfNeeded(paneInfo: paneInfo, force: true)
        }
    }

    func selectScope(_ newScope: GitDiffScope, paneInfo: PaneInfo?) {
        cancelScheduledReload()
        if scope != newScope {
            scrollOffsets.removeAll()
            reviewCoordinator.resetSelection(clearDraft: true)
        }
        scope = newScope
        reloadIfNeeded(paneInfo: paneInfo, force: true)
    }

    func reloadIfNeeded(paneInfo: PaneInfo?, force: Bool = false) {
        cancelScheduledReload()
        syncHostAvailability()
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
            if diff != nil {
                diff = nil
                diffRevision &+= 1
            }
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
                self.diffRevision &+= 1
                self.error = nil
                self.reconcileExpandedFiles(for: newDiff.files, resetUserOverrides: scopeChanged)
                self.reviewCoordinator.reconcileWithDiff(newDiff)
            case .failure(let err):
                self.error = err.localizedDescription
            }
        }
    }

    func loadCommits(paneInfo: PaneInfo?, force: Bool = false) {
        syncHostAvailability()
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
            scrollOffsets.removeAll()
        }
        let validIDs = Set(files.map(\.id))
        userCollapsedFiles.formIntersection(validIDs)
        userExpandedFiles.formIntersection(validIDs)
        scrollOffsets = scrollOffsets.filter { validIDs.contains($0.key) }

        let autoExpandLimit = files.count <= 5 ? files.count : 2
        var nextExpanded: Set<String> = []
        for (idx, file) in files.enumerated() {
            if userCollapsedFiles.contains(file.id) {
                continue
            }
            if userExpandedFiles.contains(file.id) {
                nextExpanded.insert(file.id)
            } else if idx < autoExpandLimit && !Self.shouldSkipAutoExpand(file) {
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

    var hasCustomCallbacks: Bool {
        onReviewFile != nil
            || onReviewHunk != nil
            || onOpenInNeovim != nil
            || onOpenInLeaf != nil
            || onQuickLook != nil
            || leafActionTitle != nil
            || canQuickLook != nil
            || onTapDiffLine != nil
            || inlineComposerView != nil
    }
}

// MARK: - Appearance Snapshot

private struct DiffRenderAppearance: Equatable {
    let themeRevision: UInt64
    let chrome: ChromePalette
    let chromeColors: ChromeColors
    let increaseContrast: Bool
    let fontSize: CGFloat
    let fontSpec: DiffFontSpec

    @MainActor
    static func current(revision: UInt64 = 0) -> DiffRenderAppearance {
        let sm = SessionManager.shared
        let theme = sm.config.theme
        return DiffRenderAppearance(
            themeRevision: revision,
            chrome: sm.config.chrome,
            chromeColors: ChromeColors(
                background: theme.background,
                foreground: theme.foreground,
                cursor: theme.cursor,
                palette: theme.palette,
                isDark: theme.isDark,
                p3: themeColorsAreDisplayP3
            ),
            increaseContrast: DisplayAccessibilityPreferences.current.increaseContrast,
            fontSize: sm.effectiveFontSize,
            fontSpec: DiffFontSpec.current(config: sm.config, fontSize: sm.effectiveFontSize)
        )
    }

    static func == (lhs: DiffRenderAppearance, rhs: DiffRenderAppearance) -> Bool {
        lhs.themeRevision == rhs.themeRevision
            && lhs.chromeColors == rhs.chromeColors
            && lhs.increaseContrast == rhs.increaseContrast
            && lhs.fontSize == rhs.fontSize
            && lhs.fontSpec == rhs.fontSpec
    }
}

// MARK: - Main Inspector View

struct GitDiffInspectorView: View {
    let state: GitDiffInspectorState
    var hooks: GitDiffInspectorHooks = GitDiffInspectorHooks()
    var reviewCoordinatorOverride: GitDiffReviewCoordinator? = nil

    @State private var appearance = DiffRenderAppearance.current()

    private var reviewCoordinator: GitDiffReviewCoordinator {
        reviewCoordinatorOverride ?? state.reviewCoordinator
    }

    var body: some View {
        VStack(spacing: 0) {
            DiffSubHeaderAndScopeSection(state: state, chrome: appearance.chrome)
            Divider().overlay { Color(nsColor: appearance.chrome.divider) }
            DiffBannersSection(
                state: state,
                reviewCoordinator: reviewCoordinator,
                transferProgressState: reviewCoordinator.transferProgressState,
                chrome: appearance.chrome
            )
            DiffFilesListSection(
                state: state,
                reviewCoordinator: reviewCoordinator,
                hooks: hooks,
                appearance: appearance
            )
            if hooks.inlineComposerView == nil {
                DiffComposerHostSection(
                    state: state,
                    reviewCoordinator: reviewCoordinator,
                    draftState: reviewCoordinator.draftState,
                    chrome: appearance.chrome
                )
            }
        }
        .background(
            DiffQuickLookAnchorRepresentable(coordinator: reviewCoordinator.quickLookCoordinator)
                .frame(width: 0, height: 0)
        )
        .background(Color(nsColor: appearance.chrome.surface))
        .foregroundStyle(Color(nsColor: appearance.chrome.contentPrimary))
        .frame(minWidth: 250, maxWidth: .infinity, maxHeight: .infinity)
        .onChange(of: TodoStore.shared.themeRevision) { _, _ in
            appearance = DiffRenderAppearance.current(revision: appearance.themeRevision &+ 1)
        }
        .onReceive(AgentStreamStore.shared.$themeRevision.dropFirst().removeDuplicates()) { _ in
            appearance = DiffRenderAppearance.current(revision: appearance.themeRevision &+ 1)
        }
        .onReceive(NotificationCenter.default.publisher(for: DisplayAccessibilityObserver.didChangeNotification)) { _ in
            appearance = DiffRenderAppearance.current(revision: appearance.themeRevision &+ 1)
        }
        .onReceive(NotificationCenter.default.publisher(for: Core.localDaemonConnectionDidChangeNotification)) { _ in
            state.handleHostAvailabilityChanged(paneInfo: SessionManager.shared.panes[state.focusedPane])
        }
        .onReceive(RemoteHosts.shared.objectWillChange) { _ in
            state.handleHostAvailabilityChanged(paneInfo: SessionManager.shared.panes[state.focusedPane])
        }
        .onChange(of: state.diffRevision) { _, _ in
            reviewCoordinator.reconcileWithDiff(state.diff)
        }
        .onDisappear {
            state.cancelScheduledReload()
            reviewCoordinator.cancelRemoteTransfer()
            reviewCoordinator.quickLookCoordinator.teardown()
        }
    }
}

// MARK: - Isolated Sub-Header & Scope Bar

private struct DiffSubHeaderAndScopeSection: View {
    let state: GitDiffInspectorState
    let chrome: ChromePalette

    @State private var paneInfo: PaneInfo? = nil
    @State private var lastObservedPaneRev: UInt64? = nil
    @State private var commitPopoverPresented = false

    var body: some View {
        VStack(spacing: 0) {
            subHeaderBar
            scopeBar
        }
        .onAppear {
            state.syncHostAvailability()
            let pane = state.focusedPane
            lastObservedPaneRev = AgentStreamStore.shared.paneInfoRevision[pane]
            let info = SessionManager.shared.panes[pane]
            paneInfo = info
            if state.isActive && state.diff == nil && state.error == nil && !state.loading {
                state.reloadIfNeeded(paneInfo: info, force: true)
            }
        }
        .onChange(of: state.focusedPane) { _, newPane in
            lastObservedPaneRev = AgentStreamStore.shared.paneInfoRevision[newPane]
            paneInfo = SessionManager.shared.panes[newPane]
        }
        .onReceive(AgentStreamStore.shared.$paneInfoRevision) { revisions in
            let activePane = state.focusedPane
            let rev = revisions[activePane]
            guard rev != lastObservedPaneRev else { return }
            lastObservedPaneRev = rev
            let latest = SessionManager.shared.panes[activePane]
            paneInfo = latest
            if state.isActive {
                state.scheduleReloadIfActive(paneInfo: latest)
            } else {
                state.cancelScheduledReload()
            }
        }
        .onChange(of: state.scope) { _, _ in
            if state.isActive {
                state.scheduleReloadIfActive(paneInfo: paneInfo)
            } else {
                state.cancelScheduledReload()
            }
        }
    }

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
                .overlay {
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .strokeBorder(Color(nsColor: isCommitScope ? chrome.selectedStroke : .clear), lineWidth: 0.75)
                }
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
                .overlay {
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .strokeBorder(Color(nsColor: selected ? chrome.selectedStroke : .clear), lineWidth: 0.75)
                }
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
}

// MARK: - Isolated Banners Section

private struct DiffBannersSection: View {
    let state: GitDiffInspectorState
    let reviewCoordinator: GitDiffReviewCoordinator
    let transferProgressState: GitDiffReviewCoordinator.TransferProgressState
    let chrome: ChromePalette

    @State private var queueState: AgentPromptQueue.PaneQueueState = .init()
    @State private var isHostConnected: Bool = true

    var body: some View {
        let pane = state.focusedPane
        VStack(spacing: 0) {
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
                        state.reloadIfNeeded(paneInfo: SessionManager.shared.panes[pane], force: true)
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

            if let transferText = transferProgressState.text {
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
                failedPromptRecoveryBanner(failed, pane: pane)
            }

            if !queueState.queued.isEmpty || queueState.isSending {
                queuedPromptsBanner(pane: pane)
            }
        }
        .onAppear {
            queueState = AgentPromptQueue.shared.state(for: state.focusedPane)
            isHostConnected = Core.shared.isConnected(state.focusedPane.host)
        }
        .onChange(of: state.focusedPane) { _, newPane in
            queueState = AgentPromptQueue.shared.state(for: newPane)
            isHostConnected = Core.shared.isConnected(newPane.host)
        }
        .onReceive(Core.shared.connectionDidChange) { host in
            if host == state.focusedPane.host {
                isHostConnected = Core.shared.isConnected(host)
            }
        }
        .onReceive(AgentPromptQueue.shared.$queues) { queues in
            let next = queues[state.focusedPane] ?? .init()
            if queueState != next {
                queueState = next
            }
        }
    }

    private func failedPromptRecoveryBanner(
        _ failed: AgentPromptQueue.FailedReviewPrompt,
        pane: PaneKey
    ) -> some View {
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
                        AgentPromptQueue.shared.retryFailedPrompt(for: pane, singleLine: true)
                    }
                    .font(.system(size: 11, weight: .semibold))
                    .buttonStyle(.plain)
                    .foregroundStyle(Color(nsColor: chrome.accent))
                } else {
                    Button("Retry") {
                        AgentPromptQueue.shared.retryFailedPrompt(for: pane, singleLine: false)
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
                    AgentPromptQueue.shared.discardFailedPrompt(for: pane)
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
        .overlay(alignment: .bottom) {
            Rectangle()
                .frame(height: 0.5)
                .foregroundStyle(Color(nsColor: chrome.divider))
        }
    }

    private func queuedPromptsBanner(pane: PaneKey) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(spacing: 6) {
                if queueState.isSending {
                    ProgressView().controlSize(.small).scaleEffect(0.65)
                    Text("Sending review to \(queueState.lastAgentName ?? "agent")…")
                        .font(.system(size: 11, weight: .medium))
                } else {
                    Image(systemName: queueState.isPaused ? "pause.circle.fill" : "clock")
                        .font(.system(size: 10.5))
                        .foregroundStyle(Color(nsColor: queueState.isPaused ? chrome.warning : chrome.info))
                    Text("\(queueState.queued.count) queued review\(queueState.queued.count == 1 ? "" : "s")\(queueState.isPaused ? " · Paused" : "")")
                        .font(.system(size: 11, weight: .semibold))
                }
                Spacer()
                if !queueState.queued.isEmpty {
                    let resumeDisabled = queueState.isPaused && !isHostConnected
                    Button(queueState.isPaused ? "Resume" : "Pause") {
                        if queueState.isPaused {
                            guard Core.shared.isConnected(pane.host) else { return }
                            AgentPromptQueue.shared.resumeQueue(for: pane)
                        } else {
                            AgentPromptQueue.shared.pauseQueue(for: pane)
                        }
                    }
                    .font(.system(size: 10.5, weight: .medium))
                    .buttonStyle(.plain)
                    .foregroundStyle(Color(nsColor: resumeDisabled
                        ? chrome.contentDisabled
                        : (queueState.isPaused ? chrome.accent : chrome.contentSecondary)))
                    .disabled(resumeDisabled)

                    Button("Send Now") {
                        guard Core.shared.isConnected(pane.host) else { return }
                        AgentPromptQueue.shared.sendNextNow(for: pane)
                    }
                    .font(.system(size: 10.5, weight: .semibold))
                    .buttonStyle(.plain)
                    .foregroundStyle(Color(nsColor: (queueState.isSending || !isHostConnected) ? chrome.contentDisabled : chrome.accent))
                    .disabled(queueState.isSending || !isHostConnected)

                    Button("Clear") {
                        AgentPromptQueue.shared.clearQueue(for: pane)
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
                        AgentPromptQueue.shared.removeQueuedItem(id: item.id, for: pane)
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
        .overlay(alignment: .bottom) {
            Rectangle()
                .frame(height: 0.5)
                .foregroundStyle(Color(nsColor: chrome.divider))
        }
    }
}

// MARK: - Isolated Diff Files List

private struct DiffFilesListSection: View {
    let state: GitDiffInspectorState
    let reviewCoordinator: GitDiffReviewCoordinator
    let hooks: GitDiffInspectorHooks
    let appearance: DiffRenderAppearance

    private var chrome: ChromePalette { appearance.chrome }

    var body: some View {
        let host = state.focusedPane.host
        switch state.hostAvailability {
        case .disconnected:
            emptyState(
                symbol: "bolt.slash",
                title: "Host Disconnected",
                message: "Connect to \(host) to inspect git diffs."
            )
        case .unsupported:
            emptyState(
                symbol: "arrow.triangle.2.circlepath",
                title: "Update Host Thurm",
                message: "Update Thurm on \(host) to inspect repository diffs here."
            )
        case .ready:
            if let diff = state.diff {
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
                    let focusedPane = state.focusedPane
                    let activeFilePath = hooks.selectedFilePath ?? reviewCoordinator.selectedFilePath
                    let activeSelectionRange = hooks.selectedLineIndices ?? reviewCoordinator.selectedLineIndices
                    let hasAnySelectionAnchor = reviewCoordinator.selectionAnchorIndex != nil || activeSelectionRange != nil
                    let nvimMode = GitDiffQuickActions.neovimOpenMode(for: focusedPane)
                    let coordinatorID = ObjectIdentifier(reviewCoordinator)
                    let hasCustomCallbacks = hooks.hasCustomCallbacks
                    ScrollView {
                        LazyVStack(alignment: .leading, spacing: 10) {
                            ForEach(diff.files) { file in
                                let isSelectedFile = activeFilePath == file.path
                                let activeLineRange = isSelectedFile ? activeSelectionRange : nil
                                let hasRangeAnchor = isSelectedFile && hasAnySelectionAnchor
                                let nvimEnabled = hooks.canOpenInNeovim?(file, diff)
                                    ?? GitDiffQuickActions.canOpenInNeovim(file: file, pane: focusedPane)
                                DiffFileCard(
                                    file: file,
                                    diffRevision: state.diffRevision,
                                    focusedPane: focusedPane,
                                    coordinatorID: coordinatorID,
                                    isExpanded: state.expandedFiles.contains(file.id),
                                    activeLineRange: activeLineRange,
                                    hasRangeAnchor: hasRangeAnchor,
                                    nvimMode: nvimMode,
                                    nvimEnabled: nvimEnabled,
                                    appearance: appearance,
                                    bypassEquatableOptimization: hasCustomCallbacks,
                                    actions: makeCardActions(file: file, diff: diff, focusedPane: focusedPane)
                                )
                                .equatable()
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
                    retryAction: {
                        state.reloadIfNeeded(paneInfo: SessionManager.shared.panes[state.focusedPane], force: true)
                    }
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
    }

    private func makeCardActions(
        file: GitDiffFile,
        diff: GitDiff,
        focusedPane: PaneKey
    ) -> DiffFileCardActions {
        let diffState = state
        let coordinator = reviewCoordinator
        let hooks = self.hooks
        return DiffFileCardActions(
            onToggleExpanded: { [weak diffState] in
                diffState?.toggleFileExpanded(file.id)
            },
            onReviewFile: { [weak diffState, weak coordinator] in
                if let onReviewFile = hooks.onReviewFile {
                    onReviewFile(file, diff)
                } else {
                    coordinator?.beginFileReview(file: file, diffState: diffState)
                }
            },
            onOpenInNeovim: { [weak coordinator] in
                let info = SessionManager.shared.panes[focusedPane]
                if let onOpenInNeovim = hooks.onOpenInNeovim {
                    onOpenInNeovim(file, diff)
                } else {
                    coordinator?.openInNeovim(file: file, diff: diff, pane: focusedPane, paneInfo: info)
                }
            },
            onOpenInLeaf: { [weak coordinator] in
                let info = SessionManager.shared.panes[focusedPane]
                if let onOpenInLeaf = hooks.onOpenInLeaf {
                    onOpenInLeaf(file, diff)
                } else {
                    coordinator?.openInLeaf(file: file, diff: diff, pane: focusedPane, paneInfo: info)
                }
            },
            onQuickLook: { [weak coordinator] in
                let info = SessionManager.shared.panes[focusedPane]
                if let onQuickLook = hooks.onQuickLook {
                    onQuickLook(file, diff)
                } else {
                    coordinator?.quickLook(file: file, diff: diff, pane: focusedPane, paneInfo: info)
                }
            },
            onCopyFullPath: {
                let info = SessionManager.shared.panes[focusedPane]
                _ = GitDiffQuickActions.copyFullPath(file: file, diff: diff, paneCwd: info?.cwd)
            },
            resolveLeafTitle: {
                let info = SessionManager.shared.panes[focusedPane]
                return hooks.leafActionTitle?(file, diff)
                    ?? GitDiffQuickActions.leafMenuTitle(file: file, diff: diff, pane: focusedPane, paneCwd: info?.cwd)
            },
            resolveCanQuickLook: {
                let info = SessionManager.shared.panes[focusedPane]
                return hooks.canQuickLook?(file, diff)
                    ?? GitDiffQuickActions.canQuickLook(file: file, diff: diff, pane: focusedPane, paneCwd: info?.cwd)
            },
            scrollOffset: { [weak diffState] in
                diffState?.scrollOffset(for: file.id)
            },
            onScrollOffsetChange: { [weak diffState] offset in
                diffState?.setScrollOffset(offset, for: file.id)
            },
            onReviewHunk: { [weak coordinator] hunkInfo in
                if let handler = hooks.onReviewHunk {
                    handler(file, hunkInfo, diff)
                } else {
                    coordinator?.beginHunkReview(file: file, hunk: hunkInfo)
                }
            },
            onTapLine: { [weak coordinator] lines, lineIndex, isShift in
                if let handler = hooks.onTapDiffLine {
                    handler(file, lines, lineIndex, isShift)
                } else {
                    coordinator?.tapLine(
                        file: file,
                        lines: lines,
                        index: lineIndex,
                        extendRange: isShift
                    )
                }
            },
            makeInlineComposer: hooks.inlineComposerView.map { provider in
                { provider(file) }
            }
        )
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
}

@MainActor
private struct DiffFileCardActions {
    let onToggleExpanded: @MainActor () -> Void
    let onReviewFile: @MainActor () -> Void
    let onOpenInNeovim: @MainActor () -> Void
    let onOpenInLeaf: @MainActor () -> Void
    let onQuickLook: @MainActor () -> Void
    let onCopyFullPath: @MainActor () -> Void
    let resolveLeafTitle: @MainActor () -> String?
    let resolveCanQuickLook: @MainActor () -> Bool
    let scrollOffset: @MainActor () -> CGPoint?
    let onScrollOffsetChange: @MainActor (CGPoint) -> Void
    let onReviewHunk: @MainActor (DiffLine.HunkHeaderInfo) -> Void
    let onTapLine: @MainActor ([DiffLine], Int, Bool) -> Void
    let makeInlineComposer: (@MainActor () -> AnyView)?
}

private struct DiffFileCard: View, Equatable {
    let file: GitDiffFile
    let diffRevision: UInt64
    let focusedPane: PaneKey
    let coordinatorID: ObjectIdentifier
    let isExpanded: Bool
    let activeLineRange: ClosedRange<Int>?
    let hasRangeAnchor: Bool
    let nvimMode: NeovimOpenMode
    let nvimEnabled: Bool
    let appearance: DiffRenderAppearance
    let bypassEquatableOptimization: Bool
    let actions: DiffFileCardActions

    @State private var copiedFilePath: String? = nil

    nonisolated static func == (lhs: DiffFileCard, rhs: DiffFileCard) -> Bool {
        guard !lhs.bypassEquatableOptimization && !rhs.bypassEquatableOptimization else {
            return false
        }
        return lhs.diffRevision == rhs.diffRevision
            && lhs.focusedPane == rhs.focusedPane
            && lhs.coordinatorID == rhs.coordinatorID
            && lhs.isExpanded == rhs.isExpanded
            && lhs.activeLineRange == rhs.activeLineRange
            && lhs.hasRangeAnchor == rhs.hasRangeAnchor
            && lhs.nvimMode == rhs.nvimMode
            && lhs.nvimEnabled == rhs.nvimEnabled
            && lhs.appearance == rhs.appearance
            && lhs.file == rhs.file
    }

    private var chrome: ChromePalette { appearance.chrome }
    private var colors: ChromeColors { appearance.chromeColors }

    private var collapsedLargeBadge: String? {
        guard !isExpanded, GitDiffInspectorState.shouldSkipAutoExpand(file) else { return nil }
        let bytes = file.patch.utf8.count
        if bytes > 0 {
            return ByteCountFormatter.string(fromByteCount: Int64(bytes), countStyle: .file)
        }
        let changed = UInt64(file.added) + UInt64(file.removed)
        return changed > 0 ? "\(changed)L" : nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 6) {
                Button {
                    actions.onToggleExpanded()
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

                if let sizeBadge = collapsedLargeBadge {
                    Text(sizeBadge)
                        .font(.system(size: 9.5, weight: .semibold, design: .monospaced))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .padding(.horizontal, 5)
                        .padding(.vertical, 1.5)
                        .background(
                            Capsule().fill(Color(nsColor: chrome.control))
                        )
                }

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

                fileTrailingButtons
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 7)
            .background(Color(nsColor: chrome.surfaceRaised))
            .contextMenu {
                fileContextMenu
            }

            if isExpanded {
                Divider().overlay { Color(nsColor: chrome.divider) }
                if let emptyMessage = GitDiffInspectorState.emptyPatchMessage(for: file) {
                    Text(emptyMessage)
                        .font(.system(size: 11.5))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        .padding(.horizontal, 10)
                        .padding(.vertical, 10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                } else {
                    DiffFilePatchHost(
                        file: file,
                        diffRevision: diffRevision,
                        coordinatorID: coordinatorID,
                        appearance: appearance,
                        activeLineRange: activeLineRange,
                        hasRangeAnchor: hasRangeAnchor,
                        bypassEquatableOptimization: bypassEquatableOptimization,
                        scrollOffset: actions.scrollOffset,
                        onScrollOffsetChange: actions.onScrollOffsetChange,
                        onReviewHunk: actions.onReviewHunk,
                        onTapLine: actions.onTapLine
                    )
                    .equatable()
                }

                if let composer = actions.makeInlineComposer?() {
                    Divider().overlay { Color(nsColor: chrome.divider) }
                    composer
                }
            }
        }
        .background(Color(nsColor: chrome.canvas))
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.75)
        }
    }

    @ViewBuilder
    private var fileTrailingButtons: some View {
        HStack(spacing: 2) {
            Button {
                actions.onReviewFile()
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
                    actions.onOpenInNeovim()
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
    private var fileContextMenu: some View {
        let leafTitle = actions.resolveLeafTitle()
        let quickLookEnabled = actions.resolveCanQuickLook()

        Button("Review File with Agent") {
            actions.onReviewFile()
        }
        if nvimEnabled {
            Button(nvimMode.menuTitle) {
                actions.onOpenInNeovim()
            }
        }
        if let leafTitle {
            Button(leafTitle) {
                actions.onOpenInLeaf()
            }
        }
        if quickLookEnabled {
            Button("Quick Look") {
                actions.onQuickLook()
            }
        }
        Divider()
        Button("Copy Path") {
            _ = GitDiffQuickActions.copyRelativePath(file: file)
        }
        Button("Copy Full Path") {
            actions.onCopyFullPath()
        }
    }
}

private struct DiffFilePatchHost: View, Equatable {
    let file: GitDiffFile
    let diffRevision: UInt64
    let coordinatorID: ObjectIdentifier
    let appearance: DiffRenderAppearance
    let activeLineRange: ClosedRange<Int>?
    let hasRangeAnchor: Bool
    let bypassEquatableOptimization: Bool
    let scrollOffset: @MainActor () -> CGPoint?
    let onScrollOffsetChange: @MainActor (CGPoint) -> Void
    let onReviewHunk: @MainActor (DiffLine.HunkHeaderInfo) -> Void
    let onTapLine: @MainActor ([DiffLine], Int, Bool) -> Void

    @State private var loadedDoc: KeyedHighlightState<ParsedDiffDocument>? = nil

    nonisolated static func == (lhs: DiffFilePatchHost, rhs: DiffFilePatchHost) -> Bool {
        guard !lhs.bypassEquatableOptimization && !rhs.bypassEquatableOptimization else {
            return false
        }
        return lhs.diffRevision == rhs.diffRevision
            && lhs.coordinatorID == rhs.coordinatorID
            && lhs.activeLineRange == rhs.activeLineRange
            && lhs.hasRangeAnchor == rhs.hasRangeAnchor
            && lhs.appearance == rhs.appearance
            && lhs.file == rhs.file
    }

    private var taskKey: String {
        "\(diffRevision)|\(file.id)|\(file.patch.utf8.count)"
    }

    private var resolvedDocument: ParsedDiffDocument? {
        if file.patch.utf8.count <= DiffLineCache.asyncParseThresholdBytes {
            return DiffLineCache.shared.document(for: file.patch)
        }
        return loadedDoc?.value(for: taskKey) ?? DiffLineCache.shared.cachedDocument(for: file.patch)
    }

    var body: some View {
        Group {
            if let document = resolvedDocument {
                MacVirtualizedDiffView(
                    document: document,
                    filePath: file.path,
                    chrome: appearance.chrome,
                    chromeColors: appearance.chromeColors,
                    increaseContrast: appearance.increaseContrast,
                    fontSize: appearance.fontSize,
                    fontSpec: appearance.fontSpec,
                    showLineNumbers: true,
                    selectedLineIndices: activeLineRange,
                    hasRangeAnchor: hasRangeAnchor,
                    maxEmbeddedHeight: 560,
                    scrollSyncCoordinator: nil,
                    preservedScrollOffset: scrollOffset(),
                    onScrollOffsetChange: { offset in
                        onScrollOffsetChange(offset)
                    },
                    onReviewHunk: { hunkInfo in
                        onReviewHunk(hunkInfo)
                    },
                    onTapLine: { lineIndex, isShift in
                        onTapLine(document.lines, lineIndex, isShift)
                    }
                )
            } else {
                HStack(spacing: 8) {
                    ProgressView()
                        .controlSize(.small)
                        .scaleEffect(0.7)
                    Text("Parsing diff…")
                        .font(.system(size: 11.5))
                        .foregroundStyle(Color(nsColor: appearance.chrome.contentSecondary))
                    Spacer()
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 12)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Color(nsColor: appearance.chrome.canvas))
            }
        }
        .task(id: taskKey) {
            guard file.patch.utf8.count > DiffLineCache.asyncParseThresholdBytes else { return }
            if let cached = DiffLineCache.shared.cachedDocument(for: file.patch) {
                loadedDoc = KeyedHighlightState(key: taskKey, value: cached)
                return
            }
            let key = taskKey
            let patch = file.patch
            let doc = await DiffLineCache.shared.documentAsync(for: patch)
            guard !Task.isCancelled, key == taskKey else { return }
            loadedDoc = KeyedHighlightState(key: key, value: doc)
        }
    }
}

// MARK: - Isolated Inline Review Composer Host

private struct DiffComposerHostSection: View {
    let state: GitDiffInspectorState
    let reviewCoordinator: GitDiffReviewCoordinator
    @Bindable var draftState: GitDiffReviewCoordinator.DraftState
    let chrome: ChromePalette

    @State private var paneInfo: PaneInfo? = nil
    @State private var queueState: AgentPromptQueue.PaneQueueState = .init()

    var body: some View {
        let pane = state.focusedPane
        Group {
            if let target = reviewCoordinator.activeTarget {
                Divider().overlay { Color(nsColor: chrome.divider) }
                DiffInlineReviewComposer(
                    target: target,
                    commentDraft: $draftState.text,
                    focusToken: reviewCoordinator.composerFocusToken,
                    agent: paneInfo?.agent,
                    queueState: queueState,
                    isSubmitting: reviewCoordinator.isSubmitting,
                    composerError: reviewCoordinator.composerError,
                    chrome: chrome,
                    onSubmit: {
                        reviewCoordinator.submitReview(
                            pane: pane,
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
        .onAppear {
            let activePane = state.focusedPane
            paneInfo = SessionManager.shared.panes[activePane]
            queueState = AgentPromptQueue.shared.state(for: activePane)
        }
        .onChange(of: state.focusedPane) { _, newPane in
            paneInfo = SessionManager.shared.panes[newPane]
            queueState = AgentPromptQueue.shared.state(for: newPane)
        }
        .onReceive(AgentStreamStore.shared.$paneInfoRevision) { _ in
            let next = SessionManager.shared.panes[state.focusedPane]
            if paneInfo?.agent != next?.agent {
                paneInfo = next
            }
        }
        .onReceive(AgentPromptQueue.shared.$queues) { queues in
            let next = queues[state.focusedPane] ?? .init()
            if queueState != next {
                queueState = next
            }
        }
    }
}
