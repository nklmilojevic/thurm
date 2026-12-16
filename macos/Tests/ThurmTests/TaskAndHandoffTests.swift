import AppKit
import XCTest
@testable import Thurm

final class TaskAndHandoffTests: XCTestCase {
    // MARK: - 1. Wire DTO Encoding/Decoding & Live FFI Bundle Round-Trip

    func testTaskModelsAndWireDTOsEncodeDecodeExactRustSerdeJSON() throws {
        let taskJSON = """
        {
          "id": "local/r1/amber-fox",
          "host": "local",
          "repo": "/tmp/repo",
          "repo_id": "r1",
          "slug": "amber-fox",
          "branch": "agent/amber-fox",
          "worktree": "/tmp/wt/amber-fox",
          "base": "deadbeef",
          "wip": true,
          "backend": "apfs-cow",
          "preset": "codex",
          "prompt": "Fix tests",
          "pane": 42,
          "compare_group": "arena-1",
          "handoff_id": null,
          "created": 1700000000,
          "status": "active",
          "pending_cleanup": false
        }
        """
        let record = try JSONDecoder().decode(TaskRecord.self, from: Data(taskJSON.utf8))
        XCTAssertEqual(record.id, "local/r1/amber-fox")
        XCTAssertEqual(record.backend, .apfsCow)
        XCTAssertEqual(record.status, .active)
        XCTAssertEqual(record.paneKey, PaneKey.local(42))
        XCTAssertEqual(record.compareGroup, "arena-1")
        XCTAssertTrue(record.wip)

        let trustJSON = """
        {
          "has_config": true,
          "trusted": false,
          "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
          "backend": "git-worktree",
          "base": "main",
          "setup": ["npm ci"],
          "teardown": ["rm -rf .cache"],
          "cache_symlinks": ["node_modules"],
          "warnings": ["unknown key ignored"]
        }
        """
        let bootstrap = try JSONDecoder().decode(ProjectBootstrapInfo.self, from: Data(trustJSON.utf8))
        XCTAssertTrue(bootstrap.hasConfig)
        XCTAssertFalse(bootstrap.trusted)
        XCTAssertEqual(bootstrap.backend, .gitWorktree)
        XCTAssertEqual(bootstrap.setup, ["npm ci"])
        XCTAssertEqual(bootstrap.teardown, ["rm -rf .cache"])
        XCTAssertEqual(bootstrap.cacheSymlinks, ["node_modules"])
        XCTAssertTrue(bootstrap.requiresTrustDecision)

        // Verify externally-tagged WireAgentItem + WireTodoList + WireGitDiff + WireGitCommitInfo
        let item = AgentItem(
            seq: 3,
            timestampMs: 1234,
            kind: .toolCall(callId: "c1", name: "bash", summary: "cargo test", detail: "full", isDiff: false)
        )
        let wireItem = WireAgentItem(from: item)
        let encodedItem = try JSONEncoder().encode(wireItem)
        let itemObj = try XCTUnwrap(JSONSerialization.jsonObject(with: encodedItem) as? [String: Any])
        XCTAssertEqual((itemObj["seq"] as? NSNumber)?.uint64Value, 3)
        XCTAssertEqual((itemObj["timestamp_ms"] as? NSNumber)?.uint64Value, 1234)
        let kindObj = try XCTUnwrap(itemObj["kind"] as? [String: Any])
        let toolCallObj = try XCTUnwrap(kindObj["ToolCall"] as? [String: Any])
        XCTAssertEqual(toolCallObj["call_id"] as? String, "c1")
        XCTAssertEqual(toolCallObj["is_diff"] as? Bool, false)

        let todo = TodoList(
            list: .pane(7),
            groups: [TodoGroup(title: "Step", progress: nil, items: [TodoItem(id: 1, text: "Verify", status: .active)])],
            nextID: 2,
            rev: 1,
            updatedAtMs: 99
        )
        let wireTodo = WireTodoList(from: todo)
        let encodedTodo = try JSONEncoder().encode(wireTodo)
        let todoObj = try XCTUnwrap(JSONSerialization.jsonObject(with: encodedTodo) as? [String: Any])
        XCTAssertEqual((todoObj["list"] as? [String: Any])?["pane"] as? UInt64, 7)
        XCTAssertEqual((todoObj["next_id"] as? NSNumber)?.uint64Value, 2)

        let diff = GitDiff(
            root: "/repo",
            branch: "main",
            files: [GitDiffFile(path: "src/lib.rs", status: .modified, added: 4, removed: 1, patch: "@@ -1 +1 @@\n-a\n+b")],
            truncated: false
        )
        let wireDiff = WireGitDiff(from: diff)
        XCTAssertEqual(wireDiff.toGitDiff(), diff)

        let diffLines = DiffLine.parse(diff.files[0].patch).map(WireGitDiffLine.init(from:))
        XCTAssertEqual(diffLines.map(\.kind), ["hunk", "removed", "added"])

        let commit = GitCommitInfo(oid: "abcdef123456", shortOid: "abcdef1", summary: "wip", author: "Dev", timestamp: 500)
        let wireCommit = WireGitCommitInfo(from: commit)
        XCTAssertEqual(wireCommit.toGitCommitInfo(), commit)

        let bundleInput = HandoffBundleInput(
            mode: .review,
            sourceAgent: "claude",
            targetAgent: "codex",
            paneTitle: "auth fix",
            cwd: "/repo",
            branch: "agent/auth",
            instruction: "Check safety",
            transcriptItems: [wireItem],
            todo: wireTodo,
            diff: wireDiff,
            commits: [wireCommit]
        )
        let bundleData = try JSONEncoder().encode(bundleInput)
        let decodedInput = try JSONDecoder().decode(HandoffBundleInput.self, from: bundleData)
        XCTAssertEqual(decodedInput, bundleInput)
    }

    @MainActor
    func testLiveFFIHandoffBundleBuildExcludesSecretsAndSanitizesControls() async throws {
        let store = TasksStore()
        let input = HandoffBundleInput(
            mode: .review,
            sourceAgent: "claude",
            targetAgent: "codex",
            paneTitle: "fix\u{0007}title",
            cwd: "/tmp/repo",
            branch: "agent/fix",
            instruction: "Check\r\nfor leaks",
            transcriptItems: [
                WireAgentItem(seq: 1, timestampMs: nil, kind: .user(text: "Audit auth")),
                WireAgentItem(seq: 2, timestampMs: nil, kind: .thinking(text: "hidden thoughts")),
            ],
            todo: WireTodoList(
                list: .pane(1),
                groups: [WireTodoGroup(title: "Work", items: [WireTodoItem(id: 1, text: "Run tests", status: .active)])],
                nextId: 2,
                rev: 1,
                updatedAtMs: 0
            ),
            diff: WireGitDiff(
                root: "/tmp/repo",
                branch: "agent/fix",
                files: [
                    WireGitDiffFile(path: ".env.local", status: .untracked, added: 1, removed: 0, patch: "+SECRET_TOKEN=xyz"),
                    WireGitDiffFile(path: "src/app.swift", status: .modified, added: 2, removed: 0, patch: "+let ok = true\u{0007}"),
                ]
            ),
            commits: [
                WireGitCommitInfo(oid: "111122223333", shortOid: "1111222", summary: "init", author: "Dev", timestamp: 1),
            ]
        )

        let out = try await store.buildHandoffBundle(input)
        XCTAssertEqual(out.omittedSecretFiles, 1)
        XCTAssertTrue(out.prompt.contains("src/app.swift"))
        XCTAssertTrue(out.prompt.contains("Run tests"))
        XCTAssertTrue(out.prompt.contains("Audit auth"))
        XCTAssertFalse(out.prompt.contains("SECRET_TOKEN"))
        XCTAssertFalse(out.prompt.contains(".env.local"))
        XCTAssertFalse(out.prompt.contains("hidden thoughts"))
        XCTAssertFalse(out.prompt.contains("\u{0007}"))
    }

