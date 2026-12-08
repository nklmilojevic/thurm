import AppKit
import Combine
import SwiftUI

// MARK: - Live Policy Audit Feed Store

/// Observable, host-local store for `[agents.policy]` audit entries, fed by `Request::GetPolicyAudit`
/// and live `Event::PolicyAuditAdded` events.
@MainActor
final class PolicyAuditFeedStore: ObservableObject {
    static let shared = PolicyAuditFeedStore()
    static let maxCachedEntries = 1000

    @Published private(set) var entries: [PolicyAuditEntry] = []
    @Published private(set) var isLoading = false
    @Published private(set) var isClearing = false
    @Published private(set) var errorMessage: String?
    @Published var decisionFilter: PolicyDecisionKind?
    @Published var searchText = ""

    private var refreshGeneration: UInt64 = 0
    private var clearGeneration: UInt64 = 0

    var isConnected: @MainActor () -> Bool
    var supportsAgentPolicy: @MainActor () -> Bool
    var fetchAuditRPC: @MainActor (PolicyDecisionKind?, Int, @escaping @MainActor @Sendable (Result<[PolicyAuditEntry], PolicyAuditError>) -> Void) -> Void
    var clearAuditRPC: @MainActor (@escaping @MainActor @Sendable (Result<Void, PolicyAuditError>) -> Void) -> Void

    init(
        isConnected: @escaping @MainActor () -> Bool = { Core.shared.isConnected },
        supportsAgentPolicy: @escaping @MainActor () -> Bool = { Core.shared.supportsAgentPolicy() },
        fetchAuditRPC: @escaping @MainActor (PolicyDecisionKind?, Int, @escaping @MainActor @Sendable (Result<[PolicyAuditEntry], PolicyAuditError>) -> Void) -> Void = { decision, limit, completion in
            Core.shared.getPolicyAuditAsync(pane: nil, decision: decision, limit: limit, host: localHost, completion: completion)
        },
        clearAuditRPC: @escaping @MainActor (@escaping @MainActor @Sendable (Result<Void, PolicyAuditError>) -> Void) -> Void = { completion in
            Core.shared.clearPolicyAuditAsync(host: localHost, completion: completion)
        }
    ) {
        self.isConnected = isConnected
        self.supportsAgentPolicy = supportsAgentPolicy
        self.fetchAuditRPC = fetchAuditRPC
        self.clearAuditRPC = clearAuditRPC
    }

    var isSupported: Bool {
        isConnected() && supportsAgentPolicy()
    }

    var filteredEntries: [PolicyAuditEntry] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return entries.filter { entry in
            if let decisionFilter, entry.decision != decisionFilter {
                return false
            }
            guard !query.isEmpty else { return true }
            let fields: [String] = [
                entry.sanitizedAgent,
                entry.sanitizedTool ?? "",
                entry.sanitizedVerbatimRequest ?? "",
                entry.sanitizedRuleName ?? "",
                entry.sanitizedSafetyOverride ?? "",
                entry.sanitizedWorkspace ?? "",
                "pane \(entry.pane)",
                "#\(entry.pane)",
                entry.decision.rawValue,
            ]
            return fields.contains { $0.lowercased().contains(query) }
        }
    }

    func refresh(limit: Int = 200) {
        guard isConnected() else {
            errorMessage = "Daemon is disconnected."
            isLoading = false
            return
        }
        guard supportsAgentPolicy() else {
            errorMessage = "Connected daemon does not advertise agent-policy auditing."
            isLoading = false
            return
        }
        refreshGeneration &+= 1
        let expectedGen = refreshGeneration
        isLoading = true
        errorMessage = nil
        fetchAuditRPC(decisionFilter, limit) { [weak self] result in
            guard let self, self.refreshGeneration == expectedGen else { return }
            self.isLoading = false
            switch result {
            case .success(let fetched):
                let sorted = fetched.sorted { $0.id > $1.id }
                self.entries = Array(sorted.prefix(Self.maxCachedEntries))
                self.errorMessage = nil
            case .failure(let err):
                self.errorMessage = err.message
            }
        }
    }

    func clearLog() {
        guard isConnected() else {
            errorMessage = "Daemon is disconnected."
            isClearing = false
            return
        }
        guard supportsAgentPolicy() else {
            errorMessage = "Connected daemon does not advertise agent-policy auditing."
            isClearing = false
            return
        }
        // Invalidate any pre-clear in-flight refresh so stale entries cannot resurrect,
        // while keeping clearGeneration independent so a subsequent refresh never strands isClearing.
        refreshGeneration &+= 1
        isLoading = false
        clearGeneration &+= 1
        let expectedGen = clearGeneration
        isClearing = true
        errorMessage = nil
        clearAuditRPC { [weak self] result in
            guard let self, self.clearGeneration == expectedGen else { return }
            self.isClearing = false
            switch result {
            case .success:
                self.entries = []
                self.errorMessage = nil
            case .failure(let err):
                self.errorMessage = err.message
            }
        }
    }

    func recordLiveEvent(_ payload: Any?) {
        guard let entry = PolicyAuditEntry(json: payload) else { return }
        if let idx = entries.firstIndex(where: { $0.id == entry.id }) {
            entries[idx] = entry
        } else {
            entries.insert(entry, at: 0)
            entries.sort { $0.id > $1.id }
            if entries.count > Self.maxCachedEntries {
                entries.removeLast(entries.count - Self.maxCachedEntries)
            }
        }
    }

    func resetForTesting() {
        refreshGeneration &+= 1
        clearGeneration &+= 1
        entries = []
        isLoading = false
        isClearing = false
        errorMessage = nil
        decisionFilter = nil
        searchText = ""
    }
}

