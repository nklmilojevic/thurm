import AppKit
import Foundation
import Observation
import SwiftUI

/// Allowlisted server-resolved execution mode for `Request::LaunchAgentPane`.
enum AgentLaunchMode: String, CaseIterable, Codable, Equatable, Hashable, Sendable, Identifiable {
    case standard = "standard"
    case plan = "plan"
    case fullAccess = "full_access"

    var id: String { rawValue }

    var displayLabel: String {
        switch self {
        case .standard: return "Standard"
        case .plan: return "Plan"
        case .fullAccess: return "Full Access"
        }
    }

    var systemImage: String {
        switch self {
        case .standard: return "sparkles"
        case .plan: return "list.bullet.clipboard"
        case .fullAccess: return "bolt.shield"
        }
    }
}

/// Workspace target for launching an in-chat agent pane.
enum AgentLaunchWorkspaceMode: String, CaseIterable, Equatable, Hashable, Sendable, Identifiable {
    case currentDirectory
    case newWorktree

    var id: String { rawValue }

    var displayLabel: String {
        switch self {
        case .currentDirectory: return "Current directory"
        case .newWorktree: return "New git worktree"
        }
    }

    var systemImage: String {
        switch self {
        case .currentDirectory: return "folder"
        case .newWorktree: return "arrow.triangle.branch"
        }
    }
}

/// One server-resolved agent launch option returned by `ListAgentLaunchOptions`
/// (or synthesized from legacy `ListAgentPresets`).
struct AgentLaunchOption: Identifiable, Equatable, Hashable, Sendable {
    let kind: String
    let name: String
    let preset: String
    let available: Bool
    let defaultModel: String?
    let models: [String]
    let modes: [AgentLaunchMode]

    var id: String { preset }

    /// Ordered, deduplicated modes advertised by the host. Never fabricates `full_access`.
    var allowedModes: [AgentLaunchMode] {
        var seen: Set<AgentLaunchMode> = []
        var out: [AgentLaunchMode] = []
        for mode in modes where seen.insert(mode).inserted {
            out.append(mode)
        }
        return out.isEmpty ? [.standard] : out
    }

    /// Validated model list combining `defaultModel` and advertised `models` without duplicates.
    var selectableModels: [String] {
        var seen: Set<String> = []
        var out: [String] = []
        if let def = AgentLaunchRequest.validateModel(defaultModel), seen.insert(def).inserted {
            out.append(def)
        }
        for raw in models {
            if let valid = AgentLaunchRequest.validateModel(raw), seen.insert(valid).inserted {
                out.append(valid)
            }
        }
        return out
    }

    init(
        kind: String,
        name: String,
        preset: String,
        available: Bool = true,
        defaultModel: String? = nil,
        models: [String] = [],
        modes: [AgentLaunchMode] = [.standard]
    ) {
        self.kind = kind
        self.name = name
        self.preset = preset
        self.available = available
        self.defaultModel = AgentLaunchRequest.validateModel(defaultModel)
        self.models = models.compactMap { AgentLaunchRequest.validateModel($0) }
        self.modes = modes
    }

    init?(json: [String: Any]) {
        guard let rawPreset = jsonString(json["preset"]),
              !rawPreset.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return nil }
        let kind = jsonString(json["kind"])?.trimmingCharacters(in: .whitespacesAndNewlines)
        let name = jsonString(json["name"])?.trimmingCharacters(in: .whitespacesAndNewlines)
        let available = jsonBool(json["available"]) ?? true
        let defaultModel = jsonString(json["default_model"])
        let models = (json["models"] as? [Any])?.compactMap(jsonString) ?? []
        let rawModes = (json["modes"] as? [Any])?.compactMap(jsonString) ?? []
        let parsedModes = rawModes.compactMap(AgentLaunchMode.init(rawValue:))

        self.init(
            kind: (kind?.isEmpty == false ? kind! : rawPreset.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()),
            name: (name?.isEmpty == false ? name! : rawPreset.trimmingCharacters(in: .whitespacesAndNewlines)),
            preset: rawPreset,
            available: available,
            defaultModel: defaultModel,
            models: models,
            modes: parsedModes.isEmpty ? [.standard] : parsedModes
        )
    }

    static func decodeList(from response: Any?) -> [AgentLaunchOption]? {
        guard let variant = JSON.variant(response),
              variant.name == "AgentLaunchOptions",
              let list = variant.payload as? [[String: Any]] else {
            return nil
        }
        return list.compactMap(AgentLaunchOption.init(json:))
    }

    static func decodeFallbackPresets(from response: Any?) -> [AgentLaunchOption]? {
        guard let variant = JSON.variant(response),
              variant.name == "AgentPresets",
              let list = variant.payload as? [[String: Any]] else {
            return nil
        }
        return list.compactMap { dict -> AgentLaunchOption? in
            guard let rawName = jsonString(dict["name"]),
                  !rawName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return nil }
            let command = (dict["command"] as? [Any])?.compactMap(jsonString) ?? []
            return fromLegacyPreset(AgentPreset(name: rawName, command: command))
        }
    }

    static func fromLegacyPreset(_ preset: AgentPreset) -> AgentLaunchOption {
        let displayName = preset.name.trimmingCharacters(in: .whitespacesAndNewlines)
        let kind = inferKind(presetName: displayName, command: preset.command)
        return AgentLaunchOption(
            kind: kind,
            name: displayName.isEmpty ? preset.name : displayName,
            preset: preset.name,
            available: true,
            defaultModel: nil,
            models: [],
            modes: [.standard]
        )
    }

    static func inferKind(presetName: String, command: [String]) -> String {
        let candidates = [presetName.lowercased()]
            + command.prefix(2).map { ($0 as NSString).lastPathComponent.lowercased() }
        for candidate in candidates {
            if candidate.contains("claude") { return "claude" }
            if candidate.contains("codex") { return "codex" }
            if candidate.contains("opencode") { return "opencode" }
            if candidate == "agy" || candidate.contains("antigravity") { return "agy" }
            if candidate == "pi" || candidate.hasPrefix("pi-") { return "pi" }
        }
        return presetName.lowercased()
    }
}

/// Wire request builder for `LaunchAgentPane` and legacy `CreatePaneIdempotent` fallback.
struct AgentLaunchRequest: Equatable, Sendable {
    static let maxModelBytes = 128
    static let maxInitialPromptBytes = 64 * 1024

    let preset: String
    let cwd: String?
    let inheritCwdFrom: UInt64?
    let cols: Int
    let rows: Int
    let cellWidth: Int
    let cellHeight: Int
    let model: String?
    let mode: AgentLaunchMode
    let initialPrompt: String?
    let idempotencyKey: String

