import AppIntents
import Foundation

// MARK: - Testable Bridge Reference

@MainActor
enum AppIntentsBridge {
    nonisolated static let maxQueryResults = 128

    static var bridge: AutomationBridge = .shared
    static var isSessionReady: @MainActor () -> Bool = { SessionManager.shared.sessionReady }
    static var sessionWaitTimeout: Duration = .seconds(3)

    static func awaitSessionReady(
        timeout: Duration? = nil,
        pollInterval: Duration = .milliseconds(50)
    ) async {
        let limit = timeout ?? sessionWaitTimeout
        if isSessionReady() { return }
        guard limit > .zero else { return }
        let deadline = ContinuousClock.now + limit
        while !isSessionReady(), ContinuousClock.now < deadline {
            let remaining = deadline - ContinuousClock.now
            let step = remaining < pollInterval ? remaining : pollInterval
            if step <= .zero { break }
            try? await Task.sleep(for: step)
        }
    }
}

// MARK: - Entities

struct WorkspaceEntity: AppEntity, Sendable, Hashable {
    static let typeDisplayRepresentation: TypeDisplayRepresentation = "Workspace"
    static let defaultQuery = WorkspaceEntityQuery()

    let id: String
    let name: String
    let host: String
    let tabCount: Int
    let isShown: Bool

    init(id: String, name: String, host: String, tabCount: Int = 0, isShown: Bool = false) {
        self.id = id
        self.name = name
        self.host = host
        self.tabCount = tabCount
        self.isShown = isShown
    }

    init(snapshot: AutomationWorkspaceSnapshot) {
        self.id = String(snapshot.id)
        self.name = snapshot.name
        self.host = snapshot.host
        self.tabCount = snapshot.tabCount
        self.isShown = snapshot.isShown
    }

    var displayRepresentation: DisplayRepresentation {
        let safeName = AutomationValidation.sanitizeDisplayLabel(name, maxScalars: 64)
        let title = safeName.isEmpty ? "Workspace \(id)" : safeName
        let subtitleText = host == localHost ? "This Mac" : AutomationValidation.sanitizeDisplayLabel(host, maxScalars: 48)
        return DisplayRepresentation(
            title: "\(title)",
            subtitle: "\(subtitleText)"
        )
    }
}

struct WorkspaceEntityQuery: EntityQuery, Sendable {
    func entities(for identifiers: [WorkspaceEntity.ID]) async throws -> [WorkspaceEntity] {
        let wanted = Set(identifiers.prefix(AppIntentsBridge.maxQueryResults))
        return await MainActor.run {
            let matched = AppIntentsBridge.bridge.listWorkspaces()
                .map(WorkspaceEntity.init(snapshot:))
                .filter { wanted.contains($0.id) || wanted.contains($0.name) }
            return Array(matched.prefix(AppIntentsBridge.maxQueryResults))
        }
    }

    func suggestedEntities() async throws -> [WorkspaceEntity] {
        await MainActor.run {
            Array(
                AppIntentsBridge.bridge.listWorkspaces()
                    .prefix(AppIntentsBridge.maxQueryResults)
                    .map(WorkspaceEntity.init(snapshot:))
            )
        }
    }
}

struct RemoteHostEntity: AppEntity, Sendable, Hashable {
    static let typeDisplayRepresentation: TypeDisplayRepresentation = "Remote Host"
    static let defaultQuery = RemoteHostEntityQuery()

    let id: String
    let name: String
    let connected: Bool
    let phase: String

    init(id: String, name: String, connected: Bool = false, phase: String = "disconnected") {
        self.id = id
        self.name = name
        self.connected = connected
        self.phase = phase
    }

    init(snapshot: AutomationRemoteHostSnapshot) {
        self.id = snapshot.name
        self.name = snapshot.name
        self.connected = snapshot.connected
        self.phase = snapshot.phase
    }

    var displayRepresentation: DisplayRepresentation {
        let safeName = AutomationValidation.sanitizeDisplayLabel(name, maxScalars: 48)
        let state = connected ? "Connected" : AutomationValidation.sanitizeDisplayLabel(phase, maxScalars: 32)
        return DisplayRepresentation(
            title: "\(safeName.isEmpty ? id : safeName)",
            subtitle: "\(state)"
        )
    }
}

struct RemoteHostEntityQuery: EntityQuery, Sendable {
    func entities(for identifiers: [RemoteHostEntity.ID]) async throws -> [RemoteHostEntity] {
        let wanted = Set(identifiers.prefix(AppIntentsBridge.maxQueryResults))
        return await MainActor.run {
            let matched = AppIntentsBridge.bridge.listRemoteHosts()
                .map(RemoteHostEntity.init(snapshot:))
                .filter { wanted.contains($0.id) }
            return Array(matched.prefix(AppIntentsBridge.maxQueryResults))
        }
    }

    func suggestedEntities() async throws -> [RemoteHostEntity] {
        await MainActor.run {
            Array(
                AppIntentsBridge.bridge.listRemoteHosts()
                    .prefix(AppIntentsBridge.maxQueryResults)
                    .map(RemoteHostEntity.init(snapshot:))
            )
        }
    }
}