// MARK: - Policy Settings ViewModel

@MainActor
final class PolicySettingsViewModel: ObservableObject {
    struct IdentifiedRule: Identifiable, Equatable {
        let id: UUID
        var rule: AgentPolicyRule
    }

    @Published var defaultAction: AgentPolicyDefault = .ask
    @Published var auditEnabled: Bool = true
    @Published var auditMaxEntriesText: String = "1000"
    @Published private(set) var source: String = "default"
    @Published private(set) var lockedDefault: AgentPolicyDefault?
    @Published private(set) var fileDenyRuleEntries: [IdentifiedRule] = []
    @Published private(set) var editableRuleEntries: [IdentifiedRule] = []

    var fileDenyRules: [AgentPolicyRule] {
        fileDenyRuleEntries.map(\.rule)
    }

    var editableRules: [AgentPolicyRule] {
        editableRuleEntries.map(\.rule)
    }
    @Published private(set) var loadError: String?
    @Published var saveError: String?
    @Published private(set) var isSaving = false

    private var loadGeneration: UInt64 = 0

    var loadPolicyAsync: @MainActor (@escaping @MainActor @Sendable (AgentPolicySnapshot?) -> Void) -> Void
    var savePolicyAsync: @MainActor (AgentPolicySavePayload, @escaping @MainActor @Sendable (String?) -> Void) -> Void

    init(
        loadPolicyAsync: @escaping @MainActor (@escaping @MainActor @Sendable (AgentPolicySnapshot?) -> Void) -> Void = { completion in
            Core.shared.loadAgentPolicyAsync(completion: completion)
        },
        savePolicyAsync: @escaping @MainActor (AgentPolicySavePayload, @escaping @MainActor @Sendable (String?) -> Void) -> Void = { payload, completion in
            Core.shared.saveAgentPolicyAsync(payload, completion: completion)
        }
    ) {
        self.loadPolicyAsync = loadPolicyAsync
        self.savePolicyAsync = savePolicyAsync
    }

    func applySnapshot(_ snapshot: AgentPolicySnapshot) {
        defaultAction = snapshot.defaultAction
        auditEnabled = snapshot.auditEnabled
        auditMaxEntriesText = String(snapshot.auditMaxEntries)
        source = snapshot.source
        lockedDefault = snapshot.lockedDefault
        fileDenyRuleEntries = Self.reconcileEntries(existing: fileDenyRuleEntries, nextRules: snapshot.fileDenyRules)
        editableRuleEntries = Self.reconcileEntries(existing: editableRuleEntries, nextRules: snapshot.rules)
        loadError = snapshot.error
    }

    private static func reconcileEntries(
        existing: [IdentifiedRule],
        nextRules: [AgentPolicyRule]
    ) -> [IdentifiedRule] {
        var available = existing
        return nextRules.map { rule in
            if let matchIndex = available.firstIndex(where: { $0.rule == rule }) {
                let reused = available.remove(at: matchIndex)
                return IdentifiedRule(id: reused.id, rule: rule)
            }
            return IdentifiedRule(id: UUID(), rule: rule)
        }
    }

    func reload() {
        loadGeneration &+= 1
        let expectedGen = loadGeneration
        loadPolicyAsync { [weak self] snapshot in
            guard let self, self.loadGeneration == expectedGen else { return }
            guard let snapshot else {
                self.loadError = "Could not read [agents.policy] configuration."
                return
            }
            self.applySnapshot(snapshot)
        }
    }

    func isDefaultAllowed(_ candidate: AgentPolicyDefault) -> Bool {
        guard let lockedDefault else { return true }
        return candidate >= lockedDefault
    }

    func setDefaultAction(_ next: AgentPolicyDefault, completion: (@MainActor @Sendable (String?) -> Void)? = nil) {
        let prev = defaultAction
        defaultAction = next
        commitChanges { [weak self] err in
            if err != nil {
                self?.defaultAction = prev
            }
            completion?(err)
        }
    }

    func setAuditEnabled(_ next: Bool, completion: (@MainActor @Sendable (String?) -> Void)? = nil) {
        let prev = auditEnabled
        auditEnabled = next
        commitChanges { [weak self] err in
            if err != nil {
                self?.auditEnabled = prev
            }
            completion?(err)
        }
    }

    func commitAuditMaxEntries(completion: (@MainActor @Sendable (String?) -> Void)? = nil) {
        commitChanges(completion: completion)
    }

    func addRule(_ rule: AgentPolicyRule, completion: @escaping @MainActor @Sendable (String?) -> Void) {
        var nextEntries = editableRuleEntries
        nextEntries.append(IdentifiedRule(id: UUID(), rule: rule))
        saveRulesCandidate(nextEntries, completion: completion)
    }

    func updateRule(at index: Int, rule: AgentPolicyRule, completion: @escaping @MainActor @Sendable (String?) -> Void) {
        guard editableRuleEntries.indices.contains(index) else {
            completion("Rule no longer exists.")
            return
        }
        var nextEntries = editableRuleEntries
        nextEntries[index].rule = rule
        saveRulesCandidate(nextEntries, completion: completion)
    }

    func deleteRule(at index: Int, completion: (@MainActor @Sendable (String?) -> Void)? = nil) {
        guard editableRuleEntries.indices.contains(index) else { return }
        var nextEntries = editableRuleEntries
        nextEntries.remove(at: index)
        saveRulesCandidate(nextEntries) { err in
            completion?(err)
        }
    }

