import AppKit
import Foundation

// MARK: - Snapshots & Errors

struct AutomationWindowSnapshot: Identifiable, Hashable, Sendable {
    let id: UInt64
    let title: String
    let host: HostId
    let workspaceID: UInt64
    let workspaceName: String
    let tabCount: Int
    let focusedPane: PaneKey
    let paneKeys: [PaneKey]
}

struct AutomationWorkspaceSnapshot: Identifiable, Hashable, Sendable {
    let id: UInt64
    let name: String
    let host: HostId
    let isRemote: Bool
    let isShown: Bool
    let tabCount: Int
    let lastActive: Date
}

struct AutomationPaneSnapshot: Identifiable, Hashable, Sendable {
    let key: PaneKey
    let title: String
    let cwd: String?
    let isAlive: Bool
    let active: Bool
    let workspaceID: UInt64?
    let workspaceName: String?
    let windowID: UInt64?

    var id: String { "\(key.host):\(key.id)" }
    var host: HostId { key.host }
    var paneID: UInt64 { key.id }
}

struct AutomationRemoteHostSnapshot: Identifiable, Hashable, Sendable {
    let name: HostId
    let connected: Bool
    let phase: String
    let transport: String

    var id: String { name }
}

struct AutomationActionSnapshot: Identifiable, Hashable, Sendable {
    let name: String
    let title: String
    let description: String
    let category: String
    let source: String
    let host: HostId

    var id: String { "\(host):\(name)" }
}

enum AutomationError: Error, LocalizedError, Equatable, Sendable {
    case invalidPath(String)
    case invalidDirectory(String)
    case invalidHost(String)
    case unknownHost(String)
    case hostNotConnected(String)
    case invalidPaneIdentifier(String)
    case paneNotFound(String)
    case paneNotAlive(String)
    case workspaceNotFound(String)
    case invalidText(String)
    case textTooLarge(Int)
    case invalidAction(String)
    case actionNotFound(String)
    case invalidArguments(String)
    case batchEmpty
    case operationFailed(String)

    var errorDescription: String? {
        switch self {
        case .invalidPath(let msg): return "Invalid path: \(msg)"
        case .invalidDirectory(let path): return "Not an existing directory: \(path)"
        case .invalidHost(let msg): return "Invalid host: \(msg)"
        case .unknownHost(let host): return "Unknown host: \(host)"
        case .hostNotConnected(let host): return "Host is not connected: \(host)"
        case .invalidPaneIdentifier(let raw): return "Invalid pane identifier: \(raw)"
        case .paneNotFound(let id): return "Pane not found: \(id)"
        case .paneNotAlive(let id): return "Pane is no longer running: \(id)"
        case .workspaceNotFound(let name): return "Workspace not found: \(name)"
        case .invalidText(let msg): return "Invalid text: \(msg)"
        case .textTooLarge(let limit): return "Text exceeds maximum length of \(limit) bytes"
        case .invalidAction(let msg): return "Invalid action: \(msg)"
        case .actionNotFound(let name): return "Action not found: \(name)"
        case .invalidArguments(let msg): return "Invalid arguments: \(msg)"
        case .batchEmpty: return "No valid folders were provided"
        case .operationFailed(let msg): return msg
        }
    }
}

// MARK: - Scalar & Identifier Validation

enum AutomationValidation {
    static let maxSendTextBytes = 16_384
    static let maxHostScalars = 253
    static let maxWorkspaceNameScalars = 128
    static let maxActionNameScalars = 256
    static let maxPathScalars = 4_096
    static let maxFinderBatchSize = 10
    static let maxPasteboardCandidates = 64

    static func containsDisallowedScalars(_ text: String, allowNewlinesAndTabs: Bool = false) -> Bool {
        for scalar in text.unicodeScalars {
            if scalar.value == 0 { return true }
            let category = scalar.properties.generalCategory
            if category == .lineSeparator || category == .paragraphSeparator { return true }
            if category == .format { return true }
            if category == .control {
                if allowNewlinesAndTabs && (scalar.value == 0x09 || scalar.value == 0x0A || scalar.value == 0x0D) {
                    continue
                }
                return true
            }
        }
        return false
    }