struct PaneEntity: AppEntity, Sendable, Hashable {
    static let typeDisplayRepresentation: TypeDisplayRepresentation = "Terminal Pane"
    static let defaultQuery = PaneEntityQuery()

    let id: String
    let title: String
    let host: String
    let paneID: UInt64
    let isAlive: Bool

    init(id: String, title: String, host: String, paneID: UInt64, isAlive: Bool = true) {
        self.id = id
        self.title = title
        self.host = host
        self.paneID = paneID
        self.isAlive = isAlive
    }

    init(snapshot: AutomationPaneSnapshot) {
        self.id = snapshot.id
        self.title = snapshot.title
        self.host = snapshot.host
        self.paneID = snapshot.paneID
        self.isAlive = snapshot.isAlive
    }

    var displayRepresentation: DisplayRepresentation {
        let safeTitle = AutomationValidation.sanitizeDisplayLabel(title, maxScalars: 64)
        let label = safeTitle.isEmpty ? "Pane \(paneID)" : safeTitle
        let hostLabel = host == localHost ? "This Mac" : AutomationValidation.sanitizeDisplayLabel(host, maxScalars: 48)
        return DisplayRepresentation(
            title: "\(label)",
            subtitle: "\(hostLabel) · \(paneID)"
        )
    }
}

struct PaneEntityQuery: EntityQuery, Sendable {
    func entities(for identifiers: [PaneEntity.ID]) async throws -> [PaneEntity] {
        let wanted = Set(identifiers.prefix(AppIntentsBridge.maxQueryResults))
        return await MainActor.run {
            let matched = AppIntentsBridge.bridge.listPanes()
                .map(PaneEntity.init(snapshot:))
                .filter { wanted.contains($0.id) }
            return Array(matched.prefix(AppIntentsBridge.maxQueryResults))
        }
    }

    func suggestedEntities() async throws -> [PaneEntity] {
        await MainActor.run {
            Array(
                AppIntentsBridge.bridge.listPanes()
                    .prefix(AppIntentsBridge.maxQueryResults)
                    .map(PaneEntity.init(snapshot:))
            )
        }
    }
}

struct ThurmActionEntity: AppEntity, Sendable, Hashable {
    static let typeDisplayRepresentation: TypeDisplayRepresentation = "Thurm Action"
    static let defaultQuery = ThurmActionEntityQuery()

    let id: String
    let name: String
    let title: String
    let category: String
    let host: String

    init(id: String, name: String, title: String? = nil, category: String = "", host: String = localHost) {
        self.id = id
        self.name = name
        self.title = title ?? name
        self.category = category
        self.host = host
    }

    init(snapshot: AutomationActionSnapshot) {
        self.id = snapshot.id
        self.name = snapshot.name
        self.title = snapshot.title
        self.category = snapshot.category
        self.host = snapshot.host
    }

    var displayRepresentation: DisplayRepresentation {
        let safeTitle = AutomationValidation.sanitizeDisplayLabel(title, maxScalars: 64)
        let safeCategory = AutomationValidation.sanitizeDisplayLabel(category, maxScalars: 32)
        return DisplayRepresentation(
            title: "\(safeTitle.isEmpty ? name : safeTitle)",
            subtitle: safeCategory.isEmpty ? nil : "\(safeCategory)"
        )
    }
}

struct ThurmActionEntityQuery: EntityQuery, Sendable {
    func entities(for identifiers: [ThurmActionEntity.ID]) async throws -> [ThurmActionEntity] {
        let wanted = Set(identifiers.prefix(AppIntentsBridge.maxQueryResults))
        return await MainActor.run {
            let matched = AppIntentsBridge.bridge.listActions()
                .map(ThurmActionEntity.init(snapshot:))
                .filter { wanted.contains($0.id) || wanted.contains($0.name) }
            return Array(matched.prefix(AppIntentsBridge.maxQueryResults))
        }
    }

    func suggestedEntities() async throws -> [ThurmActionEntity] {
        await MainActor.run {
            Array(
                AppIntentsBridge.bridge.listActions()
                    .prefix(AppIntentsBridge.maxQueryResults)
                    .map(ThurmActionEntity.init(snapshot:))
            )
        }
    }
}

// MARK: - App Intents

struct OpenDirectoryInThurmIntent: AppIntent, Sendable {
    static let title: LocalizedStringResource = "Open Folder in Thurm"
    static let description = IntentDescription("Opens a new Thurm tab or window in the selected folder.")
    static let openAppWhenRun: Bool = true

    @Parameter(title: "Folder", supportedTypeIdentifiers: ["public.folder", "public.item"])
    var directory: IntentFile

    @Parameter(title: "Open in New Window", default: false)
    var openInNewWindow: Bool

    init() {}

    init(directory: IntentFile, openInNewWindow: Bool = false) {
        self.directory = directory
        self.openInNewWindow = openInNewWindow
    }

