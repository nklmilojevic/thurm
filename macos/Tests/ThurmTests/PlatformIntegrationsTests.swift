import AppIntents
import AppKit
import XCTest
@testable import Thurm

@MainActor
final class PlatformIntegrationsTests: XCTestCase {
    private var tempDirs: [URL] = []

    override func tearDown() async throws {
        ScriptingBridgeHandler.bridge = .shared
        AppIntentsBridge.bridge = .shared
        HandoffCoordinator.shared.invalidate()
        HandoffCoordinator.shared.bridge = .shared
        for dir in tempDirs {
            try? FileManager.default.removeItem(at: dir)
        }
        tempDirs.removeAll()
        try await super.tearDown()
    }

    private func makeTempDir(name: String = UUID().uuidString) throws -> URL {
        let base = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-integrations-\(name)-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: base, withIntermediateDirectories: true)
        tempDirs.append(base)
        return base
    }

    private func repoRoot(filePath: StaticString = #filePath) -> URL {
        // macos/Tests/ThurmTests/PlatformIntegrationsTests.swift -> repo root
        URL(fileURLWithPath: "\(filePath)")
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
    }

    private final class StubRecorder {
        var openedTabs: [(directory: String?, host: HostId?)] = []
        var openedWindows: [(directory: String?, host: HostId?)] = []
        var splits: [(target: PaneKey?, direction: SplitDirName, directory: String?)] = []
        var focusedPanes: [PaneKey] = []
        var sentTexts: [(pane: PaneKey, text: String)] = []
        var switchedWorkspaces: [String] = []
        var ranActions: [(name: String, host: HostId?)] = []
        var kickedRemotes: [HostId] = []
        var activateCount = 0
    }

    private func makeStubBridge(
        windows: [AutomationWindowSnapshot]? = nil,
        workspaces: [AutomationWorkspaceSnapshot]? = nil,
        panes: [AutomationPaneSnapshot]? = nil,
        remoteHosts: [AutomationRemoteHostSnapshot]? = nil,
        actions: [AutomationActionSnapshot]? = nil,
        connectedHosts: Set<HostId> = [localHost, "devbox"],
        configuredRemotes: Set<HostId> = ["devbox", "offlinebox"],
        localKind: ((String) -> ItemKind?)? = nil
    ) -> (bridge: AutomationBridge, recorder: StubRecorder) {
        let rec = StubRecorder()
        let defaultPane1 = AutomationPaneSnapshot(
            key: PaneKey(localHost, 1),
            title: "zsh",
            cwd: "/tmp",
            isAlive: true,
            active: true,
            workspaceID: 1,
            workspaceName: "Main",
            windowID: 100
        )
        let defaultPane2 = AutomationPaneSnapshot(
            key: PaneKey("devbox", 42),
            title: "nvim",
            cwd: "/srv/app",
            isAlive: true,
            active: false,
            workspaceID: 2,
            workspaceName: "Devbox",
            windowID: nil
        )
        let defaultDeadPane = AutomationPaneSnapshot(
            key: PaneKey(localHost, 99),
            title: "exited",
            cwd: "/tmp",
            isAlive: false,
            active: false,
            workspaceID: 1,
            workspaceName: "Main",
            windowID: 100
        )
        let allPanes = panes ?? [defaultPane1, defaultPane2, defaultDeadPane]
        let allWorkspaces = workspaces ?? [
            AutomationWorkspaceSnapshot(
                id: 1,
                name: "Main",
                host: localHost,
                isRemote: false,
                isShown: true,
                tabCount: 1,
                lastActive: Date()
            ),
            AutomationWorkspaceSnapshot(
                id: 2,
                name: "Devbox",
                host: "devbox",
                isRemote: true,
                isShown: false,
                tabCount: 1,
                lastActive: Date(timeIntervalSinceNow: -60)
            ),
        ]
        let allWindows = windows ?? [
            AutomationWindowSnapshot(
                id: 100,
                title: "Main — zsh",
                host: localHost,
                workspaceID: 1,
                workspaceName: "Main",
                tabCount: 1,
                focusedPane: PaneKey(localHost, 1),
                paneKeys: [PaneKey(localHost, 1)]
            ),
        ]
        let allRemotes = remoteHosts ?? [
            AutomationRemoteHostSnapshot(name: "devbox", connected: true, phase: "connected", transport: "ssh"),
            AutomationRemoteHostSnapshot(name: "offlinebox", connected: false, phase: "reconnecting", transport: "tailnet"),
        ]
        let allActions = actions ?? [
            AutomationActionSnapshot(
                name: "git.status",
                title: "Git Status",
                description: "Show git status",
                category: "Git",
                source: "plugin:git",
                host: localHost
            ),
            AutomationActionSnapshot(
                name: "remote.deploy",
                title: "Deploy",
                description: "Deploy service",
                category: "Ops",
                source: "init.lua",
                host: "devbox"
            ),
        ]

        let backend = AutomationBridge.Backend(
            listWindows: { allWindows },
            listWorkspaces: { allWorkspaces },
            listPanes: { allPanes },
            listRemoteHosts: { allRemotes },
            listActions: { allActions },
            localKind: localKind ?? ExternalRoute.localKind,
            isHostConnected: { connectedHosts.contains($0) },
            isConfiguredRemote: { configuredRemotes.contains($0) },
            kickRemoteReconnect: { rec.kickedRemotes.append($0) },
            openTab: { dir, host in
                rec.openedTabs.append((dir, host))
                return PaneKey(host ?? localHost, 200)
            },
            openWindow: { dir, host in
                rec.openedWindows.append((dir, host))
                return PaneKey(host ?? localHost, 201)
            },
            splitPane: { target, dir, cwd in
                rec.splits.append((target, dir, cwd))
                return PaneKey(target?.host ?? localHost, 202)
            },
            focusPane: { key in
                rec.focusedPanes.append(key)
                return allPanes.contains(where: { $0.key == key })
            },
            sendText: { key, text in
                rec.sentTexts.append((key, text))
                return true
            },
            switchWorkspace: { name in
                rec.switchedWorkspaces.append(name)
                return allWorkspaces.contains(where: { $0.name.caseInsensitiveCompare(name) == .orderedSame })
            },
            runAction: { name, host in
                rec.ranActions.append((name, host))
                return true
            },
            activateApp: {
                rec.activateCount += 1
            }
        )
        return (AutomationBridge(backend: backend), rec)
    }

    // MARK: - SDEF & Bundle Packaging

    func testThurmSdefBundleResourceIsValidXMLAndDefinesExpectedSchema() throws {
        let bundledURL = try XCTUnwrap(
            Bundle.module.url(forResource: "Thurm", withExtension: "sdef"),
            "Thurm.sdef must be declared in Package.swift test resources"
        )
        let repoSdefURL = repoRoot()
            .appendingPathComponent("macos/Resources/Thurm.sdef")
        let bundledData = try Data(contentsOf: bundledURL)
        let repoData = try Data(contentsOf: repoSdefURL)
        XCTAssertEqual(bundledData, repoData)

        let doc = try XMLDocument(data: bundledData, options: [.nodePreserveAll])
        let root = try XCTUnwrap(doc.rootElement())
        XCTAssertEqual(root.name, "dictionary")

        let suites = try root.nodes(forXPath: "//suite[@name='Thurm Suite']")
        XCTAssertEqual(suites.count, 1)
        let suite = try XCTUnwrap(suites.first as? XMLElement)
        XCTAssertEqual(suite.attribute(forName: "code")?.stringValue, "THRM")

        let classNames = try suite.nodes(forXPath: "class/@name").compactMap(\.stringValue)
        XCTAssertEqual(Set(classNames), ["terminal window", "workspace", "pane", "remote host"])

        let extNames = try suite.nodes(forXPath: "class-extension/@extends").compactMap(\.stringValue)
        XCTAssertEqual(extNames, ["application"])

        let appElements = try suite.nodes(forXPath: "class-extension/element/@type").compactMap(\.stringValue)
        XCTAssertEqual(Set(appElements), ["terminal window", "workspace", "pane", "remote host"])

        let commandNames = try suite.nodes(forXPath: "command/@name").compactMap(\.stringValue)
        XCTAssertEqual(
            Set(commandNames),
            ["new terminal", "split pane", "focus pane", "send text", "switch workspace", "perform action"]
        )

        let commandCodes = try suite.nodes(forXPath: "command/@code").compactMap(\.stringValue)
        XCTAssertEqual(commandCodes.count, Set(commandCodes).count, "Command 8-char AppleEvent codes must be unique")
        for code in commandCodes {
            XCTAssertEqual(code.count, 8, "Unexpected command code length: \(code)")
        }

        let dirEnumerators = try suite.nodes(forXPath: "enumeration[@name='split direction']/enumerator/@name")
            .compactMap(\.stringValue)
        XCTAssertEqual(Set(dirEnumerators), ["right", "down"])
    }

    func testInfoPlistAndBuildScriptWirePlatformIntegrations() throws {
        let infoURL = repoRoot().appendingPathComponent("macos/Resources/Info.plist")
        let data = try Data(contentsOf: infoURL)
        let plist = try XCTUnwrap(
            try PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any]
        )

        XCTAssertEqual(plist["NSAppleScriptEnabled"] as? Bool, true)
        XCTAssertEqual(plist["OSAScriptingDefinition"] as? String, "Thurm.sdef")

        let activityTypes = try XCTUnwrap(plist["NSUserActivityTypes"] as? [String])
        XCTAssertEqual(activityTypes, ["com.thurm.view-pane"])

        let services = try XCTUnwrap(plist["NSServices"] as? [[String: Any]])
        let messages = services.compactMap { $0["NSMessage"] as? String }
        XCTAssertTrue(messages.contains("openFolderInThurm"))
        XCTAssertTrue(messages.contains("openWindowAtFolderInThurm"))
        for service in services {
            let sendTypes = service["NSSendTypes"] as? [String] ?? []
            XCTAssertTrue(sendTypes.contains("public.file-url"))
            XCTAssertEqual(service["NSPortName"] as? String, "Thurm")
        }

        let buildScriptURL = repoRoot().appendingPathComponent("macos/build.sh")
        let buildScript = try String(contentsOf: buildScriptURL, encoding: .utf8)
        XCTAssertTrue(buildScript.contains("Resources/Thurm.sdef"))
        XCTAssertTrue(buildScript.contains("Contents/Resources/Thurm.sdef"))
    }

    // MARK: - AutomationBridge

    func testAutomationBridgeQueriesAndPathValidation() throws {
        let dir = try makeTempDir(name: "bridge")
        let file = dir.appendingPathComponent("hello.txt")
        try Data("hi".utf8).write(to: file)

        let (bridge, rec) = makeStubBridge()
        XCTAssertEqual(bridge.listWindows().count, 1)
        XCTAssertEqual(bridge.listWorkspaces().count, 2)
        XCTAssertEqual(bridge.listPanes().count, 3)
        XCTAssertEqual(bridge.listPanes(host: "devbox").map(\.paneID), [42])
        XCTAssertEqual(bridge.listPanes(workspaceName: "main").map(\.paneID), [1, 99])
        XCTAssertEqual(bridge.listRemoteHosts().map(\.name), ["devbox", "offlinebox"])
        XCTAssertEqual(bridge.listActions().map(\.name), ["git.status", "remote.deploy"])
        XCTAssertEqual(bridge.listActions(host: localHost).map(\.name), ["git.status"])

        // Opening a local directory without an explicit host forces localHost (never leaks local path to remote host).
        let opened = try bridge.openTerminal(directory: dir.path, host: nil, newWindow: false)
        XCTAssertEqual(opened?.host, localHost)
        XCTAssertEqual(rec.openedTabs.first?.directory, dir.path)
        XCTAssertEqual(rec.openedTabs.first?.host, localHost)

        // Explicit remote host with remote path targets that remote host.
        let remoteOpened = try bridge.openTerminal(directory: "/srv/app", host: "devbox", newWindow: false)
        XCTAssertEqual(remoteOpened?.host, "devbox")
        XCTAssertEqual(rec.openedTabs.last?.directory, "/srv/app")
        XCTAssertEqual(rec.openedTabs.last?.host, "devbox")

        // File resolves to parent directory.
        let openedFromFile = try bridge.openFinderURLs([file], newWindow: true)
        XCTAssertEqual(openedFromFile.count, 1)
        XCTAssertEqual(rec.openedWindows.first?.directory, dir.path)
        XCTAssertEqual(rec.openedWindows.first?.host, localHost)

        // Symlinked directory resolves cleanly as a directory; dangling symlink is rejected.
        let linkDir = dir.appendingPathComponent("link-to-dir")
        let targetSubdir = dir.appendingPathComponent("subdir", isDirectory: true)
        try FileManager.default.createDirectory(at: targetSubdir, withIntermediateDirectories: true)
        try FileManager.default.createSymbolicLink(at: linkDir, withDestinationURL: targetSubdir)
        let openedFromSymlink = try bridge.openTerminal(directory: linkDir.path)
        XCTAssertNotNil(openedFromSymlink)

        let danglingLink = dir.appendingPathComponent("dangling")
        try FileManager.default.createSymbolicLink(atPath: danglingLink.path, withDestinationPath: "/nonexistent-\(UUID().uuidString)")
        XCTAssertThrowsError(try bridge.openTerminal(directory: danglingLink.path))

        // Reject NUL, format scalars, relative paths, and missing directories.
        XCTAssertThrowsError(try bridge.openTerminal(directory: "/tmp/\0evil"))
        XCTAssertThrowsError(try bridge.openTerminal(directory: "/tmp/\u{0600}evil"))
        XCTAssertThrowsError(try bridge.openTerminal(directory: "/tmp/\u{202E}evil"))
        XCTAssertThrowsError(try bridge.openTerminal(directory: "relative/path"))
        XCTAssertThrowsError(try bridge.openTerminal(directory: "/nonexistent-\(UUID().uuidString)"))
        XCTAssertThrowsError(try bridge.openTerminal(host: "unknown-host"))
        XCTAssertThrowsError(try bridge.openTerminal(host: "offlinebox"))
    }

    func testAutomationBridgeSplitFocusSendTextSwitchWorkspaceAndActions() throws {
        let (bridge, rec) = makeStubBridge()

        _ = try bridge.splitPane(direction: .down, directory: nil, targetPane: "devbox:42")
        XCTAssertEqual(rec.splits.first?.target, PaneKey("devbox", 42))
        XCTAssertEqual(rec.splits.first?.direction, .down)

        XCTAssertThrowsError(try bridge.splitPane(direction: .right, targetPane: "local:99")) { err in
            XCTAssertEqual(err as? AutomationError, .paneNotAlive("local:99"))
        }

        XCTAssertThrowsError(try bridge.focusPane(identifiedBy: "42", activate: false)) { err in
            XCTAssertEqual(err as? AutomationError, .paneNotFound("local:42"))
        }
    }

    func testAutomationBridgeErrorCases() throws {
        let (bridge, rec) = makeStubBridge()

        XCTAssertThrowsError(try bridge.focusPane(identifiedBy: "local:999")) { err in
            XCTAssertEqual(err as? AutomationError, .paneNotFound("local:999"))
        }
        XCTAssertThrowsError(try bridge.focusPane(identifiedBy: "bad:1:2")) { err in
            XCTAssertEqual(err as? AutomationError, .invalidPaneIdentifier("bad:1:2"))
        }
        XCTAssertThrowsError(try bridge.focusPane(identifiedBy: "-1")) { err in
            XCTAssertEqual(err as? AutomationError, .invalidPaneIdentifier("-1"))
        }

        try bridge.focusPane(identifiedBy: "devbox:42")
        XCTAssertEqual(rec.focusedPanes, [PaneKey("devbox", 42)])

        try bridge.sendText("echo hi\n", toPane: "local:1")
        XCTAssertEqual(rec.sentTexts.first?.pane, PaneKey(localHost, 1))
        XCTAssertEqual(rec.sentTexts.first?.text, "echo hi\n")

        XCTAssertThrowsError(try bridge.sendText("", toPane: "local:1"))
        XCTAssertThrowsError(try bridge.sendText("hello\0world", toPane: "local:1"))
        XCTAssertThrowsError(try bridge.sendText("hi\u{200B}there", toPane: "local:1"))
        XCTAssertThrowsError(try bridge.sendText(String(repeating: "a", count: AutomationValidation.maxSendTextBytes + 1), toPane: "local:1")) { err in
            XCTAssertEqual(err as? AutomationError, .textTooLarge(AutomationValidation.maxSendTextBytes))
        }
        XCTAssertThrowsError(try bridge.sendText("ls\n", toPane: "local:99")) { err in
            XCTAssertEqual(err as? AutomationError, .paneNotAlive("local:99"))
        }

        try bridge.switchWorkspace(named: "devbox")
        XCTAssertEqual(rec.switchedWorkspaces, ["Devbox"])
        XCTAssertThrowsError(try bridge.switchWorkspace(named: "missing"))

        try bridge.performAction(named: "git.status")
        XCTAssertEqual(rec.ranActions.first?.name, "git.status")
        XCTAssertEqual(rec.ranActions.first?.host, localHost)
        XCTAssertThrowsError(try bridge.performAction(named: "does.not.exist"))
    }

    // MARK: - Scripting

    func testScriptingKVCAndCommands() throws {
        let dir = try makeTempDir(name: "scripting")
        let (bridge, rec) = makeStubBridge()
        ScriptingBridgeHandler.bridge = bridge

        let delegate = AppDelegate()
        XCTAssertTrue(delegate.application(NSApp, delegateHandlesKey: "scriptingTerminalWindows"))
        XCTAssertTrue(delegate.application(NSApp, delegateHandlesKey: "scriptingWorkspaces"))
        XCTAssertTrue(delegate.application(NSApp, delegateHandlesKey: "scriptingPanes"))
        XCTAssertTrue(delegate.application(NSApp, delegateHandlesKey: "scriptingRemoteHosts"))
        XCTAssertTrue(delegate.application(NSApp, delegateHandlesKey: "scriptingActivePane"))
        XCTAssertTrue(delegate.application(NSApp, delegateHandlesKey: "scriptingCurrentWorkspace"))
        XCTAssertFalse(delegate.application(NSApp, delegateHandlesKey: "arbitraryPrivateKey"))

        XCTAssertEqual(delegate.scriptingTerminalWindows.count, 1)
        XCTAssertEqual(delegate.scriptingTerminalWindows.first?.workspaceName, "Main")
        XCTAssertEqual(delegate.scriptingTerminalWindows.first?.tabCount, 1)
        XCTAssertEqual(delegate.scriptingTerminalWindows.first?.panes.map(\.uniqueID), ["local:1"])
        XCTAssertEqual(delegate.scriptingWorkspaces.count, 2)
        XCTAssertEqual(delegate.scriptingWorkspaces.first?.isShown, NSNumber(value: true))
        XCTAssertEqual(delegate.scriptingPanes.count, 3)
        XCTAssertEqual(delegate.scriptingRemoteHosts.first?.name, "devbox")
        XCTAssertEqual(delegate.scriptingRemoteHosts.first?.isConnected, NSNumber(value: true))
        XCTAssertEqual(delegate.scriptingActivePane?.uniqueID, "local:1")
        XCTAssertEqual(delegate.scriptingActivePane?.workingDirectory, "/tmp")
        XCTAssertEqual(delegate.scriptingActivePane?.isAlive, NSNumber(value: true))
        XCTAssertEqual(delegate.scriptingActivePane?.isActive, NSNumber(value: true))
        XCTAssertEqual(delegate.scriptingCurrentWorkspace?.name, "Main")

        XCTAssertEqual(ThurmSplitPaneCommand.parseSplitDirection(NSNumber(value: 0x5352_4754)), .right)
        XCTAssertEqual(ThurmSplitPaneCommand.parseSplitDirection(NSNumber(value: 0x5344_574E)), .down)
        XCTAssertEqual(ThurmSplitPaneCommand.parseSplitDirection("down"), .down)

        let newCmd = ThurmNewTerminalCommand()
        newCmd.arguments = ["directory": dir.path, "newWindow": NSNumber(value: true)]
        let createdPane = newCmd.performDefaultImplementation() as? ThurmScriptingPane
        XCTAssertEqual(createdPane?.uniqueID, "local:201")
        XCTAssertEqual(rec.openedWindows.first?.directory, dir.path)

        let splitCmd = ThurmSplitPaneCommand()
        splitCmd.arguments = ["direction": NSNumber(value: 0x5344_574E), "paneID": "local:1"]
        let splitPane = splitCmd.performDefaultImplementation() as? ThurmScriptingPane
        XCTAssertEqual(splitPane?.uniqueID, "local:202")
        XCTAssertEqual(rec.splits.first?.direction, .down)

        let focusCmd = ThurmFocusPaneCommand()
        focusCmd.directParameter = "devbox:42"
        _ = focusCmd.performDefaultImplementation()
        XCTAssertEqual(rec.focusedPanes, [PaneKey("devbox", 42)])

        let sendCmd = ThurmSendTextCommand()
        sendCmd.directParameter = "pwd\n"
        sendCmd.arguments = ["paneID": "local:1"]
        _ = sendCmd.performDefaultImplementation()
        XCTAssertEqual(rec.sentTexts.first?.text, "pwd\n")

        let switchCmd = ThurmSwitchWorkspaceCommand()
        switchCmd.directParameter = "Devbox"
        _ = switchCmd.performDefaultImplementation()
        XCTAssertEqual(rec.switchedWorkspaces, ["Devbox"])

        let actionCmd = ThurmPerformActionCommand()
        actionCmd.directParameter = "remote.deploy"
        actionCmd.arguments = ["host": "devbox"]
        _ = actionCmd.performDefaultImplementation()
        XCTAssertEqual(rec.ranActions.first?.name, "remote.deploy")

        let badCmd = ThurmSendTextCommand()
        badCmd.directParameter = "bad\0text"
        _ = badCmd.performDefaultImplementation()
        XCTAssertNotEqual(badCmd.scriptErrorNumber, 0)
        XCTAssertNotNil(badCmd.scriptErrorString)
    }

    // MARK: - App Intents

    func testAppIntentsQueriesAndExecution() async throws {
        let dir = try makeTempDir(name: "intents")
        let (bridge, rec) = makeStubBridge()
        AppIntentsBridge.bridge = bridge

        let workspaces = try await WorkspaceEntityQuery().suggestedEntities()
        XCTAssertEqual(workspaces.map(\.name), ["Main", "Devbox"])
        let matchedWS = try await WorkspaceEntityQuery().entities(for: ["2"])
        XCTAssertEqual(matchedWS.map(\.name), ["Devbox"])

        let hosts = try await RemoteHostEntityQuery().suggestedEntities()
        XCTAssertEqual(hosts.map(\.name), ["devbox", "offlinebox"])

        let panes = try await PaneEntityQuery().suggestedEntities()
        XCTAssertEqual(panes.map(\.id), ["local:1", "devbox:42", "local:99"])

        let actions = try await ThurmActionEntityQuery().suggestedEntities()
        XCTAssertEqual(actions.map(\.name), ["git.status", "remote.deploy"])

        let openIntent = OpenDirectoryInThurmIntent(
            directory: IntentFile(fileURL: dir),
            openInNewWindow: true
        )
        _ = try await openIntent.perform()
        XCTAssertEqual(rec.openedWindows.first?.directory, dir.path)

        let switchIntent = SwitchWorkspaceIntent(workspace: workspaces[1])
        _ = try await switchIntent.perform()
        XCTAssertEqual(rec.switchedWorkspaces, ["Devbox"])

        let connectIntent = ConnectRemoteHostIntent(host: hosts[0], openNewTab: true)
        _ = try await connectIntent.perform()
        XCTAssertEqual(rec.openedTabs.last?.host, "devbox")

        let focusIntent = FocusPaneIntent(pane: panes[1])
        _ = try await focusIntent.perform()
        XCTAssertEqual(rec.focusedPanes, [PaneKey("devbox", 42)])

        let actionIntent = RunThurmActionIntent(actionID: "git.status")
        _ = try await actionIntent.perform()
        XCTAssertEqual(rec.ranActions.first?.name, "git.status")

        XCTAssertEqual(ThurmShortcutsProvider.appShortcuts.count, 5)
    }

    // MARK: - Finder Services

    func testFinderServicesPasteboardExtractionAndBatchCap() throws {
        let root = try makeTempDir(name: "finder")
        let folderA = root.appendingPathComponent("folderA", isDirectory: true)
        let folderB = root.appendingPathComponent("folderB", isDirectory: true)
        try FileManager.default.createDirectory(at: folderA, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: folderB, withIntermediateDirectories: true)
        let fileInA = folderA.appendingPathComponent("script.sh")
        try Data("echo ok".utf8).write(to: fileInA)

        let (bridge, rec) = makeStubBridge()
        let provider = FinderServicesProvider(bridge: bridge, isSessionReady: { true })

        // 1. Directory + file in same folder deduplicates to 1 tab.
        let pboard1 = NSPasteboard.withUniqueName()
        defer { pboard1.releaseGlobally() }
        pboard1.writeObjects([folderA as NSURL, fileInA as NSURL, folderB as NSURL])

        var err1: NSString?
        let res1 = provider.handleService(pboard: pboard1, newWindow: false, error: &err1)
        XCTAssertNil(err1)
        XCTAssertEqual(try res1.get(), [folderA.path, folderB.path])
        XCTAssertEqual(rec.openedTabs.map(\.directory), [folderA.path, folderB.path])

        // 2. Non-existent path returns error pointer.
        let pboardMissing = NSPasteboard.withUniqueName()
        defer { pboardMissing.releaseGlobally() }
        pboardMissing.writeObjects([root.appendingPathComponent("does-not-exist") as NSURL])

        var err2: NSString?
        let res2 = provider.handleService(pboard: pboardMissing, newWindow: false, error: &err2)
        XCTAssertNotNil(err2)
        if case .success = res2 { XCTFail("Expected failure for missing path") }

        // 3. Rejects non-file URLs and NUL paths.
        let pboardBad = NSPasteboard.withUniqueName()
        defer { pboardBad.releaseGlobally() }
        pboardBad.setPropertyList(["/tmp/bad\0dir", "relative/dir"], forType: NSPasteboard.PasteboardType("NSFilenamesPboardType"))
        pboardBad.setString("https://example.com/not-a-file", forType: .fileURL)

        var err3: NSString?
        let res3 = provider.handleService(pboard: pboardBad, newWindow: false, error: &err3)
        XCTAssertNotNil(err3)
        if case .success = res3 { XCTFail("Expected failure for invalid URLs") }

        // 4. Batch cap > 10 caps opened windows at 10.
        var manyDirs: [NSURL] = []
        for i in 0..<15 {
            let sub = root.appendingPathComponent("batch-\(i)", isDirectory: true)
            try FileManager.default.createDirectory(at: sub, withIntermediateDirectories: true)
            manyDirs.append(sub as NSURL)
        }
        let pboardBatch = NSPasteboard.withUniqueName()
        defer { pboardBatch.releaseGlobally() }
        pboardBatch.writeObjects(manyDirs)

        var err4: NSString?
        let res4 = provider.handleService(pboard: pboardBatch, newWindow: true, error: &err4)
        XCTAssertNil(err4)
        XCTAssertEqual(try res4.get().count, 10)
        XCTAssertEqual(rec.openedWindows.count, 10)

        // 5. Cold launch queues instead of opening immediately.
        var queued: [([String], Bool)] = []
        let coldProvider = FinderServicesProvider(
            bridge: bridge,
            isSessionReady: { false },
            enqueueColdLaunchOpen: { dirs, newWin in queued.append((dirs, newWin)) }
        )
        let pboardCold = NSPasteboard.withUniqueName()
        defer { pboardCold.releaseGlobally() }
        pboardCold.writeObjects([folderA as NSURL])
        coldProvider.openWindowAtFolderInThurm(pboardCold, userData: nil, error: nil)
        XCTAssertEqual(queued.count, 1)
        XCTAssertEqual(queued.first?.0, [folderA.path])
        XCTAssertEqual(queued.first?.1, true)
    }

    // MARK: - Continuity Handoff (`com.thurm.view-pane`)

    func testHandoffPayloadEncodeDecodeValidationAndPrivacyFlags() throws {
        XCTAssertEqual(HandoffCoordinator.activityType, "com.thurm.view-pane")

        // Local payload round-trip + privacy flags + exact iOS wire keys.
        let localPayload = try XCTUnwrap(HandoffPayload(
            host: "Nikola’s MacBook Pro",
            pane: 7,
            workspace: "Coding",
            cwd: "/Users/dev/project"
        ))
        let localActivity = NSUserActivity(activityType: HandoffCoordinator.activityType)
        localPayload.apply(to: localActivity, isLocalOrigin: true)

        XCTAssertTrue(localActivity.isEligibleForHandoff)
        XCTAssertFalse(localActivity.isEligibleForSearch)
        XCTAssertFalse(localActivity.isEligibleForPublicIndexing)
        XCTAssertEqual(localActivity.title, "Thurm — Coding")
        XCTAssertEqual(localActivity.requiredUserInfoKeys, Set(["host", "pane"]))
        XCTAssertEqual(localActivity.userInfo?["host"] as? String, "Nikola’s MacBook Pro")
        XCTAssertEqual((localActivity.userInfo?["pane"] as? NSNumber)?.uint64Value, 7)
        XCTAssertEqual(
            localActivity.webpageURL?.absoluteString,
            "https://thurm.sh/open?host=Nikola%E2%80%99s%20MacBook%20Pro&pane=7"
        )
        XCTAssertEqual(HandoffPayload.decode(from: localActivity), localPayload)

        // Remote payload never leaks remote hostname or cwd in activity title.
        let remotePayload = try XCTUnwrap(HandoffPayload(
            host: "secret-prod-bastion",
            pane: 42,
            workspace: "Ops",
            cwd: "/var/private/app"
        ))
        let remoteActivity = NSUserActivity(activityType: HandoffCoordinator.activityType)
        remotePayload.apply(to: remoteActivity, isLocalOrigin: false)
        XCTAssertEqual(remoteActivity.title, "Thurm")
        XCTAssertFalse(remoteActivity.isEligibleForPublicIndexing)
        XCTAssertEqual(remoteActivity.webpageURL?.absoluteString, "https://thurm.sh/open?host=secret-prod-bastion&pane=42")
        XCTAssertEqual(HandoffPayload.decode(from: remoteActivity), remotePayload)

        // Interop with iOS `com.thurm.view-pane` without workspace/cwd, and webpageURL fallbacks.
        let iosActivity = NSUserActivity(activityType: "com.thurm.view-pane")
        iosActivity.userInfo = ["host": "devbox", "pane": NSNumber(value: 42)]
        XCTAssertEqual(
            HandoffPayload.decode(from: iosActivity),
            HandoffPayload(host: "devbox", pane: 42, workspace: "", cwd: nil)
        )

        let iosWebActivity = NSUserActivity(activityType: "com.thurm.view-pane")
        iosWebActivity.webpageURL = URL(string: "https://thurm.sh/open?host=local&pane=1")
        XCTAssertEqual(
            HandoffPayload.decode(from: iosWebActivity),
            HandoffPayload(host: localHost, pane: 1, workspace: "", cwd: nil)
        )

        XCTAssertEqual(
            HandoffPayload.decodeWebpageURL(URL(string: "thurm://open?host=devbox&pane=9")!),
            HandoffPayload(host: "devbox", pane: 9, workspace: "", cwd: nil)
        )
        XCTAssertNil(HandoffPayload.decodeWebpageURL(URL(string: "https://evil.example/open?host=local&pane=1")!))

        // Malformed / missing / oversized rejections.
        let wrongType = NSUserActivity(activityType: "com.example.other")
        wrongType.userInfo = localActivity.userInfo
        XCTAssertNil(HandoffPayload.decode(from: wrongType))

        let badVersion = NSUserActivity(activityType: HandoffCoordinator.activityType)
        badVersion.userInfo = ["version": 2, "host": "local", "pane": 1, "workspace": "Main"]
        XCTAssertNil(HandoffPayload.decode(from: badVersion))

        let boolVersion = NSUserActivity(activityType: HandoffCoordinator.activityType)
        boolVersion.userInfo = ["version": NSNumber(value: true), "host": "local", "pane": 1, "workspace": "Main"]
        XCTAssertNil(HandoffPayload.decode(from: boolVersion))

        let boolPane = NSUserActivity(activityType: HandoffCoordinator.activityType)
        boolPane.userInfo = ["host": "local", "pane": NSNumber(value: true)]
        XCTAssertNil(HandoffPayload.decode(from: boolPane))

        let negPane = NSUserActivity(activityType: HandoffCoordinator.activityType)
        negPane.userInfo = ["host": "local", "pane": -5]
        XCTAssertNil(HandoffPayload.decode(from: negPane))

        let floatPane = NSUserActivity(activityType: HandoffCoordinator.activityType)
        floatPane.userInfo = ["host": "local", "pane": 1.5]
        XCTAssertNil(HandoffPayload.decode(from: floatPane))

        let oversizedHost = NSUserActivity(activityType: HandoffCoordinator.activityType)
        oversizedHost.userInfo = [
            "host": String(repeating: "h", count: 300),
            "pane": 1,
        ]
        XCTAssertNil(HandoffPayload.decode(from: oversizedHost))

        let badCwd = NSUserActivity(activityType: HandoffCoordinator.activityType)
        badCwd.userInfo = ["host": "local", "pane": 1, "cwd": "relative/path"]
        XCTAssertNil(HandoffPayload.decode(from: badCwd))

        let nulCwd = NSUserActivity(activityType: HandoffCoordinator.activityType)
        nulCwd.userInfo = ["host": "local", "pane": 1, "cwd": "/tmp/\0x"]
        XCTAssertNil(HandoffPayload.decode(from: nulCwd))
    }

    func testHandoffCoordinatorLifecycleAndRouting() throws {
        let dir = try makeTempDir(name: "handoff")
        let (bridge, rec) = makeStubBridge()
        var active = true
        let coordinator = HandoffCoordinator(
            bridge: bridge,
            isAppActive: { active },
            localHostNames: {
                HandoffCoordinator.LocalHostNames(
                    localizedName: "Nikola’s MacBook Pro",
                    hostName: "nikolas-mbp.local"
                )
            }
        )

        // Publishes Mac's localizedName for local panes so iOS matches the paired Mac.
        coordinator.refreshFromSession()
        XCTAssertEqual(coordinator.currentPayload?.host, "Nikola’s MacBook Pro")
        XCTAssertEqual(coordinator.currentPayload?.pane, 1)
        XCTAssertEqual(coordinator.currentActivity?.activityType, "com.thurm.view-pane")
        XCTAssertEqual(coordinator.currentActivity?.isEligibleForHandoff, true)
        XCTAssertEqual(
            coordinator.currentActivity?.webpageURL?.absoluteString,
            "https://thurm.sh/open?host=Nikola%E2%80%99s%20MacBook%20Pro&pane=1"
        )

        coordinator.resignActive()
        XCTAssertEqual(coordinator.currentActivity?.isEligibleForHandoff, false)

        active = false
        coordinator.refreshFromSession()
        XCTAssertEqual(coordinator.currentActivity?.isEligibleForHandoff, false)

        active = true
        coordinator.refreshFromSession()
        XCTAssertEqual(coordinator.currentActivity?.isEligibleForHandoff, true)

        coordinator.invalidate()
        XCTAssertNil(coordinator.currentActivity)
        XCTAssertNil(coordinator.currentPayload)

        // Incoming matching remote pane focuses existing pane.
        let matchingRemote = NSUserActivity(activityType: "com.thurm.view-pane")
        matchingRemote.userInfo = ["host": "devbox", "pane": NSNumber(value: 42)]
        XCTAssertTrue(coordinator.handleIncoming(matchingRemote))
        XCTAssertEqual(rec.focusedPanes, [PaneKey("devbox", 42)])

        // Incoming Mac localizedName, hostName (with or without `.local`, case-insensitive), and empty host all resolve to localHost.
        for localName in ["Nikola’s MacBook Pro", "nikola’s macbook pro", "NIKOLAS-MBP.LOCAL", "nikolas-mbp", ""] {
            rec.focusedPanes.removeAll()
            let localIncoming = NSUserActivity(activityType: "com.thurm.view-pane")
            localIncoming.userInfo = ["host": localName, "pane": NSNumber(value: 1)]
            XCTAssertTrue(coordinator.handleIncoming(localIncoming), "Expected local resolution for host '\(localName)'")
            XCTAssertEqual(rec.focusedPanes, [PaneKey(localHost, 1)])
        }

        // Incoming local pane with unknown id falls back to local cwd.
        let localFallback = NSUserActivity(activityType: "com.thurm.view-pane")
        localFallback.userInfo = ["host": "nikolas-mbp", "pane": NSNumber(value: 9999), "cwd": dir.path]
        XCTAssertTrue(coordinator.handleIncoming(localFallback))
        XCTAssertEqual(rec.openedTabs.last?.directory, dir.path)
        XCTAssertEqual(rec.openedTabs.last?.host, localHost)

        // Unknown remote host fails closed.
        let unknownHost = NSUserActivity(activityType: "com.thurm.view-pane")
        unknownHost.userInfo = ["host": "untrusted.evil", "pane": NSNumber(value: 1)]
        XCTAssertFalse(coordinator.handleIncoming(unknownHost))
    }
}