    // MARK: - 2. TasksStore Round-Trips & Queries

    @MainActor
    func testTasksStoreOperationsRoundTripAndUpdatePublishedState() async throws {
        final class CallRecorder: @unchecked Sendable {
            var ops: [String] = []
        }
        let recorder = CallRecorder()

        let sampleTask = TaskRecord(
            id: "local/r1/swift-fox",
            host: "local",
            repo: "/tmp/repo",
            repoId: "r1",
            slug: "swift-fox",
            branch: "agent/swift-fox",
            worktree: "/tmp/wt/swift-fox",
            base: "abc123",
            wip: false,
            backend: .apfsCow,
            preset: "claude",
            prompt: "Build UI",
            pane: nil,
            compareGroup: "arena-42",
            handoffId: nil,
            created: 100,
            status: .active,
            pendingCleanup: false
        )
        var mutablePaneTask = sampleTask
        mutablePaneTask.pane = 19
        let paneTask = mutablePaneTask

        let store = TasksStore { raw in
            guard let data = raw.data(using: .utf8),
                  let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let op = obj["op"] as? String else {
                return "{\"error\":\"bad request\"}"
            }
            recorder.ops.append(op)
            let encoder = JSONEncoder()
            switch op {
            case "task_trust_project":
                return """
                {"has_config":true,"trusted":false,"sha256":"aaaa","backend":"cow","base":"main","setup":["echo hi"],"teardown":[],"cache_symlinks":["target"],"warnings":[]}
                """
            case "task_set_trusted":
                return "\"Ok\""
            case "task_prepare":
                return String(data: try! encoder.encode(sampleTask), encoding: .utf8)
            case "task_set_pane":
                return String(data: try! encoder.encode(paneTask), encoding: .utf8)
            case "task_list":
                return String(data: try! encoder.encode([paneTask]), encoding: .utf8)
            case "task_diff":
                let diff = TaskDiffResult(
                    task: paneTask,
                    diff: WireGitDiff(root: "/tmp/wt", branch: "agent/swift-fox", files: []),
                    commits: [],
                    dirty: false,
                    ahead: 1
                )
                return String(data: try! encoder.encode(diff), encoding: .utf8)
            case "task_merge":
                let merge = TaskMergeOutcome(merged: true, targetBranch: "main", strategy: .squash, commit: "def456", message: "Merged")
                return String(data: try! encoder.encode(merge), encoding: .utf8)
            case "task_cleanup":
                return "{\"branch_deleted\":true,\"message\":\"Removed worktree\"}"
            default:
                return "{\"error\":\"unknown op\"}"
            }
        }

        let trust = try await store.trustProject(path: "/tmp/repo")
        XCTAssertTrue(trust.requiresTrustDecision)
        try await store.setTrusted(path: "/tmp/repo", sha256: "aaaa")
        let prepared = try await store.prepare(path: "/tmp/repo", preset: "claude", compareGroup: "arena-42", trust: true)
        XCTAssertEqual(prepared.id, sampleTask.id)
        let updated = try await store.setPane(id: sampleTask.id, pane: 19)
        XCTAssertEqual(updated.pane, 19)

        let listed = try await store.listTasks()
        XCTAssertEqual(listed.count, 1)
        XCTAssertEqual(store.task(for: .local(19))?.id, sampleTask.id)
        XCTAssertEqual(store.compareGroup(for: [.local(19)]), "arena-42")
        XCTAssertEqual(store.tasks(inCompareGroup: "arena-42").map(\.id), [sampleTask.id])

        let diff = try await store.diff(id: sampleTask.id)
        XCTAssertEqual(diff.ahead, 1)

        let merged = try await store.merge(id: sampleTask.id, strategy: .squash)
        XCTAssertTrue(merged.merged)
        XCTAssertEqual(store.tasks.first?.status, .merged)

        let cleanup = try await store.cleanup(id: sampleTask.id)
        XCTAssertTrue(cleanup.branchDeleted)
        XCTAssertFalse(cleanup.deferred)
        XCTAssertTrue(store.tasks.isEmpty)

        XCTAssertEqual(
            recorder.ops,
            ["task_trust_project", "task_set_trusted", "task_prepare", "task_set_pane", "task_list", "task_diff", "task_merge", "task_cleanup"]
        )
    }

    @MainActor
    func testTasksStoreCleanupBranchesOnStructuredDeferredFlagRatherThanMessage() async throws {
        let taskA = TaskRecord(
            id: "box/r1/a",
            host: "box",
            repo: "/tmp/repo",
            repoId: "r1",
            slug: "a",
            branch: "agent/a",
            worktree: "/tmp/wt/a",
            base: "abc",
            wip: false,
            backend: .remoteHandoff,
            created: 1
        )
        let taskB = TaskRecord(
            id: "box/r1/b",
            host: "box",
            repo: "/tmp/repo",
            repoId: "r1",
            slug: "b",
            branch: "agent/b",
            worktree: "/tmp/wt/b",
            base: "abc",
            wip: false,
            backend: .remoteHandoff,
            created: 2
        )
        let store = TasksStore { raw in
            let obj = try! JSONSerialization.jsonObject(with: Data(raw.utf8)) as! [String: Any]
            let id = obj["id"] as? String
            if id == "box/r1/a" {
                // deferred: true even when message does NOT mention "deferred"
                return "{\"branch_deleted\":false,\"message\":\"Host offline\",\"deferred\":true}"
            }
            // deferred omitted (defaults to false) even when message contains "deferred"
            return "{\"branch_deleted\":true,\"message\":\"Removed previously deferred worktree\"}"
        }
        store.upsertTask(taskA)
        store.upsertTask(taskB)

        let outA = try await store.cleanup(id: taskA.id, deferOnOffline: true)
        XCTAssertTrue(outA.deferred)
        XCTAssertEqual(store.tasks.first(where: { $0.id == taskA.id })?.pendingCleanup, true)

        let outB = try await store.cleanup(id: taskB.id, deferOnOffline: true)
        XCTAssertFalse(outB.deferred)
        XCTAssertNil(store.tasks.first(where: { $0.id == taskB.id }))
    }

    @MainActor
    func testTasksStorePropagatesRemoteError() async {
        let store = TasksStore { _ in
            "{\"error\":\"refusing untrusted .thurm.toml\"}"
        }
        do {
            _ = try await store.prepare(path: "/tmp/repo")
            XCTFail("Expected remote error")
        } catch let err as TaskStoreError {
            XCTAssertEqual(err, .remoteError("refusing untrusted .thurm.toml"))
        } catch {
            XCTFail("Unexpected error type: \(error)")
        }
    }

    // MARK: - 3. TaskPromptDispatcher Transient Retry & Fatal Fail-Fast

