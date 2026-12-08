import AppKit
import Combine
import SwiftUI

enum NewTaskSheetMode: String, CaseIterable, Identifiable, Sendable {
    case single
    case compare

    var id: String { rawValue }

    var label: String {
        switch self {
        case .single: return "Single Task"
        case .compare: return "Compare Arena"
        }
    }
}

struct TaskLaunchRequest: Equatable, Sendable {
    let mode: NewTaskSheetMode
    let repoPath: String
    let host: HostId
    let backend: TaskBackendPreference
    let presets: [String]
    let branch: String?
    let base: String?
    let prompt: String?
    let trustProject: Bool
    let noSetup: Bool
    let projectBootstrap: ProjectBootstrapInfo

    var isRemoteHost: Bool { host != localHost }
}

enum NewTaskSheet {
    enum BootstrapShieldTone: Equatable, Sendable {
        case success
        case warning
        case danger

        func color(in theme: SettingsTheme) -> Color {
            switch self {
            case .success: return theme.success
            case .warning: return theme.warning
            case .danger: return theme.danger
            }
        }
    }

    struct BootstrapShieldState: Equatable, Sendable {
        let systemImage: String
        let tone: BootstrapShieldTone
    }

    struct StableCommandEntry: Identifiable, Equatable, Sendable {
        struct ID: Hashable, Sendable {
            let command: String
            let occurrence: Int
        }

        let id: ID
        let command: String
    }

    static func stableCommandEntries(from commands: [String]) -> [StableCommandEntry] {
        var counts: [String: Int] = [:]
        return commands.map { command in
            let seen = counts[command, default: 0]
            counts[command] = seen + 1
            return StableCommandEntry(id: StableCommandEntry.ID(command: command, occurrence: seen), command: command)
        }
    }

    static func bootstrapShieldState(
        requiresTrustDecision: Bool,
        projectCheckError: String?
    ) -> BootstrapShieldState {
        if projectCheckError != nil {
            return BootstrapShieldState(systemImage: "xmark.shield.fill", tone: .danger)
        }
        if requiresTrustDecision {
            return BootstrapShieldState(systemImage: "exclamationmark.shield.fill", tone: .warning)
        }
        return BootstrapShieldState(systemImage: "checkmark.shield.fill", tone: .success)
    }
}

/// View-model driving the "New Agent Task" / "Compare Agents in Arena" modal sheet.
@MainActor
final class NewTaskSheetModel: ObservableObject {
    typealias TrustLoader = @MainActor (String) async throws -> ProjectBootstrapInfo
    typealias PresetsProvider = @MainActor (HostId) -> [AgentPreset]

    @Published var mode: NewTaskSheetMode
    @Published var repoPath: String {
        didSet {
            guard repoPath != oldValue else { return }
            refreshProjectTrust()
        }
    }
    @Published var selectedHost: HostId
    @Published var selectedBackend: TaskBackendPreference = .auto
    @Published var selectedSinglePreset: String?
    @Published var selectedComparePresets: [String] = []
    @Published var branch: String = ""
    @Published var baseRef: String = ""
    @Published var prompt: String = ""
    @Published var trustCommands: Bool = false {
        didSet {
            if trustCommands && skipSetup {
                skipSetup = false
            }
        }
    }
    @Published var skipSetup: Bool = false {
        didSet {
            if skipSetup && trustCommands {
                trustCommands = false
            }
        }
    }

    @Published private(set) var availableHosts: [HostId]
    @Published private(set) var availablePresets: [AgentPreset] = []
    @Published private(set) var bootstrapInfo: ProjectBootstrapInfo = .empty
    @Published private(set) var isCheckingProject = false
    @Published private(set) var projectCheckError: String?
    @Published var isLaunching = false
    @Published var launchError: String?

    private let presetsProvider: PresetsProvider
    private let trustLoader: TrustLoader
    private var checkGeneration: UInt64 = 0
    private var trustRefreshTask: Task<Void, Never>?

    var activeTrustRefreshTaskForTesting: Task<Void, Never>? { trustRefreshTask }