    static func trimASCIISpaces(_ text: String) -> String {
        let scalars = text.unicodeScalars
        var start = scalars.startIndex
        var end = scalars.endIndex
        while start < end, scalars[start].value == 0x20 {
            start = scalars.index(after: start)
        }
        while end > start {
            let prev = scalars.index(before: end)
            guard scalars[prev].value == 0x20 else { break }
            end = prev
        }
        return String(scalars[start..<end])
    }

    static func isLocalFileURL(_ url: URL) -> Bool {
        guard url.isFileURL else { return false }
        let host = url.host ?? ""
        return host.isEmpty || host.caseInsensitiveCompare("localhost") == .orderedSame
    }

    static func validatePathSyntax(_ path: String) throws -> String {
        guard !path.isEmpty else { throw AutomationError.invalidPath("path is empty") }
        guard path.unicodeScalars.count <= maxPathScalars else {
            throw AutomationError.invalidPath("path exceeds \(maxPathScalars) characters")
        }
        guard !containsDisallowedScalars(path) else {
            throw AutomationError.invalidPath("path contains disallowed control or format characters")
        }
        guard path.unicodeScalars.first == UnicodeScalar(0x2F) else {
            throw AutomationError.invalidPath("path must be absolute")
        }
        return path
    }

    static func validateLocalDirectory(
        _ rawPath: String,
        kind: (String) -> ItemKind? = ExternalRoute.localKind
    ) throws -> String {
        let path = try validatePathSyntax(rawPath)
        guard kind(path) == .directory else {
            throw AutomationError.invalidDirectory(path)
        }
        return path
    }

    static func resolveDirectory(
        forOpened url: URL,
        kind: (String) -> ItemKind? = ExternalRoute.localKind
    ) throws -> String {
        guard isLocalFileURL(url) else {
            throw AutomationError.invalidPath("URL must be a local file URL")
        }
        let path = try validatePathSyntax(url.path)
        switch kind(path) {
        case .directory?:
            return path
        case .file?:
            let parent = (path as NSString).deletingLastPathComponent
            let validParent = try validatePathSyntax(parent)
            guard kind(validParent) == .directory else {
                throw AutomationError.invalidDirectory(validParent)
            }
            return validParent
        case nil:
            throw AutomationError.invalidDirectory(path)
        }
    }

    static func resolveDirectories(
        forOpened urls: [URL],
        maxBatch: Int = maxFinderBatchSize,
        maxCandidates: Int = maxPasteboardCandidates,
        kind: (String) -> ItemKind? = ExternalRoute.localKind
    ) throws -> [String] {
        guard maxBatch > 0, maxCandidates > 0 else { throw AutomationError.batchEmpty }
        var seen = Set<String>()
        var directories: [String] = []
        var firstError: AutomationError?
        for url in urls.prefix(maxCandidates) {
            if directories.count >= maxBatch { break }
            do {
                let dir = try resolveDirectory(forOpened: url, kind: kind)
                if seen.insert(dir).inserted {
                    directories.append(dir)
                }
            } catch let err as AutomationError {
                if firstError == nil { firstError = err }
            }
        }
        if directories.isEmpty {
            throw firstError ?? AutomationError.batchEmpty
        }
        return directories
    }

    static func validateHostIdentifier(_ raw: String) throws -> HostId {
        guard !containsDisallowedScalars(raw) else {
            throw AutomationError.invalidHost("host contains disallowed characters")
        }
        let trimmed = trimASCIISpaces(raw)
        guard !trimmed.isEmpty else {
            throw AutomationError.invalidHost("host is empty")
        }
        guard trimmed.unicodeScalars.count <= maxHostScalars else {
            throw AutomationError.invalidHost("host exceeds \(maxHostScalars) characters")
        }
        for scalar in trimmed.unicodeScalars {
            if scalar.properties.isWhitespace || scalar.value == 0x2F || scalar.value == 0x3A {
                throw AutomationError.invalidHost("host contains invalid delimiter")
            }
        }
        return trimmed
    }