    func testTaskPromptDispatcherRetriesTransientStartupErrorsAndSucceeds() async throws {
        final class Counter: @unchecked Sendable {
            var attempts = 0
        }
        let counter = Counter()
        let transientErrors = [
            "pane is not ready for an agent prompt",
            "the foreground process is a shell, not an agent",
            "cannot identify the foreground process",
            "no agent is running in this pane",
            "the agent must enable bracketed paste for a multiline prompt",
            "the agent is working",
        ]

        try await TaskPromptDispatcher.sendWhenReady(
            pane: .local(5),
            text: "Implement feature",
            timeout: 5.0,
            pollInterval: 0.01
        ) { _, _, _, done in
            let idx = counter.attempts
            counter.attempts += 1
            if idx < transientErrors.count {
                done(.failure(Core.GitDiffError.daemon(transientErrors[idx])))
            } else {
                done(.success(()))
            }
        }

        XCTAssertEqual(counter.attempts, transientErrors.count + 1)
    }

    func testTaskPromptDispatcherFailsImmediatelyOnFatalInputRequestOrPendingErrors() async {
        for fatalMsg in [
            "the agent needs input; answer its request first",
            "the pane has an input request; answer its request first",
            "an agent prompt is already pending",
        ] {
            final class Counter: @unchecked Sendable { var attempts = 0 }
            let counter = Counter()
            do {
                try await TaskPromptDispatcher.sendWhenReady(
                    pane: .local(9),
                    text: "Run audit",
                    timeout: 5.0,
                    pollInterval: 0.01
                ) { _, _, _, done in
                    counter.attempts += 1
                    done(.failure(Core.GitDiffError.daemon(fatalMsg)))
                }
                XCTFail("Expected fatal error for \(fatalMsg)")
            } catch let err as TaskPromptDispatcher.DispatchError {
                XCTAssertEqual(err, .fatal(fatalMsg))
                XCTAssertEqual(counter.attempts, 1, "Fatal error must not retry")
            } catch {
                XCTFail("Unexpected error: \(error)")
            }
        }
    }

    func testTaskPromptDispatcherTimesOutWhenTransientErrorPersists() async {
        final class Counter: @unchecked Sendable { var attempts = 0 }
        let counter = Counter()
        do {
            try await TaskPromptDispatcher.sendWhenReady(
                pane: .local(11),
                text: "Hello",
                timeout: 0.08,
                pollInterval: 0.02
            ) { _, _, _, done in
                counter.attempts += 1
                done(.failure(Core.GitDiffError.daemon("the foreground process is a shell, not an agent")))
            }
            XCTFail("Expected timeout")
        } catch let err as TaskPromptDispatcher.DispatchError {
            guard case .timedOut(let pane, _) = err else {
                XCTFail("Expected timedOut, got \(err)")
                return
            }
            XCTAssertEqual(pane, .local(11))
            XCTAssertGreaterThanOrEqual(counter.attempts, 2)
        } catch {
            XCTFail("Unexpected error: \(error)")
        }
    }

    // MARK: - 4. NewTaskSheetModel & .thurm.toml Trust Gate

    @MainActor
    func testNewTaskSheetTrustGateBlocksLaunchUntilTrustedOrSkipSetup() {
        let presets = [
            AgentPreset(name: "claude", command: ["claude"]),
            AgentPreset(name: "codex", command: ["codex"]),
            AgentPreset(name: "pi", command: ["pi"]),
            AgentPreset(name: "gemini", command: ["gemini"]),
        ]
        let model = NewTaskSheetModel(
            initialMode: .single,
            initialRepoPath: "/tmp/my-repo",
            initialHost: localHost,
            availableHosts: [localHost, "devbox"],
            presetsProvider: { _ in presets }
        )

        let untrustedConfig = ProjectBootstrapInfo(
            hasConfig: true,
            trusted: false,
            sha256: "0123",
            backend: .cow,
            base: "main",
            setup: ["npm ci"],
            teardown: [],
            cacheSymlinks: ["node_modules"],
            warnings: []
        )
        model.applyProjectTrustForTesting(untrustedConfig)
        XCTAssertFalse(model.canLaunch)
        XCTAssertNotNil(model.trustGateBlockingReason)
        XCTAssertNil(model.buildLaunchRequest())

        model.trustCommands = true
        XCTAssertTrue(model.canLaunch)
        XCTAssertFalse(model.skipSetup)
        XCTAssertEqual(model.buildLaunchRequest()?.trustProject, true)
        XCTAssertEqual(model.buildLaunchRequest()?.noSetup, false)

        model.skipSetup = true
        XCTAssertFalse(model.trustCommands, "Checking Skip setup must clear Trust commands")
        XCTAssertTrue(model.canLaunch)
        XCTAssertEqual(model.buildLaunchRequest()?.noSetup, true)
        XCTAssertEqual(model.buildLaunchRequest()?.trustProject, false)

        // Compare Arena requires 2–3 presets
        model.mode = .compare
        XCTAssertEqual(model.selectedComparePresets, ["claude", "codex"])
        XCTAssertTrue(model.canLaunch)

        model.toggleComparePreset("codex") // down to 1
        XCTAssertFalse(model.canLaunch)
        model.toggleComparePreset("codex")
        model.toggleComparePreset("pi")
        XCTAssertEqual(model.selectedComparePresets.count, 3)
        XCTAssertTrue(model.canLaunch)
        model.toggleComparePreset("gemini") // capped at 3
        XCTAssertEqual(model.selectedComparePresets.count, 3)

        // Invalid branch / base ref rejected
        model.mode = .single
        model.branch = "../escape"
        XCTAssertFalse(model.canLaunch)
        model.branch = "fix-auth"
        XCTAssertEqual(model.normalizedBranch, "agent/fix-auth")
        XCTAssertTrue(model.canLaunch)
        model.baseRef = "main..other"
        XCTAssertFalse(model.canLaunch)
    }

    @MainActor
    func testNewTaskSheetBootstrapShieldStates() {
        XCTAssertEqual(
            NewTaskSheet.bootstrapShieldState(requiresTrustDecision: false, projectCheckError: nil),
            NewTaskSheet.BootstrapShieldState(systemImage: "checkmark.shield.fill", tone: .success)
        )
        XCTAssertEqual(
            NewTaskSheet.bootstrapShieldState(requiresTrustDecision: true, projectCheckError: nil),
            NewTaskSheet.BootstrapShieldState(systemImage: "exclamationmark.shield.fill", tone: .warning)
        )
        XCTAssertEqual(
            NewTaskSheet.bootstrapShieldState(requiresTrustDecision: false, projectCheckError: "refusing git operation"),
            NewTaskSheet.BootstrapShieldState(systemImage: "xmark.shield.fill", tone: .danger)
        )
        XCTAssertEqual(
            NewTaskSheet.bootstrapShieldState(requiresTrustDecision: true, projectCheckError: "inspection failed"),
            NewTaskSheet.BootstrapShieldState(systemImage: "xmark.shield.fill", tone: .danger)
        )

        let model = NewTaskSheetModel(
            initialMode: .single,
            initialRepoPath: "/tmp/my-repo",
            initialHost: localHost,
            availableHosts: [localHost],
            presetsProvider: { _ in [AgentPreset(name: "claude", command: ["claude"])] }
        )

        model.applyProjectTrustForTesting(.empty, error: "git probe failed")
        XCTAssertEqual(
            model.bootstrapShieldState,
            NewTaskSheet.BootstrapShieldState(systemImage: "xmark.shield.fill", tone: .danger)
        )

        let untrusted = ProjectBootstrapInfo(
            hasConfig: true,
            trusted: false,
            sha256: String(repeating: "a", count: 64),
            backend: .cow,
            base: "main",
            setup: ["npm ci"],
            teardown: [],
            cacheSymlinks: [],
            warnings: []
        )
        model.applyProjectTrustForTesting(untrusted)
        XCTAssertEqual(
            model.bootstrapShieldState,
            NewTaskSheet.BootstrapShieldState(systemImage: "exclamationmark.shield.fill", tone: .warning)
        )

        let trusted = ProjectBootstrapInfo(
            hasConfig: true,
            trusted: true,
            sha256: String(repeating: "a", count: 64),
            backend: .cow,
            base: "main",
            setup: ["npm ci"],
            teardown: [],
            cacheSymlinks: [],
            warnings: []
        )
        model.applyProjectTrustForTesting(trusted)
        XCTAssertEqual(
            model.bootstrapShieldState,
            NewTaskSheet.BootstrapShieldState(systemImage: "checkmark.shield.fill", tone: .success)
        )
    }