    init(
        initialMode: NewTaskSheetMode = .single,
        initialRepoPath: String = "",
        initialHost: HostId = localHost,
        availableHosts: [HostId] = [localHost],
        presetsProvider: @escaping PresetsProvider = { SessionManager.shared.presets(for: $0) },
        trustLoader: @escaping TrustLoader = { try await TasksStore.shared.trustProject(path: $0) }
    ) {
        self.mode = initialMode
        self.repoPath = initialRepoPath
        self.selectedHost = availableHosts.contains(initialHost) ? initialHost : (availableHosts.first ?? localHost)
        self.availableHosts = availableHosts.isEmpty ? [localHost] : availableHosts
        self.presetsProvider = presetsProvider
        self.trustLoader = trustLoader
        reloadPresets(for: self.selectedHost)
    }

    func hostChanged(to host: HostId) {
        selectedHost = host
        reloadPresets(for: host)
    }

    func reloadPresets(for host: HostId) {
        let presets = presetsProvider(host)
        availablePresets = presets
        let names = Set(presets.map(\.name))
        if let single = selectedSinglePreset, !names.contains(single) {
            selectedSinglePreset = presets.first?.name
        } else if selectedSinglePreset == nil {
            selectedSinglePreset = presets.first?.name
        }
        selectedComparePresets.removeAll { !names.contains($0) }
        if selectedComparePresets.isEmpty && presets.count >= 2 {
            selectedComparePresets = Array(presets.prefix(2).map(\.name))
        }
    }

    func toggleComparePreset(_ name: String) {
        if let idx = selectedComparePresets.firstIndex(of: name) {
            selectedComparePresets.remove(at: idx)
        } else if selectedComparePresets.count < 3 {
            selectedComparePresets.append(name)
        }
    }

    @discardableResult
    func refreshProjectTrust() -> Task<Void, Never>? {
        trustRefreshTask?.cancel()
        trustRefreshTask = nil
        let trimmed = repoPath.trimmingCharacters(in: .whitespacesAndNewlines)
        checkGeneration &+= 1
        let gen = checkGeneration
        projectCheckError = nil
        trustCommands = false
        skipSetup = false
        bootstrapInfo = .empty
        guard !trimmed.isEmpty else {
            isCheckingProject = false
            return nil
        }
        isCheckingProject = true
        let loader = trustLoader
        let task = Task { @MainActor [weak self] in
            guard let self else { return }
            do {
                let info = try await loader(trimmed)
                guard !Task.isCancelled, self.checkGeneration == gen else { return }
                self.bootstrapInfo = info
                self.projectCheckError = nil
                self.isCheckingProject = false
            } catch is CancellationError {
                return
            } catch {
                guard !Task.isCancelled, self.checkGeneration == gen else { return }
                self.bootstrapInfo = .empty
                self.projectCheckError = error.localizedDescription
                self.isCheckingProject = false
            }
        }
        trustRefreshTask = task
        return task
    }

    func applyProjectTrustForTesting(_ info: ProjectBootstrapInfo, error: String? = nil) {
        trustRefreshTask?.cancel()
        trustRefreshTask = nil
        checkGeneration &+= 1
        bootstrapInfo = info
        projectCheckError = error
        isCheckingProject = false
        trustCommands = false
        skipSetup = false
    }

    var isRemoteHost: Bool {
        selectedHost != localHost
    }