    func moveRule(from sourceIndex: Int, to destinationIndex: Int, completion: (@MainActor @Sendable (String?) -> Void)? = nil) {
        guard editableRuleEntries.indices.contains(sourceIndex),
              editableRuleEntries.indices.contains(destinationIndex),
              sourceIndex != destinationIndex
        else { return }
        var nextEntries = editableRuleEntries
        let item = nextEntries.remove(at: sourceIndex)
        nextEntries.insert(item, at: destinationIndex)
        saveRulesCandidate(nextEntries) { err in
            completion?(err)
        }
    }

    private func parseAuditMaxEntries() -> Int? {
        let trimmed = auditMaxEntriesText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let parsed = Int(trimmed) else { return nil }
        return parsed
    }

    private func saveRulesCandidate(
        _ nextEntries: [IdentifiedRule],
        completion: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        let nextRules = nextEntries.map(\.rule)
        saveCandidate(
            defaultAction: defaultAction,
            auditEnabled: auditEnabled,
            rules: nextRules
        ) { [weak self] err in
            if err == nil {
                self?.editableRuleEntries = nextEntries
            }
            completion(err)
        }
    }

    private func commitChanges(completion: (@MainActor @Sendable (String?) -> Void)? = nil) {
        saveCandidate(
            defaultAction: defaultAction,
            auditEnabled: auditEnabled,
            rules: editableRules
        ) { err in
            completion?(err)
        }
    }

    private func saveCandidate(
        defaultAction: AgentPolicyDefault,
        auditEnabled: Bool,
        rules: [AgentPolicyRule],
        completion: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        guard !isSaving else {
            let msg = "A policy save is already in progress."
            saveError = msg
            completion(msg)
            return
        }
        guard let maxEntries = parseAuditMaxEntries() else {
            let msg = "Audit retention limit must be a whole number between \(AgentPolicyValidation.minAuditEntries) and \(AgentPolicyValidation.maxAuditEntries)."
            saveError = msg
            completion(msg)
            return
        }
        if let validationError = AgentPolicyValidation.validateSave(
            defaultAction: defaultAction,
            auditEnabled: auditEnabled,
            auditMaxEntries: maxEntries,
            rules: rules,
            lockedDefault: lockedDefault,
            fileDenyRuleCount: fileDenyRules.count
        ) {
            saveError = validationError
            completion(validationError)
            return
        }

        let payload = AgentPolicySavePayload(
            defaultAction: defaultAction,
            auditEnabled: auditEnabled,
            auditMaxEntries: maxEntries,
            rules: rules
        )
        isSaving = true
        saveError = nil
        savePolicyAsync(payload) { [weak self] err in
            guard let self else { return }
            self.isSaving = false
            if let err {
                self.saveError = err
                completion(err)
            } else {
                self.saveError = nil
                self.reload()
                completion(nil)
            }
        }
    }
}

// MARK: - SwiftUI Views

private enum PolicyRuleSheetMode: Identifiable {
    case add
    case edit(index: Int, rule: AgentPolicyRule)

    var id: String {
        switch self {
        case .add: return "add"
        case .edit(let index, _): return "edit:\(index)"
        }
    }
}

/// Settings > Agents > Permission Policy: declarative policy defaults, locked `config.toml` floor
/// + editable overlay rules, and live Permission Audit Log viewer.
@MainActor
struct PolicySettingsSection: View {
    let items: [SettingItem]
    @ObservedObject var store: SettingsStore

    @StateObject private var model = PolicySettingsViewModel()
    @ObservedObject private var auditFeed = PolicyAuditFeedStore.shared
    @Environment(\.settingsTheme) private var theme

    @State private var activeSheet: PolicyRuleSheetMode?
    @State private var pendingDeleteIndex: Int?
    @State private var confirmClearAudit = false

