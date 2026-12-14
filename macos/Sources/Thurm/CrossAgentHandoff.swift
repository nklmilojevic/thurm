import AppKit
import Observation
import SwiftUI

struct CrossAgentHandoffRequest: Equatable, Sendable {
    let sourcePane: PaneKey
    let mode: WireHandoffMode
    let targetPreset: String
    var instruction: String?
    var createNewWorktree: Bool
    var backend: TaskBackendPreference
    var trustProject: Bool
    var noSetup: Bool
    var splitDirection: SplitDirName?
    var projectBootstrap: ProjectBootstrapInfo

    init(
        sourcePane: PaneKey,
        mode: WireHandoffMode,
        targetPreset: String,
        instruction: String? = nil,
        createNewWorktree: Bool = false,
        backend: TaskBackendPreference = .auto,
        trustProject: Bool = false,
        noSetup: Bool = false,
        splitDirection: SplitDirName? = .right,
        projectBootstrap: ProjectBootstrapInfo = .empty
    ) {
        self.sourcePane = sourcePane
        self.mode = mode
        self.targetPreset = targetPreset
        self.instruction = instruction
        self.createNewWorktree = createNewWorktree
        self.backend = backend
        self.trustProject = trustProject
        self.noSetup = noSetup
        self.splitDirection = splitDirection
        self.projectBootstrap = projectBootstrap
    }
}

struct CrossAgentHandoffResult: Equatable, Sendable {
    let sourcePane: PaneKey
    let targetPane: PaneKey
    let task: TaskRecord?
    let bundle: HandoffBundleOutput
}

enum CrossAgentHandoffError: LocalizedError, Equatable, Sendable {
    case emptyTargetPreset
    case missingRepositoryPath
    case paneCreationFailed(String)

    var errorDescription: String? {
        switch self {
        case .emptyTargetPreset:
            return "Select a target agent preset."
        case .missingRepositoryPath:
            return "Cannot determine repository path from this pane to create a new worktree."
        case .paneCreationFailed(let detail):
            return detail
        }
    }
}

/// Coordinates cross-agent handoffs ("Review with Codex", "Continue in Claude", "Hand Off to Agent…").
@MainActor
final class CrossAgentHandoffCoordinator {
    static let shared = CrossAgentHandoffCoordinator()

    struct Transport: Sendable {
        var epoch: @MainActor @Sendable (HostId) -> Int = { Core.shared.connectionEpoch(for: $0) }
        var paneInfo: @MainActor @Sendable (PaneKey) -> PaneInfo?
        var hasCapability: @MainActor @Sendable (HostId, String) -> Bool
        var fetchAgentStreamPage: @MainActor @Sendable (PaneKey, Int) async -> AgentStreamSnapshot?
        var fetchTodo: @MainActor @Sendable (PaneKey) async -> TodoList?
        var fetchGitDiffScoped: @MainActor @Sendable (PaneKey, GitDiffScope) async -> GitDiff?
        var fetchGitDiff: @MainActor @Sendable (PaneKey) async -> GitDiff?
        var fetchGitCommits: @MainActor @Sendable (PaneKey, Int) async -> [GitCommitInfo]
        var buildBundle: @MainActor @Sendable (HandoffBundleInput) async throws -> HandoffBundleOutput
        var setProjectTrusted: @MainActor @Sendable (_ path: String, _ sha256: String) async throws -> Void
        var prepareTask: @MainActor @Sendable (CrossAgentHandoffRequest, String) async throws -> TaskRecord
        var cleanupTask: @MainActor @Sendable (_ id: String) async -> Void
        var setTaskPane: @MainActor @Sendable (String, UInt64?) async throws -> Void
        var openTargetPane: @MainActor @Sendable (
            _ sourcePane: PaneKey,
            _ targetPreset: String,
            _ cwd: String?,
            _ inheritCwd: Bool,
            _ splitDirection: SplitDirName?
        ) async throws -> PaneKey
        var submitPrompt: TaskPromptDispatcher.SubmitHandler