    var trimmedRepoPath: String {
        repoPath.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var normalizedBranch: String? {
        let trimmed = branch.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        return trimmed.hasPrefix("agent/") ? trimmed : "agent/\(trimmed)"
    }

    var normalizedBaseRef: String? {
        let trimmed = baseRef.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    var normalizedPrompt: String? {
        let cleaned = DiffReviewFormatter.sanitizePromptText(prompt)
        return cleaned.isEmpty ? nil : cleaned
    }

    var isBaseRefValid: Bool {
        GitDiffScope.isValidCommitRef(normalizedBaseRef)
    }

    var isBranchValid: Bool {
        guard mode == .single, let b = normalizedBranch else { return true }
        guard b.hasPrefix("agent/"), b.count > "agent/".count else { return false }
        let slug = String(b.dropFirst("agent/".count))
        guard !slug.isEmpty,
              !slug.hasPrefix("-"),
              !slug.contains(".."),
              !slug.hasSuffix(".lock"),
              !slug.contains("/"),
              !slug.contains("\\") else { return false }
        return slug.unicodeScalars.allSatisfy { scalar in
            let v = scalar.value
            return (v >= 0x30 && v <= 0x39)
                || (v >= 0x41 && v <= 0x5A)
                || (v >= 0x61 && v <= 0x7A)
                || scalar == "-" || scalar == "_" || scalar == "."
        }
    }

    var trustGateSatisfied: Bool {
        guard bootstrapInfo.requiresTrustDecision else { return true }
        return trustCommands || skipSetup
    }

    var trustGateBlockingReason: String? {
        guard bootstrapInfo.requiresTrustDecision, !trustGateSatisfied else { return nil }
        return "Trust .thurm.toml commands for this repository or check \"Skip setup\" before launching."
    }

    var bootstrapShieldState: NewTaskSheet.BootstrapShieldState {
        NewTaskSheet.bootstrapShieldState(
            requiresTrustDecision: bootstrapInfo.requiresTrustDecision,
            projectCheckError: projectCheckError
        )
    }

    var launchDisabledReason: String? {
        if isLaunching { return "Launching…" }
        if trimmedRepoPath.isEmpty { return "Choose a repository path." }
        if isCheckingProject { return "Inspecting repository…" }
        if let projectCheckError, !projectCheckError.isEmpty { return projectCheckError }
        if mode == .compare && !(2...3).contains(selectedComparePresets.count) {
            return "Select 2 or 3 agent presets for Compare Arena."
        }
        if !isBranchValid { return "Branch name must use letters, numbers, '-', '_', or '.' without '..'." }
        if !isBaseRefValid { return "Invalid base commit/branch reference." }
        if let trustReason = trustGateBlockingReason { return trustReason }
        return nil
    }

    var canLaunch: Bool {
        launchDisabledReason == nil
    }

    func buildLaunchRequest() -> TaskLaunchRequest? {
        guard canLaunch else { return nil }
        let presets: [String]
        switch mode {
        case .single:
            presets = selectedSinglePreset.map { [$0] } ?? []
        case .compare:
            presets = selectedComparePresets
        }
        return TaskLaunchRequest(
            mode: mode,
            repoPath: trimmedRepoPath,
            host: selectedHost,
            backend: selectedBackend,
            presets: presets,
            branch: mode == .single ? normalizedBranch : nil,
            base: normalizedBaseRef,
            prompt: normalizedPrompt,
            trustProject: trustCommands,
            noSetup: skipSetup,
            projectBootstrap: bootstrapInfo
        )
    }
}

// MARK: - SwiftUI Sheet View

@MainActor
struct NewTaskSheetView: View {
    @ObservedObject var model: NewTaskSheetModel
    let onCancel: () -> Void
    let onLaunch: (TaskLaunchRequest) -> Void

    @Environment(\.settingsTheme) private var theme

    var body: some View {
        VStack(spacing: 0) {
            headerBar
            ThemedHairline()

            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    modeSection
                    repositoryCard
                    executionCard
                    if model.mode == .single {
                        branchCard
                    }
                    promptCard
                    if model.bootstrapInfo.hasConfig || model.isCheckingProject || model.projectCheckError != nil {
                        bootstrapCard
                    }
                    if let error = model.launchError, !error.isEmpty {
                        errorBanner(error)
                    }
                }
                .padding(18)
            }

            ThemedHairline()
            footerBar
        }
        .frame(width: 580, height: 640)
        .background(theme.windowBackground)
        .foregroundStyle(theme.primaryText)
        .onAppear {
            model.refreshProjectTrust()
        }
    }