    private var defaultItem: SettingItem? { items.first { $0.key == "agents.policy.default" } }
    private var auditEnabledItem: SettingItem? { items.first { $0.key == "agents.policy.audit_enabled" } }
    private var auditMaxItem: SettingItem? { items.first { $0.key == "agents.policy.audit_max_entries" } }
    private var rulesItem: SettingItem? { items.first { $0.key == "agents.policy.rules" } }

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            policyDefaultsCard
            policyRulesCard
            auditLogCard
        }
        .onAppear {
            model.reload()
            if auditFeed.isSupported {
                auditFeed.refresh()
            }
        }
        .onChange(of: store.isDaemonConnected) { _, connected in
            if connected {
                model.reload()
                if auditFeed.isSupported {
                    auditFeed.refresh()
                }
            }
        }
        .onChange(of: store.doc?.overlayExists) { _, _ in
            model.reload()
        }
        .sheet(item: $activeSheet) { mode in
            switch mode {
            case .add:
                PolicyRuleEditorSheet(
                    existingIndex: nil,
                    initialRule: AgentPolicyRule(action: .allow),
                    model: model,
                    onDismiss: { activeSheet = nil }
                )
                .environment(\.settingsTheme, theme)
                .preferredColorScheme(theme.colorScheme)
            case .edit(let index, let rule):
                PolicyRuleEditorSheet(
                    existingIndex: index,
                    initialRule: rule,
                    model: model,
                    onDismiss: { activeSheet = nil }
                )
                .environment(\.settingsTheme, theme)
                .preferredColorScheme(theme.colorScheme)
            }
        }
        .alert(
            "Delete Policy Rule?",
            isPresented: Binding(
                get: { pendingDeleteIndex != nil },
                set: { if !$0 { pendingDeleteIndex = nil } }
            )
        ) {
            Button("Delete", role: .destructive) {
                if let idx = pendingDeleteIndex {
                    pendingDeleteIndex = nil
                    model.deleteRule(at: idx)
                }
            }
            Button("Cancel", role: .cancel) {
                pendingDeleteIndex = nil
            }
        } message: {
            Text("This removes the rule from settings.toml and reloads the daemon policy.")
        }
        .alert(
            "Clear Permission Audit Log?",
            isPresented: $confirmClearAudit
        ) {
            Button("Clear Log", role: .destructive) {
                auditFeed.clearLog()
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This permanently clears all recorded agent permission policy decisions on this daemon.")
        }
    }

    // MARK: Card 1 — Policy Defaults

    private var policyDefaultsCard: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("Permission Policy")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(theme.primaryText)
                if !store.query.isEmpty, let first = items.first {
                    Spacer()
                    Button {
                        store.selectSearchResult(first)
                    } label: {
                        Label("Show in \(store.doc?.label(ofSection: first.section) ?? first.section)",
                              systemImage: "arrow.right.circle")
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(theme.accent)
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.leading, 4)

            SettingsCard {
                VStack(alignment: .leading, spacing: 0) {
                    if let floor = model.lockedDefault {
                        HStack(spacing: 8) {
                            Image(systemName: "lock.fill")
                                .font(.caption)
                                .foregroundStyle(theme.warningOnSoft)
                            Text("config.toml enforces a minimum default of \(floor.title) (cannot be relaxed in Settings).")
                                .font(.system(size: 11.5))
                                .foregroundStyle(theme.primaryText)
                            Spacer()
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 9)
                        .background(theme.warningSoft)
                        ThemedHairline()
                    }

                    // Default fallback action
                    HStack(alignment: .center, spacing: 16) {
                        VStack(alignment: .leading, spacing: 2.5) {
                            HStack(spacing: 6) {
                                Text("Fallback default")
                                    .font(.system(size: 13))
                                    .foregroundStyle(theme.primaryText)
                                if model.lockedDefault != nil {
                                    Image(systemName: "lock.fill")
                                        .font(.caption2)
                                        .foregroundStyle(theme.secondaryText)
                                        .help("Minimum enforced by config.toml")
                                }
                            }
                            Text(model.defaultAction.summary)
                                .font(.system(size: 11.5))
                                .foregroundStyle(theme.secondaryText)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)

                        ThemedPopupPicker(title: model.defaultAction.title, accessibilityLabel: "Default action") {
                            Picker("Default action", selection: Binding(
                                get: { model.defaultAction },
                                set: { next in
                                    guard model.isDefaultAllowed(next) else { return }
                                    model.setDefaultAction(next)
                                }
                            )) {
                                ForEach(AgentPolicyDefault.allCases, id: \.self) { option in
                                    let allowed = model.isDefaultAllowed(option)
                                    Text(allowed ? option.title : "\(option.title) (locked by config.toml)")
                                        .tag(option)
                                        .disabled(!allowed)
                                }
                            }
                            .pickerStyle(.inline)
                            .labelsHidden()
                            .accessibilityLabel("Default action")
                        }
                        .disabled(model.isSaving)
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                    .id(defaultItem?.key ?? "agents.policy.default")
                    .settingSpotlight(isSpotlit: store.spotlightKey == "agents.policy.default", theme: theme)

                    ThemedHairline().padding(.leading, 14)

                    // Audit enabled
                    HStack(alignment: .center, spacing: 16) {
                        VStack(alignment: .leading, spacing: 2.5) {
                            Text("Record permission audit log")
                                .font(.system(size: 13))
                                .foregroundStyle(theme.primaryText)
                            Text("Log evaluated agent permission prompts and safety overrides on the local daemon.")
                                .font(.system(size: 11.5))
                                .foregroundStyle(theme.secondaryText)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)

                        Toggle("Record permission audit log", isOn: Binding(
                            get: { model.auditEnabled },
                            set: { model.setAuditEnabled($0) }
                        ))
                        .labelsHidden()
                        .toggleStyle(.switch)
                        .controlSize(.small)
                        .tint(theme.accent)
                        .accessibilityLabel("Record permission audit log")
                        .disabled(model.isSaving)
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                    .id(auditEnabledItem?.key ?? "agents.policy.audit_enabled")
                    .settingSpotlight(isSpotlit: store.spotlightKey == "agents.policy.audit_enabled", theme: theme)

                    ThemedHairline().padding(.leading, 14)

                    // Audit max entries
                    HStack(alignment: .center, spacing: 16) {
                        VStack(alignment: .leading, spacing: 2.5) {
                            Text("Audit log retention limit")
                                .font(.system(size: 13))
                                .foregroundStyle(theme.primaryText)
                            Text("Maximum entries kept in policy-audit.json (10–10,000).")
                                .font(.system(size: 11.5))
                                .foregroundStyle(theme.secondaryText)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)

                        HStack(spacing: 8) {
                            ThemedInputField(
                                placeholder: "1000",
                                text: $model.auditMaxEntriesText,
                                alignment: .trailing,
                                width: 84,
                                onSubmitAction: { model.commitAuditMaxEntries() }
                            )
                            Button("Apply") {
                                model.commitAuditMaxEntries()
                            }
                            .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                            .disabled(model.isSaving)
                        }
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                    .id(auditMaxItem?.key ?? "agents.policy.audit_max_entries")
                    .settingSpotlight(isSpotlit: store.spotlightKey == "agents.policy.audit_max_entries", theme: theme)

                    if let err = model.saveError ?? model.loadError {
                        ThemedHairline()
                        HStack(spacing: 8) {
                            Image(systemName: "exclamationmark.triangle.fill")
                                .font(.caption)
                                .foregroundStyle(theme.dangerOnSoft)
                            Text(err)
                                .font(.caption)
                                .foregroundStyle(theme.dangerOnSoft)
                                .textSelection(.enabled)
                            Spacer()
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 8)
                        .background(theme.dangerSoft)
                    }
                }
            }
        }
    }

    // MARK: Card 2 — Declarative Policy Rules

    private var policyRulesCard: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("Policy Rules")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(theme.primaryText)
                Spacer()
                Button {
                    activeSheet = .add
                } label: {
                    Label("Add Rule\u{2026}", systemImage: "plus")
                }
                .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
                .disabled(model.isSaving || model.fileDenyRules.count + model.editableRules.count >= AgentPolicyValidation.maxRules)
            }
            .padding(.leading, 4)

            SettingsCard {
                VStack(alignment: .leading, spacing: 0) {
                    if !model.fileDenyRuleEntries.isEmpty {
                        ForEach(Array(model.fileDenyRuleEntries.enumerated()), id: \.element.id) { index, entry in
                            if index > 0 {
                                ThemedHairline().padding(.leading, 14)
                            }
                            PolicyRuleRowView(
                                rule: entry.rule,
                                orderLabel: "Floor \(index + 1)",
                                isLockedFloor: true,
                                canMoveUp: false,
                                canMoveDown: false,
                                isSaving: model.isSaving,
                                onMoveUp: {},
                                onMoveDown: {},
                                onEdit: {},
                                onDelete: {}
                            )
                        }
                        if !model.editableRuleEntries.isEmpty {
                            ThemedHairline()
                        }
                    }

                    if model.editableRuleEntries.isEmpty {
                        HStack(spacing: 10) {
                            Text(
                                model.fileDenyRuleEntries.isEmpty
                                    ? "No policy rules configured. Unmatched prompts follow the fallback default (\(model.defaultAction.title))."
                                    : "No additional rules in settings.toml. Locked config.toml deny rules evaluate first."
                            )
                            .font(.system(size: 12.5))
                            .foregroundStyle(theme.secondaryText)
                            Spacer()
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 12)
                    } else {
                        ForEach(Array(model.editableRuleEntries.enumerated()), id: \.element.id) { index, entry in
                            if index > 0 {
                                ThemedHairline().padding(.leading, 14)
                            }
                            PolicyRuleRowView(
                                rule: entry.rule,
                                orderLabel: "#\(index + 1)",
                                isLockedFloor: false,
                                canMoveUp: index > 0,
                                canMoveDown: index + 1 < model.editableRuleEntries.count,
                                isSaving: model.isSaving,
                                onMoveUp: { model.moveRule(from: index, to: index - 1) },
                                onMoveDown: { model.moveRule(from: index, to: index + 1) },
                                onEdit: { activeSheet = .edit(index: index, rule: entry.rule) },
                                onDelete: { pendingDeleteIndex = index }
                            )
                        }
                    }
                }
            }
            .id(rulesItem?.key ?? "agents.policy.rules")
            .settingSpotlight(isSpotlit: store.spotlightKey == "agents.policy.rules", theme: theme)
        }
    }

    // MARK: Card 3 — Live Audit Log Viewer

    private var auditLogCard: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Text("Permission Audit Log")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(theme.primaryText)
                if auditFeed.isLoading || auditFeed.isClearing {
                    ProgressView().controlSize(.mini)
                }
                Spacer()
                Button("Refresh") {
                    auditFeed.refresh()
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                .disabled(!auditFeed.isSupported || auditFeed.isLoading || auditFeed.isClearing)

                Button("Clear Log\u{2026}") {
                    confirmClearAudit = true
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .destructive))
                .disabled(!auditFeed.isSupported || auditFeed.entries.isEmpty || auditFeed.isClearing)
            }
            .padding(.leading, 4)

            SettingsCard {
                VStack(alignment: .leading, spacing: 0) {
                    // Filter bar
                    HStack(spacing: 10) {
                        ThemedPopupPicker(title: auditFeed.decisionFilter?.title ?? "All Decisions", accessibilityLabel: "Filter audit decisions") {
                            Picker("Filter audit decisions", selection: Binding(
                                get: { auditFeed.decisionFilter },
                                set: { next in
                                    auditFeed.decisionFilter = next
                                    if auditFeed.isSupported { auditFeed.refresh() }
                                }
                            )) {
                                Text("All Decisions").tag(PolicyDecisionKind?.none)
                                Divider()
                                ForEach(PolicyDecisionKind.allCases, id: \.self) { kind in
                                    Text(kind.title).tag(PolicyDecisionKind?.some(kind))
                                }
                            }
                            .pickerStyle(.inline)
                            .labelsHidden()
                            .accessibilityLabel("Filter audit decisions")
                        }

                        ThemedInputField(
                            placeholder: "Filter by agent, tool, command, pane\u{2026}",
                            text: $auditFeed.searchText
                        )

                        if !auditFeed.searchText.isEmpty {
                            Button {
                                auditFeed.searchText = ""
                            } label: {
                                Image(systemName: "xmark.circle.fill")
                                    .foregroundStyle(theme.secondaryText)
                            }
                            .buttonStyle(.plain)
                            .accessibilityLabel("Clear audit filter")
                            .help("Clear audit filter")
                        }
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)

                    ThemedHairline()

                    if let err = auditFeed.errorMessage {
                        HStack(spacing: 8) {
                            Image(systemName: "info.circle")
                                .foregroundStyle(theme.secondaryText)
                            Text(err)
                                .font(.system(size: 12))
                                .foregroundStyle(theme.secondaryText)
                            Spacer()
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 12)
                    } else if !auditFeed.isSupported {
                        HStack(spacing: 8) {
                            Image(systemName: "bolt.slash")
                                .foregroundStyle(theme.secondaryText)
                            Text(
                                store.isDaemonConnected
                                    ? "The running daemon does not support agent policy auditing yet. Restart or upgrade thurmd."
                                    : "Connect to the local daemon to view live permission audit decisions."
                            )
                            .font(.system(size: 12))
                            .foregroundStyle(theme.secondaryText)
                            Spacer()
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 12)
                    } else if auditFeed.filteredEntries.isEmpty {
                        HStack(spacing: 8) {
                            Text(
                                auditFeed.entries.isEmpty
                                    ? "No permission policy decisions recorded yet."
                                    : "No audit entries match the current filter."
                            )
                            .font(.system(size: 12.5))
                            .foregroundStyle(theme.secondaryText)
                            Spacer()
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 14)
                    } else {
                        ScrollView {
                            LazyVStack(alignment: .leading, spacing: 0) {
                                ForEach(Array(auditFeed.filteredEntries.enumerated()), id: \.element.id) { index, entry in
                                    if index > 0 {
                                        ThemedHairline().padding(.leading, 14)
                                    }
                                    PolicyAuditRowView(entry: entry)
                                }
                            }
                        }
                        .frame(minHeight: 150, maxHeight: 300)
                    }
                }
            }
        }
    }
}