        init(
            paneInfo: @escaping @MainActor @Sendable (PaneKey) -> PaneInfo?,
            hasCapability: @escaping @MainActor @Sendable (HostId, String) -> Bool,
            fetchAgentStreamPage: @escaping @MainActor @Sendable (PaneKey, Int) async -> AgentStreamSnapshot?,
            fetchTodo: @escaping @MainActor @Sendable (PaneKey) async -> TodoList?,
            fetchGitDiffScoped: @escaping @MainActor @Sendable (PaneKey, GitDiffScope) async -> GitDiff?,
            fetchGitDiff: @escaping @MainActor @Sendable (PaneKey) async -> GitDiff?,
            fetchGitCommits: @escaping @MainActor @Sendable (PaneKey, Int) async -> [GitCommitInfo],
            buildBundle: @escaping @MainActor @Sendable (HandoffBundleInput) async throws -> HandoffBundleOutput,
            setProjectTrusted: @escaping @MainActor @Sendable (_ path: String, _ sha256: String) async throws -> Void = { path, sha256 in
                try await TasksStore.shared.setTrusted(path: path, sha256: sha256)
            },
            prepareTask: @escaping @MainActor @Sendable (CrossAgentHandoffRequest, String) async throws -> TaskRecord,
            cleanupTask: @escaping @MainActor @Sendable (_ id: String) async -> Void = { _ in },
            setTaskPane: @escaping @MainActor @Sendable (String, UInt64?) async throws -> Void,
            openTargetPane: @escaping @MainActor @Sendable (
                _ sourcePane: PaneKey,
                _ targetPreset: String,
                _ cwd: String?,
                _ inheritCwd: Bool,
                _ splitDirection: SplitDirName?
            ) async throws -> PaneKey,
            submitPrompt: @escaping TaskPromptDispatcher.SubmitHandler
        ) {
            self.paneInfo = paneInfo
            self.hasCapability = hasCapability
            self.fetchAgentStreamPage = fetchAgentStreamPage
            self.fetchTodo = fetchTodo
            self.fetchGitDiffScoped = fetchGitDiffScoped
            self.fetchGitDiff = fetchGitDiff
            self.fetchGitCommits = fetchGitCommits
            self.buildBundle = buildBundle
            self.setProjectTrusted = setProjectTrusted
            self.prepareTask = prepareTask
            self.cleanupTask = cleanupTask
            self.setTaskPane = setTaskPane
            self.openTargetPane = openTargetPane
            self.submitPrompt = submitPrompt
        }

        static let live = Transport(
            paneInfo: { pane in
                SessionManager.shared.panes[pane]
            },
            hasCapability: { host, cap in
                Core.shared.hasCapability(host, cap)
            },
            fetchAgentStreamPage: { pane, limit in
                guard Core.shared.isConnected(pane.host) else { return nil }
                let core = Core.shared
                let epoch = core.connectionEpoch(for: pane.host)
                let versioned = core.hasCapability(pane.host, "agent-history-v1")
                return await CrossAgentHandoffCoordinator.history(pane: pane) { before, timeout in
                    guard core.connectionEpoch(for: pane.host) == epoch else { return nil }
                    var args = ["pane": pane.number, "limit": NSNumber(value: limit)]
                    if let before { args["before_seq"] = NSNumber(value: before) }
                    let name = versioned ? "AgentHistory" : "AgentStreamPage"
                    return await withCheckedContinuation { continuation in
                        core.requestAsync(object: [name: args], host: pane.host, timeout: timeout) { resp in
                            guard core.connectionEpoch(for: pane.host) == epoch else {
                                continuation.resume(returning: nil)
                                return
                            }
                            continuation.resume(returning: HistoryPage(json: resp, versioned: versioned))
                        }
                    }
                }
            },
            fetchTodo: { pane in
                guard Core.shared.isConnected(pane.host) else { return nil }
                return await withCheckedContinuation { continuation in
                    Core.shared.requestAsync(
                        object: ["TodoGet": ["list": ["pane": pane.number]]],
                        host: pane.host,
                        timeout: 10
                    ) { resp in
                        guard let v = JSON.variant(resp), v.name == "TodoList" else {
                            continuation.resume(returning: nil)
                            return
                        }
                        continuation.resume(returning: TodoList.decode(v.payload))
                    }
                }
            },
            fetchGitDiffScoped: { pane, scope in
                guard Core.shared.isConnected(pane.host) else { return nil }
                return await withCheckedContinuation { continuation in
                    Core.shared.fetchGitDiffAsync(pane, scope: scope, timeoutMs: 12_000) { result in
                        switch result {
                        case .success(let diff): continuation.resume(returning: diff)
                        case .failure: continuation.resume(returning: nil)
                        }
                    }
                }
            },
            fetchGitDiff: { pane in
                guard Core.shared.isConnected(pane.host) else { return nil }
                return await withCheckedContinuation { continuation in
                    Core.shared.requestAsync(
                        object: ["GitDiff": ["pane": pane.number]],
                        host: pane.host,
                        timeout: 12
                    ) { resp in
                        continuation.resume(returning: GitDiff(json: resp))
                    }
                }
            },
            fetchGitCommits: { pane, limit in
                guard Core.shared.isConnected(pane.host) else { return [] }
                return await withCheckedContinuation { continuation in
                    Core.shared.fetchGitCommitsAsync(pane, limit: limit, timeoutMs: 12_000) { result in
                        switch result {
                        case .success(let commits): continuation.resume(returning: commits)
                        case .failure: continuation.resume(returning: [])
                        }
                    }
                }
            },
            buildBundle: { input in
                try await TasksStore.shared.buildHandoffBundle(input)
            },
            setProjectTrusted: { path, sha256 in
                try await TasksStore.shared.setTrusted(path: path, sha256: sha256)
            },
            prepareTask: { req, repoPath in
                if req.trustProject,
                   !req.noSetup,
                   let sha = req.projectBootstrap.sha256?.trimmingCharacters(in: .whitespacesAndNewlines),
                   !sha.isEmpty {
                    try await TasksStore.shared.setTrusted(path: repoPath, sha256: sha)
                }
                return try await TasksStore.shared.prepare(
                    host: req.sourcePane.host,
                    path: repoPath,
                    branch: nil,
                    base: nil,
                    backend: req.sourcePane.isRemote ? nil : req.backend,
                    preset: req.targetPreset,
                    prompt: nil,
                    compareGroup: nil,
                    trust: false,
                    noSetup: req.noSetup
                )
            },
            cleanupTask: { id in
                _ = try? await TasksStore.shared.cleanup(
                    id: id,
                    force: false,
                    runTeardown: true,
                    deferOnOffline: false
                )
            },
            setTaskPane: { taskId, paneId in
                _ = try await TasksStore.shared.setPane(id: taskId, pane: paneId)
            },
            openTargetPane: { sourcePane, targetPreset, cwd, inheritCwd, splitDirection in
                let sm = SessionManager.shared
                let ctrl = sm.controller(for: sourcePane) ?? sm.currentRegularController ?? sm.currentController
                let size = sm.gridSize(forPoints: ctrl?.content.bounds.size ?? sm.defaultContentSize())
                let newPane = try await withCheckedThrowingContinuation { continuation in
                    sm.createPaneAsync(
                        cols: size.cols,
                        rows: size.rows,
                        inheritFrom: inheritCwd ? sourcePane : nil,
                        preset: targetPreset,
                        host: sourcePane.host,
                        cwd: cwd
                    ) { result in
                        continuation.resume(with: result)
                    }
                }
                if let splitDirection, let tab = sm.tab(for: sourcePane) {
                    tab.content.split(target: sourcePane, newPane: newPane, direction: splitDirection)
                    sm.scheduleLayoutSave()
                } else {
                    _ = sm.newTab(from: ctrl, pane: newPane, reveal: true)
                }
                return newPane
            },
            submitPrompt: { pane, prompt, timeout, done in
                Core.shared.submitAgentPromptAsync(pane, text: prompt, timeoutMs: timeout, completion: done)
            }
        )
    }