    /// Mirrors `thurm_proto::validate_agent_launch_model`: non-empty ASCII `1...128` bytes,
    /// characters in `[A-Za-z0-9._:/@-]`, never starting with `'-'`.
    nonisolated static func validateModel(_ raw: String?) -> String? {
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines),
              !trimmed.isEmpty,
              trimmed.utf8.count <= maxModelBytes,
              !trimmed.hasPrefix("-") else {
            return nil
        }
        for byte in trimmed.utf8 {
            let isAsciiAlphaNum = (byte >= 0x30 && byte <= 0x39)
                || (byte >= 0x41 && byte <= 0x5A)
                || (byte >= 0x61 && byte <= 0x7A)
            let isPunct = byte == 0x2E // .
                || byte == 0x5F // _
                || byte == 0x3A // :
                || byte == 0x2F // /
                || byte == 0x40 // @
                || byte == 0x2D // -
            if !isAsciiAlphaNum && !isPunct {
                return nil
            }
        }
        return trimmed
    }

    /// Validates and sanitizes an initial launch prompt, stripping only Unicode `Cc` control
    /// scalars (while preserving `\n`, `\t`, and Unicode `Cf` format scalars like ZWJ/ZWNJ).
    /// Returns `.success(nil)` for empty or stripped-empty prompts, and `.failure(.promptTooLarge)`
    /// only when the cleaned prompt exceeds `maxInitialPromptBytes`.
    nonisolated static func validateInitialPrompt(_ raw: String?) -> Result<String?, AgentLauncherError> {
        guard let raw else { return .success(nil) }
        let normalized = AgentStreamStore.normalizePromptText(raw)
        let filteredScalars = normalized.unicodeScalars.filter { scalar in
            if scalar == "\n" || scalar == "\t" { return true }
            return scalar.properties.generalCategory != .control
        }
        let cleaned = String(String.UnicodeScalarView(filteredScalars))
        guard !cleaned.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return .success(nil)
        }
        guard cleaned.utf8.count <= maxInitialPromptBytes else {
            return .failure(.promptTooLarge)
        }
        return .success(cleaned)
    }

    nonisolated static func sanitizeInitialPrompt(_ raw: String?) -> String? {
        guard case .success(let cleaned) = validateInitialPrompt(raw) else { return nil }
        return cleaned
    }

    nonisolated static func clampMode(_ requested: AgentLaunchMode, allowed: [AgentLaunchMode]) -> AgentLaunchMode {
        if allowed.contains(requested) {
            return requested
        }
        return allowed.first ?? .standard
    }

    func encodeLaunchAgentPanePayload(allowedModes: [AgentLaunchMode]) -> [String: Any] {
        let safeMode = Self.clampMode(mode, allowed: allowedModes)
        var body: [String: Any] = [
            "preset": preset,
            "size": [
                "cols": max(1, cols),
                "rows": max(1, rows),
                "cell_width": max(1, cellWidth),
                "cell_height": max(1, cellHeight),
            ],
            "mode": safeMode.rawValue,
            "idempotency_key": idempotencyKey,
        ]
        if let cwd, !cwd.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            body["cwd"] = cwd
        }
        if let inheritCwdFrom {
            body["inherit_cwd_from"] = NSNumber(value: inheritCwdFrom)
        }
        if let validModel = Self.validateModel(model) {
            body["model"] = validModel
        }
        if let prompt = Self.sanitizeInitialPrompt(initialPrompt) {
            body["initial_prompt"] = prompt
        }
        return ["LaunchAgentPane": body]
    }

    func encodeLegacyCreatePanePayload() -> [String: Any] {
        var req: [String: Any] = [
            "size": [
                "cols": max(1, cols),
                "rows": max(1, rows),
                "cell_width": max(1, cellWidth),
                "cell_height": max(1, cellHeight),
            ],
            "agent_preset": preset,
            "env": [Any](),
            "hold": false,
        ]
        if let cwd, !cwd.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            req["cwd"] = cwd
        }
        if let inheritCwdFrom {
            req["inherit_cwd_from"] = NSNumber(value: inheritCwdFrom)
        }
        return [
            "CreatePaneIdempotent": [
                "idempotency_key": idempotencyKey,
                "pane": req,
            ],
        ]
    }
}

/// Persists the last selected agent preset per host in `UserDefaults`.
final class AgentLauncherPreferences: @unchecked Sendable {
    static let shared = AgentLauncherPreferences()
    private static let keyPrefix = "thurm.agentLauncher.lastPreset."

    private let defaults: UserDefaults

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
    }

    private static func storageKey(for host: HostId) -> String {
        keyPrefix + host
    }

    func lastPreset(for host: HostId) -> String? {
        guard let raw = defaults.string(forKey: Self.storageKey(for: host)),
              !raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        return raw
    }

    func setLastPreset(_ preset: String, for host: HostId) {
        guard !preset.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        defaults.set(preset, forKey: Self.storageKey(for: host))
    }

    func clearLastPreset(for host: HostId) {
        defaults.removeObject(forKey: Self.storageKey(for: host))
    }
}

/// Typed initial-prompt delivery outcome, separating definite pre-submit rejections from
/// ambiguous transport failures where the daemon may already have written the prompt.
enum AgentInitialPromptOutcome: Equatable, Sendable {
    case notRequested
    case delivered
    case definiteRejection(String)
    case unconfirmedDelivery(String)
    case connectionSuperseded(String)
}

/// Outcome of an in-chat agent launch, separating pane creation from initial-prompt delivery.
struct AgentLaunchOutcome: Equatable, Sendable {
    let pane: PaneKey
    let initialPrompt: String?
    let initialPromptOutcome: AgentInitialPromptOutcome
    let preservedInDestination: Bool

    var initialPromptError: String? {
        switch initialPromptOutcome {
        case .notRequested, .delivered:
            return nil
        case .definiteRejection(let msg),
             .unconfirmedDelivery(let msg),
             .connectionSuperseded(let msg):
            return msg
        }
    }

    var promptDelivered: Bool {
        switch initialPromptOutcome {
        case .notRequested, .delivered:
            return true
        case .definiteRejection, .unconfirmedDelivery, .connectionSuperseded:
            return false
        }
    }
}

enum AgentLauncherError: LocalizedError, Equatable, Sendable {
    case notConnected(HostId)
    case connectionSuperseded(HostId, rollbackError: String? = nil)
    case noOptionSelected
    case unavailablePreset(String)
    case unsupportedMode(AgentLaunchMode, String)
    case missingRepositoryPath
    case unverifiedRemoteRepositoryRoot
    case promptTooLarge
    case daemon(String)
    case ambiguousCreateOutcome(String)
    case invalidResponse

    var errorDescription: String? {
        switch self {
        case .notConnected(let host):
            return "\(host) is not connected."
        case .connectionSuperseded(let host, let rollbackError):
            if let rollbackError, !rollbackError.isEmpty {
                return "Connection to \(host) changed while launching the agent (worktree rollback cleanup failed: \(rollbackError))."
            }
            return "Connection to \(host) changed while launching the agent."
        case .noOptionSelected:
            return "Select an agent to start."
        case .unavailablePreset(let name):
            return "\(name) is not installed on this host."
        case .unsupportedMode(let mode, let name):
            return "\(name) does not support \(mode.displayLabel) mode on this host."
        case .missingRepositoryPath:
            return "New git worktree requires a Git repository."
        case .unverifiedRemoteRepositoryRoot:
            return "Choose a local Git checkout before launching a remote worktree so uncommitted local changes are only snapshotted from the repository you intend."
        case .promptTooLarge:
            return "Initial prompt exceeds the 64 KiB launch limit."
        case .daemon(let message):
            return message
        case .ambiguousCreateOutcome(let detail):
            return detail
        case .invalidResponse:
            return "Daemon returned an unexpected response while launching the agent."
        }
    }
}