    static func validateWorkspaceName(_ raw: String) throws -> String {
        guard !containsDisallowedScalars(raw) else {
            throw AutomationError.workspaceNotFound(raw)
        }
        let trimmed = trimASCIISpaces(raw)
        guard !trimmed.isEmpty else {
            throw AutomationError.workspaceNotFound("")
        }
        guard trimmed.unicodeScalars.count <= maxWorkspaceNameScalars else {
            throw AutomationError.workspaceNotFound(trimmed)
        }
        return trimmed
    }

    static func validateActionName(_ raw: String) throws -> String {
        guard !containsDisallowedScalars(raw) else {
            throw AutomationError.invalidAction("action name contains disallowed characters")
        }
        let trimmed = trimASCIISpaces(raw)
        guard !trimmed.isEmpty else {
            throw AutomationError.invalidAction("action name is empty")
        }
        guard trimmed.unicodeScalars.count <= maxActionNameScalars else {
            throw AutomationError.invalidAction("action name exceeds \(maxActionNameScalars) characters")
        }
        return trimmed
    }

    static func validateSendText(_ text: String, maxBytes: Int = maxSendTextBytes) throws -> String {
        guard !text.isEmpty else {
            throw AutomationError.invalidText("text is empty")
        }
        let byteCount = text.utf8.count
        guard byteCount <= maxBytes else {
            throw AutomationError.textTooLarge(maxBytes)
        }
        // PTY input may contain tabs/newlines, but never NUL, C0/C1 controls, format scalars, or U+2028/U+2029.
        guard !containsDisallowedScalars(text, allowNewlinesAndTabs: true) else {
            throw AutomationError.invalidText("text contains disallowed control or format characters")
        }
        return text
    }

    static func parsePaneIdentifier(_ raw: String) throws -> PaneKey {
        guard !containsDisallowedScalars(raw) else {
            throw AutomationError.invalidPaneIdentifier(raw)
        }
        let trimmed = trimASCIISpaces(raw)
        guard !trimmed.isEmpty else {
            throw AutomationError.invalidPaneIdentifier(raw)
        }
        let scalars = trimmed.unicodeScalars
        if let colon = scalars.firstIndex(of: UnicodeScalar(0x3A)) {
            let hostPart = String(scalars[..<colon])
            let afterColon = scalars.index(after: colon)
            let idScalars = scalars[afterColon...]
            guard !idScalars.contains(UnicodeScalar(0x3A)),
                  let id = parseStrictUInt64(String(idScalars))
            else {
                throw AutomationError.invalidPaneIdentifier(raw)
            }
            let host = try validateHostIdentifier(hostPart)
            return PaneKey(host, id)
        }
        guard let id = parseStrictUInt64(trimmed) else {
            throw AutomationError.invalidPaneIdentifier(raw)
        }
        return PaneKey(localHost, id)
    }

    static func parseStrictUInt64(_ raw: String) -> UInt64? {
        guard !raw.isEmpty else { return nil }
        for scalar in raw.unicodeScalars {
            guard scalar.value >= 0x30 && scalar.value <= 0x39 else { return nil }
        }
        return UInt64(raw)
    }

    static func sanitizeDisplayLabel(_ raw: String, maxScalars: Int = 64) -> String {
        var scalars: [Unicode.Scalar] = []
        scalars.reserveCapacity(min(raw.unicodeScalars.count, maxScalars))
        for scalar in raw.unicodeScalars {
            let cat = scalar.properties.generalCategory
            if scalar.value == 0 || cat == .control || cat == .format
                || cat == .lineSeparator || cat == .paragraphSeparator {
                continue
            }
            scalars.append(scalar)
            if scalars.count >= maxScalars { break }
        }
        return trimASCIISpaces(String(String.UnicodeScalarView(scalars)))
    }
}

// MARK: - Shared Automation Bridge

@MainActor
final class AutomationBridge {
    static let shared = AutomationBridge()