    private let transport: Transport
    private var activeSheetWindow: NSWindow?
    private weak var sheetHostWindow: NSWindow?

    private let review: @MainActor (NSWindow?, String, String) async -> Bool

    init(transport: Transport = .live,
         review: @escaping @MainActor (NSWindow?, String, String) async -> Bool = CrossAgentHandoffCoordinator.reviewPrompt) {
        self.review = review
        self.transport = transport
    }

    private static func reviewPrompt(_ origin: NSWindow?, _ preset: String, _ prompt: String) async -> Bool {
        guard let window = origin, window.isVisible, window.attachedSheet == nil else { return false }
        let alert = NSAlert()
        alert.messageText = "Send this prompt to \(preset)?"
        alert.informativeText = "Review the full handoff, including earlier conversation history."
        alert.addButton(withTitle: "Send")
        alert.addButton(withTitle: "Cancel")
        let scroll = NSTextView.scrollableTextView()
        scroll.frame = NSRect(x: 0, y: 0, width: 520, height: 320)
        guard let text = scroll.documentView as? NSTextView else { return false }
        text.isEditable = false
        text.font = .monospacedSystemFont(ofSize: 12, weight: .regular)
        text.string = prompt
        text.scrollRangeToVisible(NSRange(location: 0, length: 0))
        alert.accessoryView = scroll
        return await alert.beginSheetModal(for: window) == .alertFirstButtonReturn && window.isVisible
    }

    struct HistoryPage {
        let generation: UInt64?
        let snapshot: AgentStreamSnapshot

        init(generation: UInt64?, snapshot: AgentStreamSnapshot) {
            self.generation = generation
            self.snapshot = snapshot
        }