    @MainActor
    func testNewTaskSheetRepoPathEditClearsTrustAndRefreshesWithoutSubmit() async throws {
        final class LoaderLog: @unchecked Sendable {
            var requestedPaths: [String] = []
        }
        let log = LoaderLog()

        let repoAInfo = ProjectBootstrapInfo(
            hasConfig: true,
            trusted: false,
            sha256: String(repeating: "a", count: 64),
            backend: .cow,
            base: "main",
            setup: ["npm ci"],
            teardown: [],
            cacheSymlinks: [],
            warnings: []
        )
        let repoBInfo = ProjectBootstrapInfo(
            hasConfig: true,
            trusted: false,
            sha256: String(repeating: "b", count: 64),
            backend: .gitWorktree,
            base: "develop",
            setup: ["cargo check"],
            teardown: [],
            cacheSymlinks: [],
            warnings: []
        )

        let model = NewTaskSheetModel(
            initialMode: .single,
            initialRepoPath: "/tmp/repo-a",
            initialHost: localHost,
            availableHosts: [localHost],
            presetsProvider: { _ in [AgentPreset(name: "claude", command: ["claude"])] },
            trustLoader: { path in
                log.requestedPaths.append(path)
                if path == "/tmp/repo-slow" {
                    // Simulate slow in-flight inspection superseded by rapid typing.
                    try await Task.sleep(nanoseconds: 250_000_000)
                    return repoAInfo
                }
                if path == "/tmp/repo-b" {
                    return repoBInfo
                }
                return repoAInfo
            }
        )

        model.applyProjectTrustForTesting(repoAInfo)
        model.trustCommands = true
        XCTAssertTrue(model.canLaunch)
        XCTAssertEqual(model.bootstrapInfo.sha256, repoAInfo.sha256)

        // Rapid edits without .onSubmit must immediately invalidate trustCommands & bootstrapInfo,
        // cancel prior in-flight inspections, and settle on the final repoPath.
        model.repoPath = "/tmp/repo-slow"
        XCTAssertFalse(model.trustCommands)
        XCTAssertEqual(model.bootstrapInfo, .empty)
        XCTAssertTrue(model.isCheckingProject)
        XCTAssertFalse(model.canLaunch)

        model.repoPath = "/tmp/repo-b"
        XCTAssertFalse(model.trustCommands)
        XCTAssertEqual(model.bootstrapInfo, .empty)
        XCTAssertNil(model.projectCheckError)

        await model.activeTrustRefreshTaskForTesting?.value
        // Allow superseded slow task window to elapse if it ignored cancellation.
        try await Task.sleep(nanoseconds: 50_000_000)

        XCTAssertEqual(log.requestedPaths, ["/tmp/repo-slow", "/tmp/repo-b"])
        XCTAssertFalse(model.isCheckingProject)
        XCTAssertEqual(model.bootstrapInfo, repoBInfo)
        XCTAssertFalse(model.trustCommands)
        XCTAssertFalse(model.canLaunch)

        // Clearing repoPath resets to empty without leaving stale trust state.
        model.trustCommands = true
        model.repoPath = "   "
        XCTAssertFalse(model.trustCommands)
        XCTAssertEqual(model.bootstrapInfo, .empty)
        XCTAssertFalse(model.isCheckingProject)
    }

    @MainActor
    func testLaunchPathsPinInspectedSha256AndNeverPassBlindTrustTrue() async throws {
        let sha = String(repeating: "c", count: 64)
        let bootstrap = ProjectBootstrapInfo(
            hasConfig: true,
            trusted: false,
            sha256: sha,
            backend: .cow,
            base: nil,
            setup: ["make setup"],
            teardown: [],
            cacheSymlinks: [],
            warnings: []
        )

        // 1. NewTaskSheetPresenter.prepareTasksForLaunch (single & compare) + empty sha256 case.
        final class WireCapture: @unchecked Sendable {
            var ops: [(op: String, sha256: String?, trust: Bool?)] = []
        }
        let wireCapture = WireCapture()
        let sampleTask = TaskRecord(
            id: "local/r1/pinned",
            host: "local",
            repo: "/tmp/repo",
            repoId: "r1",
            slug: "pinned",
            branch: "agent/pinned",
            worktree: "/tmp/wt/pinned",
            base: "HEAD",
            wip: false,
            backend: .apfsCow,
            preset: "claude",
            created: 1
        )
        let store = TasksStore { raw in
            let obj = try! JSONSerialization.jsonObject(with: Data(raw.utf8)) as! [String: Any]
            let op = obj["op"] as! String
            wireCapture.ops.append((op, obj["sha256"] as? String, obj["trust"] as? Bool))
            switch op {
            case "task_set_trusted":
                return "\"Ok\""
            case "task_prepare":
                return String(data: try! JSONEncoder().encode(sampleTask), encoding: .utf8)!
            default:
                return "{\"error\":\"unexpected op\"}"
            }
        }

        let singleReq = TaskLaunchRequest(
            mode: .single,
            repoPath: "/tmp/repo",
            host: localHost,
            backend: .cow,
            presets: ["claude"],
            branch: nil,
            base: nil,
            prompt: nil,
            trustProject: true,
            noSetup: false,
            projectBootstrap: bootstrap
        )
        _ = try await NewTaskSheetPresenter.shared.prepareTasksForLaunch(singleReq, store: store)
        XCTAssertEqual(wireCapture.ops.count, 2)
        XCTAssertEqual(wireCapture.ops[0].op, "task_set_trusted")
        XCTAssertEqual(wireCapture.ops[0].sha256, sha)
        XCTAssertEqual(wireCapture.ops[1].op, "task_prepare")
        XCTAssertEqual(wireCapture.ops[1].trust, false)

        wireCapture.ops.removeAll()
        let compareReq = TaskLaunchRequest(
            mode: .compare,
            repoPath: "/tmp/repo",
            host: localHost,
            backend: .cow,
            presets: ["claude", "codex"],
            branch: nil,
            base: nil,
            prompt: nil,
            trustProject: true,
            noSetup: false,
            projectBootstrap: bootstrap
        )
        _ = try await NewTaskSheetPresenter.shared.prepareTasksForLaunch(compareReq, store: store, compareGroup: "arena-pin")
        XCTAssertEqual(wireCapture.ops.map(\.op), ["task_set_trusted", "task_prepare", "task_prepare"])
        XCTAssertEqual(wireCapture.ops[0].sha256, sha)
        XCTAssertEqual(wireCapture.ops[1].trust, false)
        XCTAssertEqual(wireCapture.ops[2].trust, false)

        // When bootstrap.sha256 is nil/empty (no .thurm.toml), setTrusted is skipped and trust: false is passed.
        wireCapture.ops.removeAll()
        let noConfigReq = TaskLaunchRequest(
            mode: .single,
            repoPath: "/tmp/repo",
            host: localHost,
            backend: .cow,
            presets: ["claude"],
            branch: nil,
            base: nil,
            prompt: nil,
            trustProject: true,
            noSetup: false,
            projectBootstrap: .empty
        )
        _ = try await NewTaskSheetPresenter.shared.prepareTasksForLaunch(noConfigReq, store: store)
        XCTAssertEqual(wireCapture.ops.map(\.op), ["task_prepare"])
        XCTAssertEqual(wireCapture.ops[0].trust, false)

        // 2. SessionManager.startAgentTask & startCompareArena pin sha256 before prepareTask(..., trust: false).
        final class TransportCapture: @unchecked Sendable {
            var pinned: [(String, String)] = []
            var prepareTrustFlags: [Bool] = []
            var nextPane: UInt64 = 900
        }
        let tc = TransportCapture()
        let sm = SessionManager.shared
        let savedWorkspaces = sm.workspaces
        let savedPanes = sm.panes
        let savedExited = sm.exitedCompareGroups
        defer {
            for c in sm.liveControllers {
                c.closingWithoutConfirmation = true
                c.window?.close()
            }
            sm.workspaces = savedWorkspaces
            sm.panes = savedPanes
            sm.exitedCompareGroups = savedExited
        }
        sm.workspaces = []
        sm.panes = [:]
        let ws = sm.makeWorkspace(name: "pin-test")
        let seed = sm.makeController(root: .leaf(.local(899)), focused: .local(899), zoomed: nil, title: "Seed", frame: nil)
        seed.workspaceID = ws.id

        let arenaTransport = SessionManager.ArenaLaunchTransport(
            setProjectTrusted: { path, hash in
                tc.pinned.append((path, hash))
            },
            prepareTask: { host, repo, _, _, _, preset, _, group, trust, _ in
                tc.prepareTrustFlags.append(trust)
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
                    backend: .apfsCow,
                    preset: preset,
                    compareGroup: group,
                    created: 1
                )
            },
            cleanupTask: { _, _, _ in },
            setTaskPane: { _, _ in },
            createPane: { _, _, _, host, _ in
                tc.nextPane += 1
                return PaneKey(host, tc.nextPane)
            },
            dispatchPrompt: { _, _ in }
        )