    struct Backend {
        var listWindows: @MainActor () -> [AutomationWindowSnapshot]
        var listWorkspaces: @MainActor () -> [AutomationWorkspaceSnapshot]
        var listPanes: @MainActor () -> [AutomationPaneSnapshot]
        var listRemoteHosts: @MainActor () -> [AutomationRemoteHostSnapshot]
        var listActions: @MainActor () -> [AutomationActionSnapshot]
        var localKind: (String) -> ItemKind?
        var isHostConnected: @MainActor (HostId) -> Bool
        var isConfiguredRemote: @MainActor (HostId) -> Bool
        var kickRemoteReconnect: @MainActor (HostId) -> Void
        var openTab: @MainActor (_ directory: String?, _ host: HostId?) -> PaneKey?
        var openWindow: @MainActor (_ directory: String?, _ host: HostId?) -> PaneKey?
        var splitPane: @MainActor (_ target: PaneKey?, _ direction: SplitDirName, _ directory: String?) -> PaneKey?
        var focusPane: @MainActor (_ pane: PaneKey) -> Bool
        var sendText: @MainActor (_ pane: PaneKey, _ text: String) -> Bool
        var switchWorkspace: @MainActor (_ name: String) -> Bool
        var runAction: @MainActor (_ name: String, _ host: HostId?) -> Bool
        var activateApp: @MainActor () -> Void

        static var live: Backend {
            Backend(
                listWindows: { AutomationBridge.liveListWindows() },
                listWorkspaces: { AutomationBridge.liveListWorkspaces() },
                listPanes: { AutomationBridge.liveListPanes() },
                listRemoteHosts: { AutomationBridge.liveListRemoteHosts() },
                listActions: { AutomationBridge.liveListActions() },
                localKind: ExternalRoute.localKind,
                isHostConnected: { Core.shared.isConnected($0) },
                isConfiguredRemote: { SessionManager.shared.config.remoteNames.contains($0) },
                kickRemoteReconnect: { RemoteHosts.shared.retry($0) },
                openTab: { directory, host in
                    SessionManager.shared.newTab(
                        from: SessionManager.shared.currentController,
                        cwd: directory,
                        host: host,
                        reveal: true
                    )
                },
                openWindow: { directory, host in
                    AutomationBridge.liveOpenWindow(directory: directory, host: host)
                },
                splitPane: { target, direction, directory in
                    AutomationBridge.liveSplitPane(target: target, direction: direction, directory: directory)
                },
                focusPane: { pane in
                    AutomationBridge.liveFocusPane(pane)
                },
                sendText: { pane, text in
                    guard Core.shared.isConnected(pane.host) else { return false }
                    Core.shared.input(pane, text: text)
                    return true
                },
                switchWorkspace: { name in
                    AutomationBridge.liveSwitchWorkspace(named: name)
                },
                runAction: { name, host in
                    SessionManager.shared.runUserCommand(name, args: nil, host: host)
                    return true
                },
                activateApp: {
                    NSApp.activate()
                }
            )
        }
    }

    private let backend: Backend

    init(backend: Backend = .live) {
        self.backend = backend
    }

    // MARK: Queries

    func isHostConnected(_ host: HostId) -> Bool {
        backend.isHostConnected(host)
    }

    func listWindows() -> [AutomationWindowSnapshot] {
        backend.listWindows()
    }

    func listWorkspaces() -> [AutomationWorkspaceSnapshot] {
        backend.listWorkspaces()
    }

    func listPanes(host: HostId? = nil, workspaceName: String? = nil) -> [AutomationPaneSnapshot] {
        var panes = backend.listPanes()
        if let host {
            panes = panes.filter { $0.host == host }
        }
        if let workspaceName {
            panes = panes.filter {
                $0.workspaceName?.caseInsensitiveCompare(workspaceName) == .orderedSame
            }
        }
        return panes
    }

    func listRemoteHosts() -> [AutomationRemoteHostSnapshot] {
        backend.listRemoteHosts()
    }

    func listActions(host: HostId? = nil) -> [AutomationActionSnapshot] {
        let all = backend.listActions()
        guard let host else { return all }
        return all.filter { $0.host == host }
    }

    func activePane() -> AutomationPaneSnapshot? {
        backend.listPanes().first(where: \.active)
    }

    func currentWorkspace() -> AutomationWorkspaceSnapshot? {
        let workspaces = backend.listWorkspaces()
        return workspaces.first(where: \.isShown)
            ?? workspaces.max(by: { $0.lastActive < $1.lastActive })
    }