        init?(json: Any?, versioned: Bool) {
            if versioned {
                guard let payload = (json as? [String: Any])?["AgentHistory"] as? [String: Any],
                      let number = payload["generation"] as? NSNumber,
                      CFGetTypeID(number) != CFBooleanGetTypeID(),
                      let generation = UInt64(number.stringValue),
                      let snapshot = AgentStreamSnapshot(json: payload["snapshot"]) else { return nil }
                self.init(generation: generation, snapshot: snapshot)
            } else {
                guard let snapshot = AgentStreamSnapshot(json: json) else { return nil }
                self.init(generation: nil, snapshot: snapshot)
            }
        }
    }

    /// Only a gapless walk to sequence one in the same session verifies the original request.
    static func history(pane: PaneKey, uptime: () -> TimeInterval = { ProcessInfo.processInfo.systemUptime },
                        page: (UInt64?, TimeInterval) async -> HistoryPage?) async -> AgentStreamSnapshot? {
        let deadline = uptime() + 3
        var budget = 2 * 1024 * 1024
        var before: UInt64?
        var generation: UInt64?
        var result: AgentStreamSnapshot?
        var items: [AgentItem] = []
        pages: for _ in 0..<16 {
            let timeout = deadline - uptime()
            guard timeout >= 0.001, let response = await page(before, timeout) else { break }
            let snap = response.snapshot
            guard snap.pane == pane.id,
                  snap.supported, !snap.items.isEmpty else { break }
            if result == nil {
                generation = response.generation
                result = snap
                result?.hasMore = true
            } else if generation != response.generation || result?.sessionId != snap.sessionId
                        || result?.agentKind != snap.agentKind {
                break
            }
            var expected = before.map { $0 - 1 } ?? snap.totalItems
            for item in snap.items.reversed() {
                guard item.seq > 0, item.seq == expected, uptime() < deadline,
                      let bytes = try? JSONEncoder().encode(WireAgentItem(from: item)).count,
                      bytes <= budget else { break pages }
                budget -= bytes
                before = item.seq
                expected -= 1
                if case .thinking = item.kind { continue }
                items.append(item)
            }
            if !snap.hasMore || expected == 0 {
                result?.hasMore = snap.hasMore || expected != 0
                break
            }
            guard generation != nil, snap.sessionId?.isEmpty == false else { break }
        }
        result?.items = items.reversed()
        return result
    }

    // MARK: - Execution

