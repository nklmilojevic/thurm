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
        AppIntentsBridge.isSessionReady = { SessionManager.shared.sessionReady }
        AppIntentsBridge.sessionWaitTimeout = .seconds(3)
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
        localKind: ((String) -> ItemKind?)? = nil,
        openTabResult: ((String?, HostId?) -> PaneKey?)? = nil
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
                if let openTabResult { return openTabResult(dir, host) }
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
        let repoSdefURL = repoRoot().appendingPathComponent("macos/Resources/Thurm.sdef")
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

        let classNodes = try suite.nodes(forXPath: "class") as? [XMLElement] ?? []
        let classNames = classNodes.compactMap { $0.attribute(forName: "name")?.stringValue }
        XCTAssertEqual(Set(classNames), ["terminal window", "workspace", "pane", "remote host"])

        let extNames = try suite.nodes(forXPath: "class-extension/@extends").compactMap(\.stringValue)
        XCTAssertEqual(extNames, ["application"])

        let appElements = try suite.nodes(forXPath: "class-extension/element/@type").compactMap(\.stringValue)
        XCTAssertEqual(Set(appElements), ["terminal window", "workspace", "pane", "remote host"])

        let commandNodes = try suite.nodes(forXPath: "command") as? [XMLElement] ?? []
        let commandNames = commandNodes.compactMap { $0.attribute(forName: "name")?.stringValue }
        XCTAssertEqual(
            Set(commandNames),
            ["new terminal", "split pane", "focus pane", "send text", "switch workspace", "perform action"]
        )

        let commandCodes = commandNodes.compactMap { $0.attribute(forName: "code")?.stringValue }
        XCTAssertEqual(commandCodes.count, Set(commandCodes).count, "Command 8-char AppleEvent codes must be unique")
        for code in commandCodes {
            XCTAssertEqual(code.count, 8, "Unexpected command code length: \(code)")
        }

        // Verify 1:1 non-colliding 4-char codes across classes, enumerations, enumerators, properties, and parameters.
        let classCodes = Set(classNodes.compactMap { $0.attribute(forName: "code")?.stringValue })
        let enumCodes = Set(try suite.nodes(forXPath: "enumeration/@code").compactMap(\.stringValue))
        let enumeratorCodes = Set(try suite.nodes(forXPath: "enumeration/enumerator/@code").compactMap(\.stringValue))
        let propertyCodes = Set(try suite.nodes(forXPath: ".//property/@code").compactMap(\.stringValue))
        let paramCodes = Set(try suite.nodes(forXPath: "command/parameter/@code").compactMap(\.stringValue))

        XCTAssertEqual(classCodes.count, classNodes.count)
        XCTAssertTrue(classCodes.isDisjoint(with: enumCodes))
        XCTAssertTrue(classCodes.isDisjoint(with: enumeratorCodes))
        XCTAssertTrue(classCodes.isDisjoint(with: propertyCodes))
        XCTAssertTrue(classCodes.isDisjoint(with: paramCodes))
        XCTAssertTrue(propertyCodes.isDisjoint(with: paramCodes), "Parameter codes must not collide with property codes")
        XCTAssertTrue(enumCodes.isDisjoint(with: paramCodes))
        XCTAssertTrue(enumeratorCodes.isDisjoint(with: paramCodes))

        // Verify each class's own properties have unique codes and cocoa keys.
        for cls in classNodes {
            let props = try cls.nodes(forXPath: "property") as? [XMLElement] ?? []
            let codes = props.compactMap { $0.attribute(forName: "code")?.stringValue }
            XCTAssertEqual(codes.count, Set(codes).count)
            let cocoaKeys = props.compactMap { try? $0.nodes(forXPath: "cocoa/@key").first?.stringValue }
            XCTAssertEqual(cocoaKeys.count, Set(cocoaKeys).count)
        }

        // Verify no command parameter shares a name with a class (`pane`).
        let paramNames = Set(try suite.nodes(forXPath: "command/parameter/@name").compactMap(\.stringValue))
        XCTAssertTrue(paramNames.isDisjoint(with: Set(classNames)))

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
        XCTAssertEqual(activityTypes, [HandoffCoordinator.activityType])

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
        XCTAssertTrue(buildScript.contains("THURM_SWIFT_BUILD_SYSTEM:-swiftbuild"))
        XCTAssertTrue(buildScript.contains("release/extract-appintents.sh"))

        let extractScriptURL = repoRoot().appendingPathComponent("macos/release/extract-appintents.sh")
        let extractScript = try String(contentsOf: extractScriptURL, encoding: .utf8)
        XCTAssertTrue(extractScript.contains("Thurm-p.build"))
        XCTAssertTrue(extractScript.contains("Thurm-product.build"))
        XCTAssertTrue(extractScript.contains("Thurm.build"))
        XCTAssertTrue(extractScript.contains("appintentsmetadataprocessor"))
        XCTAssertTrue(extractScript.contains("Metadata.appintents/extract.actionsdata"))

        let ciURL = repoRoot().appendingPathComponent(".github/workflows/ci.yml")
        let ciText = try String(contentsOf: ciURL, encoding: .utf8)
        XCTAssertTrue(ciText.contains("macos/(Sources/|Tests/|Resources/|Package\\."))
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

        // activePane() must not fall back to panes.first when no pane is active.
        let inactivePane = AutomationPaneSnapshot(
            key: PaneKey(localHost, 5),
            title: "bg",
            cwd: "/tmp",
            isAlive: true,
            active: false,
            workspaceID: 1,
            workspaceName: "Main",
            windowID: 100
        )
        let (inactiveBridge, _) = makeStubBridge(panes: [inactivePane])
        XCTAssertNil(inactiveBridge.activePane())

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

        // File resolves to parent directory; multi-folder newWindow opens first as newWindow and rest as tabs.
        let dir2 = try makeTempDir(name: "bridge2")
        let openedBatch = try bridge.openFinderURLs([file, dir2], newWindow: true)
        XCTAssertEqual(openedBatch.count, 2)
        XCTAssertEqual(rec.openedWindows.map(\.directory), [dir.path])
        XCTAssertEqual(rec.openedTabs.last?.directory, dir2.path)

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

        // Reject file:// URLs with non-local host, allow file://localhost.
        XCTAssertThrowsError(try AutomationValidation.resolveDirectory(forOpened: URL(string: "file://evil.example/tmp")!))
        XCTAssertEqual(
            try AutomationValidation.resolveDirectory(
                forOpened: URL(string: "file://localhost" + dir.path.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed)!)!
            ),
            dir.path
        )

        // Reject NUL, format scalars, whitespace/empty optional strings, relative paths, and missing directories.
        XCTAssertThrowsError(try bridge.openTerminal(directory: "/tmp/\0evil"))
        XCTAssertThrowsError(try bridge.openTerminal(directory: "/tmp/\u{0600}evil"))
        XCTAssertThrowsError(try bridge.openTerminal(directory: "/tmp/\u{202E}evil"))
        XCTAssertThrowsError(try bridge.openTerminal(directory: ""))
        XCTAssertThrowsError(try bridge.openTerminal(directory: "   "))
        XCTAssertThrowsError(try bridge.openTerminal(host: ""))
        XCTAssertThrowsError(try bridge.openTerminal(host: " \t "))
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

        // Explicit dead pane fails, and implicit active dead pane also fails.
        XCTAssertThrowsError(try bridge.splitPane(direction: .right, targetPane: "local:99")) { err in
            XCTAssertEqual(err as? AutomationError, .paneNotAlive("local:99"))
        }
        let deadActive = AutomationPaneSnapshot(
            key: PaneKey(localHost, 99),
            title: "exited",
            cwd: "/tmp",
            isAlive: false,
            active: true,
            workspaceID: 1,
            workspaceName: "Main",
            windowID: 100
        )
        let (deadActiveBridge, _) = makeStubBridge(panes: [deadActive])
        XCTAssertThrowsError(try deadActiveBridge.splitPane(direction: .right, targetPane: nil)) { err in
            XCTAssertEqual(err as? AutomationError, .paneNotAlive("local:99"))
        }

        // Non-nil empty / whitespace / control optional pane IDs must fail closed (never fall back to active pane).
        XCTAssertThrowsError(try bridge.sendText("ls\n", toPane: ""))
        XCTAssertThrowsError(try bridge.sendText("ls\n", toPane: "   "))
        XCTAssertThrowsError(try bridge.sendText("ls\n", toPane: "\n"))
        XCTAssertThrowsError(try bridge.splitPane(direction: .right, targetPane: ""))
        XCTAssertThrowsError(try bridge.splitPane(direction: .right, directory: ""))
        XCTAssertThrowsError(try bridge.performAction(named: "git.status", onHost: " "))
        XCTAssertTrue(rec.sentTexts.isEmpty)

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

    func testScriptingKVCCommandsAndStrictErrors() throws {
        let dir = try makeTempDir(name: "scripting")
        let (bridge, rec) = makeStubBridge()
        ScriptingBridgeHandler.bridge = bridge

        let app = NSApplication.shared
        let delegate = AppDelegate()
        XCTAssertTrue(delegate.application(app, delegateHandlesKey: "scriptingTerminalWindows"))
        XCTAssertTrue(delegate.application(app, delegateHandlesKey: "scriptingWorkspaces"))
        XCTAssertTrue(delegate.application(app, delegateHandlesKey: "scriptingPanes"))
        XCTAssertTrue(delegate.application(app, delegateHandlesKey: "scriptingRemoteHosts"))
        XCTAssertTrue(delegate.application(app, delegateHandlesKey: "scriptingActivePane"))
        XCTAssertTrue(delegate.application(app, delegateHandlesKey: "scriptingCurrentWorkspace"))
        XCTAssertFalse(delegate.application(app, delegateHandlesKey: "arbitraryPrivateKey"))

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
        XCTAssertEqual(delegate.scriptingActivePane?.name, "zsh")
        XCTAssertEqual(delegate.scriptingActivePane?.title, "zsh")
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

        // Wrong-type optional parameters must fail closed without touching the active pane.
        let sentCountBefore = rec.sentTexts.count
        let wrongTypeSend = ThurmSendTextCommand()
        wrongTypeSend.directParameter = "echo nope\n"
        wrongTypeSend.arguments = ["paneID": NSNumber(value: 123)]
        _ = wrongTypeSend.performDefaultImplementation()
        XCTAssertEqual(wrongTypeSend.scriptErrorNumber, NSArgumentsWrongScriptError)
        XCTAssertEqual(rec.sentTexts.count, sentCountBefore)

        let wrongTypeBool = ThurmNewTerminalCommand()
        wrongTypeBool.arguments = ["newWindow": "not-a-bool"]
        _ = wrongTypeBool.performDefaultImplementation()
        XCTAssertEqual(wrongTypeBool.scriptErrorNumber, NSArgumentsWrongScriptError)

        let badCmd = ThurmSendTextCommand()
        badCmd.directParameter = "bad\0text"
        _ = badCmd.performDefaultImplementation()
        XCTAssertEqual(badCmd.scriptErrorNumber, NSArgumentsWrongScriptError)
        XCTAssertNotNil(badCmd.scriptErrorString)

        // Operational / receiver errors map to NSReceiversCantHandleCommandScriptError, operationFailed -> NSInternalScriptError.
        let missingPaneCmd = ThurmFocusPaneCommand()
        missingPaneCmd.directParameter = "local:999"
        _ = missingPaneCmd.performDefaultImplementation()
        XCTAssertEqual(missingPaneCmd.scriptErrorNumber, NSReceiversCantHandleCommandScriptError)

        let (failingOpenBridge, _) = makeStubBridge(openTabResult: { _, _ in nil })
        ScriptingBridgeHandler.bridge = failingOpenBridge
        let failedOpenCmd = ThurmNewTerminalCommand()
        _ = failedOpenCmd.performDefaultImplementation()
        XCTAssertEqual(failedOpenCmd.scriptErrorNumber, NSInternalScriptError)
    }

    // MARK: - App Intents

    func testAppIntentsQueriesLimitsAndSessionReadyWait() async throws {
        let dir = try makeTempDir(name: "intents")
        let (bridge, rec) = makeStubBridge()
        AppIntentsBridge.bridge = bridge
        AppIntentsBridge.isSessionReady = { true }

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

        // Bound check: > 128 entities are capped at AppIntentsBridge.maxQueryResults (128).
        let manyPanes = (1...160).map { idx in
            AutomationPaneSnapshot(
                key: PaneKey(localHost, UInt64(idx)),
                title: "pane-\(idx)",
                cwd: "/tmp",
                isAlive: true,
                active: idx == 1,
                workspaceID: 1,
                workspaceName: "Main",
                windowID: 1
            )
        }
        let (manyBridge, _) = makeStubBridge(panes: manyPanes)
        AppIntentsBridge.bridge = manyBridge
        let suggestedMany = try await PaneEntityQuery().suggestedEntities()
        XCTAssertEqual(suggestedMany.count, AppIntentsBridge.maxQueryResults)
        let fetchedMany = try await PaneEntityQuery().entities(for: (1...160).map { "local:\($0)" })
        XCTAssertEqual(fetchedMany.count, AppIntentsBridge.maxQueryResults)

        // Cold-launch wait flips from false -> true deterministically after initial poll.
        AppIntentsBridge.bridge = bridge
        var becameReady = false
        var readyChecks = 0
        AppIntentsBridge.isSessionReady = {
            readyChecks += 1
            if readyChecks >= 2 { becameReady = true }
            return becameReady
        }
        AppIntentsBridge.sessionWaitTimeout = .seconds(3)
        let delayedIntent = FocusPaneIntent(pane: panes[1])
        _ = try await delayedIntent.perform()
        XCTAssertTrue(becameReady)
        XCTAssertGreaterThanOrEqual(readyChecks, 2)
        XCTAssertEqual(rec.focusedPanes.last, PaneKey("devbox", 42))
    }

    // MARK: - Finder Services & Cold-Launch Queues

    func testFinderServicesPasteboardExtractionBatchCapAndColdLaunch() throws {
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

        // 3. Rejects non-file URLs, non-localhost file:// URLs, and NUL paths.
        let pboardBad = NSPasteboard.withUniqueName()
        defer { pboardBad.releaseGlobally() }
        pboardBad.setPropertyList(
            ["/tmp/bad\0dir", "relative/dir"],
            forType: NSPasteboard.PasteboardType("NSFilenamesPboardType")
        )
        pboardBad.setString("file://evil.example/tmp", forType: .fileURL)

        var err3: NSString?
        let res3 = provider.handleService(pboard: pboardBad, newWindow: false, error: &err3)
        XCTAssertNotNil(err3)
        if case .success = res3 { XCTFail("Expected failure for invalid URLs") }

        // 4. Batch cap > 10 caps at 10 (1 new window on first folder + 9 tabs in that window).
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
        XCTAssertEqual(rec.openedWindows.count, 1)
        XCTAssertEqual(rec.openedTabs.count, 2 + 9)

        // 5. Candidate inspection cap (> 64 URLs) skips candidates beyond 64.
        var candidateURLs: [URL] = []
        for i in 0..<70 {
            candidateURLs.append(root.appendingPathComponent("missing-\(i)"))
        }
        candidateURLs.append(folderA) // index 70, past maxPasteboardCandidates = 64
        XCTAssertThrowsError(try bridge.resolveFinderDirectories(candidateURLs))

        // 6. Cold-launch AppDelegate queues cap at 10 across multiple batches, Handoff stores last-wins payload, and drain runs them cleanly.
        let delegate = AppDelegate()
        delegate.isSessionReadyOverride = { false }
        let batchA = (0..<7).map { "/tmp/cold-\($0)" }
        let batchB = (7..<15).map { "/tmp/cold-\($0)" }
        delegate.enqueuePendingFinderDirectories(batchA, newWindow: true)
        delegate.enqueuePendingFinderDirectories(batchB, newWindow: false)
        XCTAssertEqual(delegate.pendingFinderOpens.count, 10)
        XCTAssertEqual(delegate.pendingFinderOpens.first?.newWindow, true)
        XCTAssertEqual(delegate.pendingFinderOpens.dropFirst().filter(\.newWindow).count, 0)

        let app = NSApplication.shared
        let act1 = NSUserActivity(activityType: HandoffCoordinator.activityType)
        act1.userInfo = ["host": "local", "pane": NSNumber(value: 1)]
        let act2 = NSUserActivity(activityType: HandoffCoordinator.activityType)
        act2.userInfo = ["host": "devbox", "pane": NSNumber(value: 42)]
        XCTAssertTrue(delegate.application(app, continue: act1, restorationHandler: { _ in }))
        XCTAssertTrue(delegate.application(app, continue: act2, restorationHandler: { _ in }))
        XCTAssertEqual(delegate.pendingHandoffPayload, HandoffPayload(host: "devbox", pane: 42))

        let (drainBridge, drainRec) = makeStubBridge(
            localKind: { $0.hasPrefix("/tmp/cold-") ? .directory : nil }
        )
        let drainCoordinator = HandoffCoordinator(bridge: drainBridge, isAppActive: { true })
        delegate.drainPendingAutomationQueues(bridge: drainBridge, handoff: drainCoordinator)
        XCTAssertTrue(delegate.pendingFinderOpens.isEmpty)
        XCTAssertNil(delegate.pendingHandoffPayload)
        XCTAssertEqual(drainRec.openedWindows.count, 1)
        XCTAssertEqual(drainRec.openedTabs.count, 9)
        XCTAssertEqual(drainRec.focusedPanes, [PaneKey("devbox", 42)])
    }

    // MARK: - Continuity Handoff (`com.thurm.view-pane`)

    func testHandoffPayloadEncodeDecodeValidationAndPrivacyFlags() throws {
        XCTAssertEqual(HandoffCoordinator.activityType, "com.thurm.view-pane")

        // Local payload round-trip + privacy flags + exact iOS wire keys (no cwd/workspace in userInfo).
        let localPayload = try XCTUnwrap(HandoffPayload(
            host: "Studio MacBook Pro",
            pane: 7
        ))
        let localActivity = NSUserActivity(activityType: HandoffCoordinator.activityType)
        localPayload.apply(to: localActivity, isLocalOrigin: true, workspaceLabel: "Coding")

        XCTAssertTrue(localActivity.isEligibleForHandoff)
        XCTAssertFalse(localActivity.isEligibleForSearch)
        XCTAssertFalse(localActivity.isEligibleForPublicIndexing)
        XCTAssertEqual(localActivity.title, "Thurm — Coding")
        XCTAssertEqual(localActivity.requiredUserInfoKeys, Set(["host", "pane"]))
        XCTAssertEqual(localActivity.userInfo?.keys.map { "\($0)" }.sorted(), ["host", "pane"])
        XCTAssertNil(localActivity.userInfo?["cwd"])
        XCTAssertNil(localActivity.userInfo?["workspace"])
        XCTAssertEqual(localActivity.userInfo?["host"] as? String, "Studio MacBook Pro")
        XCTAssertEqual((localActivity.userInfo?["pane"] as? NSNumber)?.uint64Value, 7)
        XCTAssertNil(localActivity.webpageURL)
        XCTAssertEqual(HandoffPayload.decode(from: localActivity), localPayload)

        // Remote payload never leaks remote hostname in activity title or webpageURL.
        let remotePayload = try XCTUnwrap(HandoffPayload(
            host: "secret-prod-bastion",
            pane: 42
        ))
        let remoteActivity = NSUserActivity(activityType: HandoffCoordinator.activityType)
        remotePayload.apply(to: remoteActivity, isLocalOrigin: false, workspaceLabel: "Ops")
        XCTAssertEqual(remoteActivity.title, "Thurm")
        XCTAssertFalse(remoteActivity.isEligibleForPublicIndexing)
        XCTAssertNil(remoteActivity.webpageURL)
        XCTAssertEqual(HandoffPayload.decode(from: remoteActivity), remotePayload)

        // Interop with webpageURL fallbacks (HTTPS & thurm://).
        let iosWebActivity = NSUserActivity(activityType: "com.thurm.view-pane")
        iosWebActivity.webpageURL = URL(string: "https://thurm.sh/open?host=local&pane=1")
        XCTAssertEqual(
            HandoffPayload.decode(from: iosWebActivity),
            HandoffPayload(host: localHost, pane: 1)
        )
        XCTAssertEqual(
            HandoffPayload.decodeWebpageURL(URL(string: "thurm://open?host=devbox&pane=9")!),
            HandoffPayload(host: "devbox", pane: 9)
        )
        XCTAssertNil(HandoffPayload.decodeWebpageURL(URL(string: "https://evil.example/open?host=local&pane=1")!))
        XCTAssertNil(HandoffPayload.decodeWebpageURL(URL(string: "https://thurm.sh/open?host=local&pane=1&cmd=ls")!))
        XCTAssertNil(HandoffPayload.decodeWebpageURL(URL(string: "https://thurm.sh/open?host=&pane=1")!))

        // Large-float & integer edge cases (P0-3 regression tests).
        XCTAssertEqual(HandoffPayload.parsePaneNumber(NSNumber(value: UInt64.max)), UInt64.max)
        XCTAssertNil(HandoffPayload.parsePaneNumber(NSNumber(value: 1e20)))
        XCTAssertNil(HandoffPayload.parsePaneNumber(NSNumber(value: Double(UInt64.max)))) // 2^64
        XCTAssertNil(HandoffPayload.parsePaneNumber(NSNumber(value: Double.nan)))
        XCTAssertNil(HandoffPayload.parsePaneNumber(NSNumber(value: Double.infinity)))
        XCTAssertNil(HandoffPayload.parsePaneNumber(NSNumber(value: -1.0)))
        XCTAssertNil(HandoffPayload.parsePaneNumber(NSNumber(value: 1.5)))
        XCTAssertNil(HandoffPayload.parseExactInt(NSNumber(value: Double(Int.max)))) // 2^63
        XCTAssertNil(HandoffPayload.parseExactInt(NSNumber(value: UInt64.max)))
        XCTAssertEqual(HandoffPayload.parseExactInt(NSNumber(value: 1)), 1)

        // Malformed / missing / empty / oversized rejections.
        let wrongType = NSUserActivity(activityType: "com.example.other")
        wrongType.userInfo = localActivity.userInfo
        XCTAssertNil(HandoffPayload.decode(from: wrongType))

        let emptyHost = NSUserActivity(activityType: HandoffCoordinator.activityType)
        emptyHost.userInfo = ["host": "", "pane": 1]
        XCTAssertNil(HandoffPayload.decode(from: emptyHost))

        let badVersion = NSUserActivity(activityType: HandoffCoordinator.activityType)
        badVersion.userInfo = ["version": 2, "host": "local", "pane": 1]
        XCTAssertNil(HandoffPayload.decode(from: badVersion))

        let boolVersion = NSUserActivity(activityType: HandoffCoordinator.activityType)
        boolVersion.userInfo = ["version": NSNumber(value: true), "host": "local", "pane": 1]
        XCTAssertNil(HandoffPayload.decode(from: boolVersion))

        let boolPane = NSUserActivity(activityType: HandoffCoordinator.activityType)
        boolPane.userInfo = ["host": "local", "pane": NSNumber(value: true)]
        XCTAssertNil(HandoffPayload.decode(from: boolPane))

        let negPane = NSUserActivity(activityType: HandoffCoordinator.activityType)
        negPane.userInfo = ["host": "local", "pane": -5]
        XCTAssertNil(HandoffPayload.decode(from: negPane))

        let oversizedHost = NSUserActivity(activityType: HandoffCoordinator.activityType)
        oversizedHost.userInfo = [
            "host": String(repeating: "h", count: 300),
            "pane": 1,
        ]
        XCTAssertNil(HandoffPayload.decode(from: oversizedHost))
    }

    func testHandoffCoordinatorLifecycleAndRouting() throws {
        let (bridge, rec) = makeStubBridge()
        var active = true
        let coordinator = HandoffCoordinator(
            bridge: bridge,
            isAppActive: { active },
            localHostNames: {
                HandoffCoordinator.LocalHostNames(
                    localizedName: "Studio MacBook Pro",
                    hostName: "studio-mbp.local"
                )
            }
        )
        defer { coordinator.invalidate() }

        // Publishes Mac's localizedName for local panes so iOS matches the paired Mac.
        coordinator.refreshFromSession()
        XCTAssertEqual(coordinator.currentPayload?.host, "Studio MacBook Pro")
        XCTAssertEqual(coordinator.currentPayload?.pane, 1)
        XCTAssertEqual(coordinator.currentActivity?.activityType, "com.thurm.view-pane")
        XCTAssertEqual(coordinator.currentActivity?.isEligibleForHandoff, true)
        XCTAssertNil(coordinator.currentActivity?.webpageURL)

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

        // Dead active pane or disconnected host invalidates activity (P1-8).
        let deadActive = AutomationPaneSnapshot(
            key: PaneKey(localHost, 1),
            title: "exited",
            cwd: "/tmp",
            isAlive: false,
            active: true,
            workspaceID: 1,
            workspaceName: "Main",
            windowID: 100
        )
        let (deadBridge, _) = makeStubBridge(panes: [deadActive])
        coordinator.bridge = deadBridge
        coordinator.publish(HandoffPayload(host: "Studio MacBook Pro", pane: 1)!)
        XCTAssertNotNil(coordinator.currentActivity)
        coordinator.refreshFromSession()
        XCTAssertNil(coordinator.currentActivity)

        let (disconnectedBridge, _) = makeStubBridge(connectedHosts: [])
        coordinator.bridge = disconnectedBridge
        coordinator.publish(HandoffPayload(host: "Studio MacBook Pro", pane: 1)!)
        XCTAssertNotNil(coordinator.currentActivity)
        coordinator.refreshFromSession()
        XCTAssertNil(coordinator.currentActivity)

        coordinator.bridge = bridge

        // Incoming matching remote pane focuses existing pane.
        let matchingRemote = NSUserActivity(activityType: "com.thurm.view-pane")
        matchingRemote.userInfo = ["host": "devbox", "pane": NSNumber(value: 42)]
        XCTAssertTrue(coordinator.handleIncoming(matchingRemote))
        XCTAssertEqual(rec.focusedPanes, [PaneKey("devbox", 42)])

        // Incoming Mac localizedName and hostName (with or without `.local`, case-insensitive) resolve to localHost; empty fails closed.
        for localName in ["Studio MacBook Pro", "studio macbook pro", "STUDIO-MBP.LOCAL", "studio-mbp", "local"] {
            rec.focusedPanes.removeAll()
            let localIncoming = NSUserActivity(activityType: "com.thurm.view-pane")
            localIncoming.userInfo = ["host": localName, "pane": NSNumber(value: 1)]
            XCTAssertTrue(coordinator.handleIncoming(localIncoming), "Expected local resolution for host '\(localName)'")
            XCTAssertEqual(rec.focusedPanes, [PaneKey(localHost, 1)])
        }
        XCTAssertNil(coordinator.resolveIncomingHost(""))

        // Incoming local pane with unknown id fails closed without spawning a new shell.
        let openedBefore = rec.openedTabs.count
        let missingLocal = NSUserActivity(activityType: "com.thurm.view-pane")
        missingLocal.userInfo = ["host": "studio-mbp", "pane": NSNumber(value: 9999)]
        XCTAssertFalse(coordinator.handleIncoming(missingLocal))
        XCTAssertEqual(rec.openedTabs.count, openedBefore)

        // Unknown remote host fails closed.
        let unknownHost = NSUserActivity(activityType: "com.thurm.view-pane")
        unknownHost.userInfo = ["host": "untrusted.evil", "pane": NSNumber(value: 1)]
        XCTAssertFalse(coordinator.handleIncoming(unknownHost))
    }

    func testColdLaunchHandoffDefersUntilLocalHostNamesResolves() async throws {
        let (bridge, rec) = makeStubBridge()
        var capturedCompletion: (@Sendable (HandoffCoordinator.LocalHostNames) -> Void)?
        let coordinator = HandoffCoordinator(
            bridge: bridge,
            isAppActive: { true },
            localHostNames: nil,
            fetchLocalHostNamesAsync: { done in
                capturedCompletion = done
            }
        )
        defer { coordinator.invalidate() }

        // Incoming iOS -> Mac handoff arrives while cachedLocalHostNames is still nil.
        let incoming = NSUserActivity(activityType: HandoffCoordinator.activityType)
        incoming.userInfo = ["host": "Studio MacBook Pro", "pane": NSNumber(value: 1)]
        XCTAssertTrue(coordinator.handleIncoming(incoming))
        XCTAssertNotNil(coordinator.pendingIncomingPayload)
        XCTAssertTrue(rec.focusedPanes.isEmpty)

        // Once the async LocalHostNames fetch resolves, the deferred payload replays and focuses local:1.
        let complete = try XCTUnwrap(capturedCompletion)
        complete(HandoffCoordinator.LocalHostNames(
            localizedName: "Studio MacBook Pro",
            hostName: "studio-mbp.local"
        ))
        let deadline = ContinuousClock.now + .seconds(2)
        while (coordinator.pendingIncomingPayload != nil || rec.focusedPanes.isEmpty),
              ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertNil(coordinator.pendingIncomingPayload)
        XCTAssertEqual(rec.focusedPanes, [PaneKey(localHost, 1)])

        // Once cachedLocalHostNames is populated, unknown hosts fail closed immediately.
        let unknown = NSUserActivity(activityType: HandoffCoordinator.activityType)
        unknown.userInfo = ["host": "untrusted.evil", "pane": NSNumber(value: 1)]
        XCTAssertFalse(coordinator.handleIncoming(unknown))
    }
}