/// Coordinates safe server-resolved agent discovery and launching with automatic fallback
/// to `ListAgentPresets` + `CreatePaneIdempotent` + `AgentPrompt` on older daemons.
@MainActor
final class AgentLauncherService {
    static let shared = AgentLauncherService()

    struct Transport: Sendable {
        var hasCapability: @MainActor @Sendable (HostId, String) -> Bool
        var isConnected: @MainActor @Sendable (HostId) -> Bool
        var connectionEpoch: @MainActor @Sendable (HostId) -> Int
        var requestAsync: @MainActor @Sendable (
            _ object: Any,
            _ host: HostId,
            _ timeout: TimeInterval,
            _ completion: @escaping @MainActor @Sendable (Any?) -> Void
        ) -> Void
        var cachedPresets: @MainActor @Sendable (HostId) -> [AgentPreset]
        var paneInfo: @MainActor @Sendable (PaneKey) -> PaneInfo?
        var gridMetrics: @MainActor @Sendable (PaneKey) -> (cols: Int, rows: Int, cellWidth: Int, cellHeight: Int)
        var prepareWorktree: @MainActor @Sendable (
            _ host: HostId,
            _ repoPath: String,
            _ preset: String,
            _ noSetup: Bool
        ) async throws -> TaskRecord
        var cleanupWorktreeTask: @MainActor @Sendable (_ taskId: String, _ runTeardown: Bool) async -> String?
        var setTaskPane: @MainActor @Sendable (_ taskId: String, _ paneId: UInt64?) async throws -> Void
        var openLaunchedPaneInChat: @MainActor @Sendable (_ sourcePane: PaneKey, _ newPane: PaneKey) -> Void
        /// Surfaces an undelivered/unconfirmed initial prompt into the destination tab (live or parked).
        /// Returns `true` when the destination controller preserved the prompt/notice, or `false`
        /// so the source view model can preserve it without launching a second pane.
        var surfacePromptOutcomeInDestination: @MainActor @Sendable (
            _ pane: PaneKey,
            _ prompt: String,
            _ outcome: AgentInitialPromptOutcome
        ) -> Bool
        var dispatchInitialPrompt: @MainActor @Sendable (
            _ pane: PaneKey,
            _ prompt: String,
            _ launchEpoch: Int
        ) async -> AgentInitialPromptOutcome

        static let live = Transport(
            hasCapability: { host, cap in
                Core.shared.hasCapability(host, cap)
            },
            isConnected: { host in
                Core.shared.isConnected(host)
            },
            connectionEpoch: { host in
                Core.shared.connectionEpoch(for: host)
            },
            requestAsync: { object, host, timeout, completion in
                Core.shared.requestAsync(object: object, host: host, timeout: timeout, completion: completion)
            },
            cachedPresets: { host in
                SessionManager.shared.presets(for: host)
            },
            paneInfo: { pane in
                SessionManager.shared.panes[pane]
            },
            gridMetrics: { pane in
                let sm = SessionManager.shared
                let ctrl = sm.controller(for: pane) ?? sm.currentRegularController ?? sm.currentController
                let size = sm.gridSize(forPoints: ctrl?.content.bounds.size ?? sm.defaultContentSize())
                let scale = ctrl?.window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2
                let shaper = FontShaper.shared(scale: scale)
                return (size.cols, size.rows, shaper?.cellWidth ?? 8, shaper?.cellHeight ?? 16)
            },
            prepareWorktree: { host, repoPath, preset, noSetup in
                try await TasksStore.shared.prepare(
                    host: host,
                    path: repoPath,
                    branch: nil,
                    base: nil,
                    backend: host == localHost ? .auto : nil,
                    preset: preset,
                    prompt: nil,
                    compareGroup: nil,
                    trust: false,
                    noSetup: noSetup
                )
            },
            cleanupWorktreeTask: { id, runTeardown in
                do {
                    _ = try await TasksStore.shared.cleanup(
                        id: id,
                        force: false,
                        runTeardown: runTeardown,
                        deferOnOffline: true
                    )
                    return nil
                } catch {
                    return error.localizedDescription
                }
            },
            setTaskPane: { taskId, paneId in
                _ = try await TasksStore.shared.setPane(id: taskId, pane: paneId)
            },
            openLaunchedPaneInChat: { sourcePane, newPane in
                let sm = SessionManager.shared
                let ctrl = sm.controller(for: sourcePane) ?? sm.currentRegularController ?? sm.currentController
                if let sourceTab = sm.tab(for: sourcePane) {
                    sourceTab.content.setChatActive(false, for: sourcePane, userInitiated: false)
                }
                if newPane.isRemote {
                    sm.pendingCreatedRemotePanes[newPane.host, default: []].insert(newPane)
                }
                _ = sm.newTab(from: ctrl, pane: newPane, reveal: true)
                if let newTab = sm.tab(for: newPane) {
                    newTab.content.setChatActive(true, for: newPane, userInitiated: true)
                }
            },
            surfacePromptOutcomeInDestination: { pane, prompt, outcome in
                let sm = SessionManager.shared
                let liveTab = sm.tab(for: pane)
                var targetController = liveTab?.content.chatController(for: pane)
                if targetController == nil,
                   let (ws, idx) = sm.hiddenTabLocation(for: pane),
                   let cached = ws.cachedTabs,
                   cached.indices.contains(idx) {
                    targetController = cached[idx].content.chatController(for: pane)
                }
                guard let chatCtrl = targetController else { return false }
                let draft = chatCtrl.viewModel.composerDraft
                switch outcome {
                case .notRequested, .delivered:
                    return true
                case .definiteRejection(let errorMessage):
                    AgentChatDraftRestorePolicy.restore(
                        failedText: prompt,
                        failedAttachments: [],
                        intoDraft: &draft.draftText,
                        attachments: &draft.attachments
                    )
                    draft.composerBannerError = "Agent started, but initial prompt was not delivered: \(errorMessage)"
                case .unconfirmedDelivery(let errorMessage):
                    draft.appendUnconfirmedPromptRecovery(
                        prompt: prompt,
                        reason: errorMessage
                    )
                case .connectionSuperseded:
                    return false
                }
                if let liveTab,
                   liveTab.isSelected,
                   liveTab.content.isChatActive(pane),
                   liveTab.content.focusedSurface == .pane(pane),
                   !liveTab.content.isChatDrawerOpen(pane),
                   !chatCtrl.viewModel.isFindVisible,
                   !chatCtrl.view.isHiddenOrHasHiddenAncestor,
                   let window = chatCtrl.view.window,
                   window.isKeyWindow {
                    let responderOutsideChat: Bool = {
                        guard let responderView = window.firstResponder as? NSView else { return false }
                        return !responderView.isDescendant(of: chatCtrl.view)
                    }()
                    if !responderOutsideChat {
                        chatCtrl.focusComposer()
                    }
                }
                return true
            },
            dispatchInitialPrompt: { pane, prompt, launchEpoch in
                await AgentLauncherService.dispatchInitialPromptBoundToEpoch(
                    pane: pane,
                    prompt: prompt,
                    launchEpoch: launchEpoch,
                    isConnected: { Core.shared.isConnected($0) },
                    connectionEpoch: { Core.shared.connectionEpoch(for: $0) },
                    requestAsync: { object, host, timeout, completion in
                        Core.shared.requestAsync(object: object, host: host, timeout: timeout, completion: completion)
                    }
                )
            }
        )
    }