    @discardableResult
    func performHandoff(_ request: CrossAgentHandoffRequest, origin: NSWindow? = nil) async throws -> CrossAgentHandoffResult {
        let targetPreset = request.targetPreset.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !targetPreset.isEmpty else {
            throw CrossAgentHandoffError.emptyTargetPreset
        }

        let pane = request.sourcePane
        let epoch = transport.epoch(pane.host)
        func checkConnection() throws {
            guard transport.epoch(pane.host) == epoch, !Task.isCancelled else { throw CancellationError() }
        }
        let info = transport.paneInfo(pane)
        var sourceAgent = info?.agent?.kind.trimmingCharacters(in: .whitespacesAndNewlines)
        if sourceAgent?.isEmpty == true {
            sourceAgent = info?.agent?.name
        }

        var transcriptItems: [WireAgentItem] = []
        let paneTitle = info?.title
        if transport.hasCapability(pane.host, "agent-history-v1") || transport.hasCapability(pane.host, "agent-stream") {
            let history = await transport.fetchAgentStreamPage(pane, 40)
            if history?.hasMore != false {
                // The formatter reserves its first user slot for the original request.
                transcriptItems.append(WireAgentItem(seq: 0, kind: .user(text: "[Original request unavailable, transcript incomplete]")))
            }
            if let snapshot = history {
                if (sourceAgent == nil || sourceAgent?.isEmpty == true), let kind = snapshot.agentKind {
                    sourceAgent = kind
                }
                transcriptItems.append(contentsOf: snapshot.items.map(WireAgentItem.init(from:)))
            }
        }

        var wireTodo: WireTodoList? = nil
        if transport.hasCapability(pane.host, "todo"),
           let todo = await transport.fetchTodo(pane),
           !todo.isEmpty {
            wireTodo = WireTodoList(from: todo)
        }

        var rawDiff: GitDiff? = nil
        if transport.hasCapability(pane.host, "git-diff-scopes") {
            rawDiff = await transport.fetchGitDiffScoped(pane, .working)
            if rawDiff == nil && transport.hasCapability(pane.host, "git-diff") {
                rawDiff = await transport.fetchGitDiff(pane)
            }
        } else if transport.hasCapability(pane.host, "git-diff") {
            rawDiff = await transport.fetchGitDiff(pane)
        }

        var rawCommits: [GitCommitInfo] = []
        if transport.hasCapability(pane.host, "git-diff-scopes") {
            rawCommits = await transport.fetchGitCommits(pane, 5)
        }

        let sourceCwd = info?.cwd ?? rawDiff?.root
        let branch = rawDiff?.branch.trimmingCharacters(in: .whitespacesAndNewlines)
        let input = HandoffBundleInput(
            mode: request.mode,
            sourceAgent: sourceAgent,
            targetAgent: targetPreset,
            paneTitle: paneTitle,
            cwd: request.createNewWorktree ? nil : sourceCwd,
            branch: !request.createNewWorktree && branch?.isEmpty == false ? branch : nil,
            instruction: request.instruction,
            transcriptItems: transcriptItems,
            todo: wireTodo,
            diff: rawDiff.map(WireGitDiff.init(from:)),
            commits: rawCommits.map(WireGitCommitInfo.init(from:))
        )

        try checkConnection()
        let bundle = try await transport.buildBundle(input)
        try checkConnection()
        guard await review(origin, targetPreset, bundle.prompt) else { throw CancellationError() }
        try checkConnection()

        var createdTask: TaskRecord? = nil
        var targetCwd = sourceCwd
        if request.createNewWorktree {
            guard let repoPath = (info?.git?.root ?? sourceCwd)?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !repoPath.isEmpty else {
                throw CrossAgentHandoffError.missingRepositoryPath
            }
            if request.trustProject,
               !request.noSetup,
               let sha = request.projectBootstrap.sha256?.trimmingCharacters(in: .whitespacesAndNewlines),
               !sha.isEmpty {
                try await transport.setProjectTrusted(repoPath, sha)
                try checkConnection()
            }
            var prepareRequest = request
            prepareRequest.trustProject = false
            let record = try await transport.prepareTask(prepareRequest, repoPath)
            createdTask = record
            targetCwd = record.worktree
        }
        let targetPane: PaneKey
        do {
            try checkConnection()
            targetPane = try await transport.openTargetPane(
                pane,
                targetPreset,
                targetCwd,
                !request.createNewWorktree,
                request.splitDirection
            )
        } catch {
            if let taskId = createdTask?.id, transport.epoch(pane.host) == epoch {
                await transport.cleanupTask(taskId)
            }
            throw error
        }

        try checkConnection()
        if let taskId = createdTask?.id {
            try? await transport.setTaskPane(taskId, targetPane.id)
            createdTask?.pane = targetPane.id
        }

        try checkConnection()
        try await TaskPromptDispatcher.sendWhenReady(pane: targetPane, text: bundle.prompt) { [transport] target, text, timeout, done in
            guard target.host == pane.host, transport.epoch(target.host) == epoch else {
                done(.failure(CancellationError()))
                return
            }
            transport.submitPrompt(target, text, timeout, done)
        }

        return CrossAgentHandoffResult(
            sourcePane: pane,
            targetPane: targetPane,
            task: createdTask,
            bundle: bundle
        )
    }

    // MARK: - Convenience Actions & UI

    static func preferredPreset(matching family: String, presets: [AgentPreset]) -> String {
        let lowerFamily = family.lowercased()
        if let exact = presets.first(where: { $0.name.lowercased() == lowerFamily }) {
            return exact.name
        }
        if let prefix = presets.first(where: { $0.name.lowercased().hasPrefix(lowerFamily) }) {
            return prefix.name
        }
        if let commandMatch = presets.first(where: {
            $0.command.first.map { ($0 as NSString).lastPathComponent.lowercased().contains(lowerFamily) } ?? false
        }) {
            return commandMatch.name
        }
        return family
    }

    func reviewWithCodex(from pane: PaneKey, splitDirection: SplitDirName? = .right) {
        let preset = Self.preferredPreset(matching: "codex", presets: SessionManager.shared.presets(for: pane.host))
        runInteractiveHandoff(
            CrossAgentHandoffRequest(
                sourcePane: pane,
                mode: .review,
                targetPreset: preset,
                splitDirection: splitDirection
            ),
            sourcePane: pane
        )
    }

    func continueInClaude(from pane: PaneKey, splitDirection: SplitDirName? = .right) {
        let preset = Self.preferredPreset(matching: "claude", presets: SessionManager.shared.presets(for: pane.host))
        runInteractiveHandoff(
            CrossAgentHandoffRequest(
                sourcePane: pane,
                mode: .continue,
                targetPreset: preset,
                splitDirection: splitDirection
            ),
            sourcePane: pane
        )
    }