        _ = try await sm.startAgentTask(singleReq, transport: arenaTransport)
        XCTAssertEqual(tc.pinned.count, 1)
        XCTAssertEqual(tc.pinned[0].0, "/tmp/repo")
        XCTAssertEqual(tc.pinned[0].1, sha)
        XCTAssertEqual(tc.prepareTrustFlags, [false])

        tc.pinned.removeAll()
        tc.prepareTrustFlags.removeAll()
        _ = try await sm.startCompareArena(compareReq, transport: arenaTransport)
        XCTAssertEqual(tc.pinned.count, 1)
        XCTAssertEqual(tc.pinned[0].1, sha)
        XCTAssertEqual(tc.prepareTrustFlags, [false, false])

        // 3. CrossAgentHandoffCoordinator.performHandoff pins sha256 and passes trustProject: false to prepareTask.
        tc.pinned.removeAll()
        tc.prepareTrustFlags.removeAll()
        let paneInfo = PaneInfo(json: ["id": 10, "title": "Agent", "cwd": "/tmp/repo", "alive": true], host: localHost)
        let handoffTransport = CrossAgentHandoffCoordinator.Transport(
            paneInfo: { _ in paneInfo },
            hasCapability: { _, _ in false },
            fetchAgentStreamPage: { _, _ in nil },
            fetchTodo: { _ in nil },
            fetchGitDiffScoped: { _, _ in nil },
            fetchGitDiff: { _ in nil },
            fetchGitCommits: { _, _ in [] },
            buildBundle: { _ in HandoffBundleOutput(prompt: "HANDOFF", byteLen: 7, omittedSecretFiles: 0, truncated: false) },
            setProjectTrusted: { path, hash in
                tc.pinned.append((path, hash))
            },
            prepareTask: { req, _ in
                tc.prepareTrustFlags.append(req.trustProject)
                return sampleTask
            },
            setTaskPane: { _, _ in },
            openTargetPane: { _, _, _, _, _ in .local(12) },
            submitPrompt: { _, _, _, done in done(.success(())) }
        )
        let request = CrossAgentHandoffRequest(
            sourcePane: .local(10),
            mode: .review,
            targetPreset: "codex",
            createNewWorktree: true,
            trustProject: true,
            noSetup: false,
            projectBootstrap: bootstrap
        )
        let origin = NSWindow()
        let declining = CrossAgentHandoffCoordinator(transport: handoffTransport) { window, _, prompt in
            XCTAssertTrue(window === origin)
            XCTAssertEqual(prompt, "HANDOFF")
            return false
        }
        do {
            try await declining.performHandoff(request, origin: origin)
            XCTFail("Declined worktree handoff")
        } catch is CancellationError {}
        XCTAssertTrue(tc.pinned.isEmpty)
        XCTAssertTrue(tc.prepareTrustFlags.isEmpty)

        var changing = handoffTransport
        var epoch = 1
        changing.epoch = { _ in epoch }
        let disconnected = CrossAgentHandoffCoordinator(transport: changing) { _, _, _ in
            epoch += 1
            return true
        }
        do {
            try await disconnected.performHandoff(request)
            XCTFail("Reconnected during approval")
        } catch is CancellationError {}
        XCTAssertTrue(tc.pinned.isEmpty)
        XCTAssertTrue(tc.prepareTrustFlags.isEmpty)