// MARK: - Rule Row & Editor Sheet

@MainActor
private struct PolicyRuleRowView: View {
    let rule: AgentPolicyRule
    let orderLabel: String
    let isLockedFloor: Bool
    let canMoveUp: Bool
    let canMoveDown: Bool
    let isSaving: Bool
    let onMoveUp: () -> Void
    let onMoveDown: () -> Void
    let onEdit: () -> Void
    let onDelete: () -> Void

    @Environment(\.settingsTheme) private var theme

    var body: some View {
        HStack(alignment: .center, spacing: 12) {
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    if isLockedFloor {
                        Image(systemName: "lock.fill")
                            .font(.caption2)
                            .foregroundStyle(theme.warningOnSoft)
                    }
                    Text(orderLabel)
                        .font(.caption2.monospaced().weight(.semibold))
                        .foregroundStyle(theme.tertiaryText)
                    PolicyDecisionBadge(title: rule.action.title, kind: PolicyDecisionKind(rawValue: rule.action.rawValue) ?? .ask)
                    Text(rule.name.isEmpty ? "Unnamed rule" : rule.name)
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(theme.primaryText)
                        .lineLimit(1)
                    if isLockedFloor {
                        Text("config.toml floor")
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(theme.warningOnSoft)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 1.5)
                            .background(theme.warningSoft, in: Capsule())
                    }
                }