    func runInteractiveHandoff(_ request: CrossAgentHandoffRequest, sourcePane: PaneKey) {
        let sm = SessionManager.shared
        let origin = sm.controller(for: sourcePane)?.window
        sm.view(for: sourcePane)?.showToast("Preparing handoff to \(request.targetPreset)…", duration: 4)
        Task { @MainActor [weak self] in
            guard let self else { return }
            do {
                let result = try await self.performHandoff(request, origin: origin)
                let omitted = result.bundle.omittedSecretFiles
                let note = omitted > 0 ? " (\(omitted) secret file(s) omitted)" : ""
                sm.view(for: result.targetPane)?.showToast("Handed off to \(request.targetPreset)\(note)", duration: 4)
            } catch is CancellationError {
                sm.view(for: sourcePane)?.showToast("Handoff cancelled")
            } catch {
                sm.view(for: sourcePane)?.showToast("Handoff failed: \(error.localizedDescription)", duration: 6)
            }
        }
    }

    func showHandOffSheet(from pane: PaneKey, over parentWindow: NSWindow? = nil) {
        showHandOffSheet(HandOffSheetModel(sourcePane: pane, mode: .continue), over: parentWindow)
    }

    func showHandOffSheet(_ model: HandOffSheetModel, over parentWindow: NSWindow? = nil) {
        dismissHandOffSheet()
        let sm = SessionManager.shared
        let window = parentWindow ?? sm.controller(for: model.sourcePane)?.window
        let theme = SettingsTheme.from(theme: sm.config.theme, displayP3: sm.config.displayP3)
        let rootView = HandOffSheetView(
            model: model,
            onCancel: { [weak self] in
                self?.dismissHandOffSheet()
            },
            onSubmit: { [weak self] request in
                guard let self else { return }
                let origin = self.activeSheetWindow
                model.isSubmitting = true
                model.errorMessage = nil
                Task { @MainActor [weak self] in
                    do {
                        let result = try await self?.performHandoff(request, origin: origin)
                        if self?.activeSheetWindow === origin { self?.dismissHandOffSheet() }
                        if let result {
                            sm.view(for: result.targetPane)?.showToast("Handed off to \(request.targetPreset)", duration: 4)
                        }
                    } catch is CancellationError {
                        model.isSubmitting = false
                    } catch {
                        model.isSubmitting = false
                        model.errorMessage = error.localizedDescription
                    }
                }
            }
        )
        .environment(\.settingsTheme, theme)
        .preferredColorScheme(theme.colorScheme)

        let hosting = NSHostingController(rootView: rootView)
        let sheetWindow = NSWindow(contentViewController: hosting)
        sheetWindow.styleMask = [.titled, .closable]
        sheetWindow.title = "Hand Off to Agent"
        sheetWindow.isReleasedWhenClosed = false
        sheetWindow.setContentSize(NSSize(width: 480, height: 470))
        theme.apply(to: sheetWindow)

        activeSheetWindow = sheetWindow
        sheetHostWindow = window

        if let window {
            window.beginSheet(sheetWindow) { [weak self] _ in
                MainActor.assumeIsolated {
                    guard self?.activeSheetWindow === sheetWindow else { return }
                    self?.activeSheetWindow = nil
                    self?.sheetHostWindow = nil
                }
            }
        } else {
            sheetWindow.center()
            sheetWindow.makeKeyAndOrderFront(nil)
            NSApp.activate()
        }
    }

    func dismissHandOffSheet() {
        guard let sheet = activeSheetWindow else { return }
        if let host = sheetHostWindow {
            host.endSheet(sheet)
        } else {
            sheet.close()
        }
        activeSheetWindow = nil
        sheetHostWindow = nil
    }
}

// MARK: - "Hand Off to Agent…" Sheet

@MainActor
@Observable
final class HandOffSheetModel {
    typealias TrustLoader = @MainActor (String) async throws -> ProjectBootstrapInfo

    enum Placement: String, CaseIterable, Identifiable {
        case splitRight = "Split Right"
        case splitDown = "Split Down"
        case newTab = "New Tab"

        var id: String { rawValue }

        var splitDirection: SplitDirName? {
            switch self {
            case .splitRight: return .right
            case .splitDown: return .down
            case .newTab: return nil
            }
        }
    }

    let sourcePane: PaneKey
    let repoPath: String
    let availablePresets: [AgentPreset]

    var targetPreset: String
    var mode: WireHandoffMode = .continue
    var placement: Placement = .splitRight
    var instruction: String = ""
    var createNewWorktree: Bool = false
    var backend: TaskBackendPreference = .auto
    var bootstrapInfo: ProjectBootstrapInfo = .empty
    var trustCommands: Bool = false {
        didSet {
            if trustCommands && skipSetup {
                skipSetup = false
            }
        }
    }
    var skipSetup: Bool = false {
        didSet {
            if skipSetup && trustCommands {
                trustCommands = false
            }
        }
    }
    private(set) var isCheckingProject: Bool = false
    private(set) var projectCheckError: String?
    var isSubmitting: Bool = false
    var errorMessage: String?