        let handoffCoordinator = CrossAgentHandoffCoordinator(transport: handoffTransport) { _, _, _ in true }
        _ = try await handoffCoordinator.performHandoff(request)
        XCTAssertEqual(tc.pinned.count, 1)
        XCTAssertEqual(tc.pinned[0].0, "/tmp/repo")
        XCTAssertEqual(tc.pinned[0].1, sha)
        XCTAssertEqual(tc.prepareTrustFlags, [false])
    }

    // MARK: - 5. Cross-Agent Handoff & Graceful Capability Fallback

    @MainActor
    func testCrossAgentHandoffGathersAllCapabilitiesAndDispatchesBundle() async throws {
        final class Capture: @unchecked Sendable {
            var bundleInput: HandoffBundleInput?
            var dispatchedPane: PaneKey?
            var dispatchedPrompt: String?
            var openedCwd: String?
            var openedPreset: String?
        }
        let capture = Capture()

        let paneInfo = PaneInfo(json: [
            "id": 10,
            "title": "Working on auth",
            "cwd": "/tmp/repo",
            "alive": true,
            "agent": [
                "name": "Claude Code",
                "kind": "claude",
                "status": "Done",
            ],
        ], host: localHost)

        let transport = CrossAgentHandoffCoordinator.Transport(
            paneInfo: { _ in paneInfo },
            hasCapability: { _, _ in true },
            fetchAgentStreamPage: { _, _ in
                AgentStreamSnapshot(
                    pane: 10,
                    supported: true,
                    agentKind: "claude",
                    items: [AgentItem(seq: 1, kind: .user(text: "Refactor login"))]
                )
            },
            fetchTodo: { _ in
                TodoList(
                    list: .pane(10),
                    groups: [TodoGroup(title: "Tasks", progress: nil, items: [TodoItem(id: 1, text: "Add tests", status: .active)])],
                    nextID: 2,
                    rev: 1,
                    updatedAtMs: 0
                )
            },
            fetchGitDiffScoped: { _, scope in
                XCTAssertEqual(scope, .working)
                return GitDiff(
                    root: "/tmp/repo",
                    branch: "agent/login",
                    files: [GitDiffFile(path: "Sources/Auth.swift", status: .modified, added: 3, removed: 1, patch: "@@ -1 +1 @@\n-old\n+new")]
                )
            },
            fetchGitDiff: { _ in XCTFail("Should not fall back to GitDiff when GitDiffScoped succeeded"); return nil },
            fetchGitCommits: { _, _ in
                [GitCommitInfo(oid: "abc1234", shortOid: "abc1234", summary: "wip", author: "Dev", timestamp: 10)]
            },
            buildBundle: { input in
                capture.bundleInput = input
                return HandoffBundleOutput(prompt: "REVIEW PROMPT", byteLen: 13, omittedSecretFiles: 0, truncated: false)
            },
            prepareTask: { _, _ in XCTFail("createNewWorktree is false"); throw CrossAgentHandoffError.missingRepositoryPath },
            setTaskPane: { _, _ in },
            openTargetPane: { _, preset, cwd, inheritCwd, split in
                capture.openedPreset = preset
                capture.openedCwd = cwd
                XCTAssertTrue(inheritCwd)
                XCTAssertEqual(split, .right)
                return .local(11)
            },
            submitPrompt: { pane, prompt, _, done in
                capture.dispatchedPane = pane
                capture.dispatchedPrompt = prompt
                done(.success(()))
            }
        )

        let declining = CrossAgentHandoffCoordinator(transport: transport) { _, preset, prompt in
            XCTAssertEqual(preset, "codex")
            XCTAssertEqual(prompt, "REVIEW PROMPT")
            return false
        }
        do {
            _ = try await declining.performHandoff(
                CrossAgentHandoffRequest(
                    sourcePane: .local(10),
                    mode: .review,
                    targetPreset: "codex",
                    instruction: "Focus on edge cases"
                )
            )
            XCTFail("Expected CancellationError when prompt approval is declined")
        } catch is CancellationError {}
        XCTAssertNil(capture.openedPreset)
        XCTAssertNil(capture.dispatchedPrompt)

        var approvedPrompt: String?
        let coordinator = CrossAgentHandoffCoordinator(transport: transport) { _, _, prompt in
            approvedPrompt = prompt
            return true
        }
        let result = try await coordinator.performHandoff(
            CrossAgentHandoffRequest(
                sourcePane: .local(10),
                mode: .review,
                targetPreset: "codex",
                instruction: "Focus on edge cases"
            )
        )

        XCTAssertEqual(approvedPrompt, capture.dispatchedPrompt)
        XCTAssertEqual(result.targetPane, .local(11))
        XCTAssertEqual(capture.openedPreset, "codex")
        XCTAssertEqual(capture.openedCwd, "/tmp/repo")
        XCTAssertEqual(capture.dispatchedPane, .local(11))
        XCTAssertEqual(capture.dispatchedPrompt, "REVIEW PROMPT")
        XCTAssertEqual(capture.bundleInput?.mode, .review)
        XCTAssertEqual(capture.bundleInput?.sourceAgent, "claude")
        XCTAssertEqual(capture.bundleInput?.transcriptItems.count, 1)
        XCTAssertEqual(capture.bundleInput?.todo?.groups.count, 1)
        XCTAssertEqual(capture.bundleInput?.diff?.files.count, 1)
        XCTAssertEqual(capture.bundleInput?.commits.count, 1)
    }

    @MainActor
    func testCrossAgentHandoffDegradesCleanlyWhenOptionalCapabilitiesAbsentAndUsesGitDiffFallback() async throws {
        final class Capture: @unchecked Sendable {
            var bundleInput: HandoffBundleInput?
            var createdWorktree = false
            var boundPane: UInt64?
        }
        let capture = Capture()

        let paneInfo = PaneInfo(json: [
            "id": 20,
            "title": "Legacy daemon pane",
            "cwd": "/tmp/legacy-repo",
            "alive": true,
        ], host: "remote-box")

        let createdTask = TaskRecord(
            id: "remote-box/r1/handoff",
            host: "remote-box",
            repo: "/tmp/legacy-repo",
            repoId: "r1",
            slug: "handoff",
            branch: "agent/handoff",
            worktree: "/home/dev/.local/share/thurm/worktrees/r1/handoff",
            base: "HEAD",
            wip: true,
            backend: .remoteHandoff,
            created: 1
        )

        let transport = CrossAgentHandoffCoordinator.Transport(
            paneInfo: { _ in paneInfo },
            hasCapability: { _, cap in cap == "git-diff" },
            fetchAgentStreamPage: { _, _ in XCTFail("agent-stream unsupported"); return nil },
            fetchTodo: { _ in XCTFail("todo unsupported"); return nil },
            fetchGitDiffScoped: { _, _ in XCTFail("git-diff-scopes unsupported"); return nil },
            fetchGitDiff: { _ in
                GitDiff(root: "/tmp/legacy-repo", branch: "main", files: [GitDiffFile(path: "a.txt", status: .modified, added: 1, removed: 0)])
            },
            fetchGitCommits: { _, _ in XCTFail("git-diff-scopes unsupported"); return [] },
            buildBundle: { input in
                capture.bundleInput = input
                return HandoffBundleOutput(prompt: "CONTINUE PROMPT", byteLen: 15, omittedSecretFiles: 0, truncated: false)
            },
            prepareTask: { _, repo in
                XCTAssertEqual(repo, "/tmp/legacy-repo")
                capture.createdWorktree = true
                return createdTask
            },
            setTaskPane: { id, pane in
                XCTAssertEqual(id, createdTask.id)
                capture.boundPane = pane
            },
            openTargetPane: { source, preset, cwd, inheritCwd, split in
                XCTAssertEqual(source.host, "remote-box")
                XCTAssertEqual(preset, "claude")
                XCTAssertEqual(cwd, createdTask.worktree)
                XCTAssertFalse(inheritCwd)
                XCTAssertNil(split)
                return PaneKey("remote-box", 21)
            },
            submitPrompt: { _, _, _, done in done(.success(())) }
        )

        let coordinator = CrossAgentHandoffCoordinator(transport: transport) { _, _, _ in true }
        let res = try await coordinator.performHandoff(
            CrossAgentHandoffRequest(
                sourcePane: PaneKey("remote-box", 20),
                mode: .continue,
                targetPreset: "claude",
                createNewWorktree: true,
                splitDirection: nil
            )
        )

        XCTAssertTrue(capture.createdWorktree)
        XCTAssertEqual(capture.boundPane, 21)
        XCTAssertEqual(res.task?.id, createdTask.id)
        XCTAssertEqual(capture.bundleInput?.transcriptItems, [])
        XCTAssertNil(capture.bundleInput?.todo)
        XCTAssertEqual(capture.bundleInput?.commits, [])
        XCTAssertEqual(capture.bundleInput?.diff?.files.count, 1)
        XCTAssertNil(capture.bundleInput?.branch)
        XCTAssertNil(capture.bundleInput?.cwd)
    }

    @MainActor
    func testCrossAgentHandoffCleansUpCreatedWorktreeWhenOpenTargetPaneFails() async {
        final class Capture: @unchecked Sendable {
            var cleanedTaskIds: [String] = []
        }
        let capture = Capture()

        let paneInfo = PaneInfo(json: [
            "id": 30,
            "title": "Work",
            "cwd": "/tmp/repo",
            "alive": true,
        ], host: localHost)

        let createdTask = TaskRecord(
            id: "local/r1/handoff-fail",
            host: localHost,
            repo: "/tmp/repo",
            repoId: "r1",
            slug: "handoff-fail",
            branch: "agent/handoff-fail",
            worktree: "/tmp/wt/handoff-fail",
            base: "HEAD",
            wip: false,
            backend: .gitWorktree,
            created: 1
        )

        let transport = CrossAgentHandoffCoordinator.Transport(
            paneInfo: { _ in paneInfo },
            hasCapability: { _, _ in false },
            fetchAgentStreamPage: { _, _ in nil },
            fetchTodo: { _ in nil },
            fetchGitDiffScoped: { _, _ in nil },
            fetchGitDiff: { _ in nil },
            fetchGitCommits: { _, _ in [] },
            buildBundle: { _ in
                HandoffBundleOutput(prompt: "PROMPT", byteLen: 6, omittedSecretFiles: 0, truncated: false)
            },
            prepareTask: { _, _ in createdTask },
            cleanupTask: { id in
                capture.cleanedTaskIds.append(id)
            },
            setTaskPane: { _, _ in XCTFail("setTaskPane must not run if openTargetPane fails") },
            openTargetPane: { _, _, _, _, _ in
                throw CrossAgentHandoffError.paneCreationFailed("daemon unreachable")
            },
            submitPrompt: { _, _, _, done in
                XCTFail("submitPrompt must not run if openTargetPane fails")
                done(.success(()))
            }
        )

        let coordinator = CrossAgentHandoffCoordinator(transport: transport) { _, _, _ in true }
        do {
            _ = try await coordinator.performHandoff(
                CrossAgentHandoffRequest(
                    sourcePane: .local(30),
                    mode: .review,
                    targetPreset: "codex",
                    createNewWorktree: true
                )
            )
            XCTFail("Expected paneCreationFailed")
        } catch let err as CrossAgentHandoffError {
            XCTAssertEqual(err, .paneCreationFailed("daemon unreachable"))
            XCTAssertEqual(capture.cleanedTaskIds, [createdTask.id])
        } catch {
            XCTFail("Unexpected error: \(error)")
        }
    }

    @MainActor
    func testCrossAgentHandoffPropagatesBuildBundleFailureBeforePreparingWorktreeOrOpeningPane() async {
        enum SampleError: Error, Equatable {
            case bundleFailed
        }

        let paneInfo = PaneInfo(json: [
            "id": 31,
            "title": "Work",
            "cwd": "/tmp/repo",
            "alive": true,
        ], host: localHost)

        let transport = CrossAgentHandoffCoordinator.Transport(
            paneInfo: { _ in paneInfo },
            hasCapability: { _, _ in false },
            fetchAgentStreamPage: { _, _ in nil },
            fetchTodo: { _ in nil },
            fetchGitDiffScoped: { _, _ in nil },
            fetchGitDiff: { _ in nil },
            fetchGitCommits: { _, _ in [] },
            buildBundle: { _ in throw SampleError.bundleFailed },
            prepareTask: { _, _ in
                XCTFail("prepareTask must not run when buildBundle fails")
                throw SampleError.bundleFailed
            },
            cleanupTask: { _ in
                XCTFail("cleanupTask must not run when no worktree was created")
            },
            setTaskPane: { _, _ in XCTFail("setTaskPane must not run when buildBundle fails") },
            openTargetPane: { _, _, _, _, _ in
                XCTFail("openTargetPane must not run when buildBundle fails")
                return .local(99)
            },
            submitPrompt: { _, _, _, done in
                XCTFail("submitPrompt must not run when buildBundle fails")
                done(.success(()))
            }
        )

        let coordinator = CrossAgentHandoffCoordinator(transport: transport) { _, _, _ in
            XCTFail("review must not run when buildBundle fails")
            return true
        }
        do {
            _ = try await coordinator.performHandoff(
                CrossAgentHandoffRequest(
                    sourcePane: .local(31),
                    mode: .review,
                    targetPreset: "codex",
                    createNewWorktree: true
                )
            )
            XCTFail("Expected bundleFailed")
        } catch let err as SampleError {
            XCTAssertEqual(err, .bundleFailed)
        } catch {
            XCTFail("Unexpected error: \(error)")
        }
    }

    @MainActor
    func testHandOffSheetModelTrustGateAndPreferredPresetMatching() {
        let presets = [
            AgentPreset(name: "claude-opus", command: ["claude"]),
            AgentPreset(name: "codex-cli", command: ["codex"]),
        ]
        XCTAssertEqual(CrossAgentHandoffCoordinator.preferredPreset(matching: "codex", presets: presets), "codex-cli")
        XCTAssertEqual(CrossAgentHandoffCoordinator.preferredPreset(matching: "claude", presets: presets), "claude-opus")
        XCTAssertEqual(CrossAgentHandoffCoordinator.preferredPreset(matching: "pi", presets: presets), "pi")

        let sheet = HandOffSheetModel(sourcePane: .local(1), repoPath: "/tmp/repo", availablePresets: presets)
        XCTAssertTrue(sheet.canSubmit)
        sheet.createNewWorktree = true
        sheet.bootstrapInfo = ProjectBootstrapInfo(
            hasConfig: true,
            trusted: false,
            sha256: "abcd",
            backend: .auto,
            base: nil,
            setup: ["make bootstrap"],
            teardown: [],
            cacheSymlinks: [],
            warnings: []
        )
        XCTAssertFalse(sheet.canSubmit)
        sheet.trustCommands = true
        XCTAssertTrue(sheet.canSubmit)
        XCTAssertEqual(sheet.buildRequest()?.trustProject, true)
        XCTAssertEqual(sheet.buildRequest()?.projectBootstrap.sha256, "abcd")
    }

    @MainActor
    func testHandOffSheetModelLoadProjectTrustSurfacesErrorResetsFlagsAndBlocksSubmit() async {
        final class LoaderBehavior: @unchecked Sendable {
            var shouldThrow = true
        }
        let behavior = LoaderBehavior()
        let presets = [AgentPreset(name: "codex", command: ["codex"])]
        let untrusted = ProjectBootstrapInfo(
            hasConfig: true,
            trusted: false,
            sha256: String(repeating: "d", count: 64),
            backend: .auto,
            base: nil,
            setup: ["make bootstrap"],
            teardown: [],
            cacheSymlinks: [],
            warnings: []
        )

        let sheet = HandOffSheetModel(
            sourcePane: .local(1),
            repoPath: "/tmp/repo",
            availablePresets: presets,
            trustLoader: { _ in
                if behavior.shouldThrow {
                    throw TaskStoreError.remoteError(".thurm.toml must not be a symlink")
                }
                return untrusted
            }
        )

        sheet.createNewWorktree = true
        sheet.bootstrapInfo = untrusted
        sheet.trustCommands = true
        sheet.skipSetup = false

        await sheet.loadProjectTrustIfNeeded()?.value

        XCTAssertEqual(sheet.bootstrapInfo, .empty)
        XCTAssertFalse(sheet.trustCommands)
        XCTAssertFalse(sheet.skipSetup)
        XCTAssertFalse(sheet.isCheckingProject)
        XCTAssertEqual(sheet.errorMessage, ".thurm.toml must not be a symlink")
        XCTAssertFalse(sheet.canSubmit, "Must fail closed when .thurm.toml inspection fails")
        XCTAssertNil(sheet.buildRequest())

        // Toggling createNewWorktree off clears the trust error and restores submit.
        sheet.createNewWorktree = false
        await sheet.loadProjectTrustIfNeeded()?.value
        XCTAssertNil(sheet.errorMessage)
        XCTAssertTrue(sheet.canSubmit)

        // When inspection succeeds on retry, bootstrapInfo populates and errorMessage clears.
        behavior.shouldThrow = false
        sheet.createNewWorktree = true
        await sheet.loadProjectTrustIfNeeded()?.value
        XCTAssertNil(sheet.errorMessage)
        XCTAssertEqual(sheet.bootstrapInfo, untrusted)
        XCTAssertFalse(sheet.canSubmit)
        sheet.trustCommands = true
        XCTAssertTrue(sheet.canSubmit)
        XCTAssertEqual(sheet.buildRequest()?.projectBootstrap, untrusted)
    }

    // MARK: - 6. Menu & PaneHeader Wiring

    @MainActor
    func testMainMenuRegistersNewAgentTaskAndCompareArenaActionsWithoutCollisions() throws {
        _ = NSApplication.shared
        let main = MainMenu.build()
        let warnings = MainMenu.applyKeys([:], commands: [], in: main)
        XCTAssertEqual(warnings, [])

        let newTask = try XCTUnwrap(MainMenu.item(forAction: "new_agent_task", in: main))
        XCTAssertEqual(newTask.title, "New Agent Task…")
        XCTAssertEqual(newTask.keyEquivalent, "k")
        XCTAssertEqual(newTask.keyEquivalentModifierMask, [.command, .shift])
        XCTAssertEqual(newTask.action, #selector(AppDelegate.newAgentTask(_:)))

        let compare = try XCTUnwrap(MainMenu.item(forAction: "compare_arena", in: main))
        XCTAssertEqual(compare.title, "Compare Agents in Arena…")
        XCTAssertEqual(compare.keyEquivalent, "")
        XCTAssertEqual(compare.action, #selector(AppDelegate.compareAgentsInArena(_:)))

        XCTAssertEqual(
            MainMenu.keyedItem("k", [.command, .shift], in: main)?.identifier,
            MainMenu.actionIdentifier("new_agent_task")
        )
    }

    @MainActor
    func testPaneHeaderMoreMenuContainsCrossAgentHandoffAndTaskActions() throws {
        let header = PaneHeader(pane: .local(1))
        let menu = header.buildMoreMenu()
        let titles = menu.items.filter { !$0.isSeparatorItem }.map(\.title)
        XCTAssertEqual(titles, [
            "Review with Codex",
            "Continue in Claude",
            "Hand Off to Agent…",
            "New Agent Task…",
            "Compare Agents in Arena…",
            "Copy Session Link",
        ])
        let copyItem = try XCTUnwrap(menu.items.first { $0.title == "Copy Session Link" })
        XCTAssertTrue(copyItem.target === header)
        XCTAssertEqual(copyItem.action, NSSelectorFromString("copySessionLink"))
    }
}

extension TaskAndHandoffTests {
    @MainActor
    func testIncompleteHistoryReservesOriginalSlotAndReconnectStopsPromptRetry() async throws {
        @MainActor final class State {
            var epoch = 1
            var attempts = 0
        }
        let state = State()
        var transport = CrossAgentHandoffCoordinator.Transport(
            paneInfo: { _ in nil },
            hasCapability: { _, name in name == "agent-stream" },
            fetchAgentStreamPage: { _, _ in
                let recent = (3...35).map { seq in
                    AgentItem(
                        seq: UInt64(seq),
                        kind: .assistant(text: "recent \(seq) " + String(repeating: "x", count: 1000))
                    )
                }
                return AgentStreamSnapshot(
                    pane: 10,
                    supported: true,
                    items: [AgentItem(seq: 2, kind: .user(text: "unrelated follow-up"))] + recent,
                    hasMore: true
                )
            },
            fetchTodo: { _ in nil },
            fetchGitDiffScoped: { _, _ in nil },
            fetchGitDiff: { _ in nil },
            fetchGitCommits: { _, _ in [] },
            buildBundle: { input in try await TasksStore().buildHandoffBundle(input) },
            prepareTask: { _, _ in throw CancellationError() },
            setTaskPane: { _, _ in },
            openTargetPane: { _, _, _, _, _ in .local(11) },
            submitPrompt: { _, _, _, done in
                state.attempts += 1
                state.epoch += 1
                done(.failure(Core.GitDiffError.daemon("pane is not ready")))
            }
        )
        transport.epoch = { _ in state.epoch }
        let coordinator = CrossAgentHandoffCoordinator(transport: transport) { _, _, prompt in
            XCTAssertTrue(prompt.contains("Original request unavailable"))
            XCTAssertFalse(prompt.contains("unrelated follow-up"))
            XCTAssertTrue(prompt.contains("recent 35"))
            return true
        }
        do {
            try await coordinator.performHandoff(
                CrossAgentHandoffRequest(sourcePane: .local(10), mode: .review, targetPreset: "codex")
            )
            XCTFail("Reconnected target accepted reviewed transcript")
        } catch TaskPromptDispatcher.DispatchError.fatal {}
        XCTAssertEqual(state.attempts, 1)
    }

    @MainActor
    func testCrossAgentHandoffMarksUnavailableTranscriptWhenFetchReturnsNil() async throws {
        var capturedInput: HandoffBundleInput?
        var reviewedPrompt: String?
        let transport = CrossAgentHandoffCoordinator.Transport(
            paneInfo: { _ in nil },
            hasCapability: { _, name in name == "agent-stream" },
            fetchAgentStreamPage: { _, _ in nil },
            fetchTodo: { _ in nil },
            fetchGitDiffScoped: { _, _ in nil },
            fetchGitDiff: { _ in nil },
            fetchGitCommits: { _, _ in [] },
            buildBundle: { input in
                capturedInput = input
                return try await TasksStore().buildHandoffBundle(input)
            },
            prepareTask: { _, _ in throw CancellationError() },
            setTaskPane: { _, _ in },
            openTargetPane: { _, _, _, _, _ in .local(12) },
            submitPrompt: { _, _, _, done in done(.success(())) }
        )
        let coordinator = CrossAgentHandoffCoordinator(transport: transport) { _, _, prompt in
            reviewedPrompt = prompt
            return true
        }
        _ = try await coordinator.performHandoff(
            CrossAgentHandoffRequest(sourcePane: .local(10), mode: .review, targetPreset: "codex")
        )
        XCTAssertEqual(capturedInput?.transcriptItems.count, 1)
        XCTAssertEqual(capturedInput?.transcriptItems.first?.seq, 0)
        XCTAssertTrue(reviewedPrompt?.contains("Original request unavailable") == true)
    }
}