                Text(rule.selectorSummary)
                    .font(.system(size: 11.5, design: .monospaced))
                    .foregroundStyle(theme.secondaryText)
                    .lineLimit(2)

                if !rule.optInBadges.isEmpty {
                    HStack(spacing: 5) {
                        ForEach(rule.optInBadges, id: \.self) { badge in
                            Text(badge)
                                .font(.caption2.weight(.medium))
                                .foregroundStyle(rule.hasDangerousAllowOptIn ? theme.dangerOnSoft : theme.secondaryText)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 1.5)
                                .background(
                                    (rule.hasDangerousAllowOptIn ? theme.dangerSoft : theme.controlFill),
                                    in: Capsule()
                                )
                        }
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)

            if !isLockedFloor {
                HStack(spacing: 4) {
                    Button { onMoveUp() } label: {
                        Image(systemName: "chevron.up")
                            .font(.caption.weight(.semibold))
                            .frame(width: 24, height: 24)
                    }
                    .buttonStyle(.plain)
                    .disabled(isSaving || !canMoveUp)
                    .accessibilityLabel(SettingsAccessibility.movePolicyRuleUpLabel(ruleName: rule.name, orderLabel: orderLabel))
                    .help("Move rule up")

                    Button { onMoveDown() } label: {
                        Image(systemName: "chevron.down")
                            .font(.caption.weight(.semibold))
                            .frame(width: 24, height: 24)
                    }
                    .buttonStyle(.plain)
                    .disabled(isSaving || !canMoveDown)
                    .accessibilityLabel(SettingsAccessibility.movePolicyRuleDownLabel(ruleName: rule.name, orderLabel: orderLabel))
                    .help("Move rule down")

                    Button("Edit") { onEdit() }
                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                        .disabled(isSaving)
                        .accessibilityLabel(SettingsAccessibility.editPolicyRuleLabel(ruleName: rule.name, orderLabel: orderLabel))

                    Button { onDelete() } label: {
                        Image(systemName: "trash")
                            .font(.caption.weight(.medium))
                            .foregroundStyle(theme.dangerOnSoft)
                            .frame(width: 24, height: 24)
                    }
                    .buttonStyle(.plain)
                    .disabled(isSaving)
                    .accessibilityLabel(SettingsAccessibility.deletePolicyRuleLabel(ruleName: rule.name, orderLabel: orderLabel))
                    .help("Delete rule")
                }
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }
}

@MainActor
private struct PolicyRuleEditorSheet: View {
    let existingIndex: Int?
    @ObservedObject var model: PolicySettingsViewModel
    let onDismiss: () -> Void

    @Environment(\.settingsTheme) private var theme

    @State private var name: String
    @State private var action: AgentPolicyAction
    @State private var agentsText: String
    @State private var toolsText: String
    @State private var commandGlob: String
    @State private var commandRegex: String
    @State private var pathGlob: String
    @State private var workspace: String
    @State private var repo: String
    @State private var withinRepoMode: Int // 0 = default, 1 = true, 2 = false
    @State private var allowOutsideRepo: Bool
    @State private var allowShellOperators: Bool
    @State private var allowDestructive: Bool
    @State private var errorMessage: String?