    func pane(identifiedBy rawID: String) throws -> AutomationPaneSnapshot {
        let key = try AutomationValidation.parsePaneIdentifier(rawID)
        guard let match = backend.listPanes().first(where: { $0.key == key }) else {
            throw AutomationError.paneNotFound(rawID)
        }
        return match
    }

    // MARK: Actions

    @discardableResult
    func openTerminal(
        directory rawDirectory: String? = nil,
        host rawHost: String? = nil,
        newWindow: Bool = false,
        activate: Bool = true
    ) throws -> AutomationPaneSnapshot? {
        let host = try resolveOptionalHost(rawHost)
        let effectiveHost: HostId?
        let validDirectory: String?

        if let rawDirectory {
            if let host, host != localHost {
                validDirectory = try AutomationValidation.validatePathSyntax(rawDirectory)
                effectiveHost = host
            } else {
                validDirectory = try AutomationValidation.validateLocalDirectory(
                    rawDirectory,
                    kind: backend.localKind
                )
                effectiveHost = localHost
            }
        } else {
            validDirectory = nil
            effectiveHost = host
        }

        if let effectiveHost, !backend.isHostConnected(effectiveHost) {
            throw AutomationError.hostNotConnected(effectiveHost)
        }

        let created = newWindow
            ? backend.openWindow(validDirectory, effectiveHost)
            : backend.openTab(validDirectory, effectiveHost)
        guard let paneKey = created else {
            throw AutomationError.operationFailed("Could not open terminal")
        }
        if activate { backend.activateApp() }
        return backend.listPanes().first(where: { $0.key == paneKey })
            ?? AutomationPaneSnapshot(
                key: paneKey,
                title: "Thurm",
                cwd: validDirectory,
                isAlive: true,
                active: true,
                workspaceID: nil,
                workspaceName: nil,
                windowID: nil
            )
    }

    @discardableResult
    func openFinderURLs(
        _ urls: [URL],
        newWindow: Bool = false,
        activate: Bool = true
    ) throws -> [AutomationPaneSnapshot] {
        let directories = try resolveFinderDirectories(urls)
        var opened: [AutomationPaneSnapshot] = []
        for (index, dir) in directories.enumerated() {
            // In Thurm's single-window workspace model, opening a multi-folder selection as a
            // "new window" creates one new workspace/window on the first item and attaches the rest
            // as tabs inside it rather than fighting `foldExtraWindows()`.
            let openItemInNewWindow = newWindow && index == 0
            if let snap = try openTerminal(
                directory: dir,
                host: localHost,
                newWindow: openItemInNewWindow,
                activate: activate && index == directories.count - 1
            ) {
                opened.append(snap)
            }
        }
        return opened
    }

    func resolveFinderDirectories(_ urls: [URL]) throws -> [String] {
        try AutomationValidation.resolveDirectories(
            forOpened: urls,
            maxBatch: AutomationValidation.maxFinderBatchSize,
            maxCandidates: AutomationValidation.maxPasteboardCandidates,
            kind: backend.localKind
        )
    }

    @discardableResult
    func splitPane(
        direction: SplitDirName,
        directory rawDirectory: String? = nil,
        targetPane rawPaneID: String? = nil,
        activate: Bool = true
    ) throws -> AutomationPaneSnapshot? {
        let targetSnap: AutomationPaneSnapshot?
        if let rawPaneID {
            targetSnap = try pane(identifiedBy: rawPaneID)
        } else {
            targetSnap = activePane()
        }
        if let targetSnap, !targetSnap.isAlive {
            throw AutomationError.paneNotAlive(targetSnap.id)
        }
        let targetKey = targetSnap?.key

        let targetHost = targetKey?.host ?? currentWorkspace()?.host ?? localHost
        let validDirectory: String?
        if let rawDirectory {
            if targetHost != localHost {
                validDirectory = try AutomationValidation.validatePathSyntax(rawDirectory)
            } else {
                validDirectory = try AutomationValidation.validateLocalDirectory(
                    rawDirectory,
                    kind: backend.localKind
                )
            }
        } else {
            validDirectory = nil
        }

        guard backend.isHostConnected(targetHost) else {
            throw AutomationError.hostNotConnected(targetHost)
        }
        guard let created = backend.splitPane(targetKey, direction, validDirectory) else {
            throw AutomationError.operationFailed("Could not split pane")
        }
        if activate { backend.activateApp() }
        return backend.listPanes().first(where: { $0.key == created })
            ?? AutomationPaneSnapshot(
                key: created,
                title: "Thurm",
                cwd: validDirectory,
                isAlive: true,
                active: true,
                workspaceID: nil,
                workspaceName: nil,
                windowID: nil
            )
    }