    let transport: Transport
    let preferences: AgentLauncherPreferences

    init(transport: Transport = .live, preferences: AgentLauncherPreferences = .shared) {
        self.transport = transport
        self.preferences = preferences
    }

    func fetchOptions(for host: HostId) async -> [AgentLaunchOption] {
        guard transport.isConnected(host) else {
            return transport.cachedPresets(host).map(AgentLaunchOption.fromLegacyPreset)
        }
        let startEpoch = transport.connectionEpoch(host)
        if transport.hasCapability(host, "agent-launcher") {
            let decoded: [AgentLaunchOption]? = await withCheckedContinuation { cont in
                transport.requestAsync("ListAgentLaunchOptions", host, Core.mainThreadTimeout) { resp in
                    cont.resume(returning: AgentLaunchOption.decodeList(from: resp))
                }
            }
            if let decoded {
                return decoded
            }
            guard transport.isConnected(host), transport.connectionEpoch(host) == startEpoch else {
                return transport.cachedPresets(host).map(AgentLaunchOption.fromLegacyPreset)
            }
        }
        let fallback: [AgentLaunchOption]? = await withCheckedContinuation { cont in
            transport.requestAsync("ListAgentPresets", host, Core.mainThreadTimeout) { resp in
                cont.resume(returning: AgentLaunchOption.decodeFallbackPresets(from: resp))
            }
        }
        if let fallback {
            return fallback
        }
        return transport.cachedPresets(host).map(AgentLaunchOption.fromLegacyPreset)
    }

    func preferredPreset(for host: HostId, in options: [AgentLaunchOption]) -> String? {
        if let remembered = preferences.lastPreset(for: host),
           let match = options.first(where: { $0.preset == remembered && $0.available }) {
            return match.preset
        }
        if let firstAvailable = options.first(where: { $0.available }) {
            return firstAvailable.preset
        }
        return options.first?.preset
    }