    @ObservationIgnored private let trustLoader: TrustLoader
    @ObservationIgnored private var trustCheckGeneration: UInt64 = 0
    @ObservationIgnored private var trustLoadTask: Task<Void, Never>?

    convenience init(sourcePane: PaneKey, mode: WireHandoffMode) {
        let sm = SessionManager.shared
        let info = sm.panes[sourcePane]
        self.init(
            sourcePane: sourcePane,
            repoPath: info?.git?.root ?? info?.cwd ?? "",
            availablePresets: sm.presets(for: sourcePane.host)
        )
        self.mode = mode
    }

    init(
        sourcePane: PaneKey,
        repoPath: String,
        availablePresets: [AgentPreset],
        trustLoader: @escaping TrustLoader = { try await TasksStore.shared.trustProject(path: $0) }
    ) {
        self.sourcePane = sourcePane
        self.repoPath = repoPath
        self.availablePresets = availablePresets
        self.targetPreset = availablePresets.first?.name ?? "codex"
        self.trustLoader = trustLoader
    }

    @discardableResult
    func loadProjectTrustIfNeeded() -> Task<Void, Never>? {
        trustLoadTask?.cancel()
        trustLoadTask = nil
        trustCheckGeneration &+= 1
        let gen = trustCheckGeneration

        bootstrapInfo = .empty
        trustCommands = false
        skipSetup = false
        if projectCheckError != nil {
            errorMessage = nil
        }
        projectCheckError = nil

        let trimmed = repoPath.trimmingCharacters(in: .whitespacesAndNewlines)
        guard createNewWorktree, !trimmed.isEmpty else {
            isCheckingProject = false
            return nil
        }

        isCheckingProject = true
        let loader = trustLoader
        let task = Task { @MainActor [weak self] in
            guard let self else { return }
            do {
                let info = try await loader(trimmed)
                guard !Task.isCancelled, self.trustCheckGeneration == gen else { return }
                self.bootstrapInfo = info
                self.projectCheckError = nil
                self.isCheckingProject = false
            } catch is CancellationError {
                return
            } catch {
                guard !Task.isCancelled, self.trustCheckGeneration == gen else { return }
                self.bootstrapInfo = .empty
                self.trustCommands = false
                self.skipSetup = false
                self.isCheckingProject = false
                let msg = error.localizedDescription
                self.projectCheckError = msg
                self.errorMessage = msg
            }
        }
        trustLoadTask = task
        return task
    }

    var canSubmit: Bool {
        guard !isSubmitting else { return false }
        guard !targetPreset.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return false }
        if createNewWorktree {
            if isCheckingProject { return false }
            if let projectCheckError, !projectCheckError.isEmpty { return false }
            if bootstrapInfo.requiresTrustDecision && !trustCommands && !skipSetup {
                return false
            }
        }
        return true
    }

    func buildRequest() -> CrossAgentHandoffRequest? {
        guard canSubmit else { return nil }
        let instr = DiffReviewFormatter.sanitizePromptText(instruction)
        return CrossAgentHandoffRequest(
            sourcePane: sourcePane,
            mode: mode,
            targetPreset: targetPreset.trimmingCharacters(in: .whitespacesAndNewlines),
            instruction: instr.isEmpty ? nil : instr,
            createNewWorktree: createNewWorktree,
            backend: backend,
            trustProject: trustCommands,
            noSetup: skipSetup,
            splitDirection: placement.splitDirection,
            projectBootstrap: bootstrapInfo
        )
    }
}

@MainActor
private struct HandOffSheetView: View {
    @Bindable var model: HandOffSheetModel
    let onCancel: () -> Void
    let onSubmit: (CrossAgentHandoffRequest) -> Void