    func focusPane(identifiedBy rawID: String, activate: Bool = true) throws {
        let key = try AutomationValidation.parsePaneIdentifier(rawID)
        try focusPane(key, activate: activate)
    }

    func focusPane(_ key: PaneKey, activate: Bool = true) throws {
        guard backend.listPanes().contains(where: { $0.key == key }) else {
            throw AutomationError.paneNotFound("\(key.host):\(key.id)")
        }
        guard backend.focusPane(key) else {
            throw AutomationError.paneNotFound("\(key.host):\(key.id)")
        }
        if activate { backend.activateApp() }
    }

    func sendText(_ rawText: String, toPane rawPaneID: String? = nil) throws {
        let text = try AutomationValidation.validateSendText(rawText)
        let target: AutomationPaneSnapshot
        if let rawPaneID {
            target = try pane(identifiedBy: rawPaneID)
        } else if let active = activePane() {
            target = active
        } else {
            throw AutomationError.paneNotFound("active")
        }
        guard target.isAlive else {
            throw AutomationError.paneNotAlive(target.id)
        }
        guard backend.isHostConnected(target.host) else {
            throw AutomationError.hostNotConnected(target.host)
        }
        guard backend.sendText(target.key, text) else {
            throw AutomationError.operationFailed("Failed to send text to pane \(target.id)")
        }
    }

    func switchWorkspace(named rawName: String, activate: Bool = true) throws {
        let name = try AutomationValidation.validateWorkspaceName(rawName)
        guard let match = backend.listWorkspaces().first(where: {
            $0.name.caseInsensitiveCompare(name) == .orderedSame
        }) else {
            throw AutomationError.workspaceNotFound(name)
        }
        guard backend.switchWorkspace(match.name) else {
            throw AutomationError.workspaceNotFound(match.name)
        }
        if activate { backend.activateApp() }
    }

    func connectRemoteHost(named rawHost: String, openNewTab: Bool = false, activate: Bool = true) throws {
        let host = try validateKnownHost(rawHost)
        if !backend.isHostConnected(host) {
            if host != localHost {
                backend.kickRemoteReconnect(host)
            }
            if let existingWorkspace = backend.listWorkspaces().first(where: { $0.host == host }) {
                _ = backend.switchWorkspace(existingWorkspace.name)
                if activate { backend.activateApp() }
                return
            }
            throw AutomationError.hostNotConnected(host)
        }

        if !openNewTab, let existingWorkspace = backend.listWorkspaces().first(where: { $0.host == host }) {
            _ = backend.switchWorkspace(existingWorkspace.name)
            if activate { backend.activateApp() }
            return
        }
        guard backend.openTab(nil, host) != nil else {
            throw AutomationError.operationFailed("Could not open terminal on \(host)")
        }
        if activate { backend.activateApp() }
    }

    func performAction(named rawName: String, onHost rawHost: String? = nil) throws {
        let name = try AutomationValidation.validateActionName(rawName)
        let host = try resolveOptionalHost(rawHost)
        let available = backend.listActions()
        let matched = available.first { action in
            guard action.name == name else { return false }
            if let host { return action.host == host }
            return true
        }
        guard let matched else {
            throw AutomationError.actionNotFound(name)
        }
        let targetHost = host ?? matched.host
        guard backend.isHostConnected(targetHost) else {
            throw AutomationError.hostNotConnected(targetHost)
        }
        guard backend.runAction(matched.name, targetHost) else {
            throw AutomationError.operationFailed("Could not execute action \(matched.name)")
        }
    }

    // MARK: Private Helpers

    private func resolveOptionalHost(_ raw: String?) throws -> HostId? {
        guard let raw else { return nil }
        return try validateKnownHost(raw)
    }