    static func dispatchInitialPromptBoundToEpoch(
        pane: PaneKey,
        prompt: String,
        launchEpoch: Int,
        timeout: TimeInterval = 30,
        pollInterval: TimeInterval = 0.2,
        isConnected: @escaping @MainActor @Sendable (HostId) -> Bool,
        connectionEpoch: @escaping @MainActor @Sendable (HostId) -> Int,
        requestAsync: @escaping @MainActor @Sendable (
            _ object: Any,
            _ host: HostId,
            _ timeout: TimeInterval,
            _ completion: @escaping @MainActor @Sendable (Any?) -> Void
        ) -> Void
    ) async -> AgentInitialPromptOutcome {
        @MainActor final class AttemptOutcomeBox {
            var terminalFailure: AgentInitialPromptOutcome?
        }
        let box = AttemptOutcomeBox()
        let host = pane.host

        do {
            try await TaskPromptDispatcher.sendWhenReady(
                pane: pane,
                text: prompt,
                timeout: timeout,
                pollInterval: pollInterval,
                submit: { p, text, timeoutMs, completion in
                    guard isConnected(host), connectionEpoch(host) == launchEpoch else {
                        let msg = AgentLauncherError.connectionSuperseded(host).localizedDescription
                        box.terminalFailure = .connectionSuperseded(msg)
                        completion(.failure(AgentLauncherError.connectionSuperseded(host)))
                        return
                    }
                    let effectiveTimeoutMs = max(1, timeoutMs)
                    let payload = AgentStreamStore.makeAgentPromptPayload(
                        pane: p.id,
                        text: text,
                        timeoutMs: effectiveTimeoutMs
                    )
                    let rpcTimeout = max(15.0, TimeInterval(effectiveTimeoutMs) / 1000.0 + 5.0)
                    requestAsync(payload, host, rpcTimeout) { resp in
                        guard let resp else {
                            let msg = "No reply received from \(host) before the request deadline."
                            box.terminalFailure = .unconfirmedDelivery(msg)
                            completion(.failure(AgentStoreError(message: msg, disposition: .uncertainDelivery)))
                            return
                        }
                        if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
                            if AgentStreamStore.isAmbiguousTransportErrorMessage(err) {
                                box.terminalFailure = .unconfirmedDelivery(err)
                                completion(.failure(AgentStoreError(message: err, disposition: .uncertainDelivery)))
                            } else if TaskPromptDispatcher.isTransientStartupError(err) {
                                completion(.failure(AgentStoreError(message: err, disposition: .definiteRejection)))
                            } else {
                                box.terminalFailure = .definiteRejection(err)
                                completion(.failure(AgentStoreError(message: err, disposition: .definiteRejection)))
                            }
                            return
                        }
                        if JSON.variant(resp)?.name == "AgentPrompt" {
                            completion(.success(()))
                        } else {
                            let msg = "Received an unexpected reply from \(host) after sending the initial prompt."
                            box.terminalFailure = .unconfirmedDelivery(msg)
                            completion(.failure(AgentStoreError(message: msg, disposition: .uncertainDelivery)))
                        }
                    }
                }
            )
            return .delivered
        } catch {
            if let terminal = box.terminalFailure {
                return terminal
            }
            return .definiteRejection(error.localizedDescription)
        }
    }

    private enum CreateReplyOutcome: Sendable {
        case created(UInt64)
        case definiteRejection(String)
        case ambiguous(String)
    }

    /// Resolves the local Mac directory passed to `TasksStore.prepare` for `.newWorktree` launches:
    /// - On the local host, passes the exact unmodified `PaneInfo.cwd` (falling back to `git.root`
    ///   when `cwd` is absent) so `thurm-remote` resolves the repo root directly without losing
    ///   trailing whitespace.
    /// - On remote SSH hosts, `TasksStore.prepare` snapshots and pushes a **local Mac** checkout
    ///   (including uncommitted tracked changes) to the remote host. A remote daemon's `git.root`
    ///   string only proves the remote path text — never that an unrelated Mac checkout at the same
    ///   absolute path is the same repository — so remote `.newWorktree` fails closed unless the
    ///   user explicitly chose `explicitLocalRepoPath`.
    nonisolated static func resolveWorktreeSourceDirectory(
        host: HostId,
        info: PaneInfo?,
        explicitLocalRepoPath: String? = nil
    ) throws -> String {
        if host == localHost {
            guard let rawGitRoot = info?.git?.root,
                  !rawGitRoot.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                throw AgentLauncherError.missingRepositoryPath
            }
            if let rawCwd = info?.cwd,
               !rawCwd.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                return rawCwd
            }
            return rawGitRoot
        }
        guard let explicit = explicitLocalRepoPath,
              !explicit.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw AgentLauncherError.unverifiedRemoteRepositoryRoot
        }
        return explicit
    }

    @discardableResult
    func launch(
        sourcePane: PaneKey,
        option: AgentLaunchOption,
        model: String?,
        mode: AgentLaunchMode,
        workspace: AgentLaunchWorkspaceMode,
        initialPrompt: String?,
        skipProjectHooks: Bool = false,
        explicitLocalRepoPath: String? = nil,
        idempotencyKey: String = UUID().uuidString
    ) async throws -> AgentLaunchOutcome {
        let host = sourcePane.host
        guard transport.isConnected(host) else {
            throw AgentLauncherError.notConnected(host)
        }
        guard option.available else {
            throw AgentLauncherError.unavailablePreset(option.name)
        }
        if mode == .plan && !option.allowedModes.contains(.plan) {
            throw AgentLauncherError.unsupportedMode(mode, option.name)
        }
        let sanitizedPrompt = try AgentLaunchRequest.validateInitialPrompt(initialPrompt).get()

        let launchEpoch = transport.connectionEpoch(host)
        preferences.setLastPreset(option.preset, for: host)

        let info = transport.paneInfo(sourcePane)
        var createdTask: TaskRecord? = nil
        let explicitCwd: String?
        let inheritCwdFrom: UInt64?

        switch workspace {
        case .currentDirectory:
            explicitCwd = nil
            inheritCwdFrom = sourcePane.id
        case .newWorktree:
            let sourceDirectory = try Self.resolveWorktreeSourceDirectory(
                host: host,
                info: info,
                explicitLocalRepoPath: explicitLocalRepoPath
            )
            let record = try await transport.prepareWorktree(host, sourceDirectory, option.preset, skipProjectHooks)
            guard transport.isConnected(host), transport.connectionEpoch(host) == launchEpoch else {
                let rollbackError = await transport.cleanupWorktreeTask(record.id, !skipProjectHooks)
                throw AgentLauncherError.connectionSuperseded(host, rollbackError: rollbackError)
            }
            createdTask = record
            explicitCwd = record.worktree
            inheritCwdFrom = nil
        }

        let metrics = transport.gridMetrics(sourcePane)
        let safeMode = AgentLaunchRequest.clampMode(mode, allowed: option.allowedModes)
        // Omit `initial_prompt` from `LaunchAgentPane` and dispatch through the observable client
        // readiness path below so a startup timeout never silently drops the user's first prompt.
        let req = AgentLaunchRequest(
            preset: option.preset,
            cwd: explicitCwd,
            inheritCwdFrom: inheritCwdFrom,
            cols: metrics.cols,
            rows: metrics.rows,
            cellWidth: metrics.cellWidth,
            cellHeight: metrics.cellHeight,
            model: model,
            mode: safeMode,
            initialPrompt: nil,
            idempotencyKey: idempotencyKey
        )

        let usesModernLauncher = transport.hasCapability(host, "agent-launcher")
        let wirePayload = usesModernLauncher
            ? req.encodeLaunchAgentPanePayload(allowedModes: option.allowedModes)
            : req.encodeLegacyCreatePanePayload()

        let createResult: CreateReplyOutcome = await withCheckedContinuation { cont in
            transport.requestAsync(wirePayload, host, SessionManager.directCreatePaneTimeout) { resp in
                if let v = JSON.variant(resp),
                   v.name == "PaneCreated",
                   let payload = v.payload as? [String: Any],
                   let paneId = jsonUInt64(payload["pane"]) {
                    cont.resume(returning: .created(paneId))
                } else if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
                    if AgentStreamStore.isAmbiguousTransportErrorMessage(err) {
                        cont.resume(returning: .ambiguous("Unconfirmed launch reply from \(host) (\(err)); worktree preserved if created."))
                    } else {
                        cont.resume(returning: .definiteRejection(err))
                    }
                } else if resp == nil {
                    cont.resume(returning: .ambiguous("Timed out waiting for \(host) to confirm agent launch; worktree preserved if created."))
                } else {
                    cont.resume(returning: .ambiguous("Received an unconfirmed launch reply from \(host); worktree preserved if created."))
                }
            }
        }

        var rollbackError: String? = nil
        if case .definiteRejection = createResult, let taskId = createdTask?.id {
            rollbackError = await transport.cleanupWorktreeTask(taskId, !skipProjectHooks)
        }

        guard transport.isConnected(host), transport.connectionEpoch(host) == launchEpoch else {
            throw AgentLauncherError.connectionSuperseded(host, rollbackError: rollbackError)
        }

        let paneId: UInt64
        switch createResult {
        case .created(let id):
            paneId = id
        case .definiteRejection(let message):
            if let rollbackError, !rollbackError.isEmpty {
                throw AgentLauncherError.daemon("\(message) (worktree rollback cleanup failed: \(rollbackError))")
            }
            throw AgentLauncherError.daemon(message)
        case .ambiguous(let detail):
            // Never delete a prepared worktree on an ambiguous RPC outcome: the daemon may have
            // created a live pane inside that workspace before the reply dropped.
            throw AgentLauncherError.ambiguousCreateOutcome(detail)
        }

        let newPane = PaneKey(host, paneId)
        if let taskId = createdTask?.id {
            try? await transport.setTaskPane(taskId, newPane.id)
            guard transport.isConnected(host), transport.connectionEpoch(host) == launchEpoch else {
                throw AgentLauncherError.connectionSuperseded(host)
            }
        }

        transport.openLaunchedPaneInChat(sourcePane, newPane)

        if let prompt = sanitizedPrompt {
            let promptOutcome: AgentInitialPromptOutcome
            if !transport.isConnected(host) || transport.connectionEpoch(host) != launchEpoch {
                promptOutcome = .connectionSuperseded(AgentLauncherError.connectionSuperseded(host).localizedDescription)
            } else {
                promptOutcome = await transport.dispatchInitialPrompt(newPane, prompt, launchEpoch)
            }
            switch promptOutcome {
            case .notRequested, .delivered:
                return AgentLaunchOutcome(
                    pane: newPane,
                    initialPrompt: prompt,
                    initialPromptOutcome: .delivered,
                    preservedInDestination: true
                )
            case .connectionSuperseded:
                return AgentLaunchOutcome(
                    pane: newPane,
                    initialPrompt: prompt,
                    initialPromptOutcome: promptOutcome,
                    preservedInDestination: false
                )
            case .definiteRejection, .unconfirmedDelivery:
                let preserved = transport.surfacePromptOutcomeInDestination(newPane, prompt, promptOutcome)
                return AgentLaunchOutcome(
                    pane: newPane,
                    initialPrompt: prompt,
                    initialPromptOutcome: promptOutcome,
                    preservedInDestination: preserved
                )
            }
        }

        return AgentLaunchOutcome(
            pane: newPane,
            initialPrompt: nil,
            initialPromptOutcome: .notRequested,
            preservedInDestination: true
        )
    }
}