    init(
        existingIndex: Int?,
        initialRule: AgentPolicyRule,
        model: PolicySettingsViewModel,
        onDismiss: @escaping () -> Void
    ) {
        self.existingIndex = existingIndex
        self.model = model
        self.onDismiss = onDismiss
        _name = State(initialValue: initialRule.name)
        _action = State(initialValue: initialRule.action)
        _agentsText = State(initialValue: initialRule.agents.joined(separator: ", "))
        _toolsText = State(initialValue: initialRule.tools.joined(separator: ", "))
        _commandGlob = State(initialValue: initialRule.commandGlob ?? "")
        _commandRegex = State(initialValue: initialRule.commandRegex ?? "")
        _pathGlob = State(initialValue: initialRule.pathGlob ?? "")
        _workspace = State(initialValue: initialRule.workspace ?? "")
        _repo = State(initialValue: initialRule.repo ?? "")
        let mode: Int
        switch initialRule.withinRepo {
        case .some(true): mode = 1
        case .some(false): mode = 2
        case .none: mode = 0
        }
        _withinRepoMode = State(initialValue: mode)
        _allowOutsideRepo = State(initialValue: initialRule.allowOutsideRepo)
        _allowShellOperators = State(initialValue: initialRule.allowShellOperators)
        _allowDestructive = State(initialValue: initialRule.allowDestructive)
    }

    private func buildRule() -> AgentPolicyRule {
        let withinRepo: Bool?
        switch withinRepoMode {
        case 1: withinRepo = true
        case 2: withinRepo = false
        default: withinRepo = nil
        }
        return AgentPolicyRule(
            name: name.trimmingCharacters(in: .whitespacesAndNewlines),
            action: action,
            agents: SettingList.parse(agentsText),
            tools: SettingList.parse(toolsText),
            commandGlob: AgentPolicyValidation.normalizeOptionalPattern(commandGlob),
            commandRegex: AgentPolicyValidation.normalizeOptionalPattern(commandRegex),
            pathGlob: AgentPolicyValidation.normalizeOptionalPattern(pathGlob),
            workspace: AgentPolicyValidation.normalizeOptionalPattern(workspace),
            repo: AgentPolicyValidation.normalizeOptionalPattern(repo),
            withinRepo: withinRepo,
            allowOutsideRepo: allowOutsideRepo,
            allowShellOperators: allowShellOperators,
            allowDestructive: allowDestructive
        )
    }

    private var hasDangerousOptIn: Bool {
        action == .allow && (allowOutsideRepo || allowShellOperators || allowDestructive)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text(existingIndex == nil ? "Add Policy Rule" : "Edit Policy Rule")
                    .font(.headline)
                    .foregroundStyle(theme.primaryText)
                Spacer()
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 14)

            ThemedHairline()

            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    fieldRow("Name") {
                        ThemedInputField(placeholder: "e.g. allow-cargo-tests", text: $name)
                    }

                    fieldRow("Action") {
                        ThemedPopupPicker(title: action.title, accessibilityLabel: "Action") {
                            Picker("Action", selection: $action) {
                                ForEach(AgentPolicyAction.allCases, id: \.self) { choice in
                                    Text(choice.title).tag(choice)
                                }
                            }
                            .pickerStyle(.inline)
                            .labelsHidden()
                            .accessibilityLabel("Action")
                        }
                    }

                    fieldRow("Agents") {
                        ThemedInputField(placeholder: "Comma-separated (e.g. claude, codex)", text: $agentsText)
                    }

                    fieldRow("Tools") {
                        ThemedInputField(placeholder: "Comma-separated globs (e.g. Bash, Edit, Read)", text: $toolsText)
                    }

                    fieldRow("Command Glob") {
                        ThemedInputField(placeholder: "e.g. cargo test*", text: $commandGlob)
                    }

                    fieldRow("Command Regex") {
                        ThemedInputField(placeholder: "e.g. ^git (status|diff)$", text: $commandRegex)
                    }

                    fieldRow("Path Glob") {
                        ThemedInputField(placeholder: "e.g. src/** or *.rs", text: $pathGlob)
                    }

                    fieldRow("Workspace") {
                        ThemedInputField(placeholder: "Optional workspace glob", text: $workspace)
                    }

                    fieldRow("Repo") {
                        ThemedInputField(placeholder: "Optional repository name glob", text: $repo)
                    }

                    fieldRow("Within Repo") {
                        ThemedPopupPicker(
                            title: withinRepoMode == 1 ? "Required (true)" : (withinRepoMode == 2 ? "Not required (false)" : "Default (true for Allow)"),
                            accessibilityLabel: "Within Repo"
                        ) {
                            Picker("Within Repo", selection: $withinRepoMode) {
                                Text("Default (true for Allow)").tag(0)
                                Text("Required (true)").tag(1)
                                Text("Not required (false)").tag(2)
                            }
                            .pickerStyle(.inline)
                            .labelsHidden()
                            .accessibilityLabel("Within Repo")
                        }
                    }

                    VStack(alignment: .leading, spacing: 8) {
                        Text("Safety Opt-Ins")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(theme.secondaryText)

                        Toggle("Allow outside repo", isOn: $allowOutsideRepo)
                            .toggleStyle(.checkbox)
                            .disabled(withinRepoMode == 1)
                            .onChange(of: withinRepoMode) { _, newMode in
                                if newMode == 1 { allowOutsideRepo = false }
                            }
                        Toggle("Allow shell operators (&&, |, ;, >, $())", isOn: $allowShellOperators)
                            .toggleStyle(.checkbox)
                        Toggle("Allow destructive commands (rm -rf, sudo, git reset --hard)", isOn: $allowDestructive)
                            .toggleStyle(.checkbox)

                        if hasDangerousOptIn {
                            HStack(spacing: 8) {
                                Image(systemName: "exclamationmark.triangle.fill")
                                    .foregroundStyle(theme.warningOnSoft)
                                Text("Allow rules with outside-repo, shell-operator, or destructive opt-ins bypass default safety guardrails.")
                                    .font(.caption)
                                    .foregroundStyle(theme.primaryText)
                            }
                            .padding(9)
                            .background(theme.warningSoft, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        }
                    }
                    .padding(.top, 4)

                    if let errorMessage {
                        HStack(spacing: 8) {
                            Image(systemName: "exclamationmark.triangle.fill")
                                .foregroundStyle(theme.dangerOnSoft)
                            Text(errorMessage)
                                .font(.caption)
                                .foregroundStyle(theme.dangerOnSoft)
                                .textSelection(.enabled)
                        }
                        .padding(9)
                        .background(theme.dangerSoft, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    }
                }
                .padding(20)
            }