    private func validateKnownHost(_ raw: String) throws -> HostId {
        let host = try AutomationValidation.validateHostIdentifier(raw)
        if host == localHost { return localHost }
        if backend.isConfiguredRemote(host)
            || backend.isHostConnected(host)
            || backend.listRemoteHosts().contains(where: { $0.name == host }) {
            return host
        }
        throw AutomationError.unknownHost(host)
    }

    // MARK: Live Backend Implementations

    private static func windowID(for controller: TerminalWindowController) -> UInt64 {
        controller.automationID
    }

    private static func liveListWindows() -> [AutomationWindowSnapshot] {
        let sm = SessionManager.shared
        return sm.regularControllers.map { c in
            let ws = sm.workspace(c.workspaceID)
            let tabs = sm.windowTabs(of: c)
            let panes = tabs.flatMap(\.content.paneIds)
            let title = c.window?.title.isEmpty == false ? c.window!.title : c.selectedTab.displayTitle()
            return AutomationWindowSnapshot(
                id: windowID(for: c),
                title: title,
                host: ws?.host ?? c.host,
                workspaceID: c.workspaceID,
                workspaceName: ws?.name ?? "",
                tabCount: tabs.count,
                focusedPane: c.focusedPane,
                paneKeys: panes
            )
        }
    }

    private static func liveListWorkspaces() -> [AutomationWorkspaceSnapshot] {
        let sm = SessionManager.shared
        return sm.workspaces.map { ws in
            let shownController = sm.controllerShowing(ws)
            let tabCount = shownController.map { sm.windowTabs(of: $0).count } ?? ws.hiddenTabs.count
            return AutomationWorkspaceSnapshot(
                id: ws.id,
                name: ws.name,
                host: ws.host,
                isRemote: ws.isRemote,
                isShown: shownController != nil,
                tabCount: tabCount,
                lastActive: ws.lastActive
            )
        }
    }

    private static func liveListPanes() -> [AutomationPaneSnapshot] {
        let sm = SessionManager.shared
        let activeKey = sm.currentController?.focusedPane
        var locationByPane: [PaneKey: (wsID: UInt64, wsName: String, winID: UInt64?)] = [:]

        for c in sm.liveControllers {
            let ws = sm.workspace(c.workspaceID)
            let winID = windowID(for: c)
            for tab in c.tabs where !tab.isClosed {
                for pane in tab.content.paneIds where locationByPane[pane] == nil {
                    locationByPane[pane] = (c.workspaceID, ws?.name ?? "", winID)
                }
            }
        }
        for ws in sm.workspaces where !sm.isShown(ws) {
            for tab in ws.hiddenTabs {
                for pane in tab.panes where locationByPane[pane] == nil {
                    locationByPane[pane] = (ws.id, ws.name, nil)
                }
            }
        }

        var seen = Set<PaneKey>()
        var result: [AutomationPaneSnapshot] = []

        func appendSnapshot(for key: PaneKey) {
            guard seen.insert(key).inserted else { return }
            let info = sm.panes[key]
            let loc = locationByPane[key]
            result.append(AutomationPaneSnapshot(
                key: key,
                title: info?.displayTitle ?? "Thurm",
                cwd: info?.cwd,
                isAlive: info?.alive ?? true,
                active: key == activeKey,
                workspaceID: loc?.wsID,
                workspaceName: loc?.wsName,
                windowID: loc?.winID
            ))
        }

        for c in sm.liveControllers {
            for tab in c.tabs where !tab.isClosed {
                for pane in tab.content.paneIds {
                    appendSnapshot(for: pane)
                }
            }
        }
        for ws in sm.workspaces where !sm.isShown(ws) {
            for tab in ws.hiddenTabs {
                for pane in tab.panes {
                    appendSnapshot(for: pane)
                }
            }
        }
        for key in sm.panes.keys.sorted(by: { ($0.host, $0.id) < ($1.host, $1.id) }) {
            appendSnapshot(for: key)
        }
        return result
    }