    @Environment(\.settingsTheme) private var theme

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Hand Off to Agent")
                        .font(.system(size: 16, weight: .semibold))
                        .foregroundStyle(theme.primaryText)
                    Text("Packages transcript, todo checklist, scoped diff, and recent commits.")
                        .font(.system(size: 12))
                        .foregroundStyle(theme.secondaryText)
                }
                Spacer()
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 14)

            ThemedHairline()

            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    SettingsCard {
                        VStack(alignment: .leading, spacing: 10) {
                            HStack(spacing: 8) {
                                Text("Target Agent")
                                    .font(.system(size: 12.5, weight: .medium))
                                    .frame(width: 92, alignment: .leading)
                                if model.availablePresets.isEmpty {
                                    TextField("Preset name", text: $model.targetPreset)
                                        .textFieldStyle(.roundedBorder)
                                } else {
                                    ThemedPopupPicker(title: model.targetPreset) {
                                        ForEach(model.availablePresets, id: \.name) { p in
                                            Button(p.name) {
                                                model.targetPreset = p.name
                                            }
                                        }
                                    }
                                }
                                Spacer()
                            }

                            ThemedHairline()

                            HStack(spacing: 8) {
                                Text("Mode")
                                    .font(.system(size: 12.5, weight: .medium))
                                    .frame(width: 92, alignment: .leading)
                                ThemedSegmentedControl(
                                    choices: [
                                        SettingSegmentedChoice(value: "continue", label: "Continue", symbol: nil),
                                        SettingSegmentedChoice(value: "review", label: "Review", symbol: nil),
                                    ],
                                    selectedValue: model.mode.rawValue
                                ) { raw in
                                    if let m = WireHandoffMode(rawValue: raw) {
                                        model.mode = m
                                    }
                                }
                                Spacer()
                            }

                            ThemedHairline()

                            HStack(spacing: 8) {
                                Text("Placement")
                                    .font(.system(size: 12.5, weight: .medium))
                                    .frame(width: 92, alignment: .leading)
                                ThemedPopupPicker(title: model.placement.rawValue) {
                                    ForEach(HandOffSheetModel.Placement.allCases) { p in
                                        Button(p.rawValue) {
                                            model.placement = p
                                        }
                                    }
                                }
                                Spacer()
                            }
                        }
                        .padding(12)
                    }

                    SettingsCard {
                        VStack(alignment: .leading, spacing: 6) {
                            Text("Instruction (Optional)")
                                .font(.system(size: 12.5, weight: .medium))
                            TextEditor(text: $model.instruction)
                                .font(.system(size: 12.5))
                                .scrollContentBackground(.hidden)
                                .frame(minHeight: 70, maxHeight: 100)
                                .padding(6)
                                .background(
                                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                                        .fill(theme.inputBackground)
                                )
                                .overlay(
                                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                                        .strokeBorder(theme.inputBorder, lineWidth: 0.75)
                                )
                        }
                        .padding(12)
                    }

                    SettingsCard {
                        VStack(alignment: .leading, spacing: 8) {
                            Toggle("Create isolated worktree for target agent", isOn: $model.createNewWorktree)
                                .font(.system(size: 12.5))
                                .onChange(of: model.createNewWorktree) { _, _ in
                                    model.loadProjectTrustIfNeeded()
                                }
                            if model.createNewWorktree && !model.sourcePane.isRemote {
                                HStack {
                                    Text("Backend")
                                        .font(.system(size: 12))
                                        .foregroundStyle(theme.secondaryText)
                                    ThemedPopupPicker(title: model.backend.label) {
                                        ForEach(TaskBackendPreference.allCases) { b in
                                            Button(b.label) { model.backend = b }
                                        }
                                    }
                                    Spacer()
                                }
                            }
                            if model.createNewWorktree && model.isCheckingProject {
                                HStack(spacing: 6) {
                                    ProgressView()
                                        .controlSize(.small)
                                    Text("Inspecting .thurm.toml…")
                                        .font(.system(size: 11.5))
                                        .foregroundStyle(theme.secondaryText)
                                }
                            }
                            if model.createNewWorktree && model.bootstrapInfo.requiresTrustDecision {
                                Text(".thurm.toml defines untrusted setup/teardown commands.")
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(theme.warningOnSoft)
                                Toggle("Trust .thurm.toml commands", isOn: $model.trustCommands)
                                    .font(.system(size: 12))
                                    .onChange(of: model.trustCommands) { _, v in
                                        if v { model.skipSetup = false }
                                    }
                                Toggle("Skip setup", isOn: $model.skipSetup)
                                    .font(.system(size: 12))
                                    .onChange(of: model.skipSetup) { _, v in
                                        if v { model.trustCommands = false }
                                    }
                            }
                        }
                        .padding(12)
                    }

                    if let err = model.errorMessage {
                        Text(err)
                            .font(.system(size: 12))
                            .foregroundStyle(theme.danger)
                    }
                }
                .padding(18)
            }

            ThemedHairline()

            HStack {
                Spacer()
                Button("Cancel") { onCancel() }
                    .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
                    .keyboardShortcut(.cancelAction)
                Button(model.isSubmitting ? "Sending…" : "Hand Off") {
                    if let req = model.buildRequest() {
                        onSubmit(req)
                    }
                }
                .buttonStyle(ThemedPillButtonStyle(variant: .prominent))
                .disabled(!model.canSubmit)
                .keyboardShortcut(.defaultAction)
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 12)
        }
        .frame(width: 480, height: 470)
        .background(theme.windowBackground)
        .foregroundStyle(theme.primaryText)
    }
}