            ThemedHairline()

            HStack {
                Spacer()
                Button("Cancel") { onDismiss() }
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                    .keyboardShortcut(.cancelAction)
                Button(model.isSaving ? "Saving\u{2026}" : "Save Rule") {
                    submit()
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                .disabled(model.isSaving)
                .keyboardShortcut(.defaultAction)
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 12)
        }
        .frame(width: 520, height: 560)
        .background(theme.windowBackground)
        .foregroundStyle(theme.primaryText)
    }

    @ViewBuilder
    private func fieldRow<Content: View>(_ label: String, @ViewBuilder content: () -> Content) -> some View {
        HStack(alignment: .center, spacing: 12) {
            Text(label)
                .font(.system(size: 12.5, weight: .medium))
                .foregroundStyle(theme.secondaryText)
                .frame(width: 118, alignment: .trailing)
            content()
                .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func submit() {
        let candidate = buildRule()
        let idx = existingIndex ?? model.editableRules.count
        if let err = AgentPolicyValidation.validateRule(candidate, index: idx) {
            errorMessage = err
            return
        }
        errorMessage = nil
        if let existingIndex {
            model.updateRule(at: existingIndex, rule: candidate) { err in
                if let err {
                    errorMessage = err
                } else {
                    onDismiss()
                }
            }
        } else {
            model.addRule(candidate) { err in
                if let err {
                    errorMessage = err
                } else {
                    onDismiss()
                }
            }
        }
    }
}

// MARK: - Audit Row & Badges

@MainActor
private struct PolicyAuditRowView: View {
    let entry: PolicyAuditEntry
    @Environment(\.settingsTheme) private var theme

    private static let timeFormatter: DateFormatter = {
        let fmt = DateFormatter()
        fmt.dateStyle = .none
        fmt.timeStyle = .medium
        return fmt
    }()

    private var formattedTime: String {
        let date = Date(timeIntervalSince1970: TimeInterval(entry.timestampMs) / 1000.0)
        return Self.timeFormatter.string(from: date)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                PolicyDecisionBadge(title: entry.decision.title, kind: entry.decision)
                if entry.escalated {
                    Text("ESCALATED")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(theme.dangerOnSoft)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 1.5)
                        .background(theme.dangerSoft, in: Capsule())
                }
                Text(entry.sanitizedAgent.isEmpty ? "agent" : entry.sanitizedAgent)
                    .font(.system(size: 12.5, weight: .medium))
                    .foregroundStyle(theme.primaryText)
                if let tool = entry.sanitizedTool {
                    Text(tool)
                        .font(.system(size: 11.5, design: .monospaced))
                        .foregroundStyle(theme.secondaryText)
                }
                Text("pane #\(entry.pane)")
                    .font(.caption2.monospaced())
                    .foregroundStyle(theme.tertiaryText)
                Spacer()
                Text(formattedTime)
                    .font(.caption2.monospaced())
                    .foregroundStyle(theme.tertiaryText)
            }

            if let request = entry.sanitizedVerbatimRequest {
                Text(request)
                    .font(.system(size: 11.5, design: .monospaced))
                    .foregroundStyle(theme.primaryText)
                    .lineLimit(2)
                    .textSelection(.enabled)
            }

            if entry.sanitizedRuleName != nil || entry.sanitizedSafetyOverride != nil || entry.sanitizedWorkspace != nil {
                HStack(spacing: 6) {
                    if let rule = entry.sanitizedRuleName {
                        Text("rule: \(rule)")
                            .font(.caption2)
                            .foregroundStyle(theme.secondaryText)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 1.5)
                            .background(theme.controlFill, in: Capsule())
                    }
                    if let safety = entry.sanitizedSafetyOverride {
                        Text("override: \(safety)")
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(theme.warningOnSoft)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 1.5)
                            .background(theme.warningSoft, in: Capsule())
                    }
                    if let ws = entry.sanitizedWorkspace {
                        Text("workspace: \(ws)")
                            .font(.caption2)
                            .foregroundStyle(theme.tertiaryText)
                    }
                }
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 9)
    }
}

@MainActor
private struct PolicyDecisionBadge: View {
    let title: String
    let kind: PolicyDecisionKind
    @Environment(\.settingsTheme) private var theme

    private var foreground: Color {
        switch kind {
        case .allow: return theme.success
        case .deny: return theme.dangerOnSoft
        case .escalate: return theme.warningOnSoft
        case .ask: return theme.accentOnSoft
        }
    }

    private var background: Color {
        switch kind {
        case .allow: return theme.success.opacity(0.14)
        case .deny: return theme.dangerSoft
        case .escalate: return theme.warningSoft
        case .ask: return theme.accentSoft
        }
    }

    var body: some View {
        Text(title.uppercased())
            .font(.caption2.weight(.semibold))
            .foregroundStyle(foreground)
            .padding(.horizontal, 6)
            .padding(.vertical, 1.5)
            .background(background, in: Capsule())
    }
}