    private static func liveListRemoteHosts() -> [AutomationRemoteHostSnapshot] {
        let configured = SessionManager.shared.config.remoteNames
        let statusKeys = Remotes.shared.statuses.keys.sorted()
        var ordered: [HostId] = []
        var seen = Set<HostId>()
        for host in configured + statusKeys where host != localHost {
            if seen.insert(host).inserted { ordered.append(host) }
        }
        return ordered.map { host in
            AutomationRemoteHostSnapshot(
                name: host,
                connected: Core.shared.isConnected(host),
                phase: Remotes.shared.phaseLabel(host),
                transport: Remotes.shared.statuses[host]?.transport ?? "ssh"
            )
        }
    }

    private static func liveListActions() -> [AutomationActionSnapshot] {
        let hosts = [localHost] + Core.shared.connectedRemotes
        var result: [AutomationActionSnapshot] = []
        var seen = Set<String>()

        for host in hosts {
            for action in Extensions.shared.actions(for: host)
            where action.source != "Thurm.app" && !action.hidden {
                let key = "\(host):\(action.name)"
                guard seen.insert(key).inserted else { continue }
                result.append(AutomationActionSnapshot(
                    name: action.name,
                    title: action.title.isEmpty ? action.name : action.title,
                    description: action.description,
                    category: action.category,
                    source: action.source,
                    host: host
                ))
            }
        }

        if !Extensions.shared.isAvailable(for: localHost) {
            for cmd in SessionManager.shared.config.commands where !cmd.hidden {
                let host = cmd.host ?? localHost
                let key = "\(host):\(cmd.name)"
                guard seen.insert(key).inserted else { continue }
                result.append(AutomationActionSnapshot(
                    name: cmd.name,
                    title: cmd.displayTitle,
                    description: cmd.description,
                    category: cmd.category,
                    source: "config",
                    host: host
                ))
            }
        }
        return result
    }

    private static func liveOpenWindow(directory: String?, host: HostId?) -> PaneKey? {
        let sm = SessionManager.shared
        let targetHost = host ?? (directory != nil ? localHost : (sm.currentRegularController?.host ?? localHost))
        let windowBounds = sm.currentRegularController.flatMap { $0.window == nil ? nil : $0.content.bounds.size }
        let size = sm.gridSize(forPoints: windowBounds ?? sm.defaultContentSize())
        guard let pane = sm.createPane(
            cols: size.cols,
            rows: size.rows,
            inheritFrom: nil,
            host: targetHost,
            cwd: directory
        ) else {
            return nil
        }
        let ws = sm.makeWorkspace(host: pane.host)
        sm.newWindow(pane: pane, workspace: ws)
        return pane
    }

    private static func liveSplitPane(
        target: PaneKey?,
        direction: SplitDirName,
        directory: String?
    ) -> PaneKey? {
        let sm = SessionManager.shared
        let controller: TerminalWindowController?
        if let target {
            sm.focusPane(target, activate: false)
            controller = sm.controller(for: target)
        } else {
            controller = sm.currentController
        }
        guard let controller else { return nil }
        let targetPane = target ?? controller.focusedPane
        let base = sm.gridSize(forPoints: controller.content.focusedView?.frame.size ?? controller.content.bounds.size)
        let size = SessionReconnectPolicy.splitChildGridSize(cols: base.cols, rows: base.rows, direction: direction)
        guard let created = sm.createPane(
            cols: size.cols,
            rows: size.rows,
            inheritFrom: targetPane,
            host: targetPane.host,
            cwd: directory
        ) else {
            return nil
        }
        controller.content.split(target: targetPane, newPane: created, direction: direction)
        sm.scheduleLayoutSave()
        return created
    }

    private static func liveFocusPane(_ pane: PaneKey) -> Bool {
        let sm = SessionManager.shared
        let exists = sm.tab(for: pane) != nil
            || sm.workspaces.contains(where: { !$0.hiddenTabs.filter { $0.panes.contains(pane) }.isEmpty })
        guard exists else { return false }
        sm.focusPane(pane, activate: true)
        return true
    }

    private static func liveSwitchWorkspace(named name: String) -> Bool {
        let sm = SessionManager.shared
        guard sm.workspaces.contains(where: { $0.name.caseInsensitiveCompare(name) == .orderedSame }) else {
            return false
        }
        sm.showWorkspace(named: name)
        return true
    }
}
