import AppKit
import Metal
import Observation
import os
import XCTest
@testable import Thurm

@MainActor
final class GitDiffInspectorTests: XCTestCase {
    private func requireMetal() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        _ = try XCTUnwrap(MetalContext.shared, "Metal pipeline initialization failed")
    }

    private func makeAgent(
        name: String = "Claude Code",
        kind: String = "claude",
        status: AgentStatus = .idle,
        permission: UInt64? = nil
    ) -> AgentState {
        AgentState(
            name: name,
            kind: kind,
            status: status,
            sessionId: nil,
            message: nil,
            turnMs: nil,
            turns: 1,
            hooked: true,
            topic: nil,
            permission: permission
        )
    }

    private func makePaneInfo(
        host: HostId = localHost,
        id: UInt64 = 1,
        cwd: String? = "/tmp/repo",
        agent: AgentState? = nil,
        git: GitInfo? = nil
    ) -> PaneInfo {
        var payload: [String: Any] = [
            "id": id,
            "title": "Pane \(id)",
            "alive": true,
            "password_input": false,
            "at_prompt": true,
            "restored": false,
        ]
        if let cwd {
            payload["cwd"] = cwd
        }
        if let agent {
            var agentDict: [String: Any] = [
                "name": agent.name,
                "kind": agent.kind,
                "status": agent.status.rawValue,
                "turns": agent.turns,
                "hooked": agent.hooked,
            ]
            if let perm = agent.permission {
                agentDict["permission"] = perm
            }
            payload["agent"] = agentDict
        }
        if let git {
            payload["git"] = [
                "root": git.root,
                "branch": git.branch,
                "added": git.added,
                "removed": git.removed,
            ]
        }
        return PaneInfo(json: payload, host: host)!
    }

    override func tearDown() async throws {
        AgentPromptQueue.shared.resetAllForTesting()
        AgentPromptQueue.shared.agentForPane = { pane in SessionManager.shared.panes[pane]?.agent }
        AgentPromptQueue.shared.submitPrompt = { pane, text, timeoutMs, completion in
            Core.shared.submitAgentPromptAsync(pane, text: text, timeoutMs: timeoutMs, completion: completion)
        }
        AgentPromptQueue.shared.refreshPaneInfo = { pane in
            guard Core.shared.isConnected(pane.host) else { return }
            Core.shared.requestAsync(
                object: ["PaneInfo": ["pane": pane.number]],
                host: pane.host,
                timeout: 4
            ) { resp in
                guard let v = JSON.variant(resp),
                      ["PaneInfo", "PaneActivity"].contains(v.name),
                      let info = PaneInfo(json: v.payload, host: pane.host) else { return }
                SessionManager.shared.paneInfoUpdated(info)
                AgentPromptQueue.shared.handlePaneInfoUpdated(info)
            }
        }
        try await super.tearDown()
    }

    // MARK: - Models & Protocol Decoding

    func testGitDiffAndCommitDecodingWithClampingAndSaturatingTotals() throws {
        let json: [String: Any] = [
            "GitDiff": [
                "root": "/Users/dev/project",
                "branch": "feat/diff",
                "truncated": true,
                "files": [
                    [
                        "path": "src/main.swift",
                        "status": "modified",
                        "added": 12,
                        "removed": -5,
                        "patch": "@@ -1,2 +1,3 @@\n line1\n+added\n",
                        "binary": false,
                        "truncated": false,
                    ],
                    [
                        "path": "assets/icon.png",
                        "old_path": "assets/old.png",
                        "status": "renamed",
                        "added": UInt64(UInt32.max),
                        "removed": 4_294_967_999 as Int64,
                        "patch": "",
                        "binary": true,
                        "truncated": false,
                    ],
                    [
                        "path": "huge.txt",
                        "status": "type_changed",
                        "added": 10,
                        "removed": 2,
                        "patch": "",
                        "binary": false,
                        "truncated": true,
                    ],
                ],
            ],
        ]

        let diff = try XCTUnwrap(GitDiff(json: json))
        XCTAssertEqual(diff.root, "/Users/dev/project")
        XCTAssertEqual(diff.branch, "feat/diff")
        XCTAssertTrue(diff.truncated)
        XCTAssertEqual(diff.files.count, 3)

        XCTAssertEqual(diff.files[0].status, .modified)
        XCTAssertEqual(diff.files[0].status.badge, "M")
        XCTAssertEqual(diff.files[0].removed, 0, "Negative numbers must clamp to 0")
        XCTAssertEqual(diff.files[1].status, .renamed)
        XCTAssertEqual(diff.files[1].status.badge, "R")
        XCTAssertEqual(diff.files[1].oldPath, "assets/old.png")
        XCTAssertEqual(diff.files[1].removed, UInt32.max, "Overflowing integers must clamp to UInt32.max")
        XCTAssertEqual(diff.files[2].status, .typeChanged)
        XCTAssertEqual(diff.files[2].status.badge, "T")

        XCTAssertEqual(diff.totalAdded, UInt32.max, "totalAdded must saturate instead of trapping")
        XCTAssertEqual(diff.totalRemoved, UInt32.max, "totalRemoved must saturate instead of trapping")

        XCTAssertEqual(
            GitDiffInspectorState.emptyPatchMessage(for: diff.files[1]),
            "Binary file changed."
        )
        XCTAssertEqual(
            GitDiffInspectorState.emptyPatchMessage(for: diff.files[2]),
            "Diff omitted (file too large)."
        )

        let commitsJSON: [String: Any] = [
            "GitCommits": [
                [
                    "oid": "abcdef1234567890",
                    "short_oid": "abcdef1",
                    "summary": "Add scoped diff",
                    "author": "Alice",
                    "timestamp": 1_700_000_000,
                ],
            ],
        ]
        let commits = try XCTUnwrap(GitCommitInfo.decodeList(from: commitsJSON))
        XCTAssertEqual(commits.count, 1)
        XCTAssertEqual(commits[0].shortOid, "abcdef1")
        XCTAssertEqual(commits[0].relativeTimestamp(now: Date(timeIntervalSince1970: 1_700_000_180)), "3m ago")
    }

    func testCommitRefValidationAndScopeEncoding() {
        XCTAssertEqual(GitDiffScope.validateCommitRef("  HEAD~1 \n"), "HEAD~1")
        XCTAssertEqual(GitDiffScope.validateCommitRef("v1.2.3"), "v1.2.3")
        XCTAssertNil(GitDiffScope.validateCommitRef("--upload-pack=evil"))
        XCTAssertNil(GitDiffScope.validateCommitRef("-n"))
        XCTAssertNil(GitDiffScope.validateCommitRef("HEAD..main"))
        XCTAssertNil(GitDiffScope.validateCommitRef("bad ref"))
        XCTAssertNil(GitDiffScope.validateCommitRef("bad\u{0007}ref"))
        XCTAssertNil(GitDiffScope.validateCommitRef(String(repeating: "a", count: 257)))

        XCTAssertEqual(GitDiffScope.working.wireJSONString, "\"working\"")
        XCTAssertEqual(GitDiffScope.staged.wireJSONString, "\"staged\"")
        XCTAssertEqual(GitDiffScope.unstaged.wireJSONString, "\"unstaged\"")
        XCTAssertTrue(GitDiffScope.commit(rev: "abc123").wireJSONString.contains("\"abc123\""))
    }

    // MARK: - DiffLine Parsing & Hunk Slicing

    func testDiffLineParseLineNumbersCombinedHeadersAndFirstChangedLine() throws {
        let patch = """
        diff --git a/src/lib.rs b/src/lib.rs
        index 1111111..2222222 100644
        --- a/src/lib.rs
        +++ b/src/lib.rs
        @@ -10,4 +10,5 @@ fn demo() {
         let a = 1;
        -let b = 2;
        +let b = 3;
        +let c = 4;
        \\ No newline at end of file
        """
        let lines = DiffLine.parse(patch)
        XCTAssertEqual(lines.filter { $0.kind == .hunk }.count, 1)
        let hunkIdx = try XCTUnwrap(lines.firstIndex { $0.kind == .hunk })
        XCTAssertEqual(lines[hunkIdx + 1].kind, .context)
        XCTAssertEqual(lines[hunkIdx + 1].oldLine, 10)
        XCTAssertEqual(lines[hunkIdx + 1].newLine, 10)
        XCTAssertEqual(lines[hunkIdx + 2].kind, .removed)
        XCTAssertEqual(lines[hunkIdx + 2].oldLine, 11)
        XCTAssertNil(lines[hunkIdx + 2].newLine)
        XCTAssertEqual(lines[hunkIdx + 3].kind, .added)
        XCTAssertNil(lines[hunkIdx + 3].oldLine)
        XCTAssertEqual(lines[hunkIdx + 3].newLine, 11)
        XCTAssertEqual(lines[hunkIdx + 4].newLine, 12)
        XCTAssertEqual(lines[hunkIdx + 5].kind, .meta)

        XCTAssertEqual(DiffLine.firstChangedLine(in: lines), 11)

        let hunkInfo = try XCTUnwrap(DiffLine.hunkInfo(in: lines, startingAt: hunkIdx))
        XCTAssertEqual(hunkInfo.oldRange, 10...11)
        XCTAssertEqual(hunkInfo.newRange, 10...12)
        XCTAssertTrue(hunkInfo.patchSlice.contains("+let b = 3;"))

        // Combined merge diff header (`@@@ ... @@@`).
        let combined = """
        @@@ -1,2 -1,2 +1,3 @@@
          base
        ++added_both
        """
        let combinedLines = DiffLine.parse(combined)
        XCTAssertEqual(combinedLines[0].kind, .hunk)
        XCTAssertEqual(combinedLines[1].kind, .context)
        XCTAssertEqual(combinedLines[2].kind, .added)
        XCTAssertEqual(combinedLines[2].splitMarkerAndCode.marker, "++")
        XCTAssertEqual(combinedLines[2].splitMarkerAndCode.code, "added_both")
    }

    // MARK: - Path Security & Symlink Containment

    func testDiffPathSecurityRejectsTraversalAndUnsafeScalars() {
        XCTAssertEqual(try? DiffPathSecurity.validateRelativePath("Sources/App.swift"), "Sources/App.swift")
        XCTAssertEqual(try? DiffPathSecurity.validateRelativePath("-weird-name.txt"), "-weird-name.txt")

        XCTAssertThrowsError(try DiffPathSecurity.validateRelativePath("")) {
            XCTAssertEqual($0 as? DiffPathSecurity.PathError, .emptyPath)
        }
        XCTAssertThrowsError(try DiffPathSecurity.validateRelativePath(".")) {
            XCTAssertEqual($0 as? DiffPathSecurity.PathError, .emptyPath)
        }
        XCTAssertThrowsError(try DiffPathSecurity.validateRelativePath("/etc/passwd")) {
            XCTAssertEqual($0 as? DiffPathSecurity.PathError, .unsafeLeadingCharacter)
        }
        XCTAssertThrowsError(try DiffPathSecurity.validateRelativePath("~/.ssh/id_rsa")) {
            XCTAssertEqual($0 as? DiffPathSecurity.PathError, .unsafeLeadingCharacter)
        }
        XCTAssertThrowsError(try DiffPathSecurity.validateRelativePath("Sources/../../secret")) {
            XCTAssertEqual($0 as? DiffPathSecurity.PathError, .pathTraversal)
        }
        for bad in [
            "a\0b.txt",
            "a\nb.txt",
            "a\u{007F}b.txt",
            "a\u{200B}b.txt",
            "a\u{202E}b.txt",
            "a\u{2028}b.txt",
            "a\u{0600}b.txt",
        ] {
            XCTAssertThrowsError(try DiffPathSecurity.validateRelativePath(bad), "Expected rejection for \(bad)") {
                XCTAssertEqual($0 as? DiffPathSecurity.PathError, .unsafeCharacter)
            }
        }
    }

    func testDiffPathSecurityResolveLocalFileRejectsSymlinkEscape() throws {
        let fm = FileManager.default
        let base = fm.temporaryDirectory.appendingPathComponent("thurm-diff-sec-\(UUID().uuidString)", isDirectory: true)
        let repo = base.appendingPathComponent("repo", isDirectory: true)
        let outside = base.appendingPathComponent("outside.txt")
        let inside = repo.appendingPathComponent("inside.txt")
        let escapedLink = repo.appendingPathComponent("escape.txt")

        try fm.createDirectory(at: repo, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: base) }

        try "secret".write(to: outside, atomically: true, encoding: .utf8)
        try "hello".write(to: inside, atomically: true, encoding: .utf8)
        try fm.createSymbolicLink(at: escapedLink, withDestinationURL: outside)

        let resolvedInside = try DiffPathSecurity.resolveLocalFile(root: repo.path, relativePath: "inside.txt")
        XCTAssertEqual(resolvedInside.path, inside.resolvingSymlinksInPath().standardizedFileURL.path)

        XCTAssertThrowsError(try DiffPathSecurity.resolveLocalFile(root: repo.path, relativePath: "escape.txt")) {
            XCTAssertEqual($0 as? DiffPathSecurity.PathError, .symlinkEscapesRoot)
        }
        XCTAssertThrowsError(try DiffPathSecurity.resolveLocalFile(root: repo.path, relativePath: "missing.txt")) {
            XCTAssertEqual($0 as? DiffPathSecurity.PathError, .unreadableFile)
        }
    }

    // MARK: - Canonical DiffReviewFormatter & Sanitization

    func testDiffReviewFormatterTargetsAndSingleLineFallback() throws {
        let fileTarget = DiffReviewTarget.file(path: "Sources/Foo.swift")
        XCTAssertEqual(fileTarget.locationLabel, "Sources/Foo.swift")
        XCTAssertEqual(
            DiffReviewFormatter.format(target: fileTarget, comment: ""),
            "Please review and explain the changes in `Sources/Foo.swift`."
        )
        XCTAssertEqual(
            DiffReviewFormatter.format(target: fileTarget, comment: "Check error handling"),
            "Review `Sources/Foo.swift`:\nCheck error handling"
        )

        let patch = """
        @@ -10,4 +10,4 @@
         keep
        -oldOne
        -oldTwo
        +newOne
        """
        let lines = DiffLine.parse(patch)

        // Single line target
        let single = try XCTUnwrap(DiffReviewFormatter.lineRangeTarget(
            path: "Sources/Foo.swift",
            lines: lines,
            startIndex: 4,
            endIndex: 4
        ))
        XCTAssertEqual(single.locationLabel, "Sources/Foo.swift:L11")

        // Reversed bottom-to-top selection normalization (indices 4 -> 1)
        let reversed = try XCTUnwrap(DiffReviewFormatter.lineRangeTarget(
            path: "Sources/Foo.swift",
            lines: lines,
            startIndex: 4,
            endIndex: 1
        ))
        XCTAssertEqual(reversed.locationLabel, "Sources/Foo.swift:L10-L11")

        // Old-only removed lines fall back to `(old)`
        let oldOnly = try XCTUnwrap(DiffReviewFormatter.lineRangeTarget(
            path: "Sources/Foo.swift",
            lines: lines,
            startIndex: 2,
            endIndex: 3
        ))
        XCTAssertEqual(oldOnly.locationLabel, "Sources/Foo.swift:L11-L12 (old)")

        // Backtick fence safety when code contains triple backticks
        let fencedTarget = DiffReviewTarget.lineRange(
            path: "README.md",
            startLine: 1,
            endLine: 3,
            side: .new,
            snippet: "+```swift\n+let x = 1\n+```"
        )
        let formatted = DiffReviewFormatter.format(target: fencedTarget, comment: "Line 1\r\nLine 2\u{0007}")
        XCTAssertTrue(formatted.contains("Review `README.md:L1-L3`:"))
        XCTAssertTrue(formatted.contains("Line 1\nLine 2"))
        XCTAssertFalse(formatted.contains("\u{0007}"))
        XCTAssertTrue(formatted.contains("````diff"))

        // Single-line fallback guarantees no newlines and 512-char clamp
        let longComment = String(repeating: "word ", count: 140) + "\nnext line"
        let singleLine = DiffReviewFormatter.formatSingleLine(target: fencedTarget, comment: longComment)
        XCTAssertFalse(singleLine.contains("\n"))
        XCTAssertFalse(singleLine.contains("\r"))
        XCTAssertLessThanOrEqual(singleLine.count, DiffReviewFormatter.maxSingleLineChars)
        XCTAssertTrue(singleLine.hasPrefix("Review `README.md:L1-L3`: "))
    }

    // MARK: - AgentPromptQueue Lifecycle, Auto-Dispatch & Recovery

    func testAgentPromptQueueRejectsEmptyAndMissingAgent() {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey.local(101)
        queue.agentForPane = { _ in nil }

        var results: [AgentPromptQueue.EnqueueResult] = []
        queue.enqueueOrSend(
            pane: pane,
            locationLabel: "a.swift",
            promptText: "   \n ",
            singleLineFallback: " "
        ) { results.append($0) }
        XCTAssertEqual(results, [.rejected("Review comment cannot be empty.")])

        queue.enqueueOrSend(
            pane: pane,
            locationLabel: "a.swift",
            promptText: "Review `a.swift`",
            singleLineFallback: "Review `a.swift`"
        ) { results.append($0) }
        XCTAssertEqual(results, [
            .rejected("Review comment cannot be empty."),
            .rejected("No coding agent is active in this pane."),
        ])
    }

    func testAgentPromptQueueQueuesWhenBusyAndDrainsOnIdleTransition() {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey.local(102)
        var currentStatus: AgentStatus = .working
        var sentTexts: [String] = []

        queue.agentForPane = { _ in self.makeAgent(status: currentStatus) }
        queue.submitPrompt = { _, text, _, completion in
            sentTexts.append(text)
            completion(.success(()))
        }

        var firstResult: AgentPromptQueue.EnqueueResult?
        var secondResult: AgentPromptQueue.EnqueueResult?
        queue.enqueueOrSend(
            pane: pane,
            locationLabel: "src/a.rs:L10",
            promptText: "First review",
            singleLineFallback: "First review"
        ) { firstResult = $0 }
        queue.enqueueOrSend(
            pane: pane,
            locationLabel: "src/b.rs:L20",
            promptText: "Second review",
            singleLineFallback: "Second review"
        ) { secondResult = $0 }

        XCTAssertEqual(firstResult, .queued(position: 1))
        XCTAssertEqual(secondResult, .queued(position: 2))
        XCTAssertEqual(sentTexts, [])

        // Simulate working -> idle transition via PaneInfo update
        queue.handlePaneInfoUpdated(makePaneInfo(id: 102, agent: makeAgent(status: .working)))
        XCTAssertEqual(sentTexts, [], "Staying working must not drain queue")

        currentStatus = .idle
        queue.handlePaneInfoUpdated(makePaneInfo(id: 102, agent: makeAgent(status: .idle)))
        XCTAssertEqual(sentTexts, ["First review"])
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["Second review"])

        queue.sendNextNow(for: pane)
        XCTAssertEqual(sentTexts, ["First review", "Second review"])
        XCTAssertTrue(queue.state(for: pane).queued.isEmpty)
    }

    func testAgentPromptQueueNonBusyErrorsDoNotWedgeQueueAndSupportBracketedPasteRecovery() {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey.local(103)
        queue.agentForPane = { _ in self.makeAgent(status: .idle) }

        enum MockError: LocalizedError {
            case msg(String)
            var errorDescription: String? {
                if case .msg(let s) = self { return s }
                return nil
            }
        }

        // 1. "already pending" must NOT push back into queued (would wedge at index 0)
        queue.submitPrompt = { _, _, _, completion in
            completion(.failure(MockError.msg("an agent prompt is already pending")))
        }
        var res: AgentPromptQueue.EnqueueResult?
        queue.enqueueOrSend(
            pane: pane,
            locationLabel: "src/a.rs:L1",
            promptText: "Multi\nline",
            singleLineFallback: "Single line"
        ) { res = $0 }

        XCTAssertEqual(res, .rejected("an agent prompt is already pending"))
        XCTAssertTrue(queue.state(for: pane).queued.isEmpty, "Non-busy rejection must not loop-requeue")
        XCTAssertEqual(queue.state(for: pane).failedPrompt?.kind, .alreadyPending)

        // 2. Bracketed paste error offers single-line retry without mutating promptText
        queue.submitPrompt = { _, text, _, completion in
            if text.contains("\n") {
                completion(.failure(MockError.msg("the agent must enable bracketed paste for a multiline prompt")))
            } else {
                completion(.success(()))
            }
        }
        queue.retryFailedPrompt(for: pane, singleLine: false) { res = $0 }
        XCTAssertEqual(queue.state(for: pane).failedPrompt?.kind, .bracketedPaste)

        queue.retryFailedPrompt(for: pane, singleLine: true) { res = $0 }
        XCTAssertEqual(res, .sent)
        XCTAssertNil(queue.state(for: pane).failedPrompt)

        // 3. Busy-race error re-queues cleanly at front without creating failedPrompt
        queue.submitPrompt = { _, _, _, completion in
            completion(.failure(MockError.msg("the agent is working")))
        }
        queue.refreshPaneInfo = { _ in }
        queue.enqueueOrSend(
            pane: pane,
            locationLabel: "src/c.rs:L5",
            promptText: "Race prompt",
            singleLineFallback: "Race prompt"
        ) { res = $0 }
        XCTAssertEqual(res, .queued(position: 1))
        XCTAssertNil(queue.state(for: pane).failedPrompt)
        XCTAssertEqual(queue.state(for: pane).queued.count, 1)

        // 4. Disconnect clears in-flight sending flag; PaneClosed clears pane state
        queue.clearQueue(for: pane)
        XCTAssertTrue(queue.state(for: pane).queued.isEmpty)
    }

    func testAgentPromptQueueDisconnectResetsIsSendingAndPaneClosedClearsState() {
        let queue = AgentPromptQueue.shared
        let pane1 = PaneKey.local(104)
        let pane2 = PaneKey.local(114)
        queue.agentForPane = { _ in self.makeAgent(status: .idle) }
        // Hold completion so isSending remains true
        queue.submitPrompt = { _, _, _, _ in }

        var disconnectResult: AgentPromptQueue.EnqueueResult?
        queue.enqueueOrSend(
            pane: pane1,
            locationLabel: "a.swift:L1",
            promptText: "Hold me",
            singleLineFallback: "Hold me"
        ) { disconnectResult = $0 }
        XCTAssertTrue(queue.state(for: pane1).isSending)

        queue.handleDisconnect(host: localHost)
        XCTAssertFalse(queue.state(for: pane1).isSending)
        XCTAssertEqual(disconnectResult, .rejected("Disconnected"))
        XCTAssertEqual(queue.state(for: pane1).failedPrompt?.errorMessage, "Disconnected")
        XCTAssertEqual(queue.state(for: pane1).failedPrompt?.item.promptText, "Hold me")

        queue.clearPane(pane1)
        XCTAssertEqual(queue.state(for: pane1), AgentPromptQueue.PaneQueueState())

        var closedResult: AgentPromptQueue.EnqueueResult?
        queue.enqueueOrSend(
            pane: pane2,
            locationLabel: "b.swift:L2",
            promptText: "Close me",
            singleLineFallback: "Close me"
        ) { closedResult = $0 }
        queue.clearPane(pane2)
        XCTAssertEqual(closedResult, .rejected("Pane closed"))
        XCTAssertEqual(queue.state(for: pane2), AgentPromptQueue.PaneQueueState())
    }

    // MARK: - GitDiffInspectorState & Review Coordinator

    func testGitDiffInspectorStateGenerationGuardAndExpansionPolicy() {
        let pane = PaneKey.local(201)
        let state = GitDiffInspectorState(focusedPane: pane)
        state.isConnected = { _ in true }
        state.supportsGitDiff = { _ in true }
        state.supportsGitDiffScopes = { _ in true }

        var pendingCallbacks: [(GitDiffScope, @MainActor @Sendable (Result<GitDiff, Error>) -> Void)] = []
        state.fetchDiff = { _, scope, completion in
            pendingCallbacks.append((scope, completion))
        }

        let info = makePaneInfo(id: 201, git: GitInfo(root: "/repo", branch: "main", added: 1, removed: 0))
        state.reloadIfNeeded(paneInfo: info, force: true)
        state.selectScope(.staged, paneInfo: info)
        XCTAssertEqual(pendingCallbacks.count, 2)

        // Complete stale first callback AFTER newer scope request; stale reply must be discarded!
        let staleDiff = GitDiff(root: "/repo", branch: "main", files: [GitDiffFile(path: "stale.txt", status: .modified)])
        pendingCallbacks[0].1(.success(staleDiff))
        XCTAssertNil(state.diff, "Out-of-order stale diff reply must be ignored")
        XCTAssertTrue(state.loading)

        let sixFiles = (0..<6).map { GitDiffFile(path: "file\($0).swift", status: .modified) }
        let stagedDiff = GitDiff(root: "/repo", branch: "main", files: sixFiles)
        pendingCallbacks[1].1(.success(stagedDiff))
        XCTAssertEqual(state.diff?.files.count, 6)
        XCTAssertFalse(state.loading)
        // >5 files auto-expands first 2
        XCTAssertEqual(state.expandedFiles, Set(["file0.swift", "file1.swift"]))

        // User toggles file3 open and file0 closed; same-scope refresh preserves overrides
        state.toggleFileExpanded("file0.swift")
        state.toggleFileExpanded("file3.swift")
        state.reloadIfNeeded(paneInfo: info, force: true)
        pendingCallbacks[2].1(.success(stagedDiff))
        XCTAssertEqual(state.expandedFiles, Set(["file1.swift", "file3.swift"]))
    }

    func testGitDiffReviewCoordinatorSelectionAndSubmissionFlow() throws {
        let pane = PaneKey.local(301)
        let diffState = GitDiffInspectorState(focusedPane: pane)
        let coordinator = GitDiffReviewCoordinator()

        let file = GitDiffFile(
            path: "Sources/Demo.swift",
            status: .modified,
            added: 2,
            removed: 1,
            patch: "@@ -1,3 +1,4 @@\n line1\n-old\n+newA\n+newB\n"
        )
        let lines = DiffLine.parse(file.patch)

        // Clicking non-selectable hunk header does nothing
        coordinator.tapLine(file: file, lines: lines, index: 0, extendRange: false)
        XCTAssertNil(coordinator.activeTarget)

        // Click line index 3 (+newA, newLine 2) -> single line selection
        coordinator.tapLine(file: file, lines: lines, index: 3, extendRange: false)
        XCTAssertEqual(coordinator.selectedFilePath, "Sources/Demo.swift")
        XCTAssertEqual(coordinator.selectedLineIndices, 3...3)
        XCTAssertEqual(coordinator.activeTarget?.locationLabel, "Sources/Demo.swift:L2")

        // Shift+Click line index 4 (+newB, newLine 3) -> contiguous range
        coordinator.tapLine(file: file, lines: lines, index: 4, extendRange: true)
        XCTAssertEqual(coordinator.selectedLineIndices, 3...4)
        XCTAssertEqual(coordinator.activeTarget?.locationLabel, "Sources/Demo.swift:L2-L3")

        // Rejected send when no agent active keeps draft intact and sets composerError
        let queue = AgentPromptQueue.shared
        queue.agentForPane = { _ in nil }
        coordinator.commentDraft = "Use guard let here"
        coordinator.submitReview(pane: pane, agentName: nil, promptQueue: queue, diffState: diffState)
        XCTAssertEqual(coordinator.commentDraft, "Use guard let here")
        XCTAssertEqual(coordinator.composerError, "No coding agent is active in this pane.")

        // Successful send clears draft + selection and sets statusNotice
        var deliveredPrompt = ""
        queue.agentForPane = { _ in self.makeAgent(name: "Codex", status: .idle) }
        queue.submitPrompt = { _, text, _, completion in
            deliveredPrompt = text
            completion(.success(()))
        }
        coordinator.submitReview(pane: pane, agentName: "Codex", promptQueue: queue, diffState: diffState)
        XCTAssertTrue(deliveredPrompt.contains("Review `Sources/Demo.swift:L2-L3`:"))
        XCTAssertTrue(deliveredPrompt.contains("Use guard let here"))
        XCTAssertNil(coordinator.activeTarget)
        XCTAssertNil(coordinator.selectedLineIndices)
        XCTAssertEqual(coordinator.commentDraft, "")
        XCTAssertEqual(diffState.statusNotice, "Sent to Codex")
    }

    // MARK: - Quick Actions & Floating Pane Guard

    func testGitDiffQuickActionsSafetyGatingAndFloatingGuard() throws {
        // `--` separator protects filenames starting with `-`
        let cmdWithLine = try GitDiffQuickActions.nvimSplitCommand(relativePath: "-weird file.swift", line: 42)
        XCTAssertEqual(cmdWithLine, ["nvim", "+42", "--", "-weird file.swift"])
        let cmdNoLine = try GitDiffQuickActions.nvimSplitCommand(relativePath: "src/a.rs", line: nil)
        XCTAssertEqual(cmdNoLine, ["nvim", "--", "src/a.rs"])

        XCTAssertThrowsError(try GitDiffQuickActions.nvimSplitCommand(relativePath: "../secret", line: 1))

        let localPane = PaneKey.local(401)
        let remotePane = PaneKey("devbox", 1)
        let diff = GitDiff(root: "/repo", branch: "main", files: [])
        let normalFile = GitDiffFile(path: "src/a.swift", status: .modified)
        let deletedFile = GitDiffFile(path: "src/deleted.swift", status: .deleted)
        let traversalFile = GitDiffFile(path: "../evil", status: .modified)

        // Deleted files cannot open in Neovim, Leaf, or Quick Look, but can Copy Path
        XCTAssertFalse(GitDiffQuickActions.canOpenInNeovim(file: deletedFile, pane: localPane, isConnected: { _ in true }))
        XCTAssertNil(GitDiffQuickActions.leafAction(file: deletedFile, diff: diff, pane: localPane, paneCwd: "/repo", hasAction: { _ in true }))
        XCTAssertFalse(GitDiffQuickActions.canQuickLook(file: deletedFile, diff: diff, pane: localPane, paneCwd: "/repo"))

        var copied: String?
        XCTAssertTrue(GitDiffQuickActions.copyRelativePath(file: deletedFile, writePasteboard: { copied = $0; return true }))
        XCTAssertEqual(copied, "src/deleted.swift")
        XCTAssertFalse(GitDiffQuickActions.copyRelativePath(file: traversalFile, writePasteboard: { _ in true }))

        // Disconnected host & remote transfer gating
        XCTAssertFalse(GitDiffQuickActions.canOpenInNeovim(file: normalFile, pane: localPane, isConnected: { _ in false }))
        XCTAssertTrue(GitDiffQuickActions.canOpenInNeovim(file: normalFile, pane: localPane, isConnected: { _ in true }))
        XCTAssertFalse(GitDiffQuickActions.canQuickLook(
            file: normalFile,
            diff: diff,
            pane: remotePane,
            paneCwd: "/repo",
            isConnected: { _ in true },
            canTransfer: { _ in false }
        ))
        XCTAssertTrue(GitDiffQuickActions.canQuickLook(
            file: normalFile,
            diff: diff,
            pane: remotePane,
            paneCwd: "/repo",
            isConnected: { _ in true },
            canTransfer: { _ in true }
        ))

        // Floating pane guard requires Metal TabContentView
        try requireMetal()
        let tiledPane = PaneKey.local(402)
        let floatingPane = PaneKey.local(403)
        let content = TabContentView(
            root: .leaf(tiledPane),
            focused: tiledPane,
            zoomed: nil,
            floating: [FloatingPane(pane: floatingPane, frame: [0.1, 0.1, 0.4, 0.4])]
        )
        defer { content.detachAll() }

        XCTAssertEqual(GitDiffQuickActions.neovimOpenMode(for: tiledPane, in: content), .split)
        XCTAssertEqual(GitDiffQuickActions.neovimOpenMode(for: floatingPane, in: content), .tab)
        XCTAssertEqual(GitDiffQuickActions.neovimOpenMode(for: PaneKey.local(999), in: content), .tab)
    }

    // MARK: - InspectorController & Composer Key Policy

    func testInspectorControllerModeSwitchingFocusAndWidthClamping() {
        XCTAssertEqual(InspectorController.clampWidth(120), InspectorController.minWidth)
        XCTAssertEqual(InspectorController.clampWidth(900), InspectorController.maxWidth)
        XCTAssertEqual(InspectorController.clampWidth(380), 380)

        let p1 = PaneKey.local(501)
        let p2 = PaneKey.local(502)
        let controller = InspectorController(focusedPane: p1, mode: .tasks)
        XCTAssertEqual(controller.mode, .tasks)

        controller.mode = .diff
        XCTAssertEqual(controller.state.mode, .diff)

        controller.updateFocus(p2)
        XCTAssertEqual(controller.state.focusedPane, p2)
        XCTAssertEqual(controller.todoState.focusedPane, p2)
        XCTAssertEqual(controller.diffState.focusedPane, p2)

        controller.selectList(host: localHost, key: .named("sprint"))
        XCTAssertEqual(controller.mode, .tasks)
        XCTAssertEqual(controller.todoState.pinnedList?.key, .named("sprint"))
    }

    func testDiffReviewComposerKeyPolicy() {
        XCTAssertEqual(
            DiffReviewComposerKeyPolicy.action(keyCode: 36, modifiers: [], hasMarkedText: false),
            .submit
        )
        XCTAssertEqual(
            DiffReviewComposerKeyPolicy.action(keyCode: 36, modifiers: [.shift], hasMarkedText: false),
            .insertNewline
        )
        XCTAssertEqual(
            DiffReviewComposerKeyPolicy.action(keyCode: 53, modifiers: [], hasMarkedText: false),
            .cancel
        )
        XCTAssertEqual(
            DiffReviewComposerKeyPolicy.action(keyCode: 36, modifiers: [], hasMarkedText: true),
            .passToAppKit
        )
        XCTAssertEqual(
            DiffReviewComposerKeyPolicy.action(keyCode: 53, modifiers: [], hasMarkedText: true),
            .passToAppKit
        )
    }

    // MARK: - Gate 2 Regression Tests

    func testAgentPromptQueueIgnoresStaleCompletionAfterDisconnectAndPaneClosed() {
        let queue = AgentPromptQueue.shared
        let pane1 = PaneKey.local(105)
        let pane2 = PaneKey.local(106)
        queue.agentForPane = { _ in self.makeAgent(status: .idle) }

        var completions: [@MainActor @Sendable (Result<Void, Error>) -> Void] = []
        queue.submitPrompt = { _, _, _, completion in
            completions.append(completion)
        }

        enum MockErr: LocalizedError {
            case msg(String)
            var errorDescription: String? {
                if case .msg(let s) = self { return s }
                return nil
            }
        }

        // Pane 1: disconnect + reconnect + second send before stale callback #1 fires
        var firstCompletionResult: AgentPromptQueue.EnqueueResult?
        queue.enqueueOrSend(pane: pane1, locationLabel: "a.swift:L1", promptText: "first", singleLineFallback: "first") {
            firstCompletionResult = $0
        }
        queue.handleDisconnect(host: localHost)
        XCTAssertEqual(firstCompletionResult, .rejected("Disconnected"))
        XCTAssertEqual(queue.state(for: pane1).failedPrompt?.errorMessage, "Disconnected")

        queue.enqueueOrSend(pane: pane1, locationLabel: "a.swift:L2", promptText: "second", singleLineFallback: "second")
        XCTAssertTrue(queue.state(for: pane1).isSending)
        XCTAssertEqual(completions.count, 2)

        completions[0](.failure(MockErr.msg("stale late error")))
        XCTAssertTrue(queue.state(for: pane1).isSending, "Stale completion must not clear active send")
        XCTAssertEqual(queue.state(for: pane1).failedPrompt?.errorMessage, "Disconnected",
                       "Stale completion must not overwrite failedPrompt")

        // Pane 2: PaneClosed before in-flight completion fires must not resurrect queue state
        var pane2Result: AgentPromptQueue.EnqueueResult?
        queue.enqueueOrSend(pane: pane2, locationLabel: "b.swift:L1", promptText: "first", singleLineFallback: "first") {
            pane2Result = $0
        }
        XCTAssertEqual(completions.count, 3)
        queue.clearPane(pane2)
        XCTAssertEqual(pane2Result, .rejected("Pane closed"))
        completions[2](.failure(MockErr.msg("disconnected")))
        XCTAssertEqual(queue.state(for: pane2), AgentPromptQueue.PaneQueueState())
    }

    func testAgentPromptQueueSendNextNowPreservesFIFOOnBusyAndChecksAgent() {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey.local(107)
        var activeAgent: AgentState? = makeAgent(status: .working)

        enum MockErr: LocalizedError {
            case msg(String)
            var errorDescription: String? {
                if case .msg(let s) = self { return s }
                return nil
            }
        }

        queue.agentForPane = { _ in activeAgent }
        queue.refreshPaneInfo = { _ in }
        queue.submitPrompt = { _, _, _, completion in
            completion(.failure(MockErr.msg("the agent is working")))
        }

        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L1", promptText: "first", singleLineFallback: "first")
        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L2", promptText: "second", singleLineFallback: "second")
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["first", "second"])

        // sendNextNow hitting busy race must re-insert at index 0 (preserving FIFO order)
        queue.sendNextNow(for: pane)
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["first", "second"])

        // sendNextNow when agent is gone must reject without dropping queued items
        activeAgent = nil
        var rejected: AgentPromptQueue.EnqueueResult?
        queue.sendNextNow(for: pane) { rejected = $0 }
        XCTAssertEqual(rejected, .rejected("No coding agent is active in this pane."))
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["first", "second"])
    }

    func testAgentPromptQueuePreservesUnacknowledgedFailedPromptAndChecksAgentOnRetry() {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey.local(108)
        var activeAgent: AgentState? = makeAgent(status: .idle)

        enum MockErr: LocalizedError {
            case msg(String)
            var errorDescription: String? {
                if case .msg(let s) = self { return s }
                return nil
            }
        }

        queue.agentForPane = { _ in activeAgent }
        queue.refreshPaneInfo = { _ in }
        queue.submitPrompt = { _, text, _, completion in
            if text == "first" {
                completion(.failure(MockErr.msg("an agent prompt is already pending")))
            } else {
                completion(.failure(MockErr.msg("the agent is working")))
            }
        }

        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L1", promptText: "first", singleLineFallback: "first")
        XCTAssertEqual(queue.state(for: pane).failedPrompt?.kind, .alreadyPending)
        XCTAssertEqual(queue.state(for: pane).failedPrompt?.item.promptText, "first")

        // Sending a second prompt that hits a busy race must NOT wipe the unacknowledged failedPrompt
        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L2", promptText: "second", singleLineFallback: "second")
        XCTAssertEqual(queue.state(for: pane).failedPrompt?.item.promptText, "first")
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["second"])

        // retryFailedPrompt when agent disappeared must reject and keep failedPrompt intact
        activeAgent = nil
        var retryResult: AgentPromptQueue.EnqueueResult?
        queue.retryFailedPrompt(for: pane) { retryResult = $0 }
        XCTAssertEqual(retryResult, .rejected("No coding agent is active in this pane."))
        XCTAssertEqual(queue.state(for: pane).failedPrompt?.item.promptText, "first")
    }

    func testSessionManagerPaneInfoUpdatedTriggersAgentPromptQueueDrain() {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey.local(109)
        let savedPane = SessionManager.shared.panes[pane]
        defer {
            if let savedPane {
                SessionManager.shared.panes[pane] = savedPane
            } else {
                SessionManager.shared.panes.removeValue(forKey: pane)
            }
        }

        let workingInfo = makePaneInfo(id: 109, agent: makeAgent(status: .working))
        let idleInfo = makePaneInfo(id: 109, agent: makeAgent(status: .idle))
        SessionManager.shared.panes[pane] = workingInfo
        SessionManager.shared.paneInfoUpdated(workingInfo)

        var sent: [String] = []
        queue.submitPrompt = { _, text, _, completion in
            sent.append(text)
            completion(.success(()))
        }

        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L1", promptText: "queued review", singleLineFallback: "queued review")
        XCTAssertEqual(sent, [])

        // Direct PaneInfo RPC update through SessionManager must drain the queue
        SessionManager.shared.paneInfoUpdated(idleInfo)
        XCTAssertEqual(sent, ["queued review"])
    }

    func testDiffLineParseHandlesAddedPlusPlusAndRemovedMinusMinusLines() throws {
        let patch = """
        diff --git a/doc.md b/doc.md
        --- a/doc.md
        +++ b/doc.md
        @@ -1,3 +1,3 @@
         line1
        ----
        +++x;
         line3
        """
        let lines = DiffLine.parse(patch)
        let hunkIdx = try XCTUnwrap(lines.firstIndex { $0.kind == .hunk })
        XCTAssertEqual(lines[hunkIdx + 1].kind, .context)
        XCTAssertEqual(lines[hunkIdx + 2].kind, .removed)
        XCTAssertEqual(lines[hunkIdx + 2].oldLine, 2)
        XCTAssertNil(lines[hunkIdx + 2].newLine)
        XCTAssertEqual(lines[hunkIdx + 3].kind, .added)
        XCTAssertNil(lines[hunkIdx + 3].oldLine)
        XCTAssertEqual(lines[hunkIdx + 3].newLine, 2)
        XCTAssertEqual(lines[hunkIdx + 4].kind, .context)
        XCTAssertEqual(lines[hunkIdx + 4].oldLine, 3)
        XCTAssertEqual(lines[hunkIdx + 4].newLine, 3)
    }

    func testCommitRefValidationRejectsC1Controls() {
        XCTAssertNil(GitDiffScope.validateCommitRef("HEAD\u{0080}"))
        XCTAssertNil(GitDiffScope.validateCommitRef("HEAD\u{009F}"))
        XCTAssertNil(GitDiffScope.validateCommitRef("HEAD\u{00A0}1"))
    }

    func testGitDiffReviewCoordinatorDoubleSubmitGuardPreventsDuplicateEnqueue() {
        let pane = PaneKey.local(302)
        let diffState = GitDiffInspectorState(focusedPane: pane)
        let coordinator = GitDiffReviewCoordinator()
        let file = GitDiffFile(path: "Sources/Guard.swift", status: .modified)

        coordinator.beginFileReview(file: file, diffState: diffState)
        coordinator.commentDraft = "Check double submit"

        let queue = AgentPromptQueue.shared
        queue.agentForPane = { _ in self.makeAgent(name: "Claude", status: .idle) }
        var capturedCompletions: [@MainActor @Sendable (Result<Void, Error>) -> Void] = []
        queue.submitPrompt = { _, _, _, completion in
            capturedCompletions.append(completion)
        }

        // Two rapid submissions while the first RPC is still in flight
        coordinator.submitReview(pane: pane, agentName: "Claude", promptQueue: queue, diffState: diffState)
        XCTAssertTrue(coordinator.isSubmitting)
        coordinator.submitReview(pane: pane, agentName: "Claude", promptQueue: queue, diffState: diffState)

        XCTAssertEqual(capturedCompletions.count, 1, "Second rapid submit must be blocked while isSubmitting is true")
        XCTAssertTrue(queue.state(for: pane).queued.isEmpty, "Duplicate review must not be queued")

        capturedCompletions[0](.success(()))
        XCTAssertFalse(coordinator.isSubmitting)
        XCTAssertNil(coordinator.activeTarget)
        XCTAssertEqual(coordinator.commentDraft, "")
    }

    func testRemoteQuickLookColonFilenameAndCacheHoldRelease() throws {
        // 1. Remote filename containing `:` in repo root must produce unambiguous absolute path
        let ref = try GitDiffQuickActions.remoteQuickLookReference(
            relativePath: "foo:bar.txt",
            root: "/Users/remote/repo",
            paneCwd: nil
        )
        XCTAssertEqual(ref.reference, .path("/Users/remote/repo/foo:bar.txt"))
        XCTAssertEqual(try ref.reference.remotePaths(), ["/Users/remote/repo/foo:bar.txt"])

        // 2. DiffQuickLookCoordinator holds remote cached file while active and releases on end/teardown
        let fm = FileManager.default
        let cacheRoot = fm.temporaryDirectory.appendingPathComponent("thurm-ql-hold-\(UUID().uuidString)", isDirectory: true)
        defer { try? fm.removeItem(at: cacheRoot) }

        let cache = RemoteFileCache(root: cacheRoot, maxBytes: 1024)
        let entry1 = cache.entry(host: "remote", path: "/repo/a.txt", cwd: "/repo")
        let stage1 = try cache.stage(entry1)
        try Data(repeating: 0x41, count: 600).write(to: stage1)
        let file1 = try cache.install(entry1, staged: stage1, name: "a.txt", version: "v1")

        let coordinator = DiffQuickLookCoordinator()
        coordinator.openPreviewForTesting = { _ in }
        XCTAssertTrue(coordinator.present(url: file1, cache: cache))

        // Refreshing the same file while Quick Look displays file1 must NOT delete file1
        let stage1Refresh = try cache.stage(entry1)
        try Data(repeating: 0x42, count: 600).write(to: stage1Refresh)
        let file1Fresh = try cache.install(entry1, staged: stage1Refresh, name: "a.txt", version: "v2")
        XCTAssertTrue(fm.fileExists(atPath: file1.path), "Held preview file must not be retired while shown")
        XCTAssertTrue(fm.fileExists(atPath: file1Fresh.path))

        // Switching Quick Look to the fresh file releases file1 (which is retired immediately)
        XCTAssertTrue(coordinator.present(url: file1Fresh, cache: cache))
        XCTAssertFalse(fm.fileExists(atPath: file1.path), "Old copy must be released when Quick Look switches files")
        XCTAssertTrue(fm.fileExists(atPath: file1Fresh.path))

        // Installing a second entry exceeding maxBytes leaves file1Fresh held until quickLookDidEnd()
        let entry2 = cache.entry(host: "remote", path: "/repo/b.txt", cwd: "/repo")
        try fm.setAttributes([.modificationDate: Date(timeIntervalSinceNow: -60)], ofItemAtPath: entry1.path)
        let stage2 = try cache.stage(entry2)
        try Data(repeating: 0x43, count: 600).write(to: stage2)
        let file2 = try cache.install(entry2, staged: stage2, name: "b.txt", version: "v1")
        XCTAssertTrue(fm.fileExists(atPath: file1Fresh.path), "Held preview file must not be pruned while shown")
        XCTAssertTrue(fm.fileExists(atPath: file2.path))

        // Releasing when Quick Look closes prunes the over-limit held entry
        coordinator.quickLookDidEnd()
        XCTAssertFalse(fm.fileExists(atPath: file1Fresh.path), "Released over-limit preview file should prune cleanly")
    }

    func testWatchEarlyPaneExitIgnoresCleanExitCodeZeroAndFiresOnNonZero() {
        let session = SessionManager.shared
        let cleanPane = PaneKey.local(9801)
        let failingPane = PaneKey.local(9802)

        var cleanFired = false
        session.watchEarlyPaneExit(cleanPane, timeout: 1.5) {
            cleanFired = true
        }
        session.notePaneExited(cleanPane, code: 0)
        session.removePaneFromUI(cleanPane)
        XCTAssertFalse(cleanFired, "Clean exit (code == 0) must not trigger missing-nvim toast")

        var failingFired = false
        session.watchEarlyPaneExit(failingPane, timeout: 1.5) {
            failingFired = true
        }
        session.notePaneExited(failingPane, code: 127)
        XCTAssertTrue(failingFired, "Non-zero exit (code == 127) must trigger early-exit callback")
    }

    // MARK: - Kritika PR #627 Regression Tests

    func testAgentPromptQueueBusyRejectionWhenQueueFullSetsFailedPromptAndPreservesFrontInsert() {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey.local(120)
        var status: AgentStatus = .idle

        enum MockErr: LocalizedError {
            case msg(String)
            var errorDescription: String? {
                if case .msg(let s) = self { return s }
                return nil
            }
        }

        queue.agentForPane = { _ in self.makeAgent(status: status) }
        queue.refreshPaneInfo = { _ in }

        var pendingCompletion: (@MainActor @Sendable (Result<Void, Error>) -> Void)?
        queue.submitPrompt = { _, _, _, completion in
            pendingCompletion = completion
        }

        // Start an in-flight prompt (insertAtFrontOnBusy == false)
        var inFlightResult: AgentPromptQueue.EnqueueResult?
        queue.enqueueOrSend(
            pane: pane,
            locationLabel: "a.swift:L1",
            promptText: "overflow-candidate",
            singleLineFallback: "overflow-candidate"
        ) { inFlightResult = $0 }
        XCTAssertTrue(queue.state(for: pane).isSending)

        // Fill queue to maxQueuedPerPane while in flight
        status = .working
        for i in 1...AgentPromptQueue.maxQueuedPerPane {
            queue.enqueueOrSend(
                pane: pane,
                locationLabel: "a.swift:L\(i + 1)",
                promptText: "queued-\(i)",
                singleLineFallback: "queued-\(i)"
            )
        }
        XCTAssertEqual(queue.state(for: pane).queued.count, AgentPromptQueue.maxQueuedPerPane)

        // Busy-race failure on the non-front item when queue is full must NOT silently drop or report .queued
        pendingCompletion?(.failure(MockErr.msg("the agent is working")))
        XCTAssertEqual(inFlightResult, .rejected("Review queue is full"))
        XCTAssertEqual(queue.state(for: pane).failedPrompt?.item.promptText, "overflow-candidate")
        XCTAssertEqual(queue.state(for: pane).failedPrompt?.errorMessage, "Review queue is full")
        XCTAssertEqual(queue.state(for: pane).queued.count, AgentPromptQueue.maxQueuedPerPane)

        // Now test insertAtFrontOnBusy == true when queue is at maxQueuedPerPane (popped 1, another arrived to 16)
        queue.discardFailedPrompt(for: pane)
        status = .idle
        queue.submitPrompt = { _, _, _, completion in
            pendingCompletion = completion
        }
        queue.sendNextNow(for: pane)
        XCTAssertEqual(queue.state(for: pane).queued.count, AgentPromptQueue.maxQueuedPerPane - 1)
        status = .working
        queue.enqueueOrSend(
            pane: pane,
            locationLabel: "a.swift:L99",
            promptText: "tail-item",
            singleLineFallback: "tail-item"
        )
        XCTAssertEqual(queue.state(for: pane).queued.count, AgentPromptQueue.maxQueuedPerPane)

        pendingCompletion?(.failure(MockErr.msg("the agent is working")))
        XCTAssertEqual(queue.state(for: pane).queued.first?.promptText, "queued-1",
                       "insertAtFrontOnBusy must re-insert at index 0 even when queue hit maxQueuedPerPane")
        XCTAssertEqual(queue.state(for: pane).queued.count, AgentPromptQueue.maxQueuedPerPane + 1)
    }

    func testGitDiffInspectorStateSetFocusedPaneResetsScopeAndDiscardsStaleReplies() {
        let paneA = PaneKey.local(210)
        let paneB = PaneKey.local(211)
        let state = GitDiffInspectorState(focusedPane: paneA)
        state.isConnected = { _ in true }
        state.supportsGitDiff = { _ in true }
        state.supportsGitDiffScopes = { _ in true }

        var diffCallbacks: [@MainActor @Sendable (Result<GitDiff, Error>) -> Void] = []
        var commitsCallbacks: [@MainActor @Sendable (Result<[GitCommitInfo], Error>) -> Void] = []
        state.fetchDiff = { _, _, cb in diffCallbacks.append(cb) }
        state.fetchCommits = { _, _, cb in commitsCallbacks.append(cb) }

        let infoA = makePaneInfo(id: 210, git: GitInfo(root: "/repoA", branch: "main", added: 1, removed: 0))
        let infoB = makePaneInfo(id: 211, git: GitInfo(root: "/repoB", branch: "feat", added: 2, removed: 0))

        state.selectScope(.commit(rev: "abc1234"), paneInfo: infoA)
        state.loadCommits(paneInfo: infoA, force: true)
        XCTAssertTrue(state.loading)
        XCTAssertTrue(state.commitsLoading)
        XCTAssertEqual(state.scope, .commit(rev: "abc1234"))

        // Switch pane while inactive (reloadIfActive: false): scope & loading flags must reset cleanly
        state.setFocusedPane(paneB, paneInfo: infoB, reloadIfActive: false)
        XCTAssertEqual(state.focusedPane, paneB)
        XCTAssertEqual(state.scope, .working)
        XCTAssertEqual(state.loadedScope, .working)
        XCTAssertFalse(state.loading)
        XCTAssertFalse(state.commitsLoading)

        // Switching back to paneA before paneA's old callbacks resolve must STILL discard paneA's stale callbacks
        state.setFocusedPane(paneA, paneInfo: infoA, reloadIfActive: false)
        let staleDiff = GitDiff(root: "/repoA", branch: "main", files: [GitDiffFile(path: "stale.swift", status: .modified)])
        diffCallbacks[0](.success(staleDiff))
        commitsCallbacks[0](.success([GitCommitInfo(oid: "111", shortOid: "111", summary: "stale", author: "a", timestamp: 1)]))
        XCTAssertNil(state.diff)
        XCTAssertTrue(state.commits.isEmpty)
    }

    func testDiffReviewFormatterWrapDiffFenceUsesLongestBacktickRun() {
        let snippet4 = "+````swift\n+let x = 1\n+````"
        let target4 = DiffReviewTarget.lineRange(path: "README.md", startLine: 1, endLine: 3, side: .new, snippet: snippet4)
        let formatted4 = DiffReviewFormatter.format(target: target4, comment: "Check fence")
        XCTAssertTrue(formatted4.contains("`````diff\n"), "4 backticks in body must produce 5-backtick outer fence")
        XCTAssertTrue(formatted4.hasSuffix("\n`````"))

        let snippet5 = "+`````md\n+hello\n+`````"
        let target5 = DiffReviewTarget.lineRange(path: "README.md", startLine: 1, endLine: 3, side: .new, snippet: snippet5)
        let formatted5 = DiffReviewFormatter.format(target: target5, comment: "Check 5")
        XCTAssertTrue(formatted5.contains("``````diff\n"), "5 backticks in body must produce 6-backtick outer fence")
        XCTAssertTrue(formatted5.hasSuffix("\n``````"))
    }

    func testPaneInfoEventInvokesAgentPromptQueueDrainOnceViaSessionManager() {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey.local(125)
        let savedPane = SessionManager.shared.panes[pane]
        defer {
            if let savedPane {
                SessionManager.shared.panes[pane] = savedPane
            } else {
                SessionManager.shared.panes.removeValue(forKey: pane)
            }
        }

        let workingPayload: [String: Any] = [
            "id": 125,
            "title": "Pane 125",
            "alive": true,
            "agent": ["name": "Claude", "kind": "claude", "status": "Working", "turns": 1, "hooked": true],
        ]
        let idlePayload: [String: Any] = [
            "id": 125,
            "title": "Pane 125",
            "alive": true,
            "agent": ["name": "Claude", "kind": "claude", "status": "Idle", "turns": 1, "hooked": true],
        ]

        SessionManager.shared.coreDidReceiveEvent("PaneInfo", payload: workingPayload, host: localHost)
        var submitCount = 0
        queue.submitPrompt = { _, _, _, _ in
            // Hold completion so a duplicate dispatch (if any) would be detectable, and count submissions
            submitCount += 1
        }
        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L1", promptText: "first", singleLineFallback: "first")
        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L2", promptText: "second", singleLineFallback: "second")
        XCTAssertEqual(submitCount, 0)

        SessionManager.shared.coreDidReceiveEvent("PaneInfo", payload: idlePayload, host: localHost)
        XCTAssertEqual(submitCount, 1, "Single PaneInfo event must invoke queue drain strictly once")
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["second"])
    }

    func testSessionManagerRemovePaneFromUICancelsEarlyExitWithoutFiringToast() {
        let session = SessionManager.shared
        let pane = PaneKey.local(9803)
        var fired = false
        session.watchEarlyPaneExit(pane, timeout: 1.5) {
            fired = true
        }
        session.removePaneFromUI(pane)
        XCTAssertFalse(fired, "removePaneFromUI must cancel early-exit watch without firing failure toast")
    }

    // MARK: - Large Diff Performance & Isolation Regression Tests (§6)

    private func makeLargePatch(lineCount: Int, includeLongLine: Bool = false) -> String {
        var lines: [String] = []
        lines.reserveCapacity(lineCount + 8)
        lines.append("diff --git a/Sources/Big.swift b/Sources/Big.swift")
        lines.append("--- a/Sources/Big.swift")
        lines.append("+++ b/Sources/Big.swift")
        lines.append("@@ -1,\(lineCount) +1,\(lineCount) @@ func bigDemo() {")
        for idx in 0..<lineCount {
            if includeLongLine && idx == 3 {
                let tail = String(repeating: "x", count: 4_500)
                lines.append("+\tlet\tlongValue = \"\(tail)END\"")
            } else if idx % 500 == 0 && idx > 0 {
                lines.append("@@ -\(idx),10 +\(idx),10 @@ func section\(idx)() {")
            } else if idx % 3 == 0 {
                lines.append("+\tlet item\(idx): Int = \(idx)")
            } else if idx % 5 == 0 {
                lines.append("-let old\(idx) = \(idx)")
            } else {
                lines.append(" let keep\(idx) = \(idx)")
            }
        }
        return lines.joined(separator: "\n") + "\n"
    }

    func testDecodeGitDiffResponseOffMainActorMultiMB() async throws {
        let patch = makeLargePatch(lineCount: 20_000)
        XCTAssertGreaterThan(patch.utf8.count, 400_000)
        let payloadObj: [String: Any] = [
            "GitDiff": [
                "root": "/tmp/big-repo",
                "branch": "perf/diff",
                "truncated": false,
                "files": [
                    [
                        "path": "Sources/Big.swift",
                        "status": "modified",
                        "added": 6_667,
                        "removed": 2_666,
                        "patch": patch,
                        "binary": false,
                        "truncated": false,
                    ],
                ],
            ],
        ]
        let data = try JSONSerialization.data(withJSONObject: payloadObj)
        let text = try XCTUnwrap(String(data: data, encoding: .utf8))

        let decoded: GitDiff = try await Task.detached(priority: .userInitiated) {
            XCTAssertFalse(Thread.isMainThread)
            return try Core.decodeGitDiffResponse(text, host: localHost).get()
        }.value

        XCTAssertEqual(decoded.root, "/tmp/big-repo")
        XCTAssertEqual(decoded.branch, "perf/diff")
        XCTAssertEqual(decoded.files.count, 1)
        XCTAssertEqual(decoded.files[0].patch, patch)

        let nilResult = Core.decodeGitDiffResponse(nil, host: localHost)
        if case .success = nilResult { XCTFail("Expected failure on nil response") }

        let errResult = Core.decodeGitDiffResponse("{\"error\":\"boom\"}", host: localHost)
        if case .success = errResult { XCTFail("Expected failure on daemon error") }
    }

    func testTasksStoreInvokeDecodesTaskDiffResultOffMainThread() async throws {
        let patch = makeLargePatch(lineCount: 10_000)
        let task = TaskRecord(
            id: "local/r1/big",
            host: localHost,
            repo: "/tmp/repo",
            repoId: "r1",
            slug: "big",
            branch: "agent/big",
            worktree: "/tmp/wt/big",
            base: "HEAD",
            wip: false,
            backend: .apfsCow,
            preset: "claude",
            prompt: nil,
            pane: nil,
            compareGroup: nil,
            handoffId: nil,
            created: 1,
            status: .active,
            pendingCleanup: false
        )
        let expected = TaskDiffResult(
            task: task,
            diff: WireGitDiff(
                root: "/tmp/wt/big",
                branch: "agent/big",
                files: [
                    WireGitDiffFile(
                        path: "Sources/Big.swift",
                        status: .modified,
                        added: 3_334,
                        removed: 1_333,
                        patch: patch
                    ),
                ]
            ),
            commits: [],
            dirty: false,
            ahead: 1
        )
        let jsonData = try JSONEncoder().encode(expected)
        let jsonString = try XCTUnwrap(String(data: jsonData, encoding: .utf8))

        let store = TasksStore { _ in
            XCTAssertFalse(Thread.isMainThread)
            return jsonString
        }
        let decoded = try await store.diff(id: task.id)
        XCTAssertEqual(decoded.task.id, task.id)
        XCTAssertEqual(decoded.diff.files.first?.patch, patch)
    }

    func testDiffLineCacheDocumentAsyncLargePatchAndEvictionBounds() async throws {
        let patch = makeLargePatch(lineCount: 20_000)
        let cache = DiffLineCache(maxEntries: 3)

        let doc = await Task.detached(priority: .userInitiated) {
            await cache.documentAsync(for: patch)
        }.value

        XCTAssertGreaterThanOrEqual(doc.lines.count, 20_000)
        XCTAssertGreaterThanOrEqual(doc.gutterDigits, 5)
        XCTAssertNotNil(doc.longestLineIndex)
        XCTAssertGreaterThan(doc.maxExpandedColumns, 20)
        XCTAssertGreaterThan(doc.totalCodeBytes, 300_000)
        XCTAssertFalse(doc.hunkHeaderIndices.isEmpty)
        XCTAssertNotNil(cache.cachedDocument(for: patch))

        // Verify FIFO eviction bound when maxEntries is exceeded.
        let p1 = "@@ -1 +1 @@\n+one\n"
        let p2 = "@@ -1 +1 @@\n+two\n"
        let p3 = "@@ -1 +1 @@\n+three\n"
        _ = cache.document(for: p1)
        _ = cache.document(for: p2)
        _ = cache.document(for: p3)
        XCTAssertNil(cache.cachedDocument(for: patch), "Oldest entry must be evicted when exceeding maxEntries")
        XCTAssertNotNil(cache.cachedDocument(for: p3))
    }

    func testDiffContentViewVirtualizesLargeDiffDrawSelectionCopyTapAndHunkReview() throws {
        let patch = makeLargePatch(lineCount: 20_000, includeLongLine: true)
        let doc = ParsedDiffDocument.parse(patch)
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

        var tapped: [(Int, Bool)] = []
        var reviewedHunks: [DiffLine.HunkHeaderInfo] = []

        let scrollView = DiffScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 500))
        let contentView = scrollView.diffContentView
        contentView.configure(
            document: doc,
            filePath: "Sources/Big.swift",
            chrome: chrome,
            chromeColors: chromeColors,
            fontSize: 16,
            showLineNumbers: true,
            selectedLineIndices: nil,
            hasRangeAnchor: false,
            onReviewHunk: { reviewedHunks.append($0) },
            onTapLine: { row, extend in tapped.append((row, extend)) }
        )

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 400, height: 500),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = scrollView
        scrollView.frame = NSRect(x: 0, y: 0, width: 400, height: 500)
        defer {
            window.orderOut(nil)
            window.close()
        }

        func forceSynchronizedDraw() throws {
            scrollView.layoutSubtreeIfNeeded()
            let vis = contentView.visibleRect
            XCTAssertFalse(vis.isEmpty)
            contentView.setNeedsDisplay(contentView.bounds)
            let rep = try XCTUnwrap(contentView.bitmapImageRepForCachingDisplay(in: vis))
            contentView.cacheDisplay(in: vis, to: rep)
        }

        try forceSynchronizedDraw()

        XCTAssertGreaterThan(contentView.lastDrawnRowCountForTesting, 0)
        XCTAssertLessThanOrEqual(contentView.lastDrawnRowCountForTesting, 60,
                                 "Virtualization must draw only visible rows, not all 20,000")

        // Scroll to mid-file (~row 10,000) and redraw.
        let midY = CGFloat(10_000) * contentView.rowHeight
        scrollView.contentView.setBoundsOrigin(NSPoint(x: 0, y: midY))
        scrollView.reflectScrolledClipView(scrollView.contentView)
        try forceSynchronizedDraw()

        XCTAssertLessThanOrEqual(contentView.lastDrawnRowCountForTesting, 60)
        let visibleRange = try XCTUnwrap(contentView.lastVisibleRowRangeForTesting)
        XCTAssertTrue(visibleRange.contains(10_000), "Visible window should track scrolled offset around row 10,000")

        // Scroll back near top to test selection, copy, line tap, and hunk pill review.
        scrollView.contentView.setBoundsOrigin(.zero)
        scrollView.reflectScrolledClipView(scrollView.contentView)
        try forceSynchronizedDraw()

        // Select and copy the >4096 char line and verify full text without gutter numbers.
        let longRow = try XCTUnwrap(doc.lines.firstIndex { $0.text.contains("END\"") })
        let longLineText = doc.lines[longRow].text
        XCTAssertGreaterThan(longLineText.utf16.count, 4_096)

        contentView.setTextSelectionForTesting(
            startRow: longRow,
            startUTF16: 0,
            endRow: longRow,
            endUTF16: longLineText.utf16.count
        )
        contentView.copy(nil)
        let copied = NSPasteboard.general.string(forType: .string)
        XCTAssertEqual(copied, longLineText, "Copy must preserve complete line text past 4096 char render clamp without gutter numbers")

        // Single-line tap & Shift-range tap callbacks via real NSEvents.
        func sendMouseClick(at contentPoint: NSPoint, modifiers: NSEvent.ModifierFlags = []) throws {
            let winPoint = contentView.convert(contentPoint, to: nil)
            let down = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseDown,
                location: winPoint,
                modifierFlags: modifiers,
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: 0,
                clickCount: 1,
                pressure: 1
            ))
            let up = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseUp,
                location: winPoint,
                modifierFlags: modifiers,
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: 0,
                clickCount: 1,
                pressure: 0
            ))
            contentView.mouseDown(with: down)
            contentView.mouseUp(with: up)
        }

        let rowY1 = DiffContentView.verticalPadding + (CGFloat(longRow) + 0.5) * contentView.rowHeight
        try sendMouseClick(at: NSPoint(x: contentView.codeStartX + 12, y: rowY1), modifiers: [])
        let rowY2 = DiffContentView.verticalPadding + (CGFloat(longRow + 1) + 0.5) * contentView.rowHeight
        try sendMouseClick(at: NSPoint(x: contentView.codeStartX + 12, y: rowY2), modifiers: [.shift])
        XCTAssertEqual(tapped.count, 2)
        XCTAssertEqual(tapped[0].0, longRow)
        XCTAssertFalse(tapped[0].1)
        XCTAssertEqual(tapped[1].0, longRow + 1)
        XCTAssertTrue(tapped[1].1)

        // Review Hunk pill click via real NSEvent.
        let firstHunkRow = try XCTUnwrap(doc.hunkHeaderIndices.first)
        let pillRect = try XCTUnwrap(contentView.hunkPillRectForTesting(row: firstHunkRow))
        try sendMouseClick(at: NSPoint(x: pillRect.midX, y: pillRect.midY))
        XCTAssertEqual(reviewedHunks.count, 1)
        XCTAssertEqual(reviewedHunks[0].headerIndex, firstHunkRow)
    }

    func testGitDiffInspectorStateAutoExpandThresholdsAndOverflowSafety() {
        let small = GitDiffFile(path: "small.swift", status: .modified, added: 5, removed: 2, patch: "@@ -1 +1 @@\n+a\n")
        let hugeBytes = GitDiffFile(
            path: "hugeBytes.swift",
            status: .modified,
            added: 10,
            removed: 5,
            patch: String(repeating: "+a\n", count: 50_000)
        )
        let hugeLines = GitDiffFile(path: "hugeLines.swift", status: .modified, added: 1_500, removed: 501, patch: "+a\n")
        let overflowLines = GitDiffFile(path: "overflow.swift", status: .modified, added: UInt32.max, removed: 1, patch: "+a\n")

        XCTAssertFalse(GitDiffInspectorState.shouldSkipAutoExpand(small))
        XCTAssertTrue(GitDiffInspectorState.shouldSkipAutoExpand(hugeBytes))
        XCTAssertTrue(GitDiffInspectorState.shouldSkipAutoExpand(hugeLines))
        XCTAssertTrue(GitDiffInspectorState.shouldSkipAutoExpand(overflowLines),
                      "added + removed must use UInt64 addition so UInt32 overflow cannot wrap")

        let pane = PaneKey.local(601)
        let state = GitDiffInspectorState(focusedPane: pane)
        state.isConnected = { _ in true }
        state.supportsGitDiff = { _ in true }
        state.supportsGitDiffScopes = { _ in true }

        let diff = GitDiff(root: "/repo", branch: "main", files: [small, hugeBytes, overflowLines])
        state.fetchDiff = { _, _, completion in
            completion(.success(diff))
        }
        let info = makePaneInfo(id: 601, git: GitInfo(root: "/repo", branch: "main", added: 1, removed: 0))
        state.reloadIfNeeded(paneInfo: info, force: true)

        XCTAssertEqual(state.expandedFiles, Set(["small.swift"]),
                       "Huge files must stay collapsed by default even within first 2-5 files")

        // User explicitly expands hugeBytes.swift; same-scope refresh preserves it.
        state.toggleFileExpanded("hugeBytes.swift")
        XCTAssertEqual(state.expandedFiles, Set(["small.swift", "hugeBytes.swift"]))
        state.reloadIfNeeded(paneInfo: info, force: true)
        XCTAssertEqual(state.expandedFiles, Set(["small.swift", "hugeBytes.swift"]))
    }

    func testGitDiffReviewCoordinatorCommentDraftAndTransferProgressDoNotFireObjectWillChange() {
        let coordinator = GitDiffReviewCoordinator()
        let coordinatorChanges = OSAllocatedUnfairLock(initialState: 0)
        let draftChanges = OSAllocatedUnfairLock(initialState: 0)
        let transferChanges = OSAllocatedUnfairLock(initialState: 0)

        withObservationTracking {
            _ = coordinator.activeTarget
            _ = coordinator.selectedFilePath
            _ = coordinator.selectionAnchorIndex
            _ = coordinator.selectedLineIndices
            _ = coordinator.composerFocusToken
            _ = coordinator.composerError
            _ = coordinator.isSubmitting
            _ = coordinator.actionError
        } onChange: {
            coordinatorChanges.withLock { $0 += 1 }
        }

        for draft in ["First", "Second"] {
            withObservationTracking {
                _ = coordinator.draftState.text
            } onChange: {
                draftChanges.withLock { $0 += 1 }
            }
            coordinator.commentDraft = draft
        }

        for progress in ["Fetching 10%", "Fetching 50%"] {
            withObservationTracking {
                _ = coordinator.transferProgressState.text
            } onChange: {
                transferChanges.withLock { $0 += 1 }
            }
            coordinator.transferProgressText = progress
        }

        XCTAssertEqual(coordinatorChanges.withLock { $0 }, 0,
                       "Draft and transfer progress ticks must not invalidate GitDiffReviewCoordinator observers")
        XCTAssertEqual(draftChanges.withLock { $0 }, 2)
        XCTAssertEqual(transferChanges.withLock { $0 }, 2)
        XCTAssertEqual(coordinator.commentDraft, "Second")
        XCTAssertEqual(coordinator.transferProgressText, "Fetching 50%")
    }

    func testInspectorControllerCollapsedVisibilityLifecycleAndDraftPreservation() async throws {
        let p1 = PaneKey.local(701)
        let p2 = PaneKey.local(702)
        let controller = InspectorController(focusedPane: p1, mode: .diff)
        var fetchCount = 0

        controller.diffState.isConnected = { _ in true }
        controller.diffState.supportsGitDiff = { _ in true }
        controller.diffState.supportsGitDiffScopes = { _ in true }
        controller.diffState.fetchDiff = { pane, _, completion in
            fetchCount += 1
            let file = GitDiffFile(path: "Sources/A.swift", status: .modified, added: 1, removed: 0, patch: "@@ -1 +1 @@\n+x\n")
            completion(.success(GitDiff(root: "/repo/\(pane.id)", branch: "main", files: [file])))
        }

        let info2 = makePaneInfo(id: 702, git: GitInfo(root: "/repo/702", branch: "main", added: 1, removed: 0))
        SessionManager.shared.panes[p2] = info2
        defer { SessionManager.shared.panes.removeValue(forKey: p2) }

        // Starts collapsed (`isVisible == false`): updateFocus & scheduleReloadIfActive must not fetch.
        XCTAssertFalse(controller.state.isVisible)
        XCTAssertFalse(controller.diffState.isActive)
        controller.updateFocus(p2)
        controller.diffState.scheduleReloadIfActive(paneInfo: info2, delayNs: 5_000_000)
        try await Task.sleep(nanoseconds: 25_000_000)
        XCTAssertEqual(fetchCount, 0, "Collapsed inspector must not fetch diffs")

        // Transitioning isVisible false -> true resumes & triggers reloadIfNeeded.
        controller.setVisible(true)
        XCTAssertTrue(controller.diffState.isActive)
        XCTAssertEqual(fetchCount, 1)
        XCTAssertEqual(controller.diffState.diff?.root, "/repo/702")

        // Populate review draft, target, and scroll offset; collapse & switch mode -> all must survive.
        controller.diffState.reviewCoordinator.beginFileReview(
            file: GitDiffFile(path: "Sources/A.swift", status: .modified),
            diffState: controller.diffState
        )
        controller.diffState.reviewCoordinator.commentDraft = "Keep this draft"
        controller.diffState.setScrollOffset(CGPoint(x: 12, y: 340), for: "Sources/A.swift")

        controller.mode = .tasks
        XCTAssertFalse(controller.diffState.isActive)
        controller.setVisible(false)
        controller.setVisible(true)
        controller.mode = .diff
        XCTAssertTrue(controller.diffState.isActive)
        XCTAssertEqual(controller.diffState.reviewCoordinator.commentDraft, "Keep this draft")
        XCTAssertEqual(controller.diffState.reviewCoordinator.activeTarget, .file(path: "Sources/A.swift"))
        XCTAssertEqual(controller.diffState.scrollOffset(for: "Sources/A.swift"), CGPoint(x: 12, y: 340))

        // Verify TabSplitViewController syncs isVisible on init, setInspectorOpen, and KVO collapse changes.
        try requireMetal()
        let content = TabContentView(root: .leaf(p1), focused: p1, zoomed: nil)
        defer { content.detachAll() }
        let split = TabSplitViewController(content: content, width: 220, inspector: controller)
        XCTAssertFalse(split.isInspectorOpen)
        XCTAssertFalse(controller.state.isVisible)

        split.setInspectorOpen(true, animated: false)
        XCTAssertTrue(split.isInspectorOpen)
        XCTAssertTrue(controller.state.isVisible)

        split.setInspectorOpen(false, animated: false)
        XCTAssertFalse(split.isInspectorOpen)
        XCTAssertFalse(controller.state.isVisible)
    }

    func testGitDiffInspectorIsolationIgnoresUnrelatedStreamTodoAndDraftUpdates() async throws {
        let pFocused = PaneKey.local(801)
        let pOther = PaneKey.local(802)
        let savedFocused = SessionManager.shared.panes[pFocused]
        let savedOther = SessionManager.shared.panes[pOther]
        defer {
            if let savedFocused { SessionManager.shared.panes[pFocused] = savedFocused }
            else { SessionManager.shared.panes.removeValue(forKey: pFocused) }
            if let savedOther { SessionManager.shared.panes[pOther] = savedOther }
            else { SessionManager.shared.panes.removeValue(forKey: pOther) }
            TodoStore.shared.applyEvent(["list": ["pane": 802]], host: localHost)
        }

        SessionManager.shared.panes[pFocused] = makePaneInfo(
            id: 801,
            git: GitInfo(root: "/repo", branch: "main", added: 1, removed: 0)
        )
        SessionManager.shared.panes[pOther] = makePaneInfo(
            id: 802,
            git: GitInfo(root: "/other", branch: "feat", added: 2, removed: 1)
        )

        let controller = InspectorController(focusedPane: pFocused, mode: .diff)
        var fetchCount = 0
        controller.diffState.isConnected = { _ in true }
        controller.diffState.supportsGitDiff = { _ in true }
        controller.diffState.supportsGitDiffScopes = { _ in true }
        controller.diffState.fetchDiff = { _, _, completion in
            fetchCount += 1
            let file = GitDiffFile(path: "Sources/App.swift", status: .modified, added: 1, removed: 0, patch: "@@ -1 +1 @@\n+x\n")
            completion(.success(GitDiff(root: "/repo", branch: "main", files: [file])))
        }

        controller.setVisible(true)
        controller.loadViewIfNeeded()
        controller.view.frame = NSRect(x: 0, y: 0, width: 360, height: 600)
        controller.view.layoutSubtreeIfNeeded()
        try await Task.sleep(nanoseconds: 50_000_000)
        let baselineFetches = fetchCount
        XCTAssertGreaterThanOrEqual(baselineFetches, 1)

        // Mutate unrelated pane stream, TodoStore, and commentDraft -> must NOT re-trigger diff fetches.
        AgentStreamStore.shared.notePaneInfoUpdated(
            makePaneInfo(id: 802, agent: makeAgent(status: .working), git: GitInfo(root: "/other", branch: "feat", added: 99, removed: 0))
        )
        TodoStore.shared.applyUpdatedList(
            TodoList(
                list: .pane(802),
                groups: [TodoGroup(title: "Other", progress: nil, items: [TodoItem(id: 1, text: "Task", status: .pending)])],
                nextID: 2,
                rev: 1,
                updatedAtMs: 1
            ),
            host: localHost
        )
        controller.diffState.reviewCoordinator.commentDraft = "Typing in composer..."

        // Also update focused pane with unchanged git/cwd -> key unchanged -> must NOT re-fetch.
        let sameGitFocused = makePaneInfo(
            id: 801,
            agent: makeAgent(status: .working),
            git: GitInfo(root: "/repo", branch: "main", added: 1, removed: 0)
        )
        SessionManager.shared.panes[pFocused] = sameGitFocused
        AgentStreamStore.shared.notePaneInfoUpdated(sameGitFocused)

        try await Task.sleep(nanoseconds: 220_000_000)
        XCTAssertEqual(fetchCount, baselineFetches,
                       "Unrelated pane updates, todo updates, draft edits, and non-git focused updates must not re-fetch diff")

        // Rapid burst of git changes on focused pane -> debounced into 1 fetch after 150 ms.
        for added in UInt32(2)...UInt32(5) {
            let changed = makePaneInfo(
                id: 801,
                git: GitInfo(root: "/repo", branch: "main", added: added, removed: 0)
            )
            SessionManager.shared.panes[pFocused] = changed
            AgentStreamStore.shared.notePaneInfoUpdated(changed)
        }
        let deadline = Date().addingTimeInterval(2.0)
        while fetchCount < baselineFetches + 1 && Date() < deadline {
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        XCTAssertEqual(fetchCount, baselineFetches + 1, "Rapid git count bursts should coalesce into a single debounced reload")

        // Verify InspectorModeBar and DiffSubHeaderAndScopeSection stay reactive after switching focusedPane!
        controller.updateFocus(pOther)
        let afterSwitchFetches = fetchCount
        let updatedOtherGit = GitInfo(root: "/other", branch: "feat", added: 105, removed: 2)
        let updatedOtherInfo = makePaneInfo(id: 802, git: updatedOtherGit)
        SessionManager.shared.panes[pOther] = updatedOtherInfo
        AgentStreamStore.shared.notePaneInfoUpdated(updatedOtherInfo)

        let switchDeadline = Date().addingTimeInterval(2.0)
        while (fetchCount < afterSwitchFetches + 1 || controller.state.modeBarGitSummaryForTesting != updatedOtherGit)
                && Date() < switchDeadline {
            try await Task.sleep(nanoseconds: 25_000_000)
        }
        XCTAssertEqual(controller.state.modeBarGitSummaryForTesting, updatedOtherGit,
                       "InspectorModeBar must update git badge when focusedPane switches and receives $paneInfoRevision updates")
        XCTAssertEqual(fetchCount, afterSwitchFetches + 1,
                       "DiffSubHeaderAndScopeSection must observe $paneInfoRevision on the newly focused pane")
    }

    func testDiffContentViewUsesTerminalFontAndInvalidatesCacheOnFontConfigChange() throws {
        let manager = SessionManager.shared
        let savedConfig = manager.config
        defer { manager.config = savedConfig }

        let cfg = AppConfig()
        cfg.fontFamily = "Futura"
        cfg.fontStyle = "Condensed Medium"
        cfg.fontFallback = ["Menlo"]
        cfg.fontFeatures = []
        manager.config = cfg

        let doc = ParsedDiffDocument.parse("@@ -1,2 +1,2 @@\n-let oldVal = 1\n+let newVal = 2\n")
        let chrome = cfg.chrome
        let chromeColors = ChromeColors(
            background: cfg.theme.background,
            foreground: cfg.theme.foreground,
            cursor: cfg.theme.cursor,
            palette: cfg.theme.palette,
            isDark: cfg.theme.isDark,
            p3: false
        )

        let scrollView = DiffScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
        let contentView = scrollView.diffContentView

        // 1. Initial configuration resolves codeFont via FontShaper.terminalFont with explicit DiffFontSpec.
        cfg.fontSize = 14
        let initialSpec = DiffFontSpec.current(config: cfg)
        XCTAssertEqual(initialSpec.fontSize, 14)
        contentView.configure(
            document: doc,
            filePath: "Sources/Example.swift",
            chrome: chrome,
            chromeColors: chromeColors,
            fontSize: 16,
            fontSpec: initialSpec,
            showLineNumbers: true,
            onReviewHunk: { _ in }
        )
        let expectedInitial = FontShaper.terminalFont(config: cfg, size: 16.0)
        XCTAssertEqual(contentView.codeFont.fontName, expectedInitial.fontName)
        XCTAssertEqual(contentView.codeFont.pointSize, expectedInitial.pointSize, accuracy: 0.01)
        let rowHeightAt16 = contentView.rowHeight

        // Populate ctLineCache (hunkPillRectForTesting caches the hunk header CTLine).
        _ = try XCTUnwrap(contentView.hunkPillRectForTesting(row: 0))
        XCTAssertGreaterThan(contentView.ctLineCacheCountForTesting, 0)

        // 2. Changing fontFamily/fontStyle at the SAME fontSize must trigger fontChanged and clear ctLineCache.
        cfg.fontFamily = "Helvetica Neue"
        cfg.fontStyle = "Light"
        let updatedSpec = DiffFontSpec.current(config: cfg)
        XCTAssertNotEqual(initialSpec, updatedSpec)

        contentView.configure(
            document: doc,
            filePath: "Sources/Example.swift",
            chrome: chrome,
            chromeColors: chromeColors,
            fontSize: 16,
            fontSpec: updatedSpec,
            showLineNumbers: true,
            onReviewHunk: { _ in }
        )
        XCTAssertEqual(contentView.ctLineCacheCountForTesting, 0,
                       "Changing terminal font family/style without changing fontSize must invalidate ctLineCache")
        let expectedUpdated = FontShaper.terminalFont(config: cfg, size: 16.0)
        XCTAssertEqual(contentView.codeFont.fontName, expectedUpdated.fontName)
        XCTAssertEqual(contentView.codeFont.pointSize, expectedUpdated.pointSize, accuracy: 0.01)
        XCTAssertNotEqual(expectedInitial.fontName, expectedUpdated.fontName)

        // 3. Passing fontSpec: nil falls back to SessionManager.shared.config and updates metrics cleanly.
        _ = try XCTUnwrap(contentView.hunkPillRectForTesting(row: 0))
        XCTAssertGreaterThan(contentView.ctLineCacheCountForTesting, 0)

        cfg.fontFamily = "Menlo"
        cfg.fontStyle = nil
        contentView.configure(
            document: doc,
            filePath: "Sources/Example.swift",
            chrome: chrome,
            chromeColors: chromeColors,
            fontSize: 24,
            showLineNumbers: true,
            onReviewHunk: { _ in }
        )
        XCTAssertEqual(contentView.ctLineCacheCountForTesting, 0)
        let expectedScaled = FontShaper.terminalFont(config: cfg, size: 24.0)
        XCTAssertEqual(contentView.codeFont.fontName, expectedScaled.fontName)
        XCTAssertEqual(contentView.codeFont.pointSize, expectedScaled.pointSize, accuracy: 0.01)
        XCTAssertGreaterThan(contentView.rowHeight, rowHeightAt16)
    }

    func testDiffContentViewPinsReviewHunkPillInsideNarrowVisibleRectAndHitTests() throws {
        let longSig = "func veryLongFunctionNameThatExceedsInspectorWidth(firstParam: String, secondParam: String, thirdParam: Int)"
        let patch = """
        @@ -10,3 +10,3 @@ \(longSig)
         let a = 1
        -let b = 2
        +let b = 3
        """
        let doc = ParsedDiffDocument.parse(patch)
        let cfg = SessionManager.shared.config
        let chrome = cfg.chrome
        let chromeColors = ChromeColors(
            background: cfg.theme.background,
            foreground: cfg.theme.foreground,
            cursor: cfg.theme.cursor,
            palette: cfg.theme.palette,
            isDark: cfg.theme.isDark,
            p3: false
        )

        var reviewed: [DiffLine.HunkHeaderInfo] = []
        let scrollView = DiffScrollView(frame: NSRect(x: 0, y: 0, width: 300, height: 220))
        let contentView = scrollView.diffContentView
        contentView.configure(
            document: doc,
            filePath: "Sources/LongHunk.swift",
            chrome: chrome,
            chromeColors: chromeColors,
            fontSize: 14,
            showLineNumbers: true,
            onReviewHunk: { reviewed.append($0) }
        )

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 300, height: 220),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = scrollView
        scrollView.frame = NSRect(x: 0, y: 0, width: 300, height: 220)
        defer {
            window.orderOut(nil)
            window.close()
        }

        scrollView.layoutSubtreeIfNeeded()
        let vis0 = contentView.visibleRect
        XCTAssertFalse(vis0.isEmpty)
        let rep0 = try XCTUnwrap(contentView.bitmapImageRepForCachingDisplay(in: vis0))
        contentView.cacheDisplay(in: vis0, to: rep0)

        let pill0 = try XCTUnwrap(contentView.hunkPillRectForTesting(row: 0))
        XCTAssertTrue(vis0.contains(pill0), "Pinned Review Hunk pill \(pill0) must fit inside narrow visibleRect \(vis0)")
        XCTAssertLessThanOrEqual(pill0.maxX, vis0.maxX - DiffContentView.horizontalPadding + 0.5)

        func click(at point: NSPoint) throws {
            let winPoint = contentView.convert(point, to: nil)
            let down = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseDown,
                location: winPoint,
                modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: 0,
                clickCount: 1,
                pressure: 1
            ))
            let up = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseUp,
                location: winPoint,
                modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: 0,
                clickCount: 1,
                pressure: 0
            ))
            contentView.mouseDown(with: down)
            contentView.mouseUp(with: up)
        }

        try click(at: NSPoint(x: pill0.midX, y: pill0.midY))
        XCTAssertEqual(reviewed.count, 1)
        XCTAssertEqual(reviewed[0].headerIndex, 0)

        // Scroll horizontally: pill remains pinned inside the scrolled visibleRect and hit-tests there.
        scrollView.contentView.setBoundsOrigin(NSPoint(x: 80, y: 0))
        scrollView.reflectScrolledClipView(scrollView.contentView)
        let vis1 = contentView.visibleRect
        let pill1 = try XCTUnwrap(contentView.hunkPillRectForTesting(row: 0))
        XCTAssertTrue(vis1.contains(pill1))
        XCTAssertGreaterThan(pill1.minX, pill0.minX)

        try click(at: NSPoint(x: pill1.midX, y: pill1.midY))
        XCTAssertEqual(reviewed.count, 2)
    }

    func testDiffScrollViewDisablesCopiesOnScrollAndInvalidatesFullVisibleRectOnResizeAndHorizontalScroll() throws {
        let longSig = "func veryLongFunctionNameThatExceedsInspectorWidth(firstParam: String, secondParam: String, thirdParam: Int)"
        let patch = """
        @@ -10,3 +10,3 @@ \(longSig)
         let a = 1
        -let b = 2
        +let b = 3
        """
        let doc = ParsedDiffDocument.parse(patch)
        let cfg = SessionManager.shared.config
        let chrome = cfg.chrome
        let chromeColors = ChromeColors(
            background: cfg.theme.background,
            foreground: cfg.theme.foreground,
            cursor: cfg.theme.cursor,
            palette: cfg.theme.palette,
            isDark: cfg.theme.isDark,
            p3: false
        )

        let scrollView = DiffScrollView(frame: NSRect(x: 0, y: 0, width: 300, height: 220))
        XCTAssertFalse(scrollView.contentView.copiesOnScroll,
                       "ClipView must not bit-blit scrolled pixels when Review Hunk pills are viewport-pinned")

        let contentView = scrollView.diffContentView
        contentView.configure(
            document: doc,
            filePath: "Sources/ResizeSmear.swift",
            chrome: chrome,
            chromeColors: chromeColors,
            fontSize: 14,
            showLineNumbers: true,
            onReviewHunk: { _ in }
        )

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 300, height: 220),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = scrollView
        scrollView.frame = NSRect(x: 0, y: 0, width: 300, height: 220)
        defer {
            window.orderOut(nil)
            window.close()
        }

        scrollView.layoutSubtreeIfNeeded()
        let vis0 = contentView.visibleRect
        XCTAssertFalse(vis0.isEmpty)
        let rep0 = try XCTUnwrap(contentView.bitmapImageRepForCachingDisplay(in: vis0))
        contentView.cacheDisplay(in: vis0, to: rep0)

        // Resize scrollView wider (simulating inspector drawer animation) -> must mark full visibleRect dirty.
        contentView.resetInvalidatedRectForTesting()
        window.setContentSize(NSSize(width: 360, height: 220))
        scrollView.frame = NSRect(x: 0, y: 0, width: 360, height: 220)
        scrollView.layoutSubtreeIfNeeded()
        let visResized = contentView.visibleRect
        XCTAssertEqual(visResized.width, 360, accuracy: 0.5)
        XCTAssertTrue(contentView.needsDisplay)
        XCTAssertLessThanOrEqual(contentView.lastInvalidatedRectForTesting.minX, visResized.minX + 0.5)
        XCTAssertGreaterThanOrEqual(contentView.lastInvalidatedRectForTesting.maxX, visResized.maxX - 0.5)

        // Horizontal scroll -> must mark full visibleRect dirty (not just a delta strip).
        contentView.resetInvalidatedRectForTesting()
        scrollView.contentView.setBoundsOrigin(NSPoint(x: 64, y: 0))
        scrollView.reflectScrolledClipView(scrollView.contentView)
        let visScrolled = contentView.visibleRect
        XCTAssertEqual(visScrolled.minX, 64, accuracy: 0.5)
        XCTAssertTrue(contentView.needsDisplay)
        XCTAssertLessThanOrEqual(contentView.lastInvalidatedRectForTesting.minX, visScrolled.minX + 0.5)
        XCTAssertGreaterThanOrEqual(contentView.lastInvalidatedRectForTesting.maxX, visScrolled.maxX - 0.5)
    }
}