/// Scoped per-pane observable state for the inline New Chat launcher.
@MainActor
@Observable
final class AgentLauncherState {
    private(set) var options: [AgentLaunchOption] = []
    private(set) var isLoadingOptions = false
    private(set) var hasLoadedOnce = false
    private(set) var loadedConnectionEpoch: Int? = nil
    private(set) var loadedViaOfflineFallback = false
    private(set) var loadedHost: HostId? = nil
    private var optionsLoadToken: UInt64 = 0
    var selectedPreset: String? = nil
    var selectedModel: String? = nil
    var selectedMode: AgentLaunchMode = .standard
    var workspaceMode: AgentLaunchWorkspaceMode = .currentDirectory
    var explicitLocalRepositoryPath: String? = nil
    var skipProjectHooks: Bool = false
    var isLaunching = false
    var errorMessage: String? = nil

    func hasOptionsForCurrentEpoch(_ currentEpoch: Int?) -> Bool {
        guard let currentEpoch else { return false }
        return hasLoadedOnce && loadedConnectionEpoch == currentEpoch && !isLoadingOptions
    }

    var isSelectedModeSupported: Bool {
        guard let opt = selectedOption else { return false }
        if selectedMode == .plan && !opt.allowedModes.contains(.plan) {
            return false
        }
        return true
    }

    func canUseWorktree(for pane: PaneKey, gitRoot: String?) -> Bool {
        if pane.isRemote {
            guard let explicit = explicitLocalRepositoryPath else { return false }
            return !explicit.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        }
        guard let root = gitRoot?.trimmingCharacters(in: .whitespacesAndNewlines) else { return false }
        return !root.isEmpty
    }

    var selectedOption: AgentLaunchOption? {
        if let preset = selectedPreset, let found = options.first(where: { $0.preset == preset }) {
            return found
        }
        return options.first(where: { $0.available }) ?? options.first
    }

    var availableModes: [AgentLaunchMode] {
        selectedOption?.allowedModes ?? [.standard]
    }

    var availableModels: [String] {
        selectedOption?.selectableModels ?? []
    }

    var showsUntrustedHooksHint: Bool {
        guard workspaceMode == .newWorktree, let err = errorMessage?.lowercased() else { return false }
        return err.contains("trust") || err.contains("hook") || err.contains("setup")
    }

    func applyOptions(_ loaded: [AgentLaunchOption], host: HostId, preferences: AgentLauncherPreferences = .shared) {
        let wasLoaded = hasLoadedOnce
        let previousPreset = selectedPreset
        if let prevHost = loadedHost, prevHost != host {
            explicitLocalRepositoryPath = nil
        }
        loadedHost = host
        options = loaded
        hasLoadedOnce = true
        isLoadingOptions = false
        loadedViaOfflineFallback = false

        let desiredPreset: String?
        if let current = selectedPreset, loaded.contains(where: { $0.preset == current && $0.available }) {
            desiredPreset = current
        } else if let remembered = preferences.lastPreset(for: host),
                  loaded.contains(where: { $0.preset == remembered && $0.available }) {
            desiredPreset = remembered
        } else {
            desiredPreset = loaded.first(where: { $0.available })?.preset ?? loaded.first?.preset
        }
        selectedPreset = desiredPreset

        if let opt = selectedOption {
            let presetChanged = desiredPreset != previousPreset
            if selectedMode == .plan {
                // Never silently escalate read-only Plan mode to Standard on empty reloads,
                // automatic preset fallback, or refreshed option lists that omit Plan.
                selectedMode = .plan
            } else if presetChanged {
                selectedMode = AgentLaunchRequest.clampMode(.standard, allowed: opt.allowedModes)
            } else {
                selectedMode = AgentLaunchRequest.clampMode(selectedMode, allowed: opt.allowedModes)
            }
            let models = opt.selectableModels
            if !wasLoaded || presetChanged {
                selectedModel = opt.defaultModel
            } else if let cur = selectedModel, !models.contains(cur) {
                selectedModel = opt.defaultModel
            }
        } else {
            if selectedMode != .plan {
                selectedMode = .standard
            }
            selectedModel = nil
        }
    }

    func selectPreset(_ preset: String, host: HostId, preferences: AgentLauncherPreferences = .shared) {
        guard let opt = options.first(where: { $0.preset == preset }) else { return }
        let changed = selectedPreset != opt.preset
        selectedPreset = opt.preset
        preferences.setLastPreset(opt.preset, for: host)
        if changed {
            selectedModel = opt.defaultModel
            selectedMode = AgentLaunchRequest.clampMode(.standard, allowed: opt.allowedModes)
        } else {
            selectedMode = AgentLaunchRequest.clampMode(selectedMode, allowed: opt.allowedModes)
        }
        errorMessage = nil
    }

    func selectMode(_ mode: AgentLaunchMode) {
        selectedMode = AgentLaunchRequest.clampMode(mode, allowed: availableModes)
        if isSelectedModeSupported {
            errorMessage = nil
        }
    }

    func selectModel(_ model: String?) {
        if let valid = AgentLaunchRequest.validateModel(model) {
            selectedModel = valid
        } else {
            selectedModel = nil
        }
    }

    func loadOptions(for host: HostId, service: AgentLauncherService = .shared) async {
        let targetEpoch: Int? = service.transport.isConnected(host)
            ? service.transport.connectionEpoch(host)
            : nil
        if targetEpoch == nil, hasLoadedOnce {
            // Preserve the last connected options, preset, model, and read-only mode across disconnect.
            return
        }
        optionsLoadToken &+= 1
        let token = optionsLoadToken
        isLoadingOptions = true
        let loaded = await service.fetchOptions(for: host)
        guard optionsLoadToken == token else { return }
        let currentEpoch: Int? = service.transport.isConnected(host)
            ? service.transport.connectionEpoch(host)
            : nil
        guard currentEpoch == targetEpoch else {
            isLoadingOptions = false
            return
        }
        loadedConnectionEpoch = targetEpoch
        applyOptions(loaded, host: host, preferences: service.preferences)
        loadedViaOfflineFallback = (targetEpoch == nil)
    }
}

/// T3-style inline New Chat launcher displayed when Chat is active on a plain shell pane.
struct AgentMacNewChatLauncherView: View {
    let pane: PaneKey
    let cwd: String?
    let gitRoot: String?
    @Bindable var launcherState: AgentLauncherState
    let chrome: ChromePalette
    let typography: AgentChatTypography
    let onRefreshOptions: () -> Void

    private var displayPath: String? {
        guard let cwd, !cwd.isEmpty else { return nil }
        return pane.isRemote ? cwd : abbreviatePath(cwd)
    }

    private var canUseLocalWorktree: Bool {
        guard let root = gitRoot?.trimmingCharacters(in: .whitespacesAndNewlines) else { return false }
        return !root.isEmpty
    }

    static func explicitLocalRepositoryOpenOptions(currentPath: String?) -> FilePanelService.OpenOptions {
        let existing = currentPath ?? ""
        return FilePanelService.OpenOptions(
            message: "Choose the local Mac Git repository checkout to snapshot for the remote worktree.",
            prompt: "Choose Checkout",
            directoryURL: existing.isEmpty ? nil : URL(fileURLWithPath: existing),
            allowsMultipleSelection: false,
            canChooseFiles: false,
            canChooseDirectories: true
        )
    }