    func perform() async throws -> some IntentResult {
        guard let url = directory.fileURL else {
            throw AutomationError.invalidPath("Folder has no local file URL")
        }
        await AppIntentsBridge.awaitSessionReady()
        try await MainActor.run {
            _ = try AppIntentsBridge.bridge.openFinderURLs(
                [url],
                newWindow: openInNewWindow,
                activate: true
            )
        }
        return .result()
    }
}

struct SwitchWorkspaceIntent: AppIntent, Sendable {
    static let title: LocalizedStringResource = "Switch Thurm Workspace"
    static let description = IntentDescription("Switches Thurm to the chosen workspace.")
    static let openAppWhenRun: Bool = true

    @Parameter(title: "Workspace")
    var workspace: WorkspaceEntity

    init() {}

    init(workspace: WorkspaceEntity) {
        self.workspace = workspace
    }

    func perform() async throws -> some IntentResult {
        let name = workspace.name
        await AppIntentsBridge.awaitSessionReady()
        try await MainActor.run {
            try AppIntentsBridge.bridge.switchWorkspace(named: name, activate: true)
        }
        return .result()
    }
}

struct ConnectRemoteHostIntent: AppIntent, Sendable {
    static let title: LocalizedStringResource = "Connect to Remote Host in Thurm"
    static let description = IntentDescription("Opens or focuses a terminal session on a configured remote host.")
    static let openAppWhenRun: Bool = true

    @Parameter(title: "Remote Host")
    var host: RemoteHostEntity

    @Parameter(title: "Open New Tab", default: false)
    var openNewTab: Bool

    init() {}

    init(host: RemoteHostEntity, openNewTab: Bool = false) {
        self.host = host
        self.openNewTab = openNewTab
    }

    func perform() async throws -> some IntentResult {
        let hostName = host.name
        let createTab = openNewTab
        await AppIntentsBridge.awaitSessionReady()
        try await MainActor.run {
            try AppIntentsBridge.bridge.connectRemoteHost(
                named: hostName,
                openNewTab: createTab,
                activate: true
            )
        }
        return .result()
    }
}

struct FocusPaneIntent: AppIntent, Sendable {
    static let title: LocalizedStringResource = "Focus Thurm Pane"
    static let description = IntentDescription("Brings a specific Thurm terminal pane to the front.")
    static let openAppWhenRun: Bool = true

    @Parameter(title: "Pane")
    var pane: PaneEntity

    init() {}

    init(pane: PaneEntity) {
        self.pane = pane
    }

    func perform() async throws -> some IntentResult {
        let paneID = pane.id
        await AppIntentsBridge.awaitSessionReady()
        try await MainActor.run {
            try AppIntentsBridge.bridge.focusPane(identifiedBy: paneID, activate: true)
        }
        return .result()
    }
}

struct RunThurmActionIntent: AppIntent, Sendable {
    static let title: LocalizedStringResource = "Run Thurm Action"
    static let description = IntentDescription("Triggers a registered Thurm or Lua extension action.")
    static let openAppWhenRun: Bool = false

    @Parameter(title: "Action")
    var action: ThurmActionEntity

    init() {}

    init(action: ThurmActionEntity) {
        self.action = action
    }

    init(actionID: String, host: String = localHost) {
        self.action = ThurmActionEntity(id: "\(host):\(actionID)", name: actionID, host: host)
    }

    func perform() async throws -> some IntentResult {
        let name = action.name
        let host = action.host
        await AppIntentsBridge.awaitSessionReady()
        try await MainActor.run {
            try AppIntentsBridge.bridge.performAction(named: name, onHost: host)
        }
        return .result()
    }
}

// MARK: - Shortcuts Provider

struct ThurmShortcutsProvider: AppShortcutsProvider {
    static var shortcutTileColor: ShortcutTileColor { .navy }

    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: OpenDirectoryInThurmIntent(),
            phrases: [
                "Open folder in \(.applicationName)",
                "Open terminal here in \(.applicationName)",
            ],
            shortTitle: "Open Folder",
            systemImageName: "folder.badge.plus"
        )
        AppShortcut(
            intent: SwitchWorkspaceIntent(),
            phrases: [
                "Switch workspace in \(.applicationName)",
            ],
            shortTitle: "Switch Workspace",
            systemImageName: "rectangle.stack"
        )
        AppShortcut(
            intent: ConnectRemoteHostIntent(),
            phrases: [
                "Connect to remote host in \(.applicationName)",
            ],
            shortTitle: "Connect Remote Host",
            systemImageName: "network"
        )
        AppShortcut(
            intent: FocusPaneIntent(),
            phrases: [
                "Focus pane in \(.applicationName)",
            ],
            shortTitle: "Focus Pane",
            systemImageName: "terminal"
        )
        AppShortcut(
            intent: RunThurmActionIntent(),
            phrases: [
                "Run action in \(.applicationName)",
            ],
            shortTitle: "Run Action",
            systemImageName: "bolt.circle"
        )
    }
}