    private var headerBar: some View {
        HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
                Text(model.mode == .compare ? "Compare Agents in Arena" : "New Agent Task")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(theme.primaryText)
                Text("Create an isolated worktree and launch one or more coding agents.")
                    .font(.system(size: 12))
                    .foregroundStyle(theme.secondaryText)
            }
            Spacer()
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 14)
    }

    private var modeSection: some View {
        HStack {
            Text("Mode")
                .font(.system(size: 12.5, weight: .medium))
                .foregroundStyle(theme.secondaryText)
            Spacer()
            ThemedSegmentedControl(
                choices: NewTaskSheetMode.allCases.map {
                    SettingSegmentedChoice(
                        value: $0.rawValue,
                        label: $0.label,
                        symbol: $0 == .compare ? "square.split.2x1" : "terminal"
                    )
                },
                selectedValue: model.mode.rawValue
            ) { raw in
                if let next = NewTaskSheetMode(rawValue: raw) {
                    model.mode = next
                    model.launchError = nil
                }
            }
        }
    }

    private var repositoryCard: some View {
        SettingsCard {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 8) {
                    Text("Repository")
                        .font(.system(size: 12.5, weight: .medium))
                        .foregroundStyle(theme.primaryText)
                        .frame(width: 86, alignment: .leading)
                    TextField(
                        "Repository",
                        text: $model.repoPath,
                        prompt: Text("/path/to/repository").foregroundStyle(theme.tertiaryText)
                    )
                    .textFieldStyle(.plain)
                    .font(.system(size: 12.5, design: .monospaced))
                    .accessibilityLabel("Repository")
                    .padding(.horizontal, 8)
                    .padding(.vertical, 5)
                    .background(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .fill(theme.inputBackground)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .strokeBorder(theme.inputBorder, lineWidth: 0.75)
                    )
                    .onSubmit {
                        model.refreshProjectTrust()
                    }
                    Button("Browse…") {
                        browseRepository()
                    }
                    .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
                    Button {
                        model.refreshProjectTrust()
                    } label: {
                        Image(systemName: "arrow.clockwise")
                            .font(.system(size: 11.5, weight: .medium))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Re-check .thurm.toml")
                    .help("Re-check .thurm.toml")
                }

                ThemedHairline()

                HStack(spacing: 8) {
                    Text("Host")
                        .font(.system(size: 12.5, weight: .medium))
                        .foregroundStyle(theme.primaryText)
                        .frame(width: 86, alignment: .leading)
                    ThemedPopupPicker(title: hostLabel(model.selectedHost)) {
                        ForEach(model.availableHosts, id: \.self) { host in
                            Button(hostLabel(host)) {
                                model.hostChanged(to: host)
                            }
                        }
                    }
                    Spacer()
                    if model.isRemoteHost {
                        Text("Remote Handoff")
                            .font(.system(size: 11.5))
                            .foregroundStyle(theme.secondaryText)
                    } else {
                        Text("Backend")
                            .font(.system(size: 12.5, weight: .medium))
                            .foregroundStyle(theme.secondaryText)
                        ThemedPopupPicker(title: model.selectedBackend.label) {
                            ForEach(TaskBackendPreference.allCases) { backend in
                                Button(backend.label) {
                                    model.selectedBackend = backend
                                }
                            }
                        }
                    }
                }
            }
            .padding(12)
        }
    }

    private var executionCard: some View {
        SettingsCard {
            VStack(alignment: .leading, spacing: 10) {
                if model.mode == .single {
                    HStack(spacing: 8) {
                        Text("Agent Preset")
                            .font(.system(size: 12.5, weight: .medium))
                            .foregroundStyle(theme.primaryText)
                            .frame(width: 86, alignment: .leading)
                        ThemedPopupPicker(title: model.selectedSinglePreset ?? "Shell (No Agent)") {
                            Button("Shell (No Agent)") {
                                model.selectedSinglePreset = nil
                            }
                            if !model.availablePresets.isEmpty {
                                Divider()
                                ForEach(model.availablePresets, id: \.name) { preset in
                                    Button(preset.name) {
                                        model.selectedSinglePreset = preset.name
                                    }
                                }
                            }
                        }
                        Spacer()
                    }
                } else {
                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            Text("Compare Presets (select 2–3)")
                                .font(.system(size: 12.5, weight: .medium))
                                .foregroundStyle(theme.primaryText)
                            Spacer()
                            Text("\(model.selectedComparePresets.count)/3 selected")
                                .font(.system(size: 11.5))
                                .foregroundStyle(
                                    (2...3).contains(model.selectedComparePresets.count)
                                        ? theme.secondaryText
                                        : theme.warning
                                )
                        }
                        if model.availablePresets.isEmpty {
                            Text("No [[agents]] presets configured for \(hostLabel(model.selectedHost)).")
                                .font(.system(size: 12))
                                .foregroundStyle(theme.secondaryText)
                        } else {
                            ScrollView(.horizontal) {
                                HStack(spacing: 8) {
                                    ForEach(model.availablePresets, id: \.name) { preset in
                                        let isSelected = model.selectedComparePresets.contains(preset.name)
                                        Button {
                                            model.toggleComparePreset(preset.name)
                                        } label: {
                                            HStack(spacing: 5) {
                                                Image(systemName: isSelected ? "checkmark.circle.fill" : "circle")
                                                    .font(.system(size: 11.5, weight: .semibold))
                                                Text(preset.name)
                                                    .font(.system(size: 12, weight: isSelected ? .semibold : .regular))
                                            }
                                            .padding(.horizontal, 10)
                                            .padding(.vertical, 5)
                                            .foregroundStyle(isSelected ? theme.accentOnSoft : theme.primaryText)
                                            .background(
                                                Capsule()
                                                    .fill(isSelected ? theme.accentSoft : theme.controlFill)
                                            )
                                            .overlay(
                                                Capsule()
                                                    .strokeBorder(isSelected ? theme.accent : theme.cardBorder, lineWidth: 0.75)
                                            )
                                        }
                                        .buttonStyle(.plain)
                                    }
                                }
                            }
                            .scrollIndicators(.hidden)
                        }
                    }
                }

                ThemedHairline()

                HStack(spacing: 8) {
                    Text("Base Ref")
                        .font(.system(size: 12.5, weight: .medium))
                        .foregroundStyle(theme.primaryText)
                        .frame(width: 86, alignment: .leading)
                    TextField(
                        "Base Ref",
                        text: $model.baseRef,
                        prompt: Text(model.bootstrapInfo.base ?? "HEAD + WIP snapshot (default)")
                            .foregroundStyle(theme.tertiaryText)
                    )
                    .textFieldStyle(.plain)
                    .font(.system(size: 12.5, design: .monospaced))
                    .accessibilityLabel("Base Ref")
                    .padding(.horizontal, 8)
                    .padding(.vertical, 5)
                    .background(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .fill(theme.inputBackground)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .strokeBorder(model.isBaseRefValid ? theme.inputBorder : theme.danger, lineWidth: 0.75)
                    )
                }
            }
            .padding(12)
        }
    }

    private var branchCard: some View {
        SettingsCard {
            HStack(spacing: 8) {
                Text("Branch")
                    .font(.system(size: 12.5, weight: .medium))
                    .foregroundStyle(theme.primaryText)
                    .frame(width: 86, alignment: .leading)
                TextField(
                    "Branch",
                    text: $model.branch,
                    prompt: Text("agent/<generated-slug>").foregroundStyle(theme.tertiaryText)
                )
                .textFieldStyle(.plain)
                .font(.system(size: 12.5, design: .monospaced))
                .accessibilityLabel("Branch")
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .fill(theme.inputBackground)
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .strokeBorder(model.isBranchValid ? theme.inputBorder : theme.danger, lineWidth: 0.75)
                )
            }
            .padding(12)
        }
    }

    private var promptCard: some View {
        SettingsCard {
            VStack(alignment: .leading, spacing: 6) {
                Text("Prompt")
                    .font(.system(size: 12.5, weight: .medium))
                    .foregroundStyle(theme.primaryText)
                TextEditor(text: $model.prompt)
                    .font(.system(size: 12.5))
                    .scrollContentBackground(.hidden)
                    .frame(minHeight: 84, maxHeight: 120)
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
    }

    private var bootstrapCard: some View {
        SettingsCard {
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 6) {
                    let shield = model.bootstrapShieldState
                    Image(systemName: shield.systemImage)
                        .foregroundStyle(shield.tone.color(in: theme))
                    Text(".thurm.toml Bootstrap")
                        .font(.system(size: 12.5, weight: .semibold))
                        .foregroundStyle(theme.primaryText)
                    Spacer()
                    if model.isCheckingProject {
                        ProgressView()
                            .controlSize(.small)
                    } else if model.bootstrapInfo.hasConfig && model.bootstrapInfo.trusted && model.bootstrapInfo.hasHookCommands {
                        Text("Trusted")
                            .font(.system(size: 11, weight: .medium))
                            .foregroundStyle(theme.success)
                    }
                }

                if let checkErr = model.projectCheckError {
                    Text(checkErr)
                        .font(.system(size: 11.5))
                        .foregroundStyle(theme.danger)
                }

                if !model.bootstrapInfo.cacheSymlinks.isEmpty {
                    Text("Cache symlinks: \(model.bootstrapInfo.cacheSymlinks.joined(separator: ", "))")
                        .font(.system(size: 11.5, design: .monospaced))
                        .foregroundStyle(theme.secondaryText)
                }

                if !model.bootstrapInfo.setup.isEmpty {
                    VStack(alignment: .leading, spacing: 3) {
                        Text("setup:")
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(theme.secondaryText)
                        ForEach(NewTaskSheet.stableCommandEntries(from: model.bootstrapInfo.setup)) { entry in
                            Text("  $ \(entry.command)")
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(theme.primaryText)
                                .textSelection(.enabled)
                        }
                    }
                }

                if !model.bootstrapInfo.teardown.isEmpty {
                    VStack(alignment: .leading, spacing: 3) {
                        Text("teardown:")
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(theme.secondaryText)
                        ForEach(NewTaskSheet.stableCommandEntries(from: model.bootstrapInfo.teardown)) { entry in
                            Text("  $ \(entry.command)")
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(theme.primaryText)
                                .textSelection(.enabled)
                        }
                    }
                }

                if !model.bootstrapInfo.warnings.isEmpty {
                    Text("Warnings: \(model.bootstrapInfo.warnings.joined(separator: "; "))")
                        .font(.system(size: 11))
                        .foregroundStyle(theme.warning)
                }

                if model.bootstrapInfo.requiresTrustDecision {
                    Text("This repository's .thurm.toml defines setup/teardown shell commands that are not yet trusted for its current SHA-256.")
                        .font(.system(size: 11.5))
                        .foregroundStyle(theme.warningOnSoft)
                        .padding(8)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .fill(theme.warningSoft)
                        )

                    Toggle("Trust .thurm.toml commands for this repository", isOn: $model.trustCommands)
                        .font(.system(size: 12))
                }

                if model.bootstrapInfo.hasHookCommands {
                    Toggle("Skip setup", isOn: $model.skipSetup)
                        .font(.system(size: 12))
                }
            }
            .padding(12)
        }
    }

    private func errorBanner(_ message: String) -> some View {
        HStack(spacing: 8) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(theme.danger)
            Text(message)
                .font(.system(size: 12))
                .foregroundStyle(theme.dangerOnSoft)
            Spacer()
        }
        .padding(10)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(theme.dangerSoft)
        )
    }

    private var footerBar: some View {
        HStack(spacing: 10) {
            if let reason = model.launchDisabledReason, !model.isLaunching {
                Text(reason)
                    .font(.system(size: 11.5))
                    .foregroundStyle(theme.secondaryText)
                    .lineLimit(2)
            }
            Spacer()
            Button("Cancel") {
                onCancel()
            }
            .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
            .keyboardShortcut(.cancelAction)

            Button(model.isLaunching ? "Launching…" : (model.mode == .compare ? "Launch Arena" : "Launch Task")) {
                if let request = model.buildLaunchRequest() {
                    onLaunch(request)
                }
            }
            .buttonStyle(ThemedPillButtonStyle(variant: .prominent))
            .disabled(!model.canLaunch)
            .keyboardShortcut(.defaultAction)
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 12)
    }

    private func hostLabel(_ host: HostId) -> String {
        host == localHost ? "This Mac" : host
    }

    static func repositoryOpenOptions(currentPath: String) -> FilePanelService.OpenOptions {
        FilePanelService.OpenOptions(
            prompt: "Select Repository",
            directoryURL: currentPath.isEmpty ? nil : URL(fileURLWithPath: currentPath),
            allowsMultipleSelection: false,
            canChooseFiles: false,
            canChooseDirectories: true
        )
    }

    func browseRepository(using filePanelService: FilePanelService = .shared) {
        let options = Self.repositoryOpenOptions(currentPath: model.trimmedRepoPath)
        filePanelService.open(options: options) { [weak model] urls in
            guard let model, let url = urls?.first else { return }
            if model.repoPath == url.path {
                model.refreshProjectTrust()
            } else {
                model.repoPath = url.path
            }
        }
    }
}