    func chooseExplicitLocalRepository(using filePanelService: FilePanelService = .shared) {
        let state = launcherState
        let targetHost = pane.host
        let options = Self.explicitLocalRepositoryOpenOptions(currentPath: state.explicitLocalRepositoryPath)
        filePanelService.open(options: options) { [weak state] urls in
            guard let state,
                  !state.isLaunching,
                  state.loadedHost == nil || state.loadedHost == targetHost,
                  let url = urls?.first else {
                return
            }
            state.explicitLocalRepositoryPath = url.path
            state.errorMessage = nil
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(alignment: .center, spacing: 10) {
                Image(systemName: "sparkles.rectangle.stack")
                    .font(.system(size: typography.heading2, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.accent))
                VStack(alignment: .leading, spacing: 2) {
                    Text("New Chat")
                        .font(.system(size: typography.emptyTitle, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                    if let displayPath {
                        HStack(spacing: 4) {
                            Image(systemName: "folder")
                                .font(.system(size: typography.metadata))
                            Text(displayPath)
                                .font(.system(size: typography.caption, design: .monospaced))
                                .lineLimit(1)
                                .truncationMode(.middle)
                        }
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    }
                }
                Spacer()
                if launcherState.isLoadingOptions {
                    ProgressView().controlSize(.small)
                } else {
                    Button(action: onRefreshOptions) {
                        Image(systemName: "arrow.clockwise")
                            .font(.system(size: typography.metadata, weight: .medium))
                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help("Refresh available agents")
                }
            }

            if launcherState.options.isEmpty && !launcherState.isLoadingOptions {
                Text("No coding agents detected on this host. Configure presets in Settings or press ⇧⌘M to return to Terminal.")
                    .font(.system(size: typography.emptySubtitle))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
            } else {
                VStack(alignment: .leading, spacing: 10) {
                    Text("Agent")
                        .font(.system(size: typography.metadata, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))

                    FlowChipWrap(spacing: 6) {
                        ForEach(launcherState.options) { option in
                            let isSelected = launcherState.selectedOption?.preset == option.preset
                            Button {
                                launcherState.selectPreset(option.preset, host: pane.host)
                            } label: {
                                HStack(spacing: 6) {
                                    Circle()
                                        .fill(Color(nsColor: option.available
                                            ? (isSelected ? chrome.accent : chrome.success)
                                            : chrome.contentDisabled))
                                        .frame(width: 6, height: 6)
                                    Text(option.name)
                                        .font(.system(size: typography.activity, weight: isSelected ? .semibold : .medium))
                                        .foregroundStyle(Color(nsColor: option.available
                                            ? chrome.contentPrimary
                                            : chrome.contentTertiary))
                                    if !option.available {
                                        Text("Unavailable")
                                            .font(.system(size: typography.scaled(10)))
                                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                                    }
                                }
                                .padding(.horizontal, 10)
                                .padding(.vertical, 6)
                                .background(
                                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                                        .fill(Color(nsColor: isSelected ? chrome.controlSelected : chrome.surfaceRaised))
                                )
                                .overlay {
                                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                                        .strokeBorder(
                                            Color(nsColor: isSelected ? chrome.accent : chrome.stroke),
                                            lineWidth: isSelected ? 1 : 0.5
                                        )
                                }
                            }
                            .buttonStyle(.plain)
                            .disabled(!option.available || launcherState.isLaunching)
                        }
                    }

                    HStack(spacing: 12) {
                        if launcherState.availableModes.count > 1 || !launcherState.isSelectedModeSupported {
                            VStack(alignment: .leading, spacing: 5) {
                                Text("Mode")
                                    .font(.system(size: typography.metadata, weight: .semibold))
                                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                                HStack(spacing: 4) {
                                    ForEach(launcherState.availableModes) { mode in
                                        let active = launcherState.selectedMode == mode
                                        Button {
                                            launcherState.selectMode(mode)
                                        } label: {
                                            HStack(spacing: 4) {
                                                Image(systemName: mode.systemImage)
                                                    .font(.system(size: typography.scaled(10.5)))
                                                Text(mode.displayLabel)
                                                    .font(.system(size: typography.caption, weight: active ? .semibold : .medium))
                                            }
                                            .foregroundStyle(Color(nsColor: active
                                                ? (mode == .fullAccess ? chrome.warning : chrome.accent)
                                                : chrome.contentSecondary))
                                            .padding(.horizontal, 8)
                                            .padding(.vertical, 4)
                                            .background(
                                                RoundedRectangle(cornerRadius: 6, style: .continuous)
                                                    .fill(Color(nsColor: active ? chrome.controlSelected : chrome.surfaceRaised))
                                            )
                                            .overlay {
                                                RoundedRectangle(cornerRadius: 6, style: .continuous)
                                                    .strokeBorder(Color(nsColor: active ? chrome.strokeStrong : chrome.stroke), lineWidth: 0.5)
                                            }
                                        }
                                        .buttonStyle(.plain)
                                        .disabled(launcherState.isLaunching)
                                    }
                                }
                            }
                        }

                        if !launcherState.availableModels.isEmpty {
                            VStack(alignment: .leading, spacing: 5) {
                                Text("Model")
                                    .font(.system(size: typography.metadata, weight: .semibold))
                                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                                Menu {
                                    Button("Default") {
                                        launcherState.selectModel(nil)
                                    }
                                    Divider()
                                    ForEach(launcherState.availableModels, id: \.self) { model in
                                        Button(model) {
                                            launcherState.selectModel(model)
                                        }
                                    }
                                } label: {
                                    HStack(spacing: 5) {
                                        Text(launcherState.selectedModel ?? "Default")
                                            .font(.system(size: typography.caption, weight: .medium, design: .monospaced))
                                            .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                                            .lineLimit(1)
                                        Image(systemName: "chevron.up.chevron.down")
                                            .font(.system(size: typography.scaled(9)))
                                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                                    }
                                    .padding(.horizontal, 9)
                                    .padding(.vertical, 4)
                                    .background(
                                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                                            .fill(Color(nsColor: chrome.surfaceRaised))
                                    )
                                    .overlay {
                                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                                            .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
                                    }
                                }
                                .menuStyle(.borderlessButton)
                                .fixedSize()
                                .disabled(launcherState.isLaunching)
                            }
                        }
                    }

                        if !launcherState.isSelectedModeSupported, let opt = launcherState.selectedOption {
                            VStack(alignment: .leading, spacing: 6) {
                                Text(AgentLauncherError.unsupportedMode(launcherState.selectedMode, opt.name).localizedDescription)
                                    .font(.system(size: typography.scaled(10.5)))
                                    .foregroundStyle(Color(nsColor: chrome.warning))
                                Button("Switch to Standard mode") {
                                    launcherState.selectMode(.standard)
                                }
                                .buttonStyle(.bordered)
                                .controlSize(.small)
                                .disabled(launcherState.isLaunching)
                            }
                        }

                        VStack(alignment: .leading, spacing: 5) {
                        Text("Workspace")
                            .font(.system(size: typography.metadata, weight: .semibold))
                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        HStack(spacing: 6) {
                            ForEach(AgentLaunchWorkspaceMode.allCases) { ws in
                                let active = launcherState.workspaceMode == ws
                                let disabled = launcherState.isLaunching || (ws == .newWorktree && !pane.isRemote && !canUseLocalWorktree)
                                Button {
                                    launcherState.workspaceMode = ws
                                } label: {
                                    HStack(spacing: 5) {
                                        Image(systemName: ws.systemImage)
                                            .font(.system(size: typography.scaled(10.5)))
                                        Text(ws.displayLabel)
                                            .font(.system(size: typography.caption, weight: active ? .semibold : .medium))
                                    }
                                    .foregroundStyle(Color(nsColor: disabled
                                        ? chrome.contentDisabled
                                        : (active ? chrome.contentPrimary : chrome.contentSecondary)))
                                    .padding(.horizontal, 9)
                                    .padding(.vertical, 5)
                                    .background(
                                        RoundedRectangle(cornerRadius: 7, style: .continuous)
                                            .fill(Color(nsColor: active ? chrome.controlSelected : chrome.surfaceRaised))
                                    )
                                    .overlay {
                                        RoundedRectangle(cornerRadius: 7, style: .continuous)
                                            .strokeBorder(Color(nsColor: active ? chrome.accent : chrome.stroke), lineWidth: active ? 1 : 0.5)
                                    }
                                }
                                .buttonStyle(.plain)
                                .disabled(disabled)
                            }
                        }
                        if !pane.isRemote && !canUseLocalWorktree {
                            let blocked = launcherState.workspaceMode == .newWorktree
                            Text(blocked
                                ? "New git worktree requires a Git repository. Switch to Current directory or move into a Git repository to start."
                                : "New git worktree requires a Git repository.")
                                .font(.system(size: typography.scaled(10.5)))
                                .foregroundStyle(Color(nsColor: blocked ? chrome.warning : chrome.contentTertiary))
                        } else if launcherState.workspaceMode == .newWorktree {
                            if pane.isRemote {
                                HStack(spacing: 8) {
                                    Button {
                                        chooseExplicitLocalRepository()
                                    } label: {
                                        HStack(spacing: 5) {
                                            Image(systemName: "folder.badge.plus")
                                                .font(.system(size: typography.scaled(10.5)))
                                            Text(launcherState.explicitLocalRepositoryPath == nil ? "Choose local checkout…" : "Change local checkout…")
                                                .font(.system(size: typography.caption, weight: .medium))
                                        }
                                        .foregroundStyle(Color(nsColor: chrome.accent))
                                        .padding(.horizontal, 9)
                                        .padding(.vertical, 4)
                                        .background(
                                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                                .fill(Color(nsColor: chrome.surfaceRaised))
                                        )
                                        .overlay {
                                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
                                        }
                                    }
                                    .buttonStyle(.plain)
                                    .disabled(launcherState.isLaunching)

                                    if let chosen = launcherState.explicitLocalRepositoryPath {
                                        Text(abbreviatePath(chosen))
                                            .font(.system(size: typography.caption, design: .monospaced))
                                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                                            .lineLimit(1)
                                            .truncationMode(.middle)
                                            .help(chosen)
                                        Button {
                                            launcherState.explicitLocalRepositoryPath = nil
                                        } label: {
                                            Image(systemName: "xmark.circle.fill")
                                                .font(.system(size: typography.scaled(11)))
                                                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                                        }
                                        .buttonStyle(.plain)
                                        .disabled(launcherState.isLaunching)
                                        .help("Clear chosen local checkout")
                                    }
                                }
                                if launcherState.explicitLocalRepositoryPath == nil {
                                    Text("Choose a local Mac Git checkout to snapshot and push to this host.")
                                        .font(.system(size: typography.scaled(10.5)))
                                        .foregroundStyle(Color(nsColor: chrome.warning))
                                }
                            }
                            Toggle(isOn: $launcherState.skipProjectHooks) {
                                Text("Skip project hooks (.thurm.toml setup)")
                                    .font(.system(size: typography.caption))
                                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                            }
                            .toggleStyle(.checkbox)
                            .controlSize(.small)
                            .disabled(launcherState.isLaunching)
                        }
                    }
                }
            }

            if let err = launcherState.errorMessage {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 6) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .font(.system(size: typography.metadata))
                            .foregroundStyle(Color(nsColor: chrome.danger))
                        Text(err)
                            .font(.system(size: typography.caption))
                            .foregroundStyle(Color(nsColor: chrome.danger))
                    }
                    if launcherState.showsUntrustedHooksHint && !launcherState.skipProjectHooks {
                        Button("Skip project hooks for this launch") {
                            launcherState.skipProjectHooks = true
                            launcherState.errorMessage = nil
                        }
                        .font(.system(size: typography.caption, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.accent))
                        .buttonStyle(.plain)
                    }
                }
            }

            Text("Type your first prompt below and press Enter to launch in a live terminal pane. Press ⌘J for the terminal drawer or ⇧⌘M to return to Terminal.")
                .font(.system(size: typography.caption))
                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .fill(Color(nsColor: chrome.surface))
        )
        .overlay {
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.5)
        }
    }
}

