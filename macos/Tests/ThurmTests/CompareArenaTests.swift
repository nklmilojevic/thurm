import AppKit
import XCTest
@testable import Thurm

@MainActor
final class CompareArenaTests: XCTestCase {
    private var manager: SessionManager { SessionManager.shared }
    private var savedWorkspaces: [Workspace] = []
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedSidebarTabs = true
    private var savedConfirmClose = true
    private var savedExitedGroups: Set<String> = []

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedWorkspaces = manager.workspaces
        savedPanes = manager.panes
        savedSidebarTabs = manager.config.sidebarTabs
        savedConfirmClose = manager.config.confirmClose
        savedExitedGroups = manager.exitedCompareGroups
        manager.config.sidebarTabs = true
        manager.workspaces = []
        manager.panes = [:]
        manager.exitedCompareGroups = []
        manager.askArenaTabCloseHandlerForTesting = nil
        manager.askBusyCloseHandlerForTesting = nil
    }

    override func tearDown() async throws {
        manager.askArenaTabCloseHandlerForTesting = nil
        manager.askBusyCloseHandlerForTesting = nil
        for c in manager.liveControllers {
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
        manager.config.sidebarTabs = savedSidebarTabs
        manager.config.confirmClose = savedConfirmClose
        manager.workspaces = savedWorkspaces
        manager.panes = savedPanes
        manager.exitedCompareGroups = savedExitedGroups
        Remotes.shared.pendingCloses = [:]
        try await super.tearDown()
    }

    private func makeTask(
        id: String,
        slug: String,
        preset: String,
        pane: UInt64? = nil,
        compareGroup: String? = "arena-test",
        status: TaskStatus = .active
    ) -> TaskRecord {
        TaskRecord(
            id: id,
            host: localHost,
            repo: "/tmp/repo",
            repoId: "r1",
            slug: slug,
            branch: "agent/\(slug)",
            worktree: "/tmp/wt/\(slug)",
            base: "deadbeef",
            wip: false,
            backend: .apfsCow,
            preset: preset,
            prompt: "Fix auth",
            pane: pane,
            compareGroup: compareGroup,
            handoffId: nil,
            created: 100,
            status: status,
            pendingCleanup: false
        )
    }

    private func makeAgentPaneInfo(id: UInt64, status: String = "Working", kind: String = "claude") -> PaneInfo? {
        PaneInfo(json: [
            "id": id,
            "title": "agent-\(id)",
            "cwd": "/tmp/wt/\(id)",
            "alive": true,
            "agent": [
                "name": kind,
                "kind": kind,
                "status": status,
            ],
        ], host: localHost)
    }

    // MARK: - 1. AgentWall Isolation & Compare Arena Grid

    func testAgentWallIgnoresCompareArenaTabsInGatherAndAgentStarted() throws {
        let ws = manager.makeWorkspace(name: "arena-iso")

        // Arena tab with 2 agents (panes 101, 102)
        let arenaGrid = try XCTUnwrap(SessionManager.buildCompareArenaGrid(
            panes: [.local(101), .local(102)],
            area: CGSize(width: 1600, height: 1000)
        ))
        let arenaTab = TabItem(root: arenaGrid, focused: .local(101), zoomed: nil, title: "Arena")
        arenaTab.compareGroup = "arena-abc"
        arenaTab.wall = nil

        // Regular tabs with 2 agents (panes 201, 202)
        let regular1 = TabItem(root: .leaf(.local(201)), focused: .local(201), zoomed: nil, title: "One")
        let regular2 = TabItem(root: .leaf(.local(202)), focused: .local(202), zoomed: nil, title: "Two")

        let c = manager.makeController(tabs: [arenaTab, regular1, regular2], selectedIndex: 0, frame: nil)
        c.workspaceID = ws.id

        for (id, kind) in [(UInt64(101), "claude"), (UInt64(102), "codex"), (UInt64(201), "claude"), (UInt64(202), "codex")] {
            manager.panes[.local(id)] = makeAgentPaneInfo(id: id, kind: kind)
        }

        // Gather into Agent Wall: only regular panes 201 and 202 should be gathered; arenaTab stays untouched!
        manager.toggleAgentWall(in: c, on: true)

        XCTAssertEqual(arenaTab.content.paneIds, [.local(101), .local(102)])
        XCTAssertEqual(arenaTab.compareGroup, "arena-abc")
        XCTAssertNil(arenaTab.wall)

        let wallTab = try XCTUnwrap(manager.agentWallTab(near: c))
        XCTAssertEqual(Set(wallTab.content.paneIds), [.local(201), .local(202)])
        XCTAssertNil(wallTab.compareGroup)

        // Starting an agent inside an Arena tab must never pull it onto the Agent Wall.
        manager.agentStarted(.local(101))
        XCTAssertEqual(arenaTab.content.paneIds, [.local(101), .local(102)])
        XCTAssertEqual(Set(wallTab.content.paneIds), [.local(201), .local(202)])
    }

    // MARK: - 2. Start Compare Arena & Rollback

    func testStartCompareArenaLaunchesEqualizedTabWithoutWallAndDispatchesPrompts() async throws {
        let ws = manager.makeWorkspace(name: "launch")
        let seed = manager.makeController(root: .leaf(.local(1)), focused: .local(1), zoomed: nil, title: "Main", frame: nil)
        seed.workspaceID = ws.id

        final class Capture: @unchecked Sendable {
            var preparedPresets: [String] = []
            var compareGroups: Set<String> = []
            var boundPanes: [String: UInt64] = [:]
            var dispatched: [(PaneKey, String)] = []
            var nextPaneId: UInt64 = 300
        }
        let capture = Capture()

        let transport = SessionManager.ArenaLaunchTransport(
            prepareTask: { host, repo, _, _, _, preset, prompt, group, _, _ in
                let p = preset ?? "agent"
                capture.preparedPresets.append(p)
                if let group { capture.compareGroups.insert(group) }
                return TaskRecord(
                    id: "\(host)/r1/\(p)",
                    host: host,
                    repo: repo,
                    repoId: "r1",
                    slug: p,
                    branch: "agent/\(p)",
                    worktree: "/tmp/wt/\(p)",
                    base: "HEAD",
                    wip: false,
                    backend: .apfsCow,
                    preset: p,
                    prompt: prompt,
                    pane: nil,
                    compareGroup: group,
                    handoffId: nil,
                    created: 200
                )
            },
            cleanupTask: { _, _, _ in },
            setTaskPane: { id, pane in
                if let pane { capture.boundPanes[id] = pane }
            },
            createPane: { _, _, _, host, _ in
                capture.nextPaneId += 1
                return PaneKey(host, capture.nextPaneId)
            },
            dispatchPrompt: { pane, prompt in
                capture.dispatched.append((pane, prompt))
            }
        )

        let req = TaskLaunchRequest(
            mode: .compare,
            repoPath: "/tmp/repo",
            host: localHost,
            backend: .cow,
            presets: ["claude", "codex", "pi"],
            branch: nil,
            base: nil,
            prompt: "Add unit tests",
            trustProject: true,
            noSetup: false,
            projectBootstrap: .empty
        )

        let records = try await manager.startCompareArena(req, transport: transport)
        XCTAssertEqual(records.count, 3)
        XCTAssertEqual(capture.preparedPresets, ["claude", "codex", "pi"])
        XCTAssertEqual(capture.compareGroups.count, 1)

        let group = try XCTUnwrap(capture.compareGroups.first)
        let arenaTab = seed.selectedTab
        XCTAssertEqual(arenaTab.compareGroup, group)
        XCTAssertNil(arenaTab.wall)
        XCTAssertEqual(arenaTab.content.paneIds, [.local(301), .local(302), .local(303)])
        XCTAssertEqual(capture.boundPanes["local/r1/claude"], 301)
        XCTAssertEqual(capture.boundPanes["local/r1/codex"], 302)
        XCTAssertEqual(capture.boundPanes["local/r1/pi"], 303)
        XCTAssertNotNil(seed.arenaBannerBarIfLoaded)

        // Allow detached prompt tasks to run on MainActor.
        try await Task.sleep(nanoseconds: 50_000_000)
        XCTAssertEqual(capture.dispatched.count, 3)
        XCTAssertTrue(capture.dispatched.allSatisfy { $0.1 == "Add unit tests" })
    }

    func testStartCompareArenaRollsBackPreparedTasksOnPrepareFailure() async {
        final class CleanupLog: @unchecked Sendable {
            var cleanedIDs: [String] = []
        }
        let log = CleanupLog()

        let transport = SessionManager.ArenaLaunchTransport(
            prepareTask: { host, repo, _, _, _, preset, _, group, _, _ in
                if preset == "codex" {
                    throw TaskStoreError.remoteError("setup failed")
                }
                return TaskRecord(
                    id: "\(host)/r1/\(preset ?? "a")",
                    host: host,
                    repo: repo,
                    repoId: "r1",
                    slug: preset ?? "a",
                    branch: "agent/\(preset ?? "a")",
                    worktree: "/tmp/wt/\(preset ?? "a")",
                    base: "HEAD",
                    wip: false,
                    backend: .gitWorktree,
                    preset: preset,
                    compareGroup: group,
                    created: 1
                )
            },
            cleanupTask: { id, force, runTeardown in
                XCTAssertTrue(force)
                XCTAssertFalse(runTeardown)
                log.cleanedIDs.append(id)
            },
            setTaskPane: { _, _ in },
            createPane: { _, _, _, _, _ in .local(1) },
            dispatchPrompt: { _, _ in }
        )

        let req = TaskLaunchRequest(
            mode: .compare,
            repoPath: "/tmp/repo",
            host: localHost,
            backend: .gitWorktree,
            presets: ["claude", "codex"],
            branch: nil,
            base: nil,
            prompt: nil,
            trustProject: false,
            noSetup: false,
            projectBootstrap: .empty
        )

        do {
            _ = try await manager.startCompareArena(req, transport: transport)
            XCTFail("Expected prepare failure")
        } catch {
            XCTAssertEqual(log.cleanedIDs, ["local/r1/claude"])
        }
    }

    // MARK: - 3. CompareArenaModel: Unified Files, Winner Merge & Cleanup

    func testCompareArenaModelComputesMultiCandidateFilesAndMergesWinnerWithCleanup() async throws {
        let t1 = makeTask(id: "t1", slug: "s1", preset: "claude", pane: 11)
        let t2 = makeTask(id: "t2", slug: "s2", preset: "codex", pane: 12)
        let t3 = makeTask(id: "t3", slug: "s3", preset: "pi", pane: 13)

        let diff1 = TaskDiffResult(
            task: t1,
            diff: WireGitDiff(
                root: t1.worktree,
                branch: t1.branch,
                files: [
                    WireGitDiffFile(path: "Sources/Auth.swift", status: .modified, added: 10, removed: 2, patch: "@@ -1 +1 @@\n-a\n+b"),
                    WireGitDiffFile(path: "Tests/ClaudeOnly.swift", status: .added, added: 5, removed: 0, patch: "@@ -0,0 +1 @@\n+test"),
                ]
            ),
            commits: [WireGitCommitInfo(oid: "aaa", shortOid: "aaa", summary: "auth fix", author: "Dev", timestamp: 1)],
            dirty: false,
            ahead: 1
        )
        let diff2 = TaskDiffResult(
            task: t2,
            diff: WireGitDiff(
                root: t2.worktree,
                branch: t2.branch,
                files: [
                    WireGitDiffFile(path: "Sources/Auth.swift", status: .modified, added: 6, removed: 1, patch: "@@ -1 +1 @@\n-a\n+c"),
                ]
            ),
            commits: [],
            dirty: true,
            ahead: 2
        )
        let diff3 = TaskDiffResult(
            task: t3,
            diff: WireGitDiff(
                root: t3.worktree,
                branch: t3.branch,
                files: [
                    WireGitDiffFile(path: "Sources/Auth.swift", status: .modified, added: 3, removed: 3, patch: "@@ -1 +1 @@\n-a\n+d"),
                ]
            ),
            commits: [],
            dirty: false,
            ahead: 1
        )

        final class Ops: @unchecked Sendable {
            var mergedID: String?
            var mergedStrategy: MergeStrategy?
            var cleanedIDs: [String] = []
        }
        let ops = Ops()

        let transport = CompareArenaModel.Transport(
            loadTasks: { _ in [t1, t2, t3] },
            loadDiff: { id in
                switch id {
                case "t1": return diff1
                case "t2": return diff2
                case "t3": return diff3
                default: throw TaskStoreError.remoteError("missing")
                }
            },
            mergeTask: { id, strategy, targetBranch, _ in
                ops.mergedID = id
                ops.mergedStrategy = strategy
                XCTAssertEqual(targetBranch, "main")
                return TaskMergeOutcome(merged: true, targetBranch: "main", strategy: strategy, commit: "fff", message: "Merged \(id)")
            },
            cleanupTask: { id, force, _ in
                // Simulate dirty loser t2 failing non-forced cleanup while t1 & t3 succeed.
                if id == "t2" && !force {
                    throw TaskStoreError.remoteError("worktree has uncommitted changes")
                }
                ops.cleanedIDs.append(id)
                return TaskCleanupOutcome(branchDeleted: true, message: "Removed")
            },
            paneInfo: { _ in nil },
            focusPane: { _ in }
        )

        let model = CompareArenaModel(group: "arena-test", initialCandidates: [t1, t2, t3], transport: transport)
        await model.reloadAll()

        XCTAssertEqual(model.unifiedFiles.map(\.path), ["Sources/Auth.swift", "Tests/ClaudeOnly.swift"])
        XCTAssertEqual(model.unifiedFiles[0].isMultiCandidate, true)
        XCTAssertEqual(model.unifiedFiles[0].candidateCount, 3)
        XCTAssertEqual(model.unifiedFiles[1].isMultiCandidate, false)
        XCTAssertEqual(model.multiCandidateFileCount, 1)
        XCTAssertEqual(model.selectedFilePath, "Sources/Auth.swift")

        model.showMultiCandidateOnly = true
        XCTAssertEqual(model.filteredUnifiedFiles.map(\.path), ["Sources/Auth.swift"])
        model.showMultiCandidateOnly = false

        let summaries = model.candidateSummaries
        XCTAssertEqual(summaries[0].commitCount, 1)
        XCTAssertEqual(summaries[0].totalAdded, 15)
        XCTAssertEqual(summaries[1].commitCount, 2)
        XCTAssertEqual(summaries[1].diffResult?.dirty, true)

        model.selectWinner("t1")
        model.mergeStrategy = .squash
        model.targetBranch = "main"
        model.cleanupWinnerAfterMerge = true
        model.cleanupLosersAfterMerge = true
        model.forceCleanupLosers = false

        let outcome = await model.mergeWinnerAndCleanup()
        XCTAssertEqual(outcome?.merged, true)
        XCTAssertEqual(ops.mergedID, "t1")
        XCTAssertEqual(ops.mergedStrategy, .squash)
        XCTAssertEqual(ops.cleanedIDs, ["t1", "t3"])
        // t2 had uncommitted changes and was kept with a warning instead of aborting t3 cleanup.
        XCTAssertEqual(model.candidates.map(\.id), ["t2"])
        XCTAssertEqual(model.cleanupWarnings.count, 1)
    }

    func testCompareArenaModelDoesNotCleanWorktreesWhenMergeFails() async {
        let t1 = makeTask(id: "t1", slug: "s1", preset: "claude")
        let t2 = makeTask(id: "t2", slug: "s2", preset: "codex")

        final class Ops: @unchecked Sendable {
            var cleanupCalled = false
        }
        let ops = Ops()

        let transport = CompareArenaModel.Transport(
            loadTasks: { _ in [t1, t2] },
            loadDiff: { id in
                TaskDiffResult(task: id == "t1" ? t1 : t2, diff: WireGitDiff(root: "/tmp", branch: "b", files: []), commits: [], dirty: false, ahead: 1)
            },
            mergeTask: { _, strategy, _, _ in
                TaskMergeOutcome(merged: false, targetBranch: "main", strategy: strategy, commit: nil, message: "Merge conflict in Auth.swift")
            },
            cleanupTask: { _, _, _ in
                ops.cleanupCalled = true
                return TaskCleanupOutcome(branchDeleted: true, message: "ok")
            },
            paneInfo: { _ in nil },
            focusPane: { _ in }
        )

        let model = CompareArenaModel(group: "arena-test", initialCandidates: [t1, t2], transport: transport)
        model.selectWinner("t1")
        let outcome = await model.mergeWinnerAndCleanup()

        XCTAssertEqual(outcome?.merged, false)
        XCTAssertEqual(model.mergeError, "Merge conflict in Auth.swift")
        XCTAssertFalse(ops.cleanupCalled)
        XCTAssertEqual(model.candidates.count, 2)
    }

    // MARK: - 4. TabLayout Compatibility, Restore Reconciliation, & Command Palette

    func testTabLayoutRemainsWireCompatibleAndReconcileCompareGroupsRestoresArenaHUD() async throws {
        // TabLayout does not encode compare_group, keeping postcard wire format unchanged.
        let layout = TabLayout(title: "Arena", root: .pane(.local(50)), focused: 50, zoomed: nil)
        let data = try JSONEncoder().encode(layout)
        let jsonObj = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        XCTAssertNil(jsonObj["compare_group"])
        XCTAssertNil(jsonObj["compareGroup"])

        let ws = manager.makeWorkspace(name: "restore")
        let grid = try XCTUnwrap(SessionManager.buildCompareArenaGrid(panes: [.local(50), .local(51)], area: CGSize(width: 1200, height: 800)))
        let c = manager.makeController(root: grid, focused: .local(50), zoomed: nil, title: "Restored", frame: nil)
        c.workspaceID = ws.id
        XCTAssertNil(c.selectedTab.compareGroup)
        XCTAssertNil(c.arenaBannerBarIfLoaded)

        let t1 = makeTask(id: "t50", slug: "s50", preset: "claude", pane: 50, compareGroup: "arena-restored")
        let t2 = makeTask(id: "t51", slug: "s51", preset: "codex", pane: 51, compareGroup: "arena-restored")
        let encoder = JSONEncoder()
        let store = TasksStore { _ in
            String(data: try! encoder.encode([t1, t2]), encoding: .utf8)
        }
        _ = try await store.listTasks()

        manager.reconcileCompareGroups(using: store)
        XCTAssertEqual(c.selectedTab.compareGroup, "arena-restored")
        XCTAssertNotNil(c.arenaBannerBarIfLoaded)

        let paletteTitles = manager.taskAndHandoffPaletteItems(
            focusedPane: .local(50),
            activeCompareGroup: "arena-restored",
            tasksStore: store
        ).map(\.title)
        XCTAssertEqual(paletteTitles, [
            "Compare Arena Diffs…",
            "Select Winner & Merge…",
            "Review with Codex",
            "Continue in Claude",
            "Hand Off to Agent…",
        ])

        // Exiting arena hides the HUD and prevents re-attaching on next reconcile or fallback lookup.
        XCTAssertEqual(manager.activeCompareGroupForCurrentTab(using: store)?.group, "arena-restored")
        manager.exitCompareArena(tab: c.selectedTab)
        XCTAssertNil(c.selectedTab.compareGroup)
        XCTAssertNil(c.arenaBannerBarIfLoaded)
        manager.reconcileCompareGroups(using: store)
        XCTAssertNil(c.selectedTab.compareGroup)
        XCTAssertNil(
            manager.activeCompareGroupForCurrentTab(using: store),
            "Exited compare group must not be returned by activeCompareGroupForCurrentTab fallback"
        )
    }

    // MARK: - 5. Arena HUD & Tab Close Confirmation

    func testWindowControllerSyncArenaBarWorksInSidebarAndNativeModesAndConfirmClosePrompts() throws {
        let t1 = makeTask(id: "t60", slug: "s60", preset: "claude", pane: 60, compareGroup: "arena-ui")
        let t2 = makeTask(id: "t61", slug: "s61", preset: "codex", pane: 61, compareGroup: "arena-ui")
        TasksStore.shared.upsertTask(t1)
        TasksStore.shared.upsertTask(t2)

        let ws = manager.makeWorkspace(name: "hud")
        let grid = try XCTUnwrap(SessionManager.buildCompareArenaGrid(panes: [.local(60), .local(61)], area: CGSize(width: 1200, height: 800)))
        let arenaTab = TabItem(root: grid, focused: .local(60), zoomed: nil, title: "Arena")
        arenaTab.compareGroup = "arena-ui"
        let normalTab = TabItem(root: .leaf(.local(62)), focused: .local(62), zoomed: nil, title: "Normal")

        manager.panes[.local(60)] = makeAgentPaneInfo(id: 60, status: "Working", kind: "claude")
        manager.panes[.local(61)] = makeAgentPaneInfo(id: 61, status: "Done", kind: "codex")

        // Sidebar mode
        manager.config.sidebarTabs = true
        let c = manager.makeController(tabs: [arenaTab, normalTab], selectedIndex: 0, frame: nil)
        c.workspaceID = ws.id
        c.syncArenaBar()
        let bar = try XCTUnwrap(c.arenaBannerBarIfLoaded)
        XCTAssertTrue(bar.superview === arenaTab.content)
        XCTAssertEqual(bar.buttonTitlesForTesting, ["Compare Diffs…", "Select Winner…", "Exit Arena"])
        XCTAssertEqual(bar.candidatePillTitlesForTesting, ["◌ claude", "✓ codex"])

        // Switching to a normal tab hides/removes the Arena HUD.
        c.selectTab(normalTab, focus: false)
        XCTAssertNil(c.arenaBannerBarIfLoaded)

        // Switching back to the Arena tab re-attaches it, and switching to native mode keeps it inside content.
        c.selectTab(arenaTab, focus: false)
        XCTAssertNotNil(c.arenaBannerBarIfLoaded)
        manager.config.sidebarTabs = false
        c.applyTabStyle()
        XCTAssertTrue(c.arenaBannerBarIfLoaded?.superview === arenaTab.content)

        // Close confirmation choices
        manager.askArenaTabCloseHandlerForTesting = { _, candidates in
            XCTAssertEqual(candidates.map(\.id), ["t60", "t61"])
            return .cancel
        }
        let cancelled = c.confirmClose(tab: arenaTab)
        XCTAssertFalse(cancelled.confirmed)
        XCTAssertNil(cancelled.arenaRemoveGroup)

        manager.askArenaTabCloseHandlerForTesting = { _, _ in .keepWorktrees }
        let kept = c.confirmClose(tab: arenaTab)
        XCTAssertTrue(kept.confirmed)
        XCTAssertNil(kept.arenaRemoveGroup)

        manager.askArenaTabCloseHandlerForTesting = { _, _ in .removeCleanWorktrees }
        let removed = c.confirmClose(tab: arenaTab)
        XCTAssertTrue(removed.confirmed)
        XCTAssertEqual(removed.arenaRemoveGroup, "arena-ui")
    }

    func testConfirmClosePromptsForBusyProcessWhenHandoffIDIsStale() throws {
        let ws = manager.makeWorkspace(name: "stale-handoff")
        let busyTab = TabItem(root: .leaf(.local(70)), focused: .local(70), zoomed: nil, title: "Busy")
        busyTab.handoffID = "box/r1/stale-missing"
        manager.panes[.local(70)] = PaneInfo(json: [
            "id": 70,
            "title": "cargo",
            "alive": true,
            "foreground": ["name": "cargo"],
        ], host: localHost)
        manager.config.confirmClose = true

        let c = manager.makeController(tabs: [busyTab], selectedIndex: 0, frame: nil)
        c.workspaceID = ws.id

        var busyPromptCount = 0
        manager.askBusyCloseHandlerForTesting = { busy in
            busyPromptCount += 1
            XCTAssertEqual(busy.map(\.id), [70])
            return false
        }
        let cancelled = c.confirmClose(tab: busyTab)
        XCTAssertEqual(busyPromptCount, 1)
        XCTAssertFalse(cancelled.confirmed)
        XCTAssertNil(cancelled.handoffRemove)

        manager.askBusyCloseHandlerForTesting = { _ in true }
        let confirmed = c.confirmClose(tab: busyTab)
        XCTAssertTrue(confirmed.confirmed)
        XCTAssertNil(confirmed.handoffRemove)
    }

    // MARK: - 6. Synchronized Compare Arena Scrolling & Large-Diff Virtualization (§6)

    func testCompareArenaDiffScrollSyncCoordinatorAndLargeColumnVirtualization() throws {
        var patchLines: [String] = ["@@ -1,10000 +1,10000 @@"]
        patchLines.reserveCapacity(10_005)
        for idx in 0..<10_000 {
            patchLines.append("+\tlet veryLongCandidateLine_\(idx) = \"value_\(idx)_\(String(repeating: "a", count: 80))\"")
        }
        let doc = ParsedDiffDocument.parse(patchLines.joined(separator: "\n") + "\n")
        let chrome = SessionManager.shared.config.chrome
        let theme = SessionManager.shared.config.theme
        let chromeColors = ChromeColors(
            background: theme.background,
            foreground: theme.foreground,
            cursor: theme.cursor,
            palette: theme.palette,
            isDark: theme.isDark,
            p3: false
        )

        let syncCoordinator = DiffScrollSyncCoordinator()

        func makeColumnScrollView() throws -> (NSWindow, DiffScrollView) {
            let sv = DiffScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 500))
            sv.alwaysShowHorizontalScroller = true
            sv.diffContentView.configure(
                document: doc,
                filePath: "Sources/BigArena.swift",
                chrome: chrome,
                chromeColors: chromeColors,
                fontSize: 16,
                showLineNumbers: true,
                selectedLineIndices: nil,
                hasRangeAnchor: false,
                onReviewHunk: nil,
                onTapLine: nil
            )
            syncCoordinator.register(sv)
            let win = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 400, height: 500),
                styleMask: [.titled],
                backing: .buffered,
                defer: false
            )
            win.isReleasedWhenClosed = false
            win.contentView = sv
            sv.frame = NSRect(x: 0, y: 0, width: 400, height: 500)
            sv.layoutSubtreeIfNeeded()
            XCTAssertTrue(sv.hasHorizontalScroller)
            XCTAssertFalse(sv.autohidesScrollers)
            let vis = sv.diffContentView.visibleRect
            let rep = try XCTUnwrap(sv.diffContentView.bitmapImageRepForCachingDisplay(in: vis))
            sv.diffContentView.cacheDisplay(in: vis, to: rep)
            return (win, sv)
        }

        let (win1, col1) = try makeColumnScrollView()
        let (win2, col2) = try makeColumnScrollView()
        defer {
            win1.orderOut(nil); win1.close()
            win2.orderOut(nil); win2.close()
        }
        XCTAssertGreaterThan(col1.diffContentView.lastDrawnRowCountForTesting, 0)
        XCTAssertLessThanOrEqual(col1.diffContentView.lastDrawnRowCountForTesting, 60)
        XCTAssertGreaterThan(col2.diffContentView.lastDrawnRowCountForTesting, 0)
        XCTAssertLessThanOrEqual(col2.diffContentView.lastDrawnRowCountForTesting, 60)

        // Scroll column 1 vertically & horizontally; column 2 must sync Y while preserving X = 0.
        col1.contentView.setBoundsOrigin(NSPoint(x: 120, y: 2_000))
        col1.reflectScrolledClipView(col1.contentView)

        XCTAssertEqual(syncCoordinator.verticalOffset, 2_000, accuracy: 0.5)
        XCTAssertEqual(col2.contentView.bounds.origin.y, 2_000, accuracy: 0.5)
        XCTAssertEqual(col2.contentView.bounds.origin.x, 0, accuracy: 0.5,
                       "Horizontal scroll must remain independent per column")

        // Late-registered column 3 must automatically sync to coordinator.verticalOffset.
        let (win3, col3) = try makeColumnScrollView()
        defer {
            win3.orderOut(nil)
            win3.close()
        }
        XCTAssertEqual(col3.contentView.bounds.origin.y, 2_000, accuracy: 0.5)

        // Resetting vertical offset resets all columns to y = 0 while keeping independent x.
        syncCoordinator.resetVerticalOffset()
        XCTAssertEqual(syncCoordinator.verticalOffset, 0, accuracy: 0.5)
        XCTAssertEqual(col1.contentView.bounds.origin.y, 0, accuracy: 0.5)
        XCTAssertEqual(col2.contentView.bounds.origin.y, 0, accuracy: 0.5)
        XCTAssertEqual(col3.contentView.bounds.origin.y, 0, accuracy: 0.5)
        XCTAssertEqual(col1.contentView.bounds.origin.x, 120, accuracy: 0.5)
    }

    func testCompareArenaModelCachesUnifiedFilesAndUpdatesDiffRevision() {
        let t1 = makeTask(id: "c1", slug: "s1", preset: "claude")
        let t2 = makeTask(id: "c2", slug: "s2", preset: "codex")
        let model = CompareArenaModel(group: "arena-cache", initialCandidates: [t1, t2])
        let initialRev = model.diffRevision
        XCTAssertTrue(model.unifiedFiles.isEmpty)
        XCTAssertEqual(model.multiCandidateFileCount, 0)

        let d1 = TaskDiffResult(
            task: t1,
            diff: WireGitDiff(
                root: "/tmp/wt/1",
                branch: "agent/s1",
                files: [
                    WireGitDiffFile(path: "Sources/Shared.swift", status: .modified, added: 5, removed: 2, patch: "@@ -1 +1 @@\n+a"),
                    WireGitDiffFile(path: "Sources/Only1.swift", status: .added, added: 3, removed: 0, patch: "@@ -0,0 +1 @@\n+b"),
                ]
            ),
            commits: [],
            dirty: false,
            ahead: 1
        )
        let d2 = TaskDiffResult(
            task: t2,
            diff: WireGitDiff(
                root: "/tmp/wt/2",
                branch: "agent/s2",
                files: [
                    WireGitDiffFile(path: "Sources/Shared.swift", status: .modified, added: 4, removed: 1, patch: "@@ -1 +1 @@\n+c"),
                ]
            ),
            commits: [],
            dirty: false,
            ahead: 1
        )

        model.applyDiffForTesting(d1)
        model.applyDiffForTesting(d2)
        XCTAssertGreaterThan(model.diffRevision, initialRev)
        XCTAssertEqual(model.unifiedFiles.map(\.path), ["Sources/Shared.swift", "Sources/Only1.swift"])
        XCTAssertEqual(model.multiCandidateFileCount, 1)

        // Changing selection or filter must not recompute/bump diffRevision.
        let revAfterApply = model.diffRevision
        model.selectedFilePath = "Sources/Only1.swift"
        model.fileFilter = "Only1"
        XCTAssertEqual(model.filteredUnifiedFiles.map(\.path), ["Sources/Only1.swift"])
        XCTAssertEqual(model.diffRevision, revAfterApply)
    }
}