// MARK: - Sheet Presenter & M3->M4 Launch Hook

@MainActor
final class NewTaskSheetPresenter {
    static let shared = NewTaskSheetPresenter()

    /// Hook allowing M4 (`SessionManager.startAgentTask` / `startCompareArena`) to override launch
    /// handling while keeping M3 fully functional out of the box.
    var launchHandler: ((TaskLaunchRequest) async throws -> Void)?

    private var activeSheetWindow: NSWindow?
    private weak var hostWindow: NSWindow?

    private init() {}

    func present(
        mode: NewTaskSheetMode = .single,
        over parentWindow: NSWindow? = nil
    ) {
        dismiss()
        let sm = SessionManager.shared
        let window = parentWindow ?? sm.currentRegularController?.window ?? sm.currentController?.window
        let focusedPane = (window?.windowController as? TerminalWindowController)?.focusedPane
            ?? sm.currentController?.focusedPane
        let info = focusedPane.flatMap { sm.panes[$0] }
        let initialPath = info?.git?.root ?? info?.cwd ?? FileManager.default.homeDirectoryForCurrentUser.path
        let connectedHosts = [localHost] + Core.shared.connectedRemotes
        let initialHost = (focusedPane?.host).flatMap { connectedHosts.contains($0) ? $0 : nil } ?? localHost

        let model = NewTaskSheetModel(
            initialMode: mode,
            initialRepoPath: initialPath,
            initialHost: initialHost,
            availableHosts: connectedHosts
        )

        let theme = SettingsTheme.from(theme: sm.config.theme, displayP3: sm.config.displayP3)
        let rootView = NewTaskSheetView(
            model: model,
            onCancel: { [weak self] in
                self?.dismiss()
            },
            onLaunch: { [weak self] request in
                self?.handleLaunch(request, model: model)
            }
        )
        .environment(\.settingsTheme, theme)
        .preferredColorScheme(theme.colorScheme)

        let hosting = NSHostingController(rootView: rootView)
        let sheetWindow = NSWindow(contentViewController: hosting)
        sheetWindow.styleMask = [.titled, .closable]
        sheetWindow.title = mode == .compare ? "Compare Agents in Arena" : "New Agent Task"
        sheetWindow.isReleasedWhenClosed = false
        sheetWindow.setContentSize(NSSize(width: 580, height: 640))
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

    private func handleLaunch(_ request: TaskLaunchRequest, model: NewTaskSheetModel) {
        model.isLaunching = true
        model.launchError = nil
        let handler = launchHandler ?? { [weak self] req in
            guard let self else { return }
            try await self.defaultLaunch(req)
        }
        Task { @MainActor [weak self] in
            do {
                try await handler(request)
                self?.dismiss()
            } catch {
                model.isLaunching = false
                model.launchError = error.localizedDescription
            }
        }
    }

    func prepareTasksForLaunch(
        _ request: TaskLaunchRequest,
        store: TasksStore = .shared,
        compareGroup: String? = nil
    ) async throws -> [TaskRecord] {
        try await store.pinTrustIfNeeded(
            path: request.repoPath,
            trustProject: request.trustProject,
            noSetup: request.noSetup,
            bootstrap: request.projectBootstrap
        )
        switch request.mode {
        case .single:
            let record = try await store.prepare(
                host: request.host,
                path: request.repoPath,
                branch: request.branch,
                base: request.base,
                backend: request.isRemoteHost ? nil : request.backend,
                preset: request.presets.first,
                prompt: request.prompt,
                compareGroup: nil,
                trust: false,
                noSetup: request.noSetup
            )
            return [record]

        case .compare:
            guard (2...3).contains(request.presets.count) else {
                throw TaskStoreError.remoteError("Compare Arena requires 2 or 3 presets.")
            }
            let group = compareGroup ?? ("arena-" + String(UUID().uuidString.prefix(8)).lowercased())
            var createdRecords: [TaskRecord] = []
            do {
                for preset in request.presets {
                    let rec = try await store.prepare(
                        host: request.host,
                        path: request.repoPath,
                        branch: nil,
                        base: request.base,
                        backend: request.isRemoteHost ? nil : request.backend,
                        preset: preset,
                        prompt: request.prompt,
                        compareGroup: group,
                        trust: false,
                        noSetup: request.noSetup
                    )
                    createdRecords.append(rec)
                }
            } catch {
                for rec in createdRecords {
                    _ = try? await store.cleanup(id: rec.id, force: true, runTeardown: false)
                }
                throw error
            }
            return createdRecords
        }
    }

    /// Default M3 launch flow using `TasksStore`, `SessionManager`, and `TaskPromptDispatcher`.
    private func defaultLaunch(_ request: TaskLaunchRequest) async throws {
        let createdRecords = try await prepareTasksForLaunch(request)
        switch request.mode {
        case .single:
            guard let record = createdRecords.first else { return }
            let preset = request.presets.first
            let sm = SessionManager.shared
            let hostWindowCtrl = sm.currentRegularController ?? sm.currentController
            let size = sm.gridSize(forPoints: hostWindowCtrl?.content.bounds.size ?? sm.defaultContentSize())
            let pane = try await withCheckedThrowingContinuation { continuation in
                sm.createPaneAsync(
                    cols: size.cols,
                    rows: size.rows,
                    inheritFrom: nil,
                    preset: preset,
                    host: request.host,
                    cwd: record.worktree
                ) { result in
                    continuation.resume(with: result)
                }
            }
            _ = try? await TasksStore.shared.setPane(id: record.id, pane: pane.id)
            _ = sm.newTab(from: hostWindowCtrl, pane: pane, reveal: true)
            if let prompt = request.prompt {
                Task {
                    try? await TaskPromptDispatcher.sendWhenReady(pane: pane, text: prompt)
                }
            }

        case .compare:
            let sm = SessionManager.shared
            let hostWindowCtrl = sm.currentRegularController ?? sm.currentController
            let size = sm.gridSize(forPoints: hostWindowCtrl?.content.bounds.size ?? sm.defaultContentSize())
            var panes: [PaneKey] = []
            for rec in createdRecords {
                let pane = try await withCheckedThrowingContinuation { continuation in
                    sm.createPaneAsync(
                        cols: size.cols,
                        rows: size.rows,
                        inheritFrom: nil,
                        preset: rec.preset,
                        host: request.host,
                        cwd: rec.worktree
                    ) { result in
                        continuation.resume(with: result)
                    }
                }
                _ = try? await TasksStore.shared.setPane(id: rec.id, pane: pane.id)
                panes.append(pane)
            }
            if let first = panes.first {
                _ = sm.newTab(from: hostWindowCtrl, pane: first, reveal: true)
                if let tab = sm.tab(for: first) {
                    var prev = first
                    for next in panes.dropFirst() {
                        tab.content.split(target: prev, newPane: next, direction: .right)
                        prev = next
                    }
                    tab.content.equalize()
                    sm.scheduleLayoutSave()
                }
            }
            if let prompt = request.prompt {
                for pane in panes {
                    Task {
                        try? await TaskPromptDispatcher.sendWhenReady(pane: pane, text: prompt)
                    }
                }
            }
        }
    }
}
