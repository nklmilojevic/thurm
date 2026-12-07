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
        var paneTask = sampleTask
        paneTask.pane = 19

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
        XCTAssertTrue(store.tasks.isEmpty)

        XCTAssertEqual(
            recorder.ops,
            ["task_trust_project", "task_set_trusted", "task_prepare", "task_set_pane", "task_list", "task_diff", "task_merge", "task_cleanup"]
        )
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
            dispatchPrompt: { pane, prompt in
                capture.dispatchedPane = pane
                capture.dispatchedPrompt = prompt
            }
        )

        let coordinator = CrossAgentHandoffCoordinator(transport: transport)
        let result = try await coordinator.performHandoff(
            CrossAgentHandoffRequest(
                sourcePane: .local(10),
                mode: .review,
                targetPreset: "codex",
                instruction: "Focus on edge cases"
            )
        )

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
            dispatchPrompt: { _, _ in }
        )

        let coordinator = CrossAgentHandoffCoordinator(transport: transport)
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
        XCTAssertEqual(capture.bundleInput?.branch, "agent/handoff")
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
    func testPaneHeaderMoreMenuContainsCrossAgentHandoffAndTaskActions() {
        let header = PaneHeader(pane: .local(1))
        let menu = header.buildMoreMenu()
        let titles = menu.items.filter { !$0.isSeparatorItem }.map(\.title)
        XCTAssertEqual(titles, [
            "Review with Codex",
            "Continue in Claude",
            "Hand Off to Agent…",
            "New Agent Task…",
            "Compare Agents in Arena…",
        ])
    }
}