/// Simple wrapping horizontal layout for agent selector chips.
struct FlowChipWrap: SwiftUI.Layout {
    var spacing: CGFloat = 6

    nonisolated static func measureSize(itemSizes: [CGSize], maxWidth: CGFloat, spacing: CGFloat) -> CGSize {
        var x: CGFloat = 0
        var y: CGFloat = 0
        var rowHeight: CGFloat = 0
        var maxRowWidth: CGFloat = 0
        for size in itemSizes {
            if x > 0 && x + size.width > maxWidth {
                maxRowWidth = max(maxRowWidth, x - spacing)
                x = 0
                y += rowHeight + spacing
                rowHeight = 0
            }
            rowHeight = max(rowHeight, size.height)
            x += size.width + spacing
        }
        if x > 0 {
            maxRowWidth = max(maxRowWidth, x - spacing)
        }
        return CGSize(width: min(maxWidth, maxRowWidth), height: y + rowHeight)
    }

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let maxWidth = proposal.width ?? .infinity
        let sizes = subviews.map { $0.sizeThatFits(.unspecified) }
        return Self.measureSize(itemSizes: sizes, maxWidth: maxWidth, spacing: spacing)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var x = bounds.minX
        var y = bounds.minY
        var rowHeight: CGFloat = 0
        for subview in subviews {
            let size = subview.sizeThatFits(.unspecified)
            if x > bounds.minX && x + size.width > bounds.maxX {
                x = bounds.minX
                y += rowHeight + spacing
                rowHeight = 0
            }
            subview.place(at: CGPoint(x: x, y: y), proposal: ProposedViewSize(size))
            rowHeight = max(rowHeight, size.height)
            x += size.width + spacing
        }
    }
}
