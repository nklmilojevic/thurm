import AppKit
import Foundation
import XCTest
@testable import Thurm

@MainActor
final class AgentChatRedesignTests: XCTestCase {
    private var savedHasCap: (@MainActor (HostId, String) -> Bool)!
    private var savedIsConn: (@MainActor (HostId) -> Bool)!
    private var savedConnEpoch: (@MainActor (HostId) -> Int)!
    private var savedReqAsync: (@MainActor (Any, HostId, TimeInterval, @escaping @MainActor @Sendable (Any?) -> Void) -> Void)!
    private var savedSendOneWay: (@MainActor (Any, HostId) -> Void)!
    private var savedWriteTempFile: (@MainActor (HostId, String, Data, @escaping @MainActor @Sendable ((path: String?, error: String?)) -> Void) -> Void)!
    private var savedQueueAgentForPane: (@MainActor (PaneKey) -> AgentState?)!
    private var savedQueueSubmitPrompt: (@MainActor (PaneKey, String, UInt64, @escaping @MainActor @Sendable (Result<Void, Error>) -> Void) -> Void)!
    private var savedQueueIsConnected: (@MainActor (HostId) -> Bool)!
    private var savedPanes: [PaneKey: PaneInfo] = [:]

    private let testHost: HostId = "redesign-test-host"

    override func setUp() async throws {
        try await super.setUp()
        savedHasCap = AgentStreamStore.shared.hasCapability
        savedIsConn = AgentStreamStore.shared.isConnected
        savedConnEpoch = AgentStreamStore.shared.connectionEpoch
        savedReqAsync = AgentStreamStore.shared.requestAsync
        savedSendOneWay = AgentStreamStore.shared.sendOneWay
        savedWriteTempFile = AgentStreamStore.shared.writeTempFileAsync
        savedQueueAgentForPane = AgentPromptQueue.shared.agentForPane
        savedQueueSubmitPrompt = AgentPromptQueue.shared.submitPrompt
        savedQueueIsConnected = AgentPromptQueue.shared.isConnected
        savedPanes = SessionManager.shared.panes
    }

    override func tearDown() async throws {
        AgentStreamStore.shared.hasCapability = savedHasCap
        AgentStreamStore.shared.isConnected = savedIsConn
        AgentStreamStore.shared.connectionEpoch = savedConnEpoch
        AgentStreamStore.shared.requestAsync = savedReqAsync
        AgentStreamStore.shared.sendOneWay = savedSendOneWay
        AgentStreamStore.shared.writeTempFileAsync = savedWriteTempFile
        AgentPromptQueue.shared.agentForPane = savedQueueAgentForPane
        AgentPromptQueue.shared.submitPrompt = savedQueueSubmitPrompt
        AgentPromptQueue.shared.isConnected = savedQueueIsConnected
        SessionManager.shared.panes = savedPanes
        for id: UInt64 in [9401, 9402, 9403, 9404, 9405, 9406, 9407, 9408, 9409, 9410, 9411] {
            AgentStreamStore.shared.clearPane(PaneKey(testHost, id))
            AgentStreamStore.shared.clearPane(.local(id))
            AgentPromptQueue.shared.clearPane(PaneKey(testHost, id))
        }
        AgentStreamStore.shared.noteHostResynced(testHost)
        TodoStore.shared.clearHost(testHost)
        try await super.tearDown()
    }

    private func makePaneInfo(
        host: HostId? = nil,
        id: UInt64,
        agentKind: String? = "claude",
        status: String = "Working",
        sessionId: String? = "sess-1",
        permission: UInt64? = nil,
        cwd: String = "/tmp/repo",
        gitRoot: String? = "/tmp/repo"
    ) throws -> PaneInfo {
        var json: [String: Any] = [
            "id": id,
            "title": "Pane \(id)",
            "alive": true,
            "cwd": cwd,
        ]
        if let gitRoot {
            json["git"] = ["root": gitRoot, "branch": "main", "dirty": false]
        }
        if let agentKind {
            var agent: [String: Any] = [
                "kind": agentKind,
                "name": agentKind.capitalized,
                "status": status,
                "message": status,
            ]
            if let sessionId {
                agent["session_id"] = sessionId
            }
            if let permission {
                agent["permission"] = permission
            }
            json["agent"] = agent
        }
        return try XCTUnwrap(PaneInfo(json: json, host: host ?? testHost))
    }

    private func sampleTaskRecord(worktree: String = "/tmp/repo-wt/chat-1") -> TaskRecord {
        TaskRecord(
            id: "task-wt-1",
            host: testHost,
            repo: "/tmp/repo",
            repoId: "repo-1",
            slug: "chat-1",
            branch: "thurm/chat-1",
            worktree: worktree,
            base: "main",
            wip: false,
            backend: .gitWorktree,
            preset: "claude",
            prompt: nil,
            pane: nil,
            compareGroup: nil,
            handoffId: nil,
            created: 1,
            status: .active,
            pendingCleanup: false
        )
    }

    func testCommandToolsNeverContributeEditedFiles() {
        for name in ["write_stdin", "exec_command", "shell_command", "run_command",
                     "Bash", "bash", "shell", "exec", "command", "terminal", "execute"] {
            XCTAssertEqual(AgentChatActivityGroup.category(for: name), .command, name)
            let run = AgentToolRun(seq: 1, callId: "cmd", name: name, summary: "scripts/test.sh",
                                   detail: nil, isDiff: false, output: nil, isError: false,
                                   truncated: false, completed: true)
            let group = AgentChatActivityGroup(firstSeq: 1, steps: [.tool(run)])
            XCTAssertTrue(group.editedFilePaths().isEmpty, name)
            XCTAssertTrue(AgentChatChange.files(in: [group]).isEmpty, name)
        }
        XCTAssertEqual(AgentChatActivityGroup.category(for: "write_file"), .edit)
    }

    func testChangeTargetsIgnoreWrittenContentAndHunkMarkers() {
        func changes(_ name: String, _ summary: String, _ detail: String, diff: Bool) -> [AgentChatChange] {
            AgentChatChange.changes(for: AgentToolRun(seq: 1, callId: "write", name: name, summary: summary,
                detail: detail, isDiff: diff, output: "*** Add File: output", isError: false,
                truncated: false, completed: true))
        }
        let patch = "--- a/target.swift\n+++ b/target.swift\n@@ -1 +1 @@\n--- old\n+++ new"
        for name in ["Write", "write_file"] {
            XCTAssertEqual(changes(name, "review.patch", patch, diff: false), [.init(path: "review.patch", diff: nil, summaryOnly: true)])
            XCTAssertEqual(changes(name, "review.patch", "*** Update File: other", diff: false).first?.path, "review.patch")
            XCTAssertTrue(changes(name, "src/truncated…", "text", diff: false).isEmpty)
            XCTAssertTrue(changes(name, "src/a b.swift", "text", diff: false).isEmpty)
        }
        let body = "--- old\n+++ new"
        XCTAssertEqual(changes("Edit", "real.swift", body, diff: true), [.init(path: "real.swift", diff: body, summaryOnly: true)])
        XCTAssertEqual(changes("Edit", "real.swift", "-a\n" + body, diff: true).first?.path, "real.swift")
        XCTAssertEqual(changes("apply_patch", "patch", patch, diff: true), [.init(path: "target.swift", diff: patch)])
        let acp = "--- real.swift\n+++ real.swift\n" + body
        XCTAssertEqual(changes("Edit", "Edit real.swift", acp, diff: true), [.init(path: "real.swift", diff: acp)])
        let git = "diff --git a/target.swift b/target.swift\nindex 123..456 100644\n" + patch
        let deletion = "diff --git a/gone b/gone\ndeleted file mode 100644\n--- a/gone\n+++ /dev/null\n@@ -1 +0,0 @@\n-x"
        let combined = changes("apply_patch", "patch", git + "\n" + deletion, diff: true)
        XCTAssertEqual(combined, [.init(path: "target.swift", diff: git), .init(path: "gone", diff: deletion)])
        let second = "--- a/x\n+++ b/x\n@@ -2 +2 @@\n-a\n+b"
        XCTAssertEqual(changes("apply_patch", "patch", patch + "\n" + second, diff: true).map(\.path), ["target.swift", "x"])
        XCTAssertEqual(changes("replace_file_content", "Fix a bug", #"{"TargetFile":"a  b.swift"}"#, diff: false).first?.path, "a  b.swift")
    }

    func testLossyToolTitleCannotOverrideStructuredEditPath() {
        let run = AgentToolRun(seq: 1, callId: "edit", name: "Edit", summary: "Auth.swift",
            detail: #"{"file_path":" Auth.swift "}"#, isDiff: false, output: nil,
            isError: false, truncated: false, completed: true)
        XCTAssertEqual(AgentChatChange.changes(for: run).map(\.path), [" Auth.swift "])
    }

    func testLossyToolSummaryNeverAuthorizesWorkingDiffOrLaunch() throws {
        let run = AgentToolRun(seq: 1, callId: "write", name: "Write", summary: "Auth.swift",
            detail: "file contents", isDiff: false, output: nil, isError: false, truncated: false, completed: true)
        let file = try XCTUnwrap(AgentChatChange.changes(for: run).first)
        let diff = GitDiff(root: "/repo", branch: "main", files: [
            GitDiffFile(path: "Auth.swift", status: .modified, patch: "decoy"),
            GitDiffFile(path: " Auth.swift ", status: .modified, patch: "actual")
        ])
        XCTAssertNil(file.actionPath)
        XCTAssertEqual(file.workingPatch(in: diff, cwd: "/repo"), "No verified file path.")
        let decoyOnly = GitDiff(root: "/repo", branch: "main", files: [diff.files[0]])
        XCTAssertEqual(file.workingPatch(in: decoyOnly, cwd: "/repo"), "No verified file path.")

        let verified = AgentToolRun(seq: 2, callId: "exact", name: "write_to_file", summary: "writing",
            detail: #"{"TargetFile":"Auth.swift"}"#, isDiff: false, output: nil,
            isError: false, truncated: false, completed: true)
        let group = AgentChatActivityGroup(firstSeq: 1, steps: [.tool(run), .tool(verified)])
        let files = AgentChatChange.files(in: [group])
        XCTAssertEqual(files.count, 2)
        XCTAssertEqual(Set(files.map(\.id)).count, 2)
        XCTAssertEqual(files.compactMap(\.actionPath), ["Auth.swift"])
    }

    func testHeaderlessEditKeepsItsTargetWhenSourceLooksLikeHeaders() {
        for name in ["Edit", "edit_file", "MultiEdit"] {
            for body in ["--- decoy\n+++ decoy\n+another", "--- a/old\n+++ b/new\n+body"] {
                let run = AgentToolRun(seq: 1, callId: "edit", name: name, summary: "real.swift",
                    detail: body, isDiff: true, output: nil, isError: false, truncated: false, completed: true)
                XCTAssertEqual(AgentChatChange.changes(for: run), [.init(path: "real.swift", diff: body, summaryOnly: true)])
            }
        }
    }

    func testTruncatedHeaderlessEditsNeverExposeSourceLinesAsFileTargets() throws {
        for headers in ["--- decoy.swift\n+++ decoy.swift\n", "--- a/old.swift\n+++ b/new.swift\n"] {
            // The host cuts Edit detail at a byte limit, even immediately after a newline.
            let prefix = headers + "+"
            let body = prefix + String(repeating: "x", count: 16 * 1024 - prefix.utf8.count - 1) + "\n"
            XCTAssertEqual(body.utf8.count, 16 * 1024)
            for name in ["Edit", "edit_file", "MultiEdit"] {
                for detail in [headers, body, body + "… [diff truncated]"] {
                    let run = AgentToolRun(seq: 1, callId: "edit", name: name, summary: "real.swift",
                        detail: detail, isDiff: true, output: nil, isError: false, truncated: false, completed: true)
                    let changes = AgentChatChange.changes(for: run)
                    XCTAssertEqual(changes.count, 1)
                    let change = try XCTUnwrap(changes.first)
                    XCTAssertEqual(change.path, "real.swift")
                    XCTAssertNil(change.actionPath)
                    XCTAssertTrue(change.diff == detail)
                }
            }
        }
    }

    func testWorkingDiffRequiresAnExactFileInThePaneDirectory() {
        let diff = GitDiff(root: "/repo", branch: "main", files: [
            GitDiffFile(path: "file", status: .modified, patch: "root"),
            GitDiffFile(path: "sub/file", status: .modified, patch: "partial", truncated: true),
            GitDiffFile(path: "image", status: .added, binary: true)
        ])
        func patch(_ path: String) -> String {
            AgentChatChange(path: path, diff: nil).workingPatch(in: diff, cwd: "/repo/sub")
        }
        XCTAssertEqual(patch("./file"), "partial\n… [truncated]")
        XCTAssertEqual(patch("/repo/./sub/./file"), "partial\n… [truncated]")
        XCTAssertEqual(patch("../file"), "No working tree diff for this file.")
        let dotted = GitDiff(root: "/repo/.", branch: "main", files: [
            GitDiffFile(path: "./sub/./file", status: .modified, patch: "matched")
        ])
        XCTAssertEqual(AgentChatChange(path: "file", diff: nil).workingPatch(in: dotted, cwd: "/repo/sub"), "matched")
        XCTAssertEqual(patch("/repo/file"), "root")
        XCTAssertEqual(patch("file"), "partial\n… [truncated]")
        XCTAssertEqual(patch("/repo/image"), "Binary file.")
        XCTAssertEqual(patch("/elsewhere/file"), "No working tree diff for this file.")
    }

    func testChangesKeepFullPathsAndSplitRecordedDiffs() {
        func edit(_ seq: UInt64, _ summary: String, _ detail: String?) -> AgentToolRun {
            AgentToolRun(seq: seq, callId: String(seq), name: "Edit", summary: summary,
                         detail: detail, isDiff: detail != nil, output: nil,
                         isError: false, truncated: false, completed: true)
        }
        let runs = [
            edit(1, "Sources/Client/Auth.swift", "-old\n+new"),
            edit(2, "Tests/Client/Auth.swift", nil),
            edit(3, "Edit a.rs", "--- crate/a.rs\n+++ crate/a.rs\n-old\n+new"),
            edit(4, "Apply patch", "*** Update File: App/x\n+x\n*** Add File: App/y\n+y"),
            edit(5, "Edit a.rs", nil),
            edit(6, "source", "--- a/lib/z.swift\n+++ b/lib/z.swift\n@@ -0,0 +1 @@\n+z"),
        ]
        let group = AgentChatActivityGroup(firstSeq: 1, steps: runs.map(AgentChatActivityGroup.Step.tool))
        let files = AgentChatChange.files(in: [group])
        XCTAssertEqual(files.map(\.path), ["App/x", "App/y", "Sources/Client/Auth.swift",
                                         "Tests/Client/Auth.swift", "crate/a.rs", "lib/z.swift"])
        XCTAssertEqual(files.first?.diff, "*** Update File: App/x\n+x")
        XCTAssertEqual(files.last?.diff, "--- a/lib/z.swift\n+++ b/lib/z.swift\n@@ -0,0 +1 @@\n+z")
    }

    func testLiveRailYieldsToStatusAfterCompletionAndOnNewTurn() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9401)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9401))
        let state = store.paneState(for: pane)
        let stream = store.stream(for: pane)
        let call = AgentItem(seq: 1, kind: .toolCall(callId: "a", name: "read", summary: "file",
                                                   detail: nil, isDiff: false))
        func live(_ items: [AgentItem]) -> AgentChatActivityState {
            stream.applySnapshot(.init(pane: 9401, supported: true, agentKind: "claude", sessionId: "sess-1",
                                       items: items, totalItems: UInt64(items.count)), prepend: false)
            return AgentChatActivityState(stream: stream, pane: state)
        }
        let active = live([call])
        XCTAssertEqual(active.groupID, "activity-1")
        XCTAssertFalse(active.showsWorkingRow)
        let completed = live([call, AgentItem(seq: 2, kind: .toolResult(
            callId: "a", name: nil, output: "done", isError: false, truncated: false))])
        XCTAssertNil(completed.groupID)
        XCTAssertTrue(completed.showsWorkingRow)
        let next = live([call, AgentItem(seq: 3, kind: .user(text: "Next"))])
        XCTAssertNil(next.groupID)
        XCTAssertTrue(next.showsWorkingRow)
    }

    // MARK: - 1. Multi-Item Queue Tests

    func testReturnSubmitsOnlyFollowUpAndExplicitActionUsesInterruptWireLane() async throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9401)
        store.isConnected = { _ in true }
        var deliveries: [String] = []
        store.requestAsync = { object, _, _, complete in
            if let ext = (object as? [String: Any])?["Ext"] as? [String: Any],
               ext["method"] as? String == "acp.steer", let params = ext["params"] as? String,
               let json = try? JSONSerialization.jsonObject(with: Data(params.utf8)) as? [String: Any],
               let lane = json["delivery"] as? String {
                deliveries.append(lane)
            }
            complete(["Text": "{}"])
        }
        for provider in ["agy", "claude", "codex", "pi"] {
            store.notePaneInfoUpdated(try makePaneInfo(id: 9401, agentKind: provider))
            let vm = AgentChatPaneViewModel(pane: pane, store: store)
            vm.paneState.setAcpState(AcpSessionState(pane: 9401, agent: provider, sessionId: "s",
                                                   supportsSteering: true, turnActive: true))
            let chat = MountedChat(vm)
            defer { chat.window.close() }
            deliveries.removeAll()
            for modifier: NSEvent.ModifierFlags in [[], .command] {
                vm.composerDraft.draftText = "Later"
                try await Task.sleep(for: .milliseconds(150))
                let editor = try XCTUnwrap(chat.editor)
                XCTAssertEqual(editor.string, "Later")
                let event = try XCTUnwrap(NSEvent.keyEvent(
                    with: .keyDown, location: .zero, modifierFlags: modifier, timestamp: 0,
                    windowNumber: chat.window.windowNumber, context: nil, characters: "\r",
                    charactersIgnoringModifiers: "\r", isARepeat: false, keyCode: 0x24))
                editor.keyDown(with: event)
                XCTAssertTrue(vm.composerDraft.draftText.isEmpty)
            }
            vm.composerDraft.draftText = "Now"
            XCTAssertTrue(vm.submitAcpDraft(delivery: .interrupt, store: store))
            XCTAssertEqual(deliveries, ["follow_up", "follow_up", "interrupt"])
            vm.paneState.setAcpState(AcpSessionState(pane: 9401, agent: provider, sessionId: "s",
                                                   turnActive: true, stopping: true))
            vm.composerDraft.draftText = "Keep"
            XCTAssertFalse(vm.submitAcpDraft(delivery: .interrupt, store: store))
            XCTAssertEqual(vm.composerDraft.draftText, "Keep")
        }
    }

    func testRecoveryLimitKeepsExistingEntriesAndBlocksConsumptionOfDraft() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9401)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9401))
        let vm = AgentChatPaneViewModel(pane: pane, store: store)
        let draft = vm.composerDraft
        for i in 0..<ComposerDraftState.recoveryLimit {
            XCTAssertTrue(draft.appendUnconfirmedPromptRecovery(prompt: String(i), reason: "No acknowledgement"))
        }
        let saved = draft.unconfirmedPromptRecoveries
        let image = AgentPendingAttachment(filename: "image.png", mimeType: "image/png",
                                           imageData: Data([1]), byteCount: 1)
        draft.replaceDraft(text: "Keep", attachments: [image])
        XCTAssertNotNil(draft.recoveryLimitMessage)
        XCTAssertFalse(vm.submitDraftIfAllowed(store: store))
        XCTAssertEqual(draft.draftText, "Keep")
        XCTAssertEqual(draft.attachments, [image])
        XCTAssertFalse(draft.appendUnconfirmedPromptRecovery(prompt: "late", reason: "No acknowledgement"))
        XCTAssertNotNil(draft.composerBannerError)
        XCTAssertEqual(draft.unconfirmedPromptRecoveries, saved)
        draft.removeUnconfirmedPromptRecovery(id: saved[0].id)
        XCTAssertNil(draft.recoveryLimitMessage)
        XCTAssertTrue(vm.submitDraftIfAllowed(store: store))
        XCTAssertEqual(store.promptQueue(for: pane).first?.attachments, [image])
    }

    func testRecoveryBudgetIncludesRetainedAttachmentBytes() {
        let draft = ComposerDraftState()
        let data = Data(repeating: 0, count: 1024 * 1024)
        let image = AgentPendingAttachment(filename: "image.png", mimeType: "image/png",
                                           imageData: data, byteCount: UInt64(data.count))
        draft.attachments = Array(repeating: image, count: 64)
        XCTAssertTrue(draft.appendUnconfirmedPromptRecovery(prompt: "saved", reason: "No acknowledgement"))
        XCTAssertNotNil(draft.recoveryLimitMessage)
        draft.attachments.removeLast()
        XCTAssertNil(draft.recoveryLimitMessage)
    }

    func testLostAcpAcknowledgementDoesNotResendOrOverwriteNextDraft() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9401)
        store.isConnected = { _ in true }
        store.notePaneInfoUpdated(try makePaneInfo(id: 9401))
        let vm = AgentChatPaneViewModel(pane: pane, store: store)
        vm.paneState.setAcpState(AcpSessionState(pane: 9401, agent: "pi", sessionId: "s", turnActive: true))
        let draft = vm.composerDraft
        let image = AgentPendingAttachment(filename: "next.png", mimeType: "image/png", byteCount: 1)
        var sends = 0
        store.requestAsync = { _, _, _, complete in
            sends += 1
            draft.draftText = "Next"
            draft.attachments = [image]
            complete(["error": "connection to thurmd lost"])
        }
        draft.draftText = "Unconfirmed"
        XCTAssertTrue(vm.submitDraftIfAllowed(store: store))
        XCTAssertEqual(sends, 1)
        XCTAssertEqual(draft.draftText, "Next")
        XCTAssertEqual(draft.attachments, [image])
        XCTAssertEqual(draft.unconfirmedPromptRecoveries.first?.prompt, "Unconfirmed")
        XCTAssertFalse(draft.sendingAcp)
    }

    func testPendingAcpPermissionBlocksBothRoutesAndKeepsDraft() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9402)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9402))
        let vm = AgentChatPaneViewModel(pane: pane, store: store)
        vm.paneState.setAcpState(AcpSessionState(
            pane: 9402, agent: "claude", sessionId: "s", turnActive: true,
            pendingPermissionId: 17, pendingPermissionRequest: "swift test"
        ))
        let image = AgentPendingAttachment(filename: "keep.png", mimeType: "image/png", byteCount: 1)
        vm.composerDraft.replaceDraft(text: "Keep", attachments: [image])
        XCTAssertFalse(vm.submitDraftIfAllowed(store: store))
        XCTAssertFalse(vm.submitAcpDraft(delivery: .interrupt, store: store))
        XCTAssertEqual(vm.composerDraft.draftText, "Keep")
        XCTAssertEqual(vm.composerDraft.attachments, [image])
    }

    func testInterruptBindsOriginalTurnOnWireAndRejectsUploadRollover() async throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9402)
        let image = AgentPendingAttachment(filename: "shot.png", mimeType: "image/png",
                                           imageData: Data([1]), byteCount: 1)
        store.isConnected = { _ in true }
        store.connectionEpoch = { _ in 1 }
        var requests: [[String: Any]] = []
        store.requestAsync = { object, _, _, complete in
            if let ext = (object as? [String: Any])?["Ext"] as? [String: Any],
               ext["method"] as? String == "acp.steer", let params = ext["params"] as? String,
               let json = try? JSONSerialization.jsonObject(with: Data(params.utf8)) as? [String: Any] {
                requests.append(json)
            }
            complete(["Text": "{}"])
        }
        func record(_ turn: String?) {
            var payload: [String: Any] = [
                "pane": 9402, "agent": "pi", "session_id": "same", "turn_active": true,
                "supports_steering": true
            ]
            payload["turn_id"] = turn
            store.recordAcpState(host: testHost, payload: payload)
        }
        func send(_ delivery: AcpPromptDelivery, upload: Bool = false) async -> String? {
            await withCheckedContinuation { continuation in
                store.steerAcpPrompt(pane: pane, text: "test", attachments: upload ? [image] : [],
                                     delivery: delivery) { continuation.resume(returning: $0) }
            }
        }

        record("active-1")
        let first = await send(.interrupt)
        XCTAssertNil(first)
        let follow = await send(.followUp)
        XCTAssertNil(follow)
        store.writeTempFileAsync = { _, _, _, done in done(("/tmp/shot.png", nil)) }
        let uploaded = await send(.interrupt, upload: true)
        XCTAssertNil(uploaded)

        store.writeTempFileAsync = { _, _, _, done in
            record("active-2")
            done(("/tmp/shot.png", nil))
        }
        let stale = await send(.interrupt, upload: true)
        XCTAssertNotNil(stale)
        XCTAssertEqual(requests.count, 3)
        record("active-1")
        let queued = await send(.followUp, upload: true)
        XCTAssertNil(queued)
        record(nil)
        let legacy = await send(.interrupt)
        XCTAssertNil(legacy)
        record("")
        let empty = await send(.interrupt)
        XCTAssertNil(empty)
        XCTAssertEqual(requests.compactMap { $0["delivery"] as? String },
                       ["interrupt", "follow_up", "interrupt", "follow_up", "interrupt", "interrupt"])
        XCTAssertEqual(requests.map { $0["expected_turn_id"] as? String },
                       ["active-1", nil, "active-1", nil, nil, nil])
        XCTAssertEqual(requests.filter { $0.keys.contains("expected_turn_id") }.count, 2)
    }

    func testExplicitInterruptKeepsTurnCapturedBeforeScrollCallback() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9402)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9402, agentKind: "pi"))
        store.isConnected = { _ in true }
        store.requestAsync = { _, _, _, _ in XCTFail("A stale action reached the replacement turn") }
        func record(_ turn: String) {
            store.recordAcpState(host: testHost, payload: [
                "pane": 9402, "agent": "pi", "session_id": "same",
                "turn_active": true, "turn_id": turn
            ])
        }
        record("before")
        let model = AgentChatPaneViewModel(pane: pane, store: store)
        model.composerDraft.draftText = "Only interrupt the original turn"
        XCTAssertTrue(model.submitAcpDraft(delivery: .interrupt, store: store) { record("after") })
        XCTAssertEqual(model.composerDraft.draftText, "Only interrupt the original turn")
        XCTAssertFalse(model.composerDraft.sendingAcp)
    }

    func testInterruptUploadAllowsHistoryAndPrefersTurnIdentity() async {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9402)
        let image = AgentPendingAttachment(filename: "shot.png", mimeType: "image/png",
                                           imageData: Data([1]), byteCount: 1)
        store.isConnected = { _ in true }
        store.connectionEpoch = { _ in 1 }
        var sends = 0
        store.requestAsync = { _, _, _, complete in
            sends += 1
            complete(["Text": "{}"])
        }
        for (turn, seq, allowed) in [(nil as String?, 1, true), ("active", 1, true),
                                     ("active", 101, true), (nil, 101, false)] {
            var payload: [String: Any] = ["pane": 9402, "agent": "pi", "session_id": "same",
                                          "turn_active": true, "supports_steering": true]
            payload["turn_id"] = turn
            store.recordAcpState(host: testHost, payload: payload)
            let stream = store.stream(for: pane)
            stream.applySnapshot(.init(pane: 9402, supported: true, agentKind: "pi", sessionId: "same",
                items: [AgentItem(seq: 100, kind: .assistant(text: "working"))], totalItems: 100), prepend: false)
            store.writeTempFileAsync = { _, _, _, done in
                stream.applySnapshot(.init(pane: 9402, supported: true, agentKind: "pi", sessionId: "same",
                    items: [AgentItem(seq: UInt64(seq), kind: .user(text: "prompt"))], totalItems: 101), prepend: true)
                done(("/tmp/shot.png", nil))
            }
            let error: String? = await withCheckedContinuation { continuation in
                store.steerAcpPrompt(pane: pane, text: "test", attachments: [image], delivery: .interrupt) {
                    continuation.resume(returning: $0)
                }
            }
            XCTAssertEqual(error == nil, allowed)
            store.clearPane(pane)
        }
        XCTAssertEqual(sends, 3)
    }

    func testInterruptUploadDoesNotCrossTurnsInSameSession() async {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9402)
        let image = AgentPendingAttachment(filename: "shot.png", mimeType: "image/png",
                                           imageData: Data([1]), byteCount: 1)
        store.isConnected = { _ in true }
        store.connectionEpoch = { _ in 1 }
        var sends = 0
        store.requestAsync = { _, _, _, complete in
            sends += 1
            complete(["Text": "{}"])
        }
        func record(_ active: Bool, queued: Int = 0) {
            store.recordAcpState(host: testHost, payload: [
                "pane": 9402, "agent": "pi", "session_id": "same", "turn_active": active,
                "queue_count": queued, "supports_steering": true
            ])
        }
        for (delivery, transition, allowed) in [(AcpPromptDelivery.interrupt, "idle", false),
                                                 (.interrupt, "drain", false), (.interrupt, "user", false),
                                                 (.interrupt, "same", true),
                                                 (.followUp, "idle", true)] {
            record(true, queued: 1)
            store.writeTempFileAsync = { _, _, _, done in
                if transition == "idle" { record(false) }
                if transition == "user" {
                    store.stream(for: pane).applySnapshot(.init(
                        pane: 9402, supported: true, agentKind: "pi", sessionId: "same",
                        items: [AgentItem(seq: 6, kind: .user(text: "Queued"))], totalItems: 1
                    ), prepend: false)
                }
                record(true, queued: transition == "drain" ? 0 : 1)
                done(("/tmp/shot.png", nil))
            }
            let error: String? = await withCheckedContinuation { continuation in
                store.steerAcpPrompt(pane: pane, text: "test", attachments: [image], delivery: delivery) {
                    continuation.resume(returning: $0)
                }
            }
            XCTAssertEqual(error == nil, allowed, transition)
        }
        XCTAssertEqual(sends, 2)
    }

    func testAcpUploadRequiresSameOpenSessionAtDispatch() async throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9402)
        let image = AgentPendingAttachment(filename: "shot.png", mimeType: "image/png",
                                           imageData: Data([1]), byteCount: 1)
        store.isConnected = { _ in true }
        store.connectionEpoch = { _ in 1 }
        var methods: [String] = []
        store.requestAsync = { request, _, _, complete in
            let ext = (request as? [String: Any])?["Ext"] as? [String: Any]
            methods.append(ext?["method"] as? String ?? "unexpected request")
            complete(["Text": "{}"])
        }
        func record(_ id: String, closed: Bool = false) {
            store.recordAcpState(host: testHost, payload: [
                "pane": 9402, "agent": "pi", "session_id": id, "closed": closed
            ])
        }
        record("")
        var rejected = false
        store.steerAcpPrompt(pane: pane, text: "test", attachments: [image]) { rejected = $0 != nil }
        XCTAssertTrue(rejected)
        for (next, closed) in [("", false), ("other", false), ("same", true), ("same", false)] {
            // Returning to an earlier session requires a real transition, not a replay.
            store.notePaneInfoUpdated(try makePaneInfo(id: 9402, agentKind: "pi", sessionId: "same"))
            record("same")
            XCTAssertEqual(store.acpState(for: pane)?.sessionId, "same")
            store.writeTempFileAsync = { _, _, _, done in
                record(next, closed: closed)
                done(("/tmp/shot.png", nil))
            }
            let error: String? = await withCheckedContinuation { continuation in
                store.steerAcpPrompt(pane: pane, text: "test", attachments: [image]) {
                    continuation.resume(returning: $0)
                }
            }
            XCTAssertEqual(error == nil, next == "same" && !closed)
            if next == "other" {
                store.notePaneInfoUpdated(try makePaneInfo(id: 9402, agentKind: "pi", sessionId: next))
                record("same")
                XCTAssertEqual(store.acpState(for: pane)?.sessionId, next)
            }
        }
        // Each confirmed resume reads current controls. Only the final upload
        // keeps its original session from preparation through submission.
        XCTAssertEqual(methods, ["acp.state", "acp.state", "acp.steer"])
    }

    func testQueueMoveKeepsIdentityAttachmentsAndPause() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9403)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9403))
        let image = AgentPendingAttachment(filename: "shot.png", mimeType: "image/png", byteCount: 1)
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "A", attachments: []))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "B", attachments: [image]))
        store.pauseQueue(for: pane, reason: .user)
        let id = try XCTUnwrap(store.promptQueue(for: pane).items.last?.id)
        store.moveQueuedPrompt(id: id, direction: .up, for: pane)
        store.moveQueuedPrompt(id: id, direction: .up, for: pane)
        store.moveQueuedPrompt(id: UUID(), direction: .down, for: pane)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["B", "A"])
        XCTAssertEqual(store.promptQueue(for: pane).first?.attachments, [image])
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        store.moveQueuedPrompt(id: id, direction: .down, for: pane)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["A", "B"])
    }

    func testFinishingQueueEditDuringCodexBindingWaitsForReadiness() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9401)
        store.isConnected = { _ in true }
        var sends = 0
        store.requestAsync = { _, _, _, complete in
            sends += 1
            complete(["AgentPrompt": "Submitted"])
        }
        store.notePaneInfoUpdated(try makePaneInfo(id: 9401, agentKind: "codex", status: "Idle", sessionId: nil))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "Later", attachments: []))
        store.setEditingQueuedPrompt(true, for: pane)
        var bound = try makePaneInfo(id: 9401, agentKind: "codex", status: "Idle")
        bound.agent?.hooked = true
        store.notePaneInfoUpdated(bound)
        store.setEditingQueuedPrompt(false, for: pane)
        XCTAssertEqual(sends, 0)
        XCTAssertEqual(store.promptQueue(for: pane).first?.text, "Later")
        bound.agent?.status = .working
        store.notePaneInfoUpdated(bound)
        bound.agent?.status = .idle
        store.notePaneInfoUpdated(bound)
        XCTAssertEqual(sends, 1)
    }

    func testCodexFirstSessionBindingDoesNotDrainBeforePromptSubmit() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9401)
        store.isConnected = { _ in true }
        var requests: [String] = []
        var pending = false
        store.requestAsync = { object, _, _, complete in
            let request = (object as? [String: Any])?["AgentPrompt"] as? [String: Any]
            XCTAssertEqual(request?["wait"] as? Bool, false)
            requests.append(request?["text"] as? String ?? "")
            if pending {
                complete(["error": "a prompt is already pending"])
            } else {
                pending = true
                complete(["AgentPrompt": "Submitted"])
            }
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9401, agentKind: "codex", sessionId: nil))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "First", attachments: []))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "Next", attachments: []))
        let next = try XCTUnwrap(store.promptQueue(for: pane).items.last)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9401, agentKind: "codex", status: "Idle", sessionId: nil))
        XCTAssertEqual(requests, ["First"])

        var bound = try makePaneInfo(id: 9401, agentKind: "codex", status: "Idle", sessionId: "first")
        bound.agent?.hooked = true
        store.notePaneInfoUpdated(bound)
        XCTAssertEqual(store.promptQueue(for: pane).boundSessionId, "first")
        bound.agent?.topic = "New session"
        store.notePaneInfoUpdated(bound)
        XCTAssertEqual(requests, ["First"])
        XCTAssertEqual(store.promptQueue(for: pane).items, [next])
        XCTAssertFalse(store.promptQueue(for: pane).isPaused)

        bound.agent?.status = .working
        store.notePaneInfoUpdated(bound)
        XCTAssertEqual(requests, ["First"])
        pending = false
        bound.agent?.status = .idle
        store.notePaneInfoUpdated(bound)
        XCTAssertEqual(requests, ["First", "Next"])
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)
    }

    func testCodexFirstBindingStillRejectsReplacementAndAllowsUnhookedCompletion() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9401)
        store.isConnected = { _ in true }
        var sends = 0
        store.requestAsync = { _, _, _, complete in
            sends += 1
            complete(["AgentPrompt": "Submitted"])
        }
        let idle = try makePaneInfo(id: 9401, agentKind: "codex", status: "Idle", sessionId: nil)
        store.notePaneInfoUpdated(idle)
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "Original", attachments: []))
        store.reconcileQueueSession(for: pane, agentKind: "codex", sessionId: "first")
        var bound = idle
        bound.agent?.hooked = true
        bound.agent?.sessionId = "first"
        store.notePaneInfoUpdated(bound)
        XCTAssertEqual(store.promptQueue(for: pane).first?.text, "Original")
        bound.agent?.sessionId = "replacement"
        store.notePaneInfoUpdated(bound)
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)
        XCTAssertEqual(sends, 0)

        store.clearPane(pane)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9401, agentKind: "codex", sessionId: nil))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "No hooks", attachments: []))
        store.notePaneInfoUpdated(idle)
        XCTAssertEqual(sends, 1)
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)
    }

    func testDoneAcknowledgementDoesNotDrainChatButCoalescedCompletionDoes() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9401)
        store.isConnected = { _ in true }
        var sends = 0
        store.requestAsync = { _, _, _, complete in
            sends += 1
            complete(["AgentPrompt": "Submitted"])
        }
        var info = try makePaneInfo(id: 9401, agentKind: "codex")
        info.agent?.hooked = true
        store.notePaneInfoUpdated(info)
        for text in ["First", "Next", "Last"] {
            XCTAssertTrue(store.queuePrompt(pane: pane, text: text, attachments: []))
        }
        info.agent?.status = .done
        info.agent?.turns = 1
        store.notePaneInfoUpdated(info)
        XCTAssertEqual(sends, 1)
        store.setEditingQueuedPrompt(true, for: pane)
        info.agent?.status = .idle
        store.notePaneInfoUpdated(info)
        store.setEditingQueuedPrompt(false, for: pane)
        XCTAssertEqual(sends, 1)
        XCTAssertEqual(store.promptQueue(for: pane).first?.text, "Next")
        info.agent?.turns = 2
        store.notePaneInfoUpdated(info)
        XCTAssertEqual(sends, 2)
        info.agent?.status = .done
        info.agent?.turns = 3
        store.notePaneInfoUpdated(info)
        XCTAssertEqual(sends, 3)
    }

    func testDiffQueueDistinguishesDoneAcknowledgementFromCoalescedCompletion() throws {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey(testHost, 9401)
        var info = try makePaneInfo(id: 9401, agentKind: "codex")
        info.agent?.hooked = true
        queue.agentForPane = { _ in info.agent }
        queue.isConnected = { _ in true }
        var sent: [String] = []
        queue.submitPrompt = { _, text, _, complete in
            sent.append(text)
            complete(.success(()))
        }
        for text in ["First", "Next", "Last", "Final"] {
            queue.enqueueOrSend(pane: pane, locationLabel: "File", promptText: text, singleLineFallback: text)
        }
        info.agent?.status = .done
        info.agent?.turns = 1
        queue.handlePaneInfoUpdated(info)
        XCTAssertEqual(sent, ["First"])
        info.agent?.status = .idle
        queue.handlePaneInfoUpdated(info)
        XCTAssertEqual(sent, ["First"])
        info.agent?.turns = 2
        queue.handlePaneInfoUpdated(info)
        XCTAssertEqual(sent, ["First", "Next"])
        queue.handlePaneInfoUpdated(info)
        XCTAssertEqual(sent, ["First", "Next"])
        info.agent?.status = .done
        info.agent?.turns = 3
        queue.handlePaneInfoUpdated(info)
        XCTAssertEqual(sent, ["First", "Next", "Last"])
        info.agent?.turns = 4
        queue.handlePaneInfoUpdated(info)
        XCTAssertEqual(sent, ["First", "Next", "Last", "Final"])
    }

    func testRepeatedReadyMetadataDrainsOnlyAfterAnotherTurnOrPermissionClear() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9401)
        store.isConnected = { _ in true }
        var sends = 0
        store.requestAsync = { _, _, _, complete in
            sends += 1
            complete(["AgentPrompt": "Submitted"])
        }
        for status in ["Idle", "Done"] {
            store.clearPane(pane)
            sends = 0
            store.notePaneInfoUpdated(try makePaneInfo(id: 9401, agentKind: "codex"))
            for text in ["A", "B", "C"] {
                XCTAssertTrue(store.queuePrompt(pane: pane, text: text, attachments: []))
            }
            var ready = try makePaneInfo(id: 9401, agentKind: "codex", status: status)
            ready.agent?.hooked = true
            ready.agent?.turns = 1
            store.notePaneInfoUpdated(ready)
            XCTAssertEqual(sends, 1)
            ready.agent?.topic = "Updated topic"
            store.notePaneInfoUpdated(ready)
            XCTAssertEqual(sends, 1, status)
            ready.agent?.turns = 2
            store.notePaneInfoUpdated(ready)
            XCTAssertEqual(sends, 2, status)
            ready.agent?.permission = 77
            store.notePaneInfoUpdated(ready)
            XCTAssertEqual(sends, 2, status)
            ready.agent?.permission = nil
            store.notePaneInfoUpdated(ready)
            XCTAssertEqual(sends, 3, status)
        }
    }

    func testMultiItemQueueEnforcesFIFOAndCapAt8() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9401)
        var submitted: [String] = []

        store.isConnected = { _ in true }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submitted.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9401, status: "Working"))

        for i in 1...AgentPanePromptQueue.maxItems {
            XCTAssertTrue(store.queuePrompt(pane: pane, text: "Follow-up \(i)", attachments: []))
        }
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 8)
        XCTAssertTrue(store.promptQueue(for: pane).isFull)
        XCTAssertEqual(store.queuedPrompts[pane]?.text, "Follow-up 1", "Backwards-compatible queuedPrompts must expose queue.first")
        XCTAssertEqual(store.paneState(for: pane).queuedPrompt?.text, "Follow-up 1")

        XCTAssertFalse(store.queuePrompt(pane: pane, text: "Follow-up 9", attachments: []))
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 8)

        let vm = AgentChatPaneViewModel(pane: pane, store: store)
        vm.composerDraft.draftText = "Overflow prompt"
        XCTAssertFalse(vm.submitDraftIfAllowed(store: store))
        XCTAssertEqual(vm.composerDraft.draftText, "Overflow prompt")
        XCTAssertNotNil(vm.composerDraft.composerBannerError)

        store.notePaneInfoUpdated(try makePaneInfo(id: 9401, status: "Idle"))
        XCTAssertEqual(submitted, ["Follow-up 1"])
        XCTAssertEqual(store.promptQueue(for: pane).items.first?.text, "Follow-up 2")

        store.notePaneInfoUpdated(try makePaneInfo(id: 9401, status: "Done"))
        XCTAssertEqual(submitted, ["Follow-up 1", "Follow-up 2"])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 6)
    }

    func testMultiItemQueueInlineEditRemoveAndSendNowPromote() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9402)
        var submitted: [String] = []

        store.isConnected = { _ in true }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submitted.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9402, status: "Working"))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "First", attachments: []))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "Second", attachments: []))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "Third", attachments: []))

        let items = store.promptQueue(for: pane).items
        XCTAssertEqual(items.map(\.text), ["First", "Second", "Third"])

        XCTAssertFalse(store.updateQueuedPrompt(id: items[1].id, text: "   \n  ", for: pane))
        XCTAssertTrue(store.updateQueuedPrompt(id: items[1].id, text: "Second (edited)", for: pane))
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["First", "Second (edited)", "Third"])
        XCTAssertEqual(store.promptQueue(for: pane).items[1].id, items[1].id)

        store.removeQueuedPrompt(id: items[0].id, for: pane)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Second (edited)", "Third"])

        // Pause before reporting daemon-valid Idle state so auto-drain does not fire, then test Send Now.
        store.pauseQueue(for: pane, reason: .user)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9402, status: "Idle"))
        XCTAssertTrue(submitted.isEmpty)

        let thirdID = store.promptQueue(for: pane).items[1].id
        var sendResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane, id: thirdID) { sendResult = $0 }
        XCTAssertEqual(try sendResult?.get(), .submitted)
        XCTAssertEqual(submitted, ["Third"])
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Second (edited)"])
    }

    func testSendNowDefinitiveBusyRejectionRestoresOriginalFIFOOrder() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9406)

        store.isConnected = { _ in true }
        store.requestAsync = { _, _, _, completion in
            completion(["error": "the agent is working"])
        }

        // Pane appears Idle locally (paused so no auto-drain), then daemon races with a definite busy rejection.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Working"))
        store.queuePrompt(pane: pane, text: "First item", attachments: [])
        store.queuePrompt(pane: pane, text: "Second item", attachments: [])
        store.queuePrompt(pane: pane, text: "Third item", attachments: [])
        store.pauseQueue(for: pane, reason: .user)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Idle"))

        let secondID = store.promptQueue(for: pane).items[1].id
        var sendResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane, id: secondID) { sendResult = $0 }

        if case .failure(let err) = sendResult {
            XCTAssertEqual(err.disposition, .definiteRejection)
        } else {
            XCTFail("Expected busy rejection")
        }
        XCTAssertEqual(
            store.promptQueue(for: pane).items.map(\.text),
            ["First item", "Second item", "Third item"],
            "Definitive Send Now rejection must restore the item in its original FIFO position"
        )
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
    }

    func testSendNowRejectedMiddleItemRestoresAheadOfNewerDraftsWhenNeighborsRemoved() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9406)

        @MainActor final class HoldState {
            var heldCompletion: (@MainActor @Sendable (Any?) -> Void)?
        }
        let state = HoldState()

        store.isConnected = { _ in true }
        store.requestAsync = { _, _, _, completion in
            state.heldCompletion = completion
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Working"))
        store.queuePrompt(pane: pane, text: "A", attachments: [])
        store.queuePrompt(pane: pane, text: "B", attachments: [])
        store.queuePrompt(pane: pane, text: "C", attachments: [])
        store.pauseQueue(for: pane, reason: .user)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Idle"))

        let items = store.promptQueue(for: pane).items
        store.sendQueuedPromptNow(pane: pane, id: items[1].id)
        XCTAssertNotNil(state.heldCompletion)

        // While B is in-flight, user removes both neighbors A and C, then appends a newer draft D.
        store.removeQueuedPrompt(id: items[0].id, for: pane)
        store.removeQueuedPrompt(id: items[2].id, for: pane)
        store.queuePrompt(pane: pane, text: "D", attachments: [])
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["D"])

        // B is definitively rejected -> must restore at index 0 ahead of newer draft D.
        state.heldCompletion?(["error": "the agent is working"])
        XCTAssertEqual(
            store.promptQueue(for: pane).items.map(\.text),
            ["B", "D"],
            "Rejected follow-up with no surviving neighbors must restore ahead of drafts queued later"
        )
    }

    func testQueueSuspendsAutoDispatchDuringInlineEditWithoutClobberingPauseReason() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9406)
        var submitted: [String] = []

        store.isConnected = { _ in true }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submitted.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Working"))
        store.queuePrompt(pane: pane, text: "Original text", attachments: [])
        let itemID = try XCTUnwrap(store.promptQueue(for: pane).items.first?.id)

        // 1. Start inline editing on an unpaused queue, then agent becomes Idle before Save.
        store.setEditingQueuedPrompt(true, for: pane)
        XCTAssertFalse(store.promptQueue(for: pane).isPaused)
        XCTAssertNil(store.promptQueue(for: pane).pauseReason)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Idle"))
        XCTAssertTrue(submitted.isEmpty, "Queue must not auto-send while an item is being edited")
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)
        XCTAssertFalse(store.promptQueue(for: pane).isPaused)
        XCTAssertNil(store.promptQueue(for: pane).pauseReason)

        // Save edited text and release edit hold -> dispatches edited text!
        XCTAssertTrue(store.updateQueuedPrompt(id: itemID, text: "Updated text", for: pane))
        store.setEditingQueuedPrompt(false, for: pane)
        XCTAssertEqual(submitted, ["Updated text"])

        // 2. Inline editing on an already paused queue (.turnError) preserves pauseReason and does NOT dispatch on finish.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Working"))
        store.queuePrompt(pane: pane, text: "Paused item", attachments: [])
        let pausedID = try XCTUnwrap(store.promptQueue(for: pane).items.first?.id)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Error"))
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .turnError)

        store.setEditingQueuedPrompt(true, for: pane)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Idle"))
        XCTAssertTrue(store.updateQueuedPrompt(id: pausedID, text: "Paused item edited", for: pane))
        store.setEditingQueuedPrompt(false, for: pane)
        XCTAssertEqual(submitted, ["Updated text"], "Ending inline edit on a paused queue must not auto-dispatch")
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .turnError)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Paused item edited"])
    }

    func testPauseDuringInFlightSendDoesNotDiscardDefinitivelyRejectedPrompt() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9407)
        var heldCompletion: (@MainActor @Sendable (Any?) -> Void)?

        store.isConnected = { _ in true }
        store.requestAsync = { _, _, _, completion in
            heldCompletion = completion
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9407, status: "Working"))
        store.queuePrompt(pane: pane, text: "Head prompt", attachments: [])
        store.queuePrompt(pane: pane, text: "Second prompt", attachments: [])

        // Idle starts draining "Head prompt" (held in flight).
        store.notePaneInfoUpdated(try makePaneInfo(id: 9407, status: "Idle"))
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Second prompt"])

        // User pauses while Head prompt is still in flight.
        store.pauseQueue(for: pane, reason: .user)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .user)

        // Daemon definitively rejects the held send -> Head prompt is restored and .user pause reason preserved.
        heldCompletion?(["error": "the agent is working"])
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Head prompt", "Second prompt"])
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .user)
    }

    func testInFlightSlotReservationPreventsDroppingRejectedHeadOnFullQueue() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9407)
        var heldCompletion: (@MainActor @Sendable (Any?) -> Void)?

        store.isConnected = { _ in true }
        store.requestAsync = { _, _, _, completion in
            heldCompletion = completion
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9407, status: "Working"))
        for i in 1...AgentPanePromptQueue.maxItems {
            XCTAssertTrue(store.queuePrompt(pane: pane, text: "Item \(i)", attachments: []))
        }

        // Idle starts draining Item 1 (7 waiting + 1 reserved = 8).
        store.notePaneInfoUpdated(try makePaneInfo(id: 9407, status: "Idle"))
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 7)
        XCTAssertEqual(store.promptQueue(for: pane).reservedInFlightCount, 1)
        XCTAssertTrue(store.promptQueue(for: pane).isFull)

        // Enqueuing a 9th item while Item 1 is in flight must be rejected.
        XCTAssertFalse(store.queuePrompt(pane: pane, text: "Item 9", attachments: []))

        // Definitive rejection restores Item 1 back to index 0 without dropping it.
        heldCompletion?(["error": "the agent is working"])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 8)
        XCTAssertEqual(store.promptQueue(for: pane).items.first?.text, "Item 1")
        XCTAssertEqual(store.promptQueue(for: pane).reservedInFlightCount, 0)
    }

    func testSessionSwitchDuringAttachmentMaterializationCancelsInFlightLastQueuedItem() async throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9408)
        @MainActor final class UploadGateState {
            var requestCount = 0
            var heldUploadCompletion: (@MainActor @Sendable ((path: String?, error: String?)) -> Void)?
            var uploadStartedCont: CheckedContinuation<Void, Never>?
        }
        let state = UploadGateState()

        store.isConnected = { _ in true }
        store.writeTempFileAsync = { _, _, _, completion in
            state.heldUploadCompletion = completion
            state.uploadStartedCont?.resume()
            state.uploadStartedCont = nil
        }
        store.requestAsync = { _, _, _, completion in
            state.requestCount += 1
            completion(["AgentPrompt": "Submitted"])
        }

        let pngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
        let pngData = try XCTUnwrap(Data(base64Encoded: pngBase64))
        let att = AgentPendingAttachment(filename: "shot.png", mimeType: "image/png", imageData: pngData, byteCount: UInt64(pngData.count))

        store.notePaneInfoUpdated(try makePaneInfo(id: 9408, agentKind: "claude", status: "Working", sessionId: "sess-old"))
        XCTAssertTrue(store.queuePrompt(pane: pane, text: "For old session", attachments: [att]))

        // Idle pops the last queued item and starts remote attachment upload; wait deterministically via continuation.
        let idleInfo = try makePaneInfo(id: 9408, agentKind: "claude", status: "Idle", sessionId: "sess-old")
        await withCheckedContinuation { cont in
            state.uploadStartedCont = cont
            store.notePaneInfoUpdated(idleInfo)
            if !store.drainInFlight.contains(pane) {
                state.uploadStartedCont = nil
                cont.resume()
            }
        }
        let finishUpload = try XCTUnwrap(state.heldUploadCompletion)

        // Confirmed session switch happens while attachment upload is still in flight!
        store.notePaneInfoUpdated(try makePaneInfo(id: 9408, agentKind: "claude", status: "Idle", sessionId: "sess-new"))

        // Upload finishes -> preflight validity check aborts BEFORE hitting daemon requestAsync!
        finishUpload((path: "/tmp/remote-shot.png", error: nil))
        XCTAssertEqual(state.requestCount, 0, "Prompt bound to old session must never be transmitted to new session")
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)
    }

    func testSameEpochLostAcknowledgementDoesNotReinsertUncertainPromptIntoFIFO() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9406)

        @MainActor final class TimeoutCaseState {
            var submitted: [String] = []
            var nextReply: Any? = nil
        }
        let state = TimeoutCaseState()

        store.isConnected = { _ in true }
        store.connectionEpoch = { _ in 5 }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                state.submitted.append(text)
                completion(state.nextReply)
                return
            }
            completion(nil)
        }

        let ambiguousReplies: [(String, Any?)] = [
            ("nil timeout", nil),
            ("daemon timeout", ["error": "thurmd did not answer in time"]),
            ("direct host timeout", ["error": "the host did not answer in time"]),
            ("connection lost", ["error": "connection to thurmd lost"]),
            ("unreadable answer", ["error": "the daemon's answer could not be read"]),
        ]

        for (label, reply) in ambiguousReplies {
            store.clearPane(pane)
            state.submitted.removeAll()
            state.nextReply = reply

            store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Working"))
            store.queuePrompt(pane: pane, text: "First timed-out prompt", attachments: [])
            store.queuePrompt(pane: pane, text: "Second untouched prompt", attachments: [])

            store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Idle"))
            XCTAssertEqual(state.submitted, ["First timed-out prompt"], "Expected single submit for \(label)")
            XCTAssertEqual(
                store.promptQueue(for: pane).items.map(\.text),
                ["Second untouched prompt"],
                "Uncertain prompt (\(label)) must NOT be re-inserted into the resumable FIFO"
            )
            XCTAssertTrue(store.promptQueue(for: pane).isPaused, "Queue must pause after \(label)")
            XCTAssertNotNil(store.promptQueue(for: pane).unconfirmedDeliveryMessage, "Notice must be shown for \(label)")
        }
    }

    func testSendNowRequiresFreshEpochPaneMetadataAndReconcilesIdentityBeforeDequeuing() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9404)

        @MainActor final class ReconnectState {
            var epoch = 1
            var connected = true
            var submitted: [String] = []
        }
        let state = ReconnectState()

        store.isConnected = { _ in state.connected }
        store.connectionEpoch = { _ in state.epoch }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                state.submitted.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Working", sessionId: "sess-1"))
        store.queuePrompt(pane: pane, text: "Retained follow-up", attachments: [])

        // Disconnect and reconnect BEFORE fresh PaneInfo arrives.
        state.connected = false
        state.epoch += 1
        store.clearHost(testHost)
        state.connected = true

        XCTAssertFalse(store.canSendQueuedPromptNow(for: pane), "Send Now must be disabled until fresh current-epoch PaneInfo arrives")
        var preRefreshResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane) { preRefreshResult = $0 }
        if case .failure = preRefreshResult {} else { XCTFail("Send Now before fresh PaneInfo must fail") }
        XCTAssertTrue(state.submitted.isEmpty)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Retained follow-up"])

        // Fresh PaneInfo reports Working -> Send Now remains blocked without mutating queue.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Working", sessionId: "sess-1"))
        XCTAssertFalse(store.canSendQueuedPromptNow(for: pane))
        var busyResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane) { busyResult = $0 }
        if case .failure = busyResult {} else { XCTFail("Send Now while Working must fail without dequeuing") }
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Retained follow-up"])

        // Fresh PaneInfo reports Idle on the SAME session -> Send Now becomes eligible and succeeds.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Idle", sessionId: "sess-1"))
        XCTAssertTrue(store.canSendQueuedPromptNow(for: pane))
        var okResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane) { okResult = $0 }
        XCTAssertEqual(try okResult?.get(), .submitted)
        XCTAssertEqual(state.submitted, ["Retained follow-up"])
    }

    func testInlineEditGuardSurvivesDisconnectAndBlocksResumeUntilEditEnds() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9406)

        @MainActor final class EditReconnectState {
            var epoch = 1
            var connected = true
            var submitted: [String] = []
        }
        let state = EditReconnectState()

        store.isConnected = { _ in state.connected }
        store.connectionEpoch = { _ in state.epoch }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                state.submitted.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Working", sessionId: "sess-1"))
        store.queuePrompt(pane: pane, text: "Original text", attachments: [])
        let itemID = try XCTUnwrap(store.promptQueue(for: pane).items.first?.id)

        // Begin inline editing, then disconnect.
        store.setEditingQueuedPrompt(true, for: pane)
        state.connected = false
        state.epoch += 1
        store.clearHost(testHost)
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)

        // Reconnect, feed fresh Idle metadata, and click Resume while editor is still open.
        state.connected = true
        store.notePaneInfoUpdated(try makePaneInfo(id: 9406, status: "Idle", sessionId: "sess-1"))
        store.resumeQueue(for: pane)
        XCTAssertTrue(state.submitted.isEmpty, "Resume must not dispatch old text while inline editor is still open")
        XCTAssertFalse(store.canSendQueuedPromptNow(for: pane))

        // Save new text and close editor -> new saved text is dispatched!
        XCTAssertTrue(store.updateQueuedPrompt(id: itemID, text: "Edited after reconnect", for: pane))
        store.setEditingQueuedPrompt(false, for: pane)
        XCTAssertEqual(state.submitted, ["Edited after reconnect"])
    }

    func testDisconnectDuringAttachmentPreparationRestoresQueuedPromptPausedWithoutSubmitting() async throws {
        let store = AgentStreamStore.shared
        let remoteHost = HostId("remote-box-\(UUID().uuidString)")
        let pane = PaneKey(remoteHost, 9408)
        defer {
            store.clearPane(pane)
            store.noteHostResynced(remoteHost)
        }

        @MainActor final class PrepState {
            var epoch = 1
            var connected = true
            var submittedPrompts: [String] = []
            var heldUploadCompletion: (@MainActor @Sendable ((path: String?, error: String?)) -> Void)?
            var uploadStartedCont: CheckedContinuation<Void, Never>?
        }
        let state = PrepState()

        store.isConnected = { _ in state.connected }
        store.connectionEpoch = { _ in state.epoch }
        store.writeTempFileAsync = { _, _, _, completion in
            state.heldUploadCompletion = completion
            state.uploadStartedCont?.resume()
            state.uploadStartedCont = nil
        }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                state.submittedPrompts.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }

        let pngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
        let pngData = try XCTUnwrap(Data(base64Encoded: pngBase64))
        let attachment = AgentPendingAttachment(filename: "shot.png", mimeType: "image/png", imageData: pngData, byteCount: UInt64(pngData.count))

        store.notePaneInfoUpdated(try makePaneInfo(host: remoteHost, id: 9408, status: "Working", sessionId: "sess-r1"))
        store.queuePrompt(pane: pane, text: "With screenshot", attachments: [attachment])
        store.queuePrompt(pane: pane, text: "Follow-up two", attachments: [])

        // Idle begins draining head -> wait deterministically for remote attachment upload to start before AgentPrompt is issued.
        let idleInfo = try makePaneInfo(host: remoteHost, id: 9408, status: "Idle", sessionId: "sess-r1")
        await withCheckedContinuation { cont in
            state.uploadStartedCont = cont
            store.notePaneInfoUpdated(idleInfo)
            if !store.drainInFlight.contains(pane) {
                state.uploadStartedCont = nil
                cont.resume()
            }
        }
        XCTAssertNotNil(state.heldUploadCompletion)
        XCTAssertTrue(state.submittedPrompts.isEmpty)

        // Disconnect via Core while attachment preparation is still in-flight.
        state.connected = false
        state.epoch += 1
        Core.shared.disconnect(remoteHost)

        // Item known not to have been submitted must be restored to FIFO and paused.
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["With screenshot", "Follow-up two"])
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .disconnected)

        // Late upload completion must NOT issue AgentPrompt or duplicate the item.
        state.heldUploadCompletion?((path: "/tmp/remote/shot.png", error: nil))
        XCTAssertTrue(state.submittedPrompts.isEmpty)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["With screenshot", "Follow-up two"])
    }

    func testMultiItemQueuePauseResumeAndAutoPauseOnErrorAndInterrupt() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9403)
        var submitted: [String] = []

        store.isConnected = { _ in true }
        store.hasCapability = { _, cap in cap == "agent-interrupt" }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submitted.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            if let dict = obj as? [String: Any], dict["InterruptAgent"] != nil {
                completion(["Ok": NSNull()])
                return
            }
            completion(nil)
        }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Working"))
        store.queuePrompt(pane: pane, text: "Step A", attachments: [])
        store.queuePrompt(pane: pane, text: "Step B", attachments: [])

        store.pauseQueue(for: pane, reason: .user)
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Idle"))
        XCTAssertTrue(submitted.isEmpty)

        store.resumeQueue(for: pane)
        XCTAssertEqual(submitted, ["Step A"])
        XCTAssertFalse(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Step B"])

        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Error"))
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .turnError)

        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Idle"))
        XCTAssertEqual(submitted, ["Step A"])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)

        store.queuePrompt(pane: pane, text: "Step C", attachments: [])
        store.notePaneInfoUpdated(try makePaneInfo(id: 9403, status: "Working"))
        store.resumeQueue(for: pane)
        XCTAssertFalse(store.promptQueue(for: pane).isPaused)
        store.interruptAgent(pane: pane)
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .interrupted)
    }

    func testMultiItemQueuePausesOnDisconnectRequiresFreshEpochForResumeAndRejectsOfflineSendNow() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9404)
        var epoch = 1
        var connected = true
        var submitted: [String] = []
        var heldCompletion: (@MainActor @Sendable (Any?) -> Void)?

        store.isConnected = { _ in connected }
        store.connectionEpoch = { _ in epoch }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submitted.append(text)
                if text == "Uncertain in-flight" {
                    heldCompletion = completion
                } else {
                    completion(["AgentPrompt": "Submitted"])
                }
                return
            }
            completion(nil)
        }

        let workingInfo = try makePaneInfo(id: 9404, status: "Working", sessionId: "sess-1")
        SessionManager.shared.panes[pane] = try makePaneInfo(id: 9404, status: "Idle", sessionId: "sess-1")
        store.notePaneInfoUpdated(workingInfo)
        store.queuePrompt(pane: pane, text: "Uncertain in-flight", attachments: [])
        store.queuePrompt(pane: pane, text: "Remaining follow-up", attachments: [])

        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Idle", sessionId: "sess-1"))
        XCTAssertEqual(submitted, ["Uncertain in-flight"])
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Remaining follow-up"])

        // Disconnect via Core.shared.disconnect (also covers supervisor-driven remote disconnects).
        connected = false
        epoch += 1
        Core.shared.disconnect(testHost)

        // Late callback from pre-disconnect send must NOT re-insert uncertain prompt.
        heldCompletion?(["error": "connection reset"])

        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .disconnected)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Remaining follow-up"])

        // Offline Resume and offline Send Now must leave queue paused and items completely intact.
        XCTAssertFalse(store.canResumeQueue(for: pane))
        store.resumeQueue(for: pane)
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .disconnected)
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Remaining follow-up"])

        var offlineSendResult: Result<AgentPromptSubmitOutcome, AgentStoreError>?
        store.sendQueuedPromptNow(pane: pane) { offlineSendResult = $0 }
        if case .failure = offlineSendResult {} else { XCTFail("Offline Send Now must fail") }
        XCTAssertEqual(store.promptQueue(for: pane).items.map(\.text), ["Remaining follow-up"])

        // Reconnect BEFORE fresh PaneInfo arrives -> resumeQueue still waits for fresh metadata!
        connected = true
        XCTAssertFalse(store.canResumeQueue(for: pane))
        store.resumeQueue(for: pane)
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(submitted, ["Uncertain in-flight"])

        // Fresh PaneInfo arrives on the new connection epoch -> stays paused until explicit Resume!
        let reboundState = store.paneState(for: pane)
        XCTAssertTrue(reboundState.promptQueue.isPaused)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9404, status: "Idle", sessionId: "sess-1"))
        XCTAssertEqual(submitted, ["Uncertain in-flight"], "Must never auto-dispatch after reconnect before explicit resume")
        XCTAssertTrue(store.canResumeQueue(for: pane))

        store.resumeQueue(for: pane)
        XCTAssertEqual(submitted, ["Uncertain in-flight", "Remaining follow-up"])
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)
    }

    func testMultiItemQueueClearsOnConfirmedSessionOrAgentChangeAndPaneClose() throws {
        let store = AgentStreamStore.shared
        let pane = PaneKey(testHost, 9405)
        store.isConnected = { _ in true }

        store.notePaneInfoUpdated(try makePaneInfo(id: 9405, agentKind: "claude", status: "Working", sessionId: "sess-A"))
        store.queuePrompt(pane: pane, text: "Stay on A", attachments: [])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)

        store.notePaneInfoUpdated(try makePaneInfo(id: 9405, agentKind: nil))
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)

        store.notePaneInfoUpdated(try makePaneInfo(id: 9405, agentKind: "claude", status: "Working", sessionId: "sess-B"))
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)

        store.queuePrompt(pane: pane, text: "For Claude B", attachments: [])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)
        store.notePaneInfoUpdated(try makePaneInfo(id: 9405, agentKind: "codex", status: "Working", sessionId: nil))
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)

        store.queuePrompt(pane: pane, text: "For Codex", attachments: [])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1)
        store.clearPane(pane)
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)
    }

    func testDiffAgentPromptQueueResumeFromErrorSendNowClearsPauseInterruptAndOfflineGuards() throws {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey(testHost, 9405)
        var status: AgentStatus = .working
        var connected = true
        var sent: [String] = []

        queue.isConnected = { _ in connected }
        queue.agentForPane = { _ in
            AgentState(name: "Claude", kind: "claude", status: status)
        }
        queue.submitPrompt = { _, text, _, completion in
            sent.append(text)
            completion(.success(()))
        }

        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L1", promptText: "Review 1", singleLineFallback: "Review 1")
        XCTAssertEqual(queue.state(for: pane).queued.count, 1)

        // 1. .error auto-pauses, and clicking Resume while still in .error dispatches!
        status = .error
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Error"))
        XCTAssertTrue(queue.state(for: pane).isPaused)
        XCTAssertTrue(sent.isEmpty)

        queue.resumeQueue(for: pane)
        XCTAssertEqual(sent, ["Review 1"], "Explicit Resume must dispatch even while status is still .error")
        XCTAssertFalse(queue.state(for: pane).isPaused)

        // 2. Pausing a 1-item queue and draining it with Send Now clears stale isPaused.
        status = .working
        queue.enqueueOrSend(pane: pane, locationLabel: "b.swift:L2", promptText: "Review 2", singleLineFallback: "Review 2")
        queue.pauseQueue(for: pane)
        XCTAssertTrue(queue.state(for: pane).isPaused)
        queue.sendNextNow(for: pane)
        XCTAssertEqual(sent, ["Review 1", "Review 2"])
        XCTAssertFalse(queue.state(for: pane).isPaused, "Draining queue via Send Now must clear isPaused")

        // A newly queued review now drains cleanly on working -> idle.
        queue.enqueueOrSend(pane: pane, locationLabel: "c.swift:L3", promptText: "Review 3", singleLineFallback: "Review 3")
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Working"))
        status = .idle
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Idle"))
        XCTAssertEqual(sent, ["Review 1", "Review 2", "Review 3"])

        // 3. Chat Stop (interruptAgent) pauses Diff review queue so working -> idle without error does NOT drain.
        status = .working
        AgentStreamStore.shared.isConnected = { _ in true }
        AgentStreamStore.shared.hasCapability = { _, cap in cap == "agent-interrupt" }
        AgentStreamStore.shared.requestAsync = { _, _, _, completion in completion(["Ok": NSNull()]) }
        queue.enqueueOrSend(pane: pane, locationLabel: "d.swift:L4", promptText: "Review 4", singleLineFallback: "Review 4")
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Working"))
        AgentStreamStore.shared.interruptAgent(pane: pane)
        XCTAssertTrue(queue.state(for: pane).isPaused)

        status = .idle
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9405, status: "Idle"))
        XCTAssertEqual(sent, ["Review 1", "Review 2", "Review 3"], "Working->Idle after Chat Stop must not drain Diff queue")

        // 4. Offline Resume leaves pause flag and FIFO completely untouched.
        connected = false
        queue.handleDisconnect(host: testHost)
        queue.resumeQueue(for: pane)
        XCTAssertTrue(queue.state(for: pane).isPaused)
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["Review 4"])
    }

    // MARK: - 2. Inline Agent Launcher Tests

    func testListAgentLaunchOptionsDecodingAndModeAllowlistFiltering() throws {
        let wire: [String: Any] = [
            "AgentLaunchOptions": [
                [
                    "kind": "claude",
                    "name": "Claude Code",
                    "preset": "claude",
                    "available": true,
                    "default_model": "sonnet",
                    "models": ["sonnet", "opus", "--evil-flag", "bad model"],
                    "modes": ["standard", "plan"],
                ],
                [
                    "kind": "codex",
                    "name": "Codex",
                    "preset": "codex",
                    "available": false,
                    "default_model": "gpt-5.4",
                    "models": ["gpt-5.4"],
                    "modes": ["standard", "full_access"],
                ],
            ],
        ]

        let options = try XCTUnwrap(AgentLaunchOption.decodeList(from: wire))
        XCTAssertEqual(options.count, 2)
        XCTAssertEqual(options[0].selectableModels, ["sonnet", "opus"])
        XCTAssertEqual(options[0].allowedModes, [.standard, .plan])
        XCTAssertFalse(options[0].allowedModes.contains(.fullAccess))
        XCTAssertEqual(options[1].allowedModes, [.standard, .fullAccess])

        let req = AgentLaunchRequest(
            preset: "claude",
            cwd: nil,
            inheritCwdFrom: 42,
            cols: 120,
            rows: 36,
            cellWidth: 8,
            cellHeight: 16,
            model: "sonnet",
            mode: .fullAccess,
            initialPrompt: "Inspect\r\nthe diff",
            idempotencyKey: "key-123"
        )
        let encoded = req.encodeLaunchAgentPanePayload(allowedModes: options[0].allowedModes)
        let body = try XCTUnwrap(encoded["LaunchAgentPane"] as? [String: Any])
        XCTAssertEqual(body["preset"] as? String, "claude")
        XCTAssertEqual(body["mode"] as? String, "standard")
        XCTAssertEqual(body["model"] as? String, "sonnet")
        XCTAssertEqual((body["inherit_cwd_from"] as? NSNumber)?.uint64Value, 42)
        XCTAssertEqual(body["initial_prompt"] as? String, "Inspect\nthe diff")
        XCTAssertEqual(body["idempotency_key"] as? String, "key-123")
    }

    func testLauncherRequiresFreshFullAccessSelectionAfterSwitchingAgents() throws {
        let suiteName = "thurm.test.launcher.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let prefs = AgentLauncherPreferences(defaults: defaults)
        let options = [
            AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, defaultModel: "sonnet", models: ["sonnet"], modes: [.standard, .fullAccess]),
            AgentLaunchOption(kind: "codex", name: "Codex", preset: "codex", available: true, defaultModel: "gpt-5.4", models: ["gpt-5.4"], modes: [.standard, .fullAccess]),
        ]

        let state = AgentLauncherState()
        state.applyOptions(options, host: "host-a", preferences: prefs)
        XCTAssertEqual(state.selectedPreset, "claude")

        state.selectMode(.fullAccess)
        XCTAssertEqual(state.selectedMode, .fullAccess)

        // Switching to Codex (which ALSO advertises Full Access) MUST reset mode back to Standard!
        state.selectPreset("codex", host: "host-a", preferences: prefs)
        XCTAssertEqual(state.selectedPreset, "codex")
        XCTAssertEqual(state.selectedMode, .standard, "Full Access must never carry over across agent switches")

        // Refreshing options where current preset disappears and falls back to another also resets to Standard.
        state.selectMode(.fullAccess)
        state.applyOptions([options[0]], host: "host-a", preferences: prefs)
        XCTAssertEqual(state.selectedPreset, "claude")
        XCTAssertEqual(state.selectedMode, .standard)
    }

    func testLauncherFallbackUsesExactFFISchemaPreservesWhitespacePresetAndHandlesPromptFailureInDestination() async throws {
        let suiteName = "thurm.test.launcher.fallback.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        @MainActor final class FallbackState {
            var capturedCreatePayload: [String: Any]?
            var openedInChat: [(PaneKey, PaneKey)] = []
            var destinationOutcomes: [(PaneKey, String, AgentInitialPromptOutcome)] = []
            var nextPromptOutcome: AgentInitialPromptOutcome = .delivered
        }
        let state = FallbackState()

        let transport = AgentLauncherService.Transport(
            hasCapability: { _, _ in false },
            isConnected: { _ in true },
            connectionEpoch: { _ in 1 },
            requestAsync: { object, _, _, completion in
                if let str = object as? String, str == "ListAgentPresets" {
                    completion(["AgentPresets": [
                        ["name": " claude-custom ", "command": ["claude"]],
                    ]])
                    return
                }
                if let dict = object as? [String: Any],
                   let create = dict["CreatePaneIdempotent"] as? [String: Any] {
                    state.capturedCreatePayload = create
                    completion(["PaneCreated": ["pane": NSNumber(value: UInt64(77))]])
                    return
                }
                completion(nil)
            },
            cachedPresets: { _ in [] },
            paneInfo: { pane in
                try? self.makePaneInfo(host: pane.host, id: pane.id, agentKind: nil, cwd: "/tmp/repo")
            },
            gridMetrics: { _ in (110, 34, 8, 16) },
            prepareWorktree: { _, _, _, _ in
                XCTFail("Current directory launch must not prepare a worktree")
                throw AgentLauncherError.invalidResponse
            },
            cleanupWorktreeTask: { _, _ in nil },
            setTaskPane: { _, _ in },
            openLaunchedPaneInChat: { src, dst in state.openedInChat.append((src, dst)) },
            surfacePromptOutcomeInDestination: { pane, prompt, outcome in
                state.destinationOutcomes.append((pane, prompt, outcome))
                return true
            },
            dispatchInitialPrompt: { _, _, _ in
                state.nextPromptOutcome
            }
        )

        let prefs = AgentLauncherPreferences(defaults: defaults)
        let service = AgentLauncherService(transport: transport, preferences: prefs)
        let options = await service.fetchOptions(for: testHost)
        XCTAssertEqual(options.count, 1)
        XCTAssertEqual(options[0].preset, " claude-custom ", "Exact wire preset name must be preserved verbatim")
        XCTAssertEqual(options[0].name, "claude-custom")

        // Verify FFI CreatePaneIdempotent schema: idempotency_key + pane.{size, agent_preset, env, hold, inherit_cwd_from}.
        let outcome = try await service.launch(
            sourcePane: PaneKey(testHost, 12),
            option: options[0],
            model: nil,
            mode: .standard,
            workspace: .currentDirectory,
            initialPrompt: "Explain this repository",
            idempotencyKey: "idem-1"
        )
        XCTAssertEqual(outcome.pane, PaneKey(testHost, 77))
        XCTAssertTrue(outcome.promptDelivered)
        XCTAssertEqual(prefs.lastPreset(for: testHost), " claude-custom ")
        XCTAssertEqual(state.capturedCreatePayload?["idempotency_key"] as? String, "idem-1")
        let innerPane = try XCTUnwrap(state.capturedCreatePayload?["pane"] as? [String: Any])
        XCTAssertEqual(innerPane["agent_preset"] as? String, " claude-custom ")
        XCTAssertEqual(innerPane["hold"] as? Bool, false)
        XCTAssertNotNil(innerPane["env"] as? [Any])
        XCTAssertEqual((innerPane["inherit_cwd_from"] as? NSNumber)?.uint64Value, 12)

        // When initial prompt dispatch fails after pane creation, surface error in destination pane!
        state.nextPromptOutcome = .definiteRejection("agent not ready")
        let partial = try await service.launch(
            sourcePane: PaneKey(testHost, 12),
            option: options[0],
            model: nil,
            mode: .standard,
            workspace: .currentDirectory,
            initialPrompt: "Retryable first prompt"
        )
        XCTAssertEqual(partial.pane, PaneKey(testHost, 77))
        XCTAssertFalse(partial.promptDelivered)
        XCTAssertTrue(partial.preservedInDestination)
        XCTAssertEqual(state.destinationOutcomes.count, 1)
        XCTAssertEqual(state.destinationOutcomes[0].0, PaneKey(testHost, 77))
        XCTAssertEqual(state.destinationOutcomes[0].1, "Retryable first prompt")
        XCTAssertEqual(state.destinationOutcomes[0].2, .definiteRejection("agent not ready"))
    }

    func testLauncherWorktreePreservesTrailingSpacePathSkipsCleanupOnAmbiguousReplyAndRejectsSupersededEpoch() async throws {
        let suiteName = "thurm.test.launcher.wt.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        @MainActor final class WorktreeState {
            var capturedRepoPaths: [String] = []
            var capturedNoSetupFlags: [Bool] = []
            var cleanedUpTasks: [(id: String, runTeardown: Bool)] = []
            var cleanupErrorToReturn: String? = nil
            var openedTabs = 0
            var dispatchedPrompts = 0
            var epoch = 1
            var hasExactGitRoot = true
            var replyMode: String = "ok"
            var supersedeDuringPrepareWorktree = false
            var supersedeDuringExplicitError = false
            var supersedeDuringSetTaskPane = false
            var cwdForPane: String = "/tmp/my-repo /subdir"
            var gitRootForPane: String? = "/tmp/my-repo"
        }
        let state = WorktreeState()

        let transport = AgentLauncherService.Transport(
            hasCapability: { _, cap in
                cap == "agent-launcher" || (cap == "exact-git-root" && state.hasExactGitRoot)
            },
            isConnected: { _ in true },
            connectionEpoch: { _ in state.epoch },
            requestAsync: { _, _, _, completion in
                switch state.replyMode {
                case "ok":
                    completion(["PaneCreated": ["pane": NSNumber(value: UInt64(88))]])
                case "explicitError":
                    if state.supersedeDuringExplicitError {
                        state.epoch += 1
                    }
                    completion(["error": "spawn failed"])
                case "ambiguousTimeout":
                    completion(nil)
                case "liveDaemonTimeout":
                    completion(["error": "thurmd did not answer in time"])
                case "liveDirectHostTimeout":
                    completion(["error": "the host did not answer in time"])
                case "liveConnectionLost":
                    completion(["error": "connection to thurmd lost"])
                case "liveUnreadable":
                    completion(["error": "the daemon's answer could not be read"])
                case "superseded":
                    state.epoch += 1
                    completion(["PaneCreated": ["pane": NSNumber(value: UInt64(99))]])
                default:
                    completion(nil)
                }
            },
            cachedPresets: { _ in [] },
            paneInfo: { pane in
                try? self.makePaneInfo(host: pane.host, id: pane.id, agentKind: nil, cwd: state.cwdForPane, gitRoot: state.gitRootForPane)
            },
            gridMetrics: { _ in (120, 36, 8, 16) },
            prepareWorktree: { _, repoPath, _, noSetup in
                state.capturedRepoPaths.append(repoPath)
                state.capturedNoSetupFlags.append(noSetup)
                if state.supersedeDuringPrepareWorktree {
                    state.epoch += 1
                }
                return self.sampleTaskRecord()
            },
            cleanupWorktreeTask: { id, runTeardown in
                state.cleanedUpTasks.append((id: id, runTeardown: runTeardown))
                return state.cleanupErrorToReturn
            },
            setTaskPane: { _, _ in
                if state.supersedeDuringSetTaskPane {
                    state.epoch += 1
                }
            },
            openLaunchedPaneInChat: { _, _ in state.openedTabs += 1 },
            surfacePromptOutcomeInDestination: { _, _, _ in true },
            dispatchInitialPrompt: { _, _, _ in
                state.dispatchedPrompts += 1
                return .delivered
            }
        )

        let service = AgentLauncherService(transport: transport, preferences: AgentLauncherPreferences(defaults: defaults))
        let opt = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, defaultModel: "sonnet", models: ["sonnet"], modes: [.standard, .plan])

        // 1a. Local host resolves worktree from exact unmodified PaneInfo.cwd (not trimmed git.root) and forwards noSetup.
        let localOutcome = try await service.launch(
            sourcePane: PaneKey(localHost, 10),
            option: opt,
            model: "sonnet",
            mode: .plan,
            workspace: .newWorktree,
            initialPrompt: "Build feature",
            skipProjectHooks: true
        )
        XCTAssertEqual(localOutcome.pane, PaneKey(localHost, 88))
        XCTAssertEqual(state.capturedRepoPaths, ["/tmp/my-repo /subdir"])
        XCTAssertEqual(state.capturedNoSetupFlags, [true])

        // 1b. Remote SSH host WITHOUT an explicit user-chosen local checkout ALWAYS fails closed
        //     (.unverifiedRemoteRepositoryRoot), even if an identically named local directory exists on the Mac.
        let tempRoot = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-remote-collision-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempRoot, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempRoot) }

        for (cwd, root) in [
            ("/Users/dev/my-repo /remote-only-subdir", "/Users/dev/my-repo "),
            ("/Users/dev/my-repo /remote-only-subdir", "/Users/dev/my-repo"),
            ("/symlink/subdir", "/Users/dev/my-repo"),
            ("\(tempRoot.path)/subdir", tempRoot.path),
        ] {
            XCTAssertThrowsError(try AgentLauncherService.resolveWorktreeSourceDirectory(
                host: testHost,
                info: try makePaneInfo(host: testHost, id: 10, agentKind: nil, cwd: cwd, gitRoot: root),
                explicitLocalRepoPath: nil
            )) { err in
                XCTAssertEqual(err as? AgentLauncherError, .unverifiedRemoteRepositoryRoot)
            }
        }
        // Whitespace-only explicit local path also fails closed on remote hosts.
        XCTAssertThrowsError(try AgentLauncherService.resolveWorktreeSourceDirectory(
            host: testHost,
            info: try makePaneInfo(host: testHost, id: 10, agentKind: nil, cwd: "/srv/repo", gitRoot: "/srv/repo"),
            explicitLocalRepoPath: "   "
        )) { err in
            XCTAssertEqual(err as? AgentLauncherError, .unverifiedRemoteRepositoryRoot)
        }

        // 1c. Remote SSH host WITH an explicit user-chosen local checkout succeeds, preserves trailing spaces
        //     verbatim, and works regardless of remote logical symlink cwd or legacy daemon capabilities.
        state.capturedRepoPaths.removeAll()
        state.hasExactGitRoot = false
        state.cwdForPane = "/home/user/link-to-repo/sub"
        state.gitRootForPane = "/srv/repos/actual-repo"
        let explicitSpacedLocal = "/Users/dev/my-local-repo "
        let resolvedExplicit = try AgentLauncherService.resolveWorktreeSourceDirectory(
            host: testHost,
            info: try makePaneInfo(host: testHost, id: 10, agentKind: nil, cwd: "/home/user/link-to-repo/sub", gitRoot: "/srv/repos/actual-repo"),
            explicitLocalRepoPath: explicitSpacedLocal
        )
        XCTAssertEqual(resolvedExplicit, explicitSpacedLocal)

        let remoteExplicitOutcome = try await service.launch(
            sourcePane: PaneKey(testHost, 10),
            option: opt,
            model: "sonnet",
            mode: .standard,
            workspace: .newWorktree,
            initialPrompt: "Remote explicit checkout",
            explicitLocalRepoPath: explicitSpacedLocal
        )
        XCTAssertEqual(remoteExplicitOutcome.pane, PaneKey(testHost, 88))
        XCTAssertEqual(
            state.capturedRepoPaths,
            [explicitSpacedLocal],
            "Remote SSH worktree launch must pass the explicit user-chosen local checkout path verbatim"
        )

        // Remote launch without explicitLocalRepoPath fails closed via service.launch even with exact-git-root.
        state.capturedRepoPaths.removeAll()
        state.hasExactGitRoot = true
        state.cwdForPane = "\(tempRoot.path)/subdir"
        state.gitRootForPane = tempRoot.path
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: "sonnet",
                mode: .standard,
                workspace: .newWorktree,
                initialPrompt: "Must fail closed",
                explicitLocalRepoPath: nil
            )
            XCTFail("Expected unverifiedRemoteRepositoryRoot when remote .newWorktree omits explicitLocalRepoPath")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .unverifiedRemoteRepositoryRoot)
        }
        XCTAssertTrue(state.capturedRepoPaths.isEmpty, "Failed remote worktree launch must never call prepareWorktree")

        let explicitRemoteLocalRepo = "/Users/dev/my-repo"

        // 2. Ambiguous RPC timeouts & transport failures (including live FFI envelopes) NEVER delete prepared worktree.
        for mode in ["ambiguousTimeout", "liveDaemonTimeout", "liveDirectHostTimeout", "liveConnectionLost", "liveUnreadable"] {
            state.replyMode = mode
            do {
                _ = try await service.launch(
                    sourcePane: PaneKey(testHost, 10),
                    option: opt,
                    model: nil,
                    mode: .standard,
                    workspace: .newWorktree,
                    initialPrompt: nil,
                    explicitLocalRepoPath: explicitRemoteLocalRepo
                )
                XCTFail("Expected ambiguousCreateOutcome for \(mode)")
            } catch let err as AgentLauncherError {
                if case .ambiguousCreateOutcome = err {} else { XCTFail("Unexpected error for \(mode): \(err)") }
            }
            XCTAssertTrue(state.cleanedUpTasks.isEmpty, "Ambiguous create reply (\(mode)) must never delete prepared worktree")
        }

        // 3. Explicit daemon rejection cleans up the prepared worktree.
        state.replyMode = "explicitError"
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: nil,
                mode: .standard,
                workspace: .newWorktree,
                initialPrompt: nil,
                explicitLocalRepoPath: explicitRemoteLocalRepo
            )
            XCTFail("Expected daemon rejection")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .daemon("spawn failed"))
        }
        XCTAssertEqual(state.cleanedUpTasks.map(\.id), ["task-wt-1"])
        XCTAssertEqual(state.cleanedUpTasks.map(\.runTeardown), [true])

        // 4. Superseded connection epoch rejects PaneCreated and never opens a tab.
        let tabsBefore = state.openedTabs
        state.replyMode = "superseded"
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: nil,
                mode: .standard,
                workspace: .currentDirectory,
                initialPrompt: nil
            )
            XCTFail("Expected connectionSuperseded")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .connectionSuperseded(testHost))
        }
        XCTAssertEqual(state.openedTabs, tabsBefore)

        // 4b. Epoch changing while awaiting setTaskPane aborts before opening tab or sending prompt.
        let promptsBefore = state.dispatchedPrompts
        state.replyMode = "ok"
        state.supersedeDuringSetTaskPane = true
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: nil,
                mode: .standard,
                workspace: .newWorktree,
                initialPrompt: "Never send across epoch",
                explicitLocalRepoPath: explicitRemoteLocalRepo
            )
            XCTFail("Expected connectionSuperseded after setTaskPane")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .connectionSuperseded(testHost))
        }
        state.supersedeDuringSetTaskPane = false
        XCTAssertEqual(state.openedTabs, tabsBefore)
        XCTAssertEqual(state.dispatchedPrompts, promptsBefore)

        // 4c. Epoch changing during prepareWorktree cleans up the prepared worktree before throwing connectionSuperseded,
        //     respecting skipProjectHooks (runTeardown == false) so untrusted-hook repos never leak orphaned worktrees.
        state.cleanedUpTasks.removeAll()
        state.replyMode = "ok"
        state.supersedeDuringPrepareWorktree = true
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: nil,
                mode: .standard,
                workspace: .newWorktree,
                initialPrompt: nil,
                skipProjectHooks: true,
                explicitLocalRepoPath: explicitRemoteLocalRepo
            )
            XCTFail("Expected connectionSuperseded after prepareWorktree")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .connectionSuperseded(testHost))
        }
        state.supersedeDuringPrepareWorktree = false
        XCTAssertEqual(state.cleanedUpTasks.map(\.id), ["task-wt-1"], "Worktree prepared on superseded epoch must be cleaned up")
        XCTAssertEqual(state.cleanedUpTasks.map(\.runTeardown), [false], "Rollback cleanup must pass runTeardown=false when skipProjectHooks is true")

        // 4d. Definite daemon rejection coinciding with epoch change still cleans up the prepared worktree and respects skipProjectHooks.
        state.cleanedUpTasks.removeAll()
        state.replyMode = "explicitError"
        state.supersedeDuringExplicitError = true
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: nil,
                mode: .standard,
                workspace: .newWorktree,
                initialPrompt: nil,
                skipProjectHooks: true,
                explicitLocalRepoPath: explicitRemoteLocalRepo
            )
            XCTFail("Expected connectionSuperseded on superseded definite rejection")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .connectionSuperseded(testHost))
        }
        state.supersedeDuringExplicitError = false
        XCTAssertEqual(state.cleanedUpTasks.map(\.id), ["task-wt-1"], "Definite rejection on superseded epoch must still clean up worktree")
        XCTAssertEqual(state.cleanedUpTasks.map(\.runTeardown), [false], "Definite rejection rollback must respect skipProjectHooks")

        // 4e. Non-deferred rollback cleanup failures are surfaced in the thrown AgentLauncherError rather than silently swallowed.
        state.cleanedUpTasks.removeAll()
        state.replyMode = "explicitError"
        state.cleanupErrorToReturn = "teardown blocked"
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: nil,
                mode: .standard,
                workspace: .newWorktree,
                initialPrompt: nil,
                explicitLocalRepoPath: explicitRemoteLocalRepo
            )
            XCTFail("Expected daemon rejection with rollback error")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .daemon("spawn failed (worktree rollback cleanup failed: teardown blocked)"))
        }

        state.replyMode = "ok"
        state.supersedeDuringPrepareWorktree = true
        state.cleanupErrorToReturn = "worktree busy"
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(testHost, 10),
                option: opt,
                model: nil,
                mode: .standard,
                workspace: .newWorktree,
                initialPrompt: nil,
                explicitLocalRepoPath: explicitRemoteLocalRepo
            )
            XCTFail("Expected connectionSuperseded with rollback error")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .connectionSuperseded(testHost, rollbackError: "worktree busy"))
            XCTAssertTrue(err.localizedDescription.contains("worktree rollback cleanup failed: worktree busy"))
        }
        state.supersedeDuringPrepareWorktree = false
        state.cleanupErrorToReturn = nil

        // 5. Local non-repository shell directory (gitRoot == nil) rejects .newWorktree with .missingRepositoryPath.
        state.gitRootForPane = nil
        state.replyMode = "ok"
        do {
            _ = try await service.launch(
                sourcePane: PaneKey(localHost, 10),
                option: opt,
                model: nil,
                mode: .standard,
                workspace: .newWorktree,
                initialPrompt: nil
            )
            XCTFail("Expected missingRepositoryPath for non-git local directory")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .missingRepositoryPath)
        }
    }

    func testDelayedLaunchPreservesTextTypedWhileLaunchingAndRestoresOnFailure() async throws {
        let suiteName = "thurm.test.launcher.draft.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let pane = PaneKey(testHost, 9401)
        let vm = AgentChatPaneViewModel(pane: pane, store: .shared)
        let opt = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, modes: [.standard])
        vm.launcherState.applyOptions([opt], host: testHost, preferences: AgentLauncherPreferences(defaults: defaults))

        @MainActor final class DelayedLaunchState {
            var releaseLaunch: (@MainActor () -> Void)?
            var requestStartedCont: CheckedContinuation<Void, Never>?
            var shouldFail = false
        }
        let state = DelayedLaunchState()

        let transport = AgentLauncherService.Transport(
            hasCapability: { _, _ in true },
            isConnected: { _ in true },
            connectionEpoch: { _ in 1 },
            requestAsync: { _, _, _, completion in
                state.releaseLaunch = {
                    if state.shouldFail {
                        completion(["error": "daemon busy"])
                    } else {
                        completion(["PaneCreated": ["pane": NSNumber(value: UInt64(55))]])
                    }
                }
                state.requestStartedCont?.resume()
                state.requestStartedCont = nil
            },
            cachedPresets: { _ in [] },
            paneInfo: { _ in nil },
            gridMetrics: { _ in (120, 36, 8, 16) },
            prepareWorktree: { _, _, _, _ in self.sampleTaskRecord() },
            cleanupWorktreeTask: { _, _ in nil },
            setTaskPane: { _, _ in },
            openLaunchedPaneInChat: { _, _ in },
            surfacePromptOutcomeInDestination: { _, _, _ in true },
            dispatchInitialPrompt: { _, _, _ in .delivered }
        )
        let service = AgentLauncherService(transport: transport, preferences: AgentLauncherPreferences(defaults: defaults))

        // 1. On success, text typed while launching is preserved untouched.
        vm.composerDraft.draftText = "First prompt"
        var launchTask: Task<Void, Never>?
        await withCheckedContinuation { cont in
            state.requestStartedCont = cont
            launchTask = vm.launchAgentFromDraft(service: service)
            if launchTask == nil {
                state.requestStartedCont = nil
                cont.resume()
            }
        }
        let awaitedLaunchTask = try XCTUnwrap(launchTask)
        XCTAssertEqual(vm.composerDraft.draftText, "", "Submitted snapshot should be consumed before awaiting")
        vm.composerDraft.draftText = "Typed while launching"

        let releaseSuccess = try XCTUnwrap(state.releaseLaunch)
        releaseSuccess()
        await awaitedLaunchTask.value
        XCTAssertEqual(vm.composerDraft.draftText, "Typed while launching", "Successful launch must not clear text typed mid-launch")

        // 2. On failure, original prompt is restored ahead of newer text without overwriting it.
        state.releaseLaunch = nil
        state.shouldFail = true
        vm.composerDraft.draftText = "Failing prompt"
        var failTask: Task<Void, Never>?
        await withCheckedContinuation { cont in
            state.requestStartedCont = cont
            failTask = vm.launchAgentFromDraft(service: service)
            if failTask == nil {
                state.requestStartedCont = nil
                cont.resume()
            }
        }
        let awaitedFailTask = try XCTUnwrap(failTask)
        vm.composerDraft.draftText = "Newer note"

        let releaseFailure = try XCTUnwrap(state.releaseLaunch)
        releaseFailure()
        await awaitedFailTask.value
        XCTAssertEqual(vm.composerDraft.draftText, "Failing prompt\n\nNewer note")
    }

    func testFlowChipWrapMeasuresWidestRowWhenLastRowIsNarrower() {
        let sizes = [
            CGSize(width: 110, height: 28),
            CGSize(width: 110, height: 28),
            CGSize(width: 50, height: 28),
        ]
        // Max width 260 fits row 1 = 110 + 6 + 110 = 226, row 2 = 50.
        let measured = FlowChipWrap.measureSize(itemSizes: sizes, maxWidth: 260, spacing: 6)
        XCTAssertEqual(measured.width, 226, accuracy: 0.5)
        XCTAssertEqual(measured.height, 28 + 6 + 28, accuracy: 0.5)
    }

    // MARK: - 3. Inline Plan Card, Quick Commands, Skill Autocomplete, Contrast & Draft Guards

    func testInlinePlanCardResolvesMultiGroupTodoStorePreservesGroupHeadingsAndAccessibilityStatus() throws {
        let pane = PaneKey(testHost, 9401)
        let list = TodoList(
            list: .pane(pane.id),
            groups: [
                TodoGroup(
                    title: "Backend",
                    progress: nil,
                    items: [TodoItem(id: 1, text: "Verify schema", status: .done)]
                ),
                TodoGroup(
                    title: "Frontend",
                    progress: nil,
                    items: [
                        TodoItem(id: 2, text: "Verify schema", status: .active),
                        TodoItem(id: 3, text: "Ship PR", status: .pending),
                    ]
                ),
            ],
            nextID: 4,
            rev: 2,
            updatedAtMs: 1000
        )
        TodoStore.shared.applyUpdatedList(list, host: testHost)

        let stored = TodoStore.shared.list(host: testHost, key: .pane(pane.id))
        let model = try XCTUnwrap(AgentPlanCardModel.resolve(todoList: stored, streamItems: []))
        XCTAssertEqual(model.source, .todoStore)
        XCTAssertEqual(model.title, "Plan")
        XCTAssertEqual(model.groups.count, 2)
        XCTAssertEqual(model.groups.map(\.title), ["Backend", "Frontend"])
        XCTAssertEqual(model.completedCount, 1)
        XCTAssertEqual(model.totalCount, 3)
        XCTAssertEqual(model.activeStep?.text, "Verify schema")
        XCTAssertEqual(model.steps[0].accessibilityStatusLabel, "Completed")
        XCTAssertEqual(model.steps[1].accessibilityStatusLabel, "In progress")
        XCTAssertEqual(model.steps[2].accessibilityStatusLabel, "Pending")
    }

    func testInlinePlanCardHidesPreviousPlanAfterEmptyPlanUpdate() throws {
        let oldPlan = """
        {"plan":[
          {"content":"Old step","status":"in_progress"}
        ]}
        """
        let emptyClear = #"{"plan":[]}"#
        let items = [
            AgentItem(seq: 1, kind: .toolCall(callId: "c1", name: "update_plan", summary: "Set plan", detail: oldPlan, isDiff: false)),
            AgentItem(seq: 2, kind: .toolCall(callId: "c2", name: "update_plan", summary: "Clear plan", detail: emptyClear, isDiff: false)),
        ]
        XCTAssertNil(
            AgentPlanCardModel.resolve(todoList: nil, streamItems: items),
            "An explicit empty plan array must clear any previous transcript plan"
        )
        XCTAssertEqual(AgentPlanCardModel.parseSteps(from: "[]"), [])
        XCTAssertNil(AgentPlanCardModel.parseSteps(from: "unparseable text"))
    }

    func testQuickCommandPolicyProtectsUnsentDraftAndAttachments() {
        let draft = ComposerDraftState()
        draft.draftText = "Unsent important prompt"
        draft.attachments = [AgentPendingAttachment(filename: "shot.png", mimeType: "image/png", byteCount: 32)]

        // Cancelling confirmation leaves text and attachments untouched.
        XCTAssertFalse(AgentChatQuickCommandPolicy.apply(command: "/model", to: draft, confirmReplace: { false }))
        XCTAssertEqual(draft.draftText, "Unsent important prompt")
        XCTAssertEqual(draft.attachments.count, 1)

        // Accepting confirmation replaces cleanly.
        XCTAssertTrue(AgentChatQuickCommandPolicy.apply(command: "/model", to: draft, confirmReplace: { true }))
        XCTAssertEqual(draft.draftText, "/model ")
        XCTAssertTrue(draft.attachments.isEmpty)

        // Empty draft skips confirmation entirely.
        draft.clearDraft()
        var prompted = false
        XCTAssertTrue(AgentChatQuickCommandPolicy.apply(command: "/plan", to: draft, confirmReplace: {
            prompted = true
            return false
        }))
        XCTAssertFalse(prompted)
        XCTAssertEqual(draft.draftText, "/plan ")
    }

    func testSkillAutocompleteReplacesWholeTokenMidWordAndLeavesTrailingProseIntact() throws {
        let text = "Please run $review, then check logs"
        // Caret right after "$re" (UTF-16 index 14).
        let match = try XCTUnwrap(AgentSkillAutocompleteMatcher.match(in: text, cursorUTF16: 14))
        XCTAssertEqual(match.query, "re")
        let replaced = (text as NSString).replacingCharacters(in: match.replaceRange, with: "$refactor ")
        XCTAssertEqual(replaced, "Please run $refactor , then check logs")
    }

    func testSendButtonForegroundMaintainsReadableContrastOnWhiteAccent() throws {
        let palette = Array(repeating: UInt32(0xFFFFFF), count: 16)
        let colors = ChromeColors(
            background: 0x111111,
            foreground: 0xEEEEEE,
            cursor: 0xFFFFFF,
            palette: palette,
            isDark: true,
            p3: false
        )
        let whiteAccent = ChromeRGBA(0xFFFFFF)
        let normalFg = AgentChatComposerStyle.sendButtonForegroundRGBA(
            accent: whiteAccent,
            chromeColors: colors,
            increasedContrast: false
        )
        let highContrastFg = AgentChatComposerStyle.sendButtonForegroundRGBA(
            accent: whiteAccent,
            chromeColors: colors,
            increasedContrast: true
        )
        XCTAssertGreaterThanOrEqual(ChromeColors.contrastRatio(normalFg, over: whiteAccent), 4.5)
        XCTAssertGreaterThanOrEqual(ChromeColors.contrastRatio(highContrastFg, over: whiteAccent), 7.0)

        // Pattern NSColor cannot convert to sRGB/deviceRGB; rgba(from:fallback:) must return fallback without throwing.
        let patternColor = NSColor(patternImage: NSImage(size: NSSize(width: 1, height: 1)))
        let expectedFallback = ChromeRGBA(0x123456)
        XCTAssertEqual(AgentChatComposerStyle.rgba(from: patternColor, fallback: expectedFallback), expectedFallback)

        // sendButtonForeground prefers chromeColors.accent when non-nil and falls back to rgba(from: accent) when nil.
        XCTAssertNotNil(colors.accent)
        let preferredColor = AgentChatComposerStyle.sendButtonForeground(
            accent: .black,
            chromeColors: colors,
            increasedContrast: false
        )
        let preferredRGBA = AgentChatComposerStyle.rgba(from: NSColor(preferredColor))
        XCTAssertGreaterThanOrEqual(
            ChromeColors.contrastRatio(preferredRGBA, over: try XCTUnwrap(colors.accent)),
            4.5,
            "sendButtonForeground must prefer non-nil chromeColors.accent over the fallback NSColor"
        )

        let noAccentColors = ChromeColors(
            background: 0x111111,
            foreground: 0xEEEEEE,
            cursor: 0x111111,
            palette: [],
            isDark: true,
            p3: false
        )
        XCTAssertNil(noAccentColors.accent)
        let fallbackOnWhite = AgentChatComposerStyle.rgba(
            from: NSColor(AgentChatComposerStyle.sendButtonForeground(
                accent: .white,
                chromeColors: noAccentColors,
                increasedContrast: false
            ))
        )
        let fallbackOnBlack = AgentChatComposerStyle.rgba(
            from: NSColor(AgentChatComposerStyle.sendButtonForeground(
                accent: .black,
                chromeColors: noAccentColors,
                increasedContrast: false
            ))
        )
        XCTAssertGreaterThanOrEqual(ChromeColors.contrastRatio(fallbackOnWhite, over: whiteAccent), 4.5)
        XCTAssertGreaterThanOrEqual(ChromeColors.contrastRatio(fallbackOnBlack, over: ChromeRGBA(0x000000)), 4.5)
    }

    func testEditAndResendPrefillsComposerBumpsGenerationAndFocusesComposer() {
        let pane = PaneKey(testHost, 9401)
        let vm = AgentChatPaneViewModel(pane: pane, store: .shared)
        vm.composerDraft.attachments = [
            AgentPendingAttachment(filename: "stale.png", mimeType: "image/png", byteCount: 16),
        ]
        vm.composerDraft.composerBannerError = "Old error"
        let genBefore = vm.composerDraft.generation
        let focusBefore = vm.composerFocusToken

        vm.beginEditAndResend(text: "/tmp/shot.png\n\nPlease rerun with --release")

        XCTAssertEqual(vm.composerDraft.draftText, "/tmp/shot.png\n\nPlease rerun with --release")
        XCTAssertTrue(vm.composerDraft.attachments.isEmpty)
        XCTAssertNil(vm.composerDraft.composerBannerError)
        XCTAssertEqual(vm.composerDraft.generation, genBefore + 1)
        XCTAssertEqual(vm.composerFocusToken, focusBefore + 1)
    }

    func testComposerDraftGenerationGuardDropsStaleAsyncAttachmentLoadsDeterministically() async throws {
        let draft = ComposerDraftState()
        let pngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
        let pngData = try XCTUnwrap(Data(base64Encoded: pngBase64))

        // 1. Start async attach, then clear draft immediately; await tasks deterministically.
        let staleTasks = ComposerDraftState.attach(dataList: [pngData], urls: [], to: draft) { _ in }
        draft.clearDraft()
        for task in staleTasks { await task.value }
        XCTAssertTrue(draft.attachments.isEmpty, "Late async attachment decode must not bleed across draft.generation")

        // 2. Explicit drop-captured generation that became stale before callback runs is also dropped.
        let dropGen = draft.generation
        draft.replaceDraft(text: "Next draft")
        let dropTasks = ComposerDraftState.attach(
            dataList: [pngData],
            urls: [],
            to: draft,
            expectedGeneration: dropGen
        ) { _ in }
        for task in dropTasks { await task.value }
        XCTAssertTrue(draft.attachments.isEmpty)

        // 3. Positive control: matching generation lands cleanly.
        let okTasks = ComposerDraftState.attach(dataList: [pngData], urls: [], to: draft) { _ in }
        for task in okTasks { await task.value }
        XCTAssertEqual(draft.attachments.count, 1)
    }

    func testTurnSummaryIncludesOptionalTokenSummary() {
        let items: [AgentChatDisplayItem] = [
            .user(seq: 1, text: "Fix bug", timestampMs: 1_000),
            .activity(AgentChatActivityGroup(firstSeq: 2, steps: [
                .tool(AgentToolRun(seq: 2, callId: "t1", name: "Edit", summary: "/tmp/repo/src/main.rs", detail: nil, isDiff: true, output: "ok", isError: false, truncated: false, completed: true, timestampMs: 1_100)),
            ])),
            .other(seq: 3, label: "Tokens", text: "1.2k in / 340 out"),
            .assistant(seq: 4, text: "Done.", timestampMs: 4_000),
        ]
        let summaries = AgentChatDisplayItem.turnSummaries(in: items, gitRoot: "/tmp/repo", cwd: "/tmp/repo")
        let summary = summaries["a-4"]
        XCTAssertEqual(summary?.stepCount, 1)
        XCTAssertEqual(summary?.editedFiles, ["src/main.rs"])
        XCTAssertEqual(summary?.tokenSummary, "1.2k in / 340 out")
        XCTAssertTrue(summary?.formattedLabel.contains("1.2k in / 340 out") == true)
    }

    func testLaunchRejectsDraftWithAttachmentsAndInvalidWorktreeWithoutConsumingDraft() async throws {
        let suiteName = "thurm.test.launcher.elig.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let pane = PaneKey(testHost, 9401)
        let store = AgentStreamStore.shared
        // Agent exits leaving plain shell pane outside any Git repo.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9401, agentKind: nil, cwd: "/tmp/plain-dir", gitRoot: nil))

        let vm = AgentChatPaneViewModel(pane: pane, store: store)
        let opt = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, modes: [.standard])
        vm.launcherState.applyOptions([opt], host: testHost, preferences: AgentLauncherPreferences(defaults: defaults))

        @MainActor final class SpyState {
            var requestCount = 0
        }
        let spy = SpyState()
        let transport = AgentLauncherService.Transport(
            hasCapability: { _, _ in true },
            isConnected: { _ in true },
            connectionEpoch: { _ in 1 },
            requestAsync: { _, _, _, completion in
                spy.requestCount += 1
                completion(["PaneCreated": ["pane": NSNumber(value: UInt64(66))]])
            },
            cachedPresets: { _ in [] },
            paneInfo: { _ in try? self.makePaneInfo(id: 9401, agentKind: nil, cwd: "/tmp/plain-dir", gitRoot: nil) },
            gridMetrics: { _ in (120, 36, 8, 16) },
            prepareWorktree: { _, _, _, _ in self.sampleTaskRecord() },
            cleanupWorktreeTask: { _, _ in nil },
            setTaskPane: { _, _ in },
            openLaunchedPaneInChat: { _, _ in },
            surfacePromptOutcomeInDestination: { _, _, _ in true },
            dispatchInitialPrompt: { _, _, _ in .delivered }
        )
        let service = AgentLauncherService(transport: transport, preferences: AgentLauncherPreferences(defaults: defaults))

        // 1. Draft with attached image blocks Start/Return and preserves text + attachments intact.
        let pngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
        let pngData = try XCTUnwrap(Data(base64Encoded: pngBase64))
        let att = AgentPendingAttachment(filename: "diagram.png", mimeType: "image/png", imageData: pngData, byteCount: UInt64(pngData.count))
        vm.composerDraft.draftText = "Look at this screenshot"
        vm.composerDraft.attachments = [att]

        XCTAssertFalse(AgentChatLauncherEligibility.canStart(
            isLaunching: false,
            selectedOptionAvailable: true,
            hasAttachments: true,
            workspaceMode: .currentDirectory,
            canUseWorktree: true
        ))
        XCTAssertNil(vm.launchAgentFromDraft(service: service))
        XCTAssertEqual(spy.requestCount, 0)
        XCTAssertEqual(vm.composerDraft.draftText, "Look at this screenshot")
        XCTAssertEqual(vm.composerDraft.attachments.count, 1)
        XCTAssertNotNil(vm.composerDraft.composerBannerError)

        // 2. Explicit .newWorktree selection on a remote pane without an explicit local checkout
        //    is NOT silently reset and blocks Start/Return with .unverifiedRemoteRepositoryRoot.
        vm.composerDraft.attachments = []
        vm.launcherState.workspaceMode = .newWorktree
        XCTAssertFalse(AgentChatLauncherEligibility.canStart(
            isLaunching: false,
            selectedOptionAvailable: true,
            hasAttachments: false,
            workspaceMode: .newWorktree,
            canUseWorktree: false
        ))
        XCTAssertNil(vm.launchAgentFromDraft(service: service))
        XCTAssertEqual(spy.requestCount, 0)
        XCTAssertEqual(vm.launcherState.workspaceMode, .newWorktree, "Must not silently fall back to Current directory")
        XCTAssertEqual(vm.composerDraft.draftText, "Look at this screenshot")
        XCTAssertEqual(vm.launcherState.errorMessage, AgentLauncherError.unverifiedRemoteRepositoryRoot.localizedDescription)

        // 3. Explicit .newWorktree selection on a local pane outside a Git repo is NOT silently reset
        //    and blocks Start/Return with .missingRepositoryPath.
        let localPane = PaneKey.local(9402)
        defer { store.clearPane(localPane) }
        store.notePaneInfoUpdated(try makePaneInfo(host: localPane.host, id: 9402, agentKind: nil, cwd: "/tmp/plain-dir", gitRoot: nil))
        let localVM = AgentChatPaneViewModel(pane: localPane, store: store)
        localVM.launcherState.applyOptions([opt], host: localPane.host, preferences: AgentLauncherPreferences(defaults: defaults))
        localVM.composerDraft.draftText = "Local draft"
        localVM.launcherState.workspaceMode = .newWorktree
        XCTAssertNil(localVM.launchAgentFromDraft(service: service))
        XCTAssertEqual(spy.requestCount, 0)
        XCTAssertEqual(localVM.launcherState.workspaceMode, .newWorktree)
        XCTAssertEqual(localVM.composerDraft.draftText, "Local draft")
        XCTAssertEqual(localVM.launcherState.errorMessage, AgentLauncherError.missingRepositoryPath.localizedDescription)
    }

    func testInitialPromptDispatchChecksEpochBeforeRetryAndSeparatesUnconfirmedDeliveryFromRejection() async throws {
        let pane = PaneKey(testHost, 9499)

        // 1. Transient startup error followed by connection epoch change before retry aborts without sending on new epoch.
        @MainActor final class RetryEpochState {
            var epoch = 1
            var attempts = 0
        }
        let retryState = RetryEpochState()
        let supersededOutcome = await AgentLauncherService.dispatchInitialPromptBoundToEpoch(
            pane: pane,
            prompt: "Run checks",
            launchEpoch: 1,
            timeout: 2.0,
            pollInterval: 0.02,
            isConnected: { _ in true },
            connectionEpoch: { _ in retryState.epoch },
            requestAsync: { _, _, _, completion in
                retryState.attempts += 1
                if retryState.attempts == 1 {
                    retryState.epoch = 2
                    completion(["error": "pane is not ready"])
                } else {
                    XCTFail("Must not send retry on superseded connection epoch")
                    completion(["AgentPrompt": "Submitted"])
                }
            }
        )
        XCTAssertEqual(retryState.attempts, 1)
        if case .connectionSuperseded = supersededOutcome {} else {
            XCTFail("Expected connectionSuperseded, got \(supersededOutcome)")
        }

        // 2. Live FFI timeout envelopes return .unconfirmedDelivery immediately without retrying.
        for timeoutMessage in ["thurmd did not answer in time", "the host did not answer in time"] {
            @MainActor final class TimeoutCounter { var attempts = 0 }
            let counter = TimeoutCounter()
            let outcome = await AgentLauncherService.dispatchInitialPromptBoundToEpoch(
                pane: pane,
                prompt: "Deploy changes",
                launchEpoch: 1,
                timeout: 2.0,
                pollInterval: 0.02,
                isConnected: { _ in true },
                connectionEpoch: { _ in 1 },
                requestAsync: { _, _, _, completion in
                    counter.attempts += 1
                    completion(["error": timeoutMessage])
                }
            )
            XCTAssertEqual(counter.attempts, 1, "Unconfirmed timeout must not retry and double-send")
            XCTAssertEqual(outcome, .unconfirmedDelivery(timeoutMessage))
        }

        // 3. Explicit non-transient daemon rejection returns .definiteRejection.
        let rejectedOutcome = await AgentLauncherService.dispatchInitialPromptBoundToEpoch(
            pane: pane,
            prompt: "Ask question",
            launchEpoch: 1,
            timeout: 2.0,
            pollInterval: 0.02,
            isConnected: { _ in true },
            connectionEpoch: { _ in 1 },
            requestAsync: { _, _, _, completion in
                completion(["error": "agent needs input before accepting prompt"])
            }
        )
        XCTAssertEqual(rejectedOutcome, .definiteRejection("agent needs input before accepting prompt"))
    }

    func testSourcePreservesFailedOrUnconfirmedPromptWhenDestinationTabCannotPreserveIt() async throws {
        let suiteName = "thurm.test.launcher.fallback.src.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let pane = PaneKey(testHost, 9401)
        let vm = AgentChatPaneViewModel(pane: pane, store: .shared)
        let opt = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, modes: [.standard])
        vm.launcherState.applyOptions([opt], host: testHost, preferences: AgentLauncherPreferences(defaults: defaults))

        @MainActor final class MissingDestState {
            var nextOutcome: AgentInitialPromptOutcome = .definiteRejection("agent exited")
        }
        let state = MissingDestState()

        let transport = AgentLauncherService.Transport(
            hasCapability: { _, _ in true },
            isConnected: { _ in true },
            connectionEpoch: { _ in 1 },
            requestAsync: { _, _, _, completion in
                completion(["PaneCreated": ["pane": NSNumber(value: UInt64(88))]])
            },
            cachedPresets: { _ in [] },
            paneInfo: { _ in nil },
            gridMetrics: { _ in (120, 36, 8, 16) },
            prepareWorktree: { _, _, _, _ in self.sampleTaskRecord() },
            cleanupWorktreeTask: { _, _ in nil },
            setTaskPane: { _, _ in },
            openLaunchedPaneInChat: { _, _ in },
            surfacePromptOutcomeInDestination: { _, _, _ in false },
            dispatchInitialPrompt: { _, _, _ in state.nextOutcome }
        )
        let service = AgentLauncherService(transport: transport, preferences: AgentLauncherPreferences(defaults: defaults))

        // 1. Definite rejection when destination is gone -> restores draft in source with banner error.
        vm.composerDraft.draftText = "First prompt for parked/closed tab"
        let task1 = try XCTUnwrap(vm.launchAgentFromDraft(service: service))
        await task1.value
        XCTAssertEqual(vm.composerDraft.draftText, "First prompt for parked/closed tab")
        XCTAssertNotNil(vm.composerDraft.composerBannerError)
        XCTAssertTrue(vm.composerDraft.unconfirmedPromptRecoveries.isEmpty)

        // 2. Two consecutive unconfirmed deliveries when destination tabs are gone -> BOTH remain recoverable!
        state.nextOutcome = .unconfirmedDelivery("thurmd did not answer in time")
        vm.composerDraft.composerBannerError = nil
        vm.composerDraft.draftText = "First timed-out launch prompt"
        let task2 = try XCTUnwrap(vm.launchAgentFromDraft(service: service))
        await task2.value
        XCTAssertEqual(vm.composerDraft.draftText, "", "Unconfirmed delivery must not prefill a send-ready draft")

        state.nextOutcome = .unconfirmedDelivery("the host did not answer in time")
        vm.composerDraft.draftText = "Second timed-out launch prompt"
        let task3 = try XCTUnwrap(vm.launchAgentFromDraft(service: service))
        await task3.value
        XCTAssertEqual(vm.composerDraft.draftText, "")

        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries.count, 2)
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries[0].prompt, "First timed-out launch prompt")
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries[0].reason, "thurmd did not answer in time")
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries[1].prompt, "Second timed-out launch prompt")
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries[1].reason, "the host did not answer in time")

        // Loading the first recovery entry removes only that entry, preserving the second.
        let firstID = vm.composerDraft.unconfirmedPromptRecoveries[0].id
        let secondID = vm.composerDraft.unconfirmedPromptRecoveries[1].id
        vm.composerDraft.loadUnconfirmedPromptRecovery(id: firstID)
        XCTAssertEqual(vm.composerDraft.draftText, "First timed-out launch prompt")
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries.map(\.id), [secondID])

        // Dismissing the second entry leaves loaded draft text untouched.
        vm.composerDraft.removeUnconfirmedPromptRecovery(id: secondID)
        XCTAssertTrue(vm.composerDraft.unconfirmedPromptRecoveries.isEmpty)
        XCTAssertEqual(vm.composerDraft.draftText, "First timed-out launch prompt")
    }

    // MARK: - 4. Round-5 GitHub & Local Kritika Regression Tests

    func testComposerDraftAttachPreservesInputOrderAcrossOutOfOrderConcurrentDecodes() async throws {
        final class OrderGate: @unchecked Sendable {
            private let sem = DispatchSemaphore(value: 0)
            private let lock = NSLock()
            private var acquired = false
            func waitForRelease() -> Bool {
                let ok = sem.wait(timeout: .now() + 2) == .success
                lock.withLock { acquired = ok }
                return ok
            }
            func signalRelease() { sem.signal() }
            var didAcquireSignal: Bool { lock.withLock { acquired } }
        }
        let gate = OrderGate()
        let draft = ComposerDraftState()
        let firstURL = URL(fileURLWithPath: "/tmp/first.png")
        let secondURL = URL(fileURLWithPath: "/tmp/second.png")

        let tasks = ComposerDraftState.attach(
            dataList: [Data([0x01])],
            urls: [firstURL, secondURL],
            to: draft,
            fileLoader: { url in
                if url == firstURL {
                    _ = gate.waitForRelease()
                    return .success(AgentPendingAttachment(filename: "first.png", mimeType: "image/png", localURL: url, byteCount: 10))
                } else {
                    return .success(AgentPendingAttachment(filename: "second.png", mimeType: "image/png", localURL: url, byteCount: 20))
                }
            },
            memoryLoader: { _, _ in
                .success(AgentPendingAttachment(filename: "third-memory.png", mimeType: "image/png", byteCount: 30))
            },
            onError: { _ in }
        )
        XCTAssertEqual(tasks.count, 3)

        // Wait deterministically for tasks[1] and tasks[2] to complete while tasks[0] is still blocked.
        await tasks[1].value
        await tasks[2].value
        XCTAssertTrue(
            draft.attachments.isEmpty,
            "Out-of-order completions must remain buffered behind blocked head index 0"
        )

        gate.signalRelease()
        await tasks[0].value
        XCTAssertTrue(gate.didAcquireSignal, "Head task must have waited for explicit signal without timing out")
        XCTAssertEqual(
            draft.attachments.map(\.filename),
            ["first.png", "second.png", "third-memory.png"],
            "Concurrent attachment decodes finishing out of order must preserve input order"
        )
    }

    func testComposerDraftClearWipesRecoveriesWhileClearDraftPreservesThemAndStaleLaunchIgnored() async throws {
        let suiteName = "thurm.test.launcher.clear.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let pane = PaneKey(testHost, 9409)
        let store = AgentStreamStore.shared
        let vm = AgentChatPaneViewModel(pane: pane, store: store)
        let opt = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, modes: [.standard])
        vm.launcherState.applyOptions([opt], host: testHost, preferences: AgentLauncherPreferences(defaults: defaults))

        // 1. clearDraft preserves unconfirmedPromptRecoveries, while clear() wipes them.
        vm.composerDraft.appendUnconfirmedPromptRecovery(prompt: "Timed-out prompt", reason: "timeout")
        vm.composerDraft.draftText = "Current text"
        vm.composerDraft.clearDraft()
        XCTAssertEqual(vm.composerDraft.draftText, "")
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries.count, 1)
        vm.composerDraft.clear()
        XCTAssertTrue(vm.composerDraft.unconfirmedPromptRecoveries.isEmpty)

        // 2. Verify generation guard AND hasAgent guard independently across both catch (error) and do (unpreserved outcome) paths.
        @MainActor final class StaleLaunchGate {
            var release: (@MainActor () -> Void)?
            var startedCont: CheckedContinuation<Void, Never>?
            var replyPayload: [String: Any] = ["error": "stale failure"]
            var promptOutcome: AgentInitialPromptOutcome = .unconfirmedDelivery("timed out")
        }
        let gate = StaleLaunchGate()
        let transport = AgentLauncherService.Transport(
            hasCapability: { _, _ in true },
            isConnected: { _ in true },
            connectionEpoch: { _ in 1 },
            requestAsync: { _, _, _, completion in
                let payload = gate.replyPayload
                gate.release = { completion(payload) }
                gate.startedCont?.resume()
                gate.startedCont = nil
            },
            cachedPresets: { _ in [] },
            paneInfo: { _ in nil },
            gridMetrics: { _ in (120, 36, 8, 16) },
            prepareWorktree: { _, _, _, _ in self.sampleTaskRecord() },
            cleanupWorktreeTask: { _, _ in nil },
            setTaskPane: { _, _ in },
            openLaunchedPaneInChat: { _, _ in },
            surfacePromptOutcomeInDestination: { _, _, _ in false },
            dispatchInitialPrompt: { _, _, _ in gate.promptOutcome }
        )
        let service = AgentLauncherService(transport: transport, preferences: AgentLauncherPreferences(defaults: defaults))

        func startLaunch(_ prompt: String) async throws -> Task<Void, Never> {
            gate.release = nil
            vm.composerDraft.draftText = prompt
            var task: Task<Void, Never>?
            await withCheckedContinuation { cont in
                gate.startedCont = cont
                task = vm.launchAgentFromDraft(service: service)
                if task == nil {
                    gate.startedCont = nil
                    cont.resume()
                }
            }
            return try XCTUnwrap(task)
        }

        // 2a. Catch branch: explicit clear() (pane close / session wipe) suppresses all mutations and recoveries.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9409, agentKind: nil))
        XCTAssertFalse(vm.paneState.hasAgent)
        gate.replyPayload = ["error": "stale failure"]
        let catchClearTask = try await startLaunch("Catch clear prompt")
        vm.composerDraft.clear()
        XCTAssertFalse(vm.paneState.hasAgent)
        try XCTUnwrap(gate.release)()
        await catchClearTask.value
        XCTAssertFalse(vm.launcherState.isLaunching)
        XCTAssertEqual(vm.composerDraft.draftText, "")
        XCTAssertNil(vm.composerDraft.composerBannerError)
        XCTAssertNil(vm.launcherState.errorMessage)
        XCTAssertTrue(vm.composerDraft.unconfirmedPromptRecoveries.isEmpty)

        // 2b. Catch branch: paneState.hasAgent becomes true while launch is in flight -> leaves draftText and
        //     composerBannerError untouched while preserving the failed prompt as a copy-only recovery.
        let catchAgentTask = try await startLaunch("Catch agent prompt")
        let genDuringCatchAgent = vm.composerDraft.generation
        vm.composerDraft.draftText = "Active agent draft"
        store.notePaneInfoUpdated(try makePaneInfo(id: 9409, agentKind: "claude", status: "Idle", sessionId: "sess-live-1"))
        XCTAssertTrue(vm.paneState.hasAgent)
        XCTAssertEqual(vm.composerDraft.generation, genDuringCatchAgent)
        try XCTUnwrap(gate.release)()
        await catchAgentTask.value
        XCTAssertFalse(vm.launcherState.isLaunching)
        XCTAssertEqual(vm.composerDraft.draftText, "Active agent draft")
        XCTAssertNil(vm.composerDraft.composerBannerError)
        XCTAssertNil(vm.launcherState.errorMessage)
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries.count, 1)
        let catchRecovery = try XCTUnwrap(vm.composerDraft.unconfirmedPromptRecoveries.first)
        XCTAssertEqual(catchRecovery.prompt, "Catch agent prompt")
        XCTAssertFalse(catchRecovery.allowLoadIntoDraft, "Superseded launch recovery must be copy-only")
        // Attempting to load a copy-only recovery into the live agent draft must be a no-op.
        vm.composerDraft.loadUnconfirmedPromptRecovery(id: catchRecovery.id)
        XCTAssertEqual(vm.composerDraft.draftText, "Active agent draft")
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries.count, 1)
        vm.composerDraft.clear()

        // 2b-ii. Catch branch: draft superseded by replaceDraft (without clear) while hasAgent == false ->
        //        leaves draftText, composerBannerError, and launcherState.errorMessage untouched and records
        //        a copy-only recovery.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9409, agentKind: nil))
        XCTAssertFalse(vm.paneState.hasAgent)
        gate.replyPayload = ["error": "stale failure"]
        let catchReplaceTask = try await startLaunch("Catch replace prompt")
        let clearGenBeforeReplace = vm.composerDraft.clearGeneration
        vm.composerDraft.replaceDraft(text: "Fresh error-path draft")
        XCTAssertEqual(vm.composerDraft.clearGeneration, clearGenBeforeReplace)
        XCTAssertFalse(vm.paneState.hasAgent)
        try XCTUnwrap(gate.release)()
        await catchReplaceTask.value
        XCTAssertFalse(vm.launcherState.isLaunching)
        XCTAssertEqual(vm.composerDraft.draftText, "Fresh error-path draft")
        XCTAssertNil(vm.composerDraft.composerBannerError)
        XCTAssertNil(vm.launcherState.errorMessage)
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries.count, 1)
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries[0].prompt, "Catch replace prompt")
        XCTAssertFalse(vm.composerDraft.unconfirmedPromptRecoveries[0].allowLoadIntoDraft)
        vm.composerDraft.clear()

        // 2c. Do branch (.unconfirmedDelivery, !preservedInDestination): draft superseded by replaceDraft (without clear)
        //     leaves draftText/composerBannerError untouched and preserves copy-only recovery.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9409, agentKind: nil))
        gate.replyPayload = ["PaneCreated": ["pane": NSNumber(value: UInt64(99))]]
        gate.promptOutcome = .unconfirmedDelivery("thurmd did not answer in time")
        let doGenTask = try await startLaunch("Do gen unconfirmed prompt")
        vm.composerDraft.replaceDraft(text: "Fresh user draft")
        XCTAssertFalse(vm.paneState.hasAgent)
        try XCTUnwrap(gate.release)()
        await doGenTask.value
        XCTAssertFalse(vm.launcherState.isLaunching)
        XCTAssertEqual(vm.composerDraft.draftText, "Fresh user draft")
        XCTAssertNil(vm.composerDraft.composerBannerError)
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries.count, 1)
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries[0].prompt, "Do gen unconfirmed prompt")
        XCTAssertFalse(vm.composerDraft.unconfirmedPromptRecoveries[0].allowLoadIntoDraft)
        vm.composerDraft.clear()

        // 2d. Do branch (.definiteRejection, !preservedInDestination): hasAgent becomes true -> leaves draftText and
        //     composerBannerError untouched while preserving the rejected prompt as a copy-only recovery.
        gate.promptOutcome = .definiteRejection("agent exited")
        let doAgentTask = try await startLaunch("Do agent rejected prompt")
        let genDuringDoAgent = vm.composerDraft.generation
        store.notePaneInfoUpdated(try makePaneInfo(id: 9409, agentKind: "claude", status: "Idle", sessionId: "sess-live-2"))
        XCTAssertTrue(vm.paneState.hasAgent)
        XCTAssertEqual(vm.composerDraft.generation, genDuringDoAgent)
        try XCTUnwrap(gate.release)()
        await doAgentTask.value
        XCTAssertFalse(vm.launcherState.isLaunching)
        XCTAssertEqual(vm.composerDraft.draftText, "")
        XCTAssertNil(vm.composerDraft.composerBannerError)
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries.count, 1)
        XCTAssertEqual(vm.composerDraft.unconfirmedPromptRecoveries[0].prompt, "Do agent rejected prompt")
        XCTAssertFalse(vm.composerDraft.unconfirmedPromptRecoveries[0].allowLoadIntoDraft)
        vm.composerDraft.clear()

        // 2e. Do branch (.unconfirmedDelivery, !preservedInDestination): explicit clear() drops stale recovery cleanly.
        store.notePaneInfoUpdated(try makePaneInfo(id: 9409, agentKind: nil))
        gate.promptOutcome = .unconfirmedDelivery("thurmd did not answer in time")
        let doClearTask = try await startLaunch("Do clear unconfirmed prompt")
        vm.composerDraft.clear()
        try XCTUnwrap(gate.release)()
        await doClearTask.value
        XCTAssertFalse(vm.launcherState.isLaunching)
        XCTAssertEqual(vm.composerDraft.draftText, "")
        XCTAssertNil(vm.composerDraft.composerBannerError)
        XCTAssertTrue(vm.composerDraft.unconfirmedPromptRecoveries.isEmpty)
    }

    func testValidateInitialPromptPreservesFormatCharactersAndAllowsControlOnlyPrompt() {
        // ZWJ family emoji and Persian ZWNJ (Unicode Cf) must be preserved intact.
        let emojiWithZWJ = "Fix \u{1F469}\u{200D}\u{1F4BB} and \u{0645}\u{06CC}\u{200C}\u{062E}\u{0648}\u{0627}\u{0647}\u{0645}"
        XCTAssertEqual(AgentLaunchRequest.validateInitialPrompt(emojiWithZWJ), .success(emojiWithZWJ))

        // Control-only string strips Cc controls to empty and returns .success(nil), NOT .promptTooLarge.
        XCTAssertEqual(AgentLaunchRequest.validateInitialPrompt("\u{0007}\u{0008}\u{001B}"), .success(nil))

        // Preserves \n and \t while stripping Cc controls.
        XCTAssertEqual(AgentLaunchRequest.validateInitialPrompt("Line 1\r\n\tLine\u{0007} 2"), .success("Line 1\n\tLine 2"))

        // Rejects over-limit prompts explicitly with .promptTooLarge.
        let oversized = String(repeating: "a", count: AgentLaunchRequest.maxInitialPromptBytes + 1)
        XCTAssertEqual(AgentLaunchRequest.validateInitialPrompt(oversized), .failure(.promptTooLarge))
    }

    func testAgentPromptQueueRepeatedErrorDoesNotRePauseAndFailedSendNowClearsStalePause() throws {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey(testHost, 9410)
        var status: AgentStatus = .working
        var shouldFail = false
        var sent: [String] = []

        queue.isConnected = { _ in true }
        queue.agentForPane = { _ in
            AgentState(name: "Claude", kind: "claude", status: status)
        }
        queue.submitPrompt = { _, text, _, completion in
            if shouldFail {
                completion(.failure(NSError(domain: "test", code: 1, userInfo: [NSLocalizedDescriptionKey: "pane not ready for an agent prompt"])))
            } else {
                sent.append(text)
                completion(.success(()))
            }
        }

        // 1. Repeated .error status ticks after manual Resume must NOT re-pause the queue.
        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L1", promptText: "First", singleLineFallback: "First")
        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L2", promptText: "Second", singleLineFallback: "Second")
        status = .error
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Error"))
        XCTAssertTrue(queue.state(for: pane).isPaused)

        queue.resumeQueue(for: pane)
        XCTAssertEqual(sent, ["First"])
        XCTAssertFalse(queue.state(for: pane).isPaused)

        // Repeated .error tick while already in .error must NOT re-pause "Second".
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Error"))
        XCTAssertFalse(queue.state(for: pane).isPaused, "Repeated .error ticks must not re-pause after explicit Resume")

        // 2. Paused 1-item queue drained via sendNextNow that fails with non-busy error clears stale isPaused.
        queue.pauseQueue(for: pane)
        XCTAssertTrue(queue.state(for: pane).isPaused)
        shouldFail = true
        queue.sendNextNow(for: pane)
        XCTAssertNotNil(queue.state(for: pane).failedPrompt)
        XCTAssertTrue(queue.state(for: pane).queued.isEmpty)
        XCTAssertFalse(queue.state(for: pane).isPaused, "Failed sendNextNow leaving queued empty must clear stale isPaused")

        queue.discardFailedPrompt(for: pane)
        XCTAssertFalse(queue.state(for: pane).isPaused)
        shouldFail = false
        status = .working
        queue.enqueueOrSend(pane: pane, locationLabel: "b.swift:L9", promptText: "Third", singleLineFallback: "Third")
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Working"))
        status = .idle
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Idle"))
        XCTAssertEqual(sent, ["First", "Third"])
    }

    func testAgentStreamStoreInitialSessionMetadataErrorResumeSessionCleanupStaleSendTokensAndMountedObserver() throws {
        let store = AgentStreamStore.shared
        let freshHost = HostId("initial-session-host-\(UUID().uuidString)")
        let pane = PaneKey(freshHost, 9411)
        defer {
            store.clearPane(pane)
            store.noteHostResynced(freshHost)
            SessionManager.shared.panes.removeValue(forKey: pane)
        }

        var connected = true
        var epoch = 1
        var submitted: [String] = []
        var heldCompletions: [(@MainActor @Sendable (Any?) -> Void)] = []
        var holdNextRequest = false

        store.isConnected = { _ in connected }
        store.connectionEpoch = { _ in epoch }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submitted.append(text)
                if holdNextRequest {
                    heldCompletions.append(completion)
                } else {
                    completion(["AgentPrompt": "Submitted"])
                }
                return
            }
            completion(nil)
        }

        // 1. Initial session before first PaneActivity: SessionManager.shared.panes metadata unlocks Resume & Send Now.
        SessionManager.shared.panes[pane] = try makePaneInfo(host: freshHost, id: 9411, status: "Idle", sessionId: "sess-init")
        store.queuePrompt(pane: pane, text: "Initial follow-up", attachments: [])
        store.pauseQueue(for: pane, reason: .user)
        XCTAssertTrue(store.canResumeQueue(for: pane))
        XCTAssertTrue(store.canSendQueuedPromptNow(for: pane))
        store.resumeQueue(for: pane)
        XCTAssertEqual(submitted, ["Initial follow-up"])

        // 2. Repeated .error ticks do not re-pause after explicit resumeQueue, and resumeQueue dispatches on .error.
        store.notePaneInfoUpdated(try makePaneInfo(host: freshHost, id: 9411, status: "Working", sessionId: "sess-init"))
        store.queuePrompt(pane: pane, text: "Err 1", attachments: [])
        store.queuePrompt(pane: pane, text: "Err 2", attachments: [])
        store.notePaneInfoUpdated(try makePaneInfo(host: freshHost, id: 9411, status: "Error", sessionId: "sess-init"))
        XCTAssertTrue(store.promptQueue(for: pane).isPaused)
        XCTAssertEqual(store.promptQueue(for: pane).pauseReason, .turnError)

        store.resumeQueue(for: pane)
        XCTAssertEqual(submitted, ["Initial follow-up", "Err 1"], "resumeQueue must dispatch immediately while status is .error")
        XCTAssertFalse(store.promptQueue(for: pane).isPaused)

        store.notePaneInfoUpdated(try makePaneInfo(host: freshHost, id: 9411, status: "Error", sessionId: "sess-init"))
        XCTAssertFalse(store.promptQueue(for: pane).isPaused, "Repeated .error ticks must not re-pause")

        // 3. Mounted AgentChatPaneViewModel rebinds live paneState on post-reconnect notePaneInfoUpdated even
        //    without subscribe, and .requestIssued disconnect surfaces unconfirmedDeliveryMessage on an empty queue.
        let vm = AgentChatPaneViewModel(pane: pane, store: store)
        store.registerStreamObserver(vm, for: pane)
        defer { store.unregisterStreamObserver(vm, for: pane) }
        holdNextRequest = true
        store.notePaneInfoUpdated(try makePaneInfo(host: freshHost, id: 9411, status: "Idle", sessionId: "sess-init"))
        XCTAssertEqual(submitted, ["Initial follow-up", "Err 1", "Err 2"])
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty)
        XCTAssertEqual(heldCompletions.count, 1)

        connected = false
        epoch += 1
        store.clearHost(freshHost)
        XCTAssertNotNil(vm.paneState.promptQueue.unconfirmedDeliveryMessage, "Mounted view must see unconfirmed delivery notice immediately on disconnect")
        XCTAssertNotNil(store.promptQueue(for: pane).unconfirmedDeliveryMessage, "Disconnect during .requestIssued must surface unconfirmed delivery notice")
        XCTAssertTrue(store.promptQueue(for: pane).items.isEmpty)

        // 4. Stale pre-disconnect send completion must NOT clear a newer post-reconnect send's isSending / drainInFlight.
        let staleCompletion = heldCompletions.removeFirst()
        connected = true
        store.notePaneInfoUpdated(try makePaneInfo(host: freshHost, id: 9411, status: "Working", sessionId: "sess-init"))
        XCTAssertIdentical(vm.paneState, store.paneState(for: pane), "Mounted observer must rebind to live paneState on notePaneInfoUpdated after clearHost")
        store.queuePrompt(pane: pane, text: "Post-reconnect send", attachments: [])
        store.notePaneInfoUpdated(try makePaneInfo(host: freshHost, id: 9411, status: "Idle", sessionId: "sess-init"))
        XCTAssertTrue(store.sendingPanes.contains(pane))
        XCTAssertTrue(store.drainInFlight.contains(pane))
        XCTAssertTrue(vm.paneState.isSending)

        // Fire stale pre-disconnect completion while newer send is still in flight!
        staleCompletion(["error": "connection lost"])
        XCTAssertTrue(store.sendingPanes.contains(pane), "Stale completion must not clear newer send's sendingPanes")
        XCTAssertTrue(store.drainInFlight.contains(pane), "Stale completion must not clear newer send's drainInFlight")
        XCTAssertTrue(vm.paneState.isSending, "Stale completion must not clear newer send's isSending")

        // Finish newer send cleanly.
        heldCompletions.removeFirst()(["AgentPrompt": "Submitted"])
        XCTAssertFalse(store.sendingPanes.contains(pane))
        XCTAssertFalse(store.drainInFlight.contains(pane))
        XCTAssertFalse(vm.paneState.isSending)

        // 5. Empty retained entry with unconfirmedDeliveryMessage clears on confirmed session change.
        store.notePaneInfoUpdated(try makePaneInfo(host: freshHost, id: 9411, status: "Working", sessionId: "sess-init"))
        store.queuePrompt(pane: pane, text: "Will time out", attachments: [])
        holdNextRequest = false
        store.requestAsync = { _, _, _, completion in completion(nil) }
        store.notePaneInfoUpdated(try makePaneInfo(host: freshHost, id: 9411, status: "Idle", sessionId: "sess-init"))
        XCTAssertTrue(store.promptQueue(for: pane).items.isEmpty)
        XCTAssertNotNil(store.promptQueue(for: pane).unconfirmedDeliveryMessage)

        store.notePaneInfoUpdated(try makePaneInfo(host: freshHost, id: 9411, status: "Idle", sessionId: "sess-brand-new"))
        XCTAssertNil(store.promptQueue(for: pane).unconfirmedDeliveryMessage, "Session change must clear retained empty unconfirmed delivery notice")
        XCTAssertEqual(store.promptQueue(for: pane), .empty)
    }

    func testLauncherStatePreservesModelChoiceAcrossRefreshAndSamePresetSelection() throws {
        let suiteName = "thurm.test.launcher.model.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let prefs = AgentLauncherPreferences(defaults: defaults)
        let options = [
            AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, defaultModel: "sonnet", models: ["sonnet", "opus"], modes: [.standard]),
            AgentLaunchOption(kind: "codex", name: "Codex", preset: "codex", available: true, defaultModel: "gpt-5.4", models: ["gpt-5.4"], modes: [.standard]),
        ]

        let state = AgentLauncherState()
        state.applyOptions(options, host: "host-m", preferences: prefs)
        XCTAssertEqual(state.selectedModel, "sonnet")

        // User chooses explicit Default (nil) -> preserved across refresh and re-selecting same preset.
        state.selectModel(nil)
        XCTAssertNil(state.selectedModel)
        state.applyOptions(options, host: "host-m", preferences: prefs)
        XCTAssertNil(state.selectedModel, "Refreshing options must preserve explicit Default (nil) model choice")
        state.selectPreset("claude", host: "host-m", preferences: prefs)
        XCTAssertNil(state.selectedModel, "Re-selecting active preset must preserve explicit Default (nil) model choice")

        // User chooses non-default model ("opus") -> preserved across refresh and same-preset selection.
        state.selectModel("opus")
        state.applyOptions(options, host: "host-m", preferences: prefs)
        XCTAssertEqual(state.selectedModel, "opus")

        // Switching to a different preset adopts that preset's default model.
        state.selectPreset("codex", host: "host-m", preferences: prefs)
        XCTAssertEqual(state.selectedModel, "gpt-5.4")
    }

    func testInlinePlanCardParsesWriteTodosDescriptionCRLFAndCachesOnPaneAgentStream() throws {
        // 1. write_todos JSON with "description" key.
        let writeTodosJSON = """
        {"todos":[
          {"description":"Inspect crash logs","status":"completed"},
          {"description":"Patch race condition","status":"in_progress"}
        ]}
        """
        let jsonItem = AgentItem(seq: 1, kind: .toolCall(callId: "t1", name: "write_todos", summary: "Update todos", detail: writeTodosJSON, isDiff: false))
        let stream = PaneAgentStream()
        stream.applySnapshot(
            AgentStreamSnapshot(pane: 1, supported: true, agentKind: "claude", sessionId: "s1", items: [jsonItem], hasMore: false, totalItems: 1),
            prepend: false
        )
        let cachedModel = try XCTUnwrap(AgentPlanCardModel.resolve(todoList: nil, cachedTranscriptPlan: stream.cachedTranscriptPlan))
        XCTAssertEqual(cachedModel.steps.map(\.text), ["Inspect crash logs", "Patch race condition"])
        XCTAssertEqual(cachedModel.steps.map(\.status), [.done, .active])

        // 2. CRLF markdown checklist + `* [/] ` active marker.
        let crlfMarkdown = "- [x] Done step\r\n* [/] Active star step\r\n* [ ] Pending step\r\n"
        let mdSteps = try XCTUnwrap(AgentPlanCardModel.parseSteps(from: crlfMarkdown))
        XCTAssertEqual(mdSteps.map(\.text), ["Done step", "Active star step", "Pending step"])
        XCTAssertEqual(mdSteps.map(\.status), [.done, .active, .pending])
    }

    // MARK: - 5. Round-6 Kritika Regression Tests

    func testLauncherLoadOptionsSupersedesInFlightLoadOnReconnectWithoutDroppingReload() async throws {
        let suiteName = "thurm.test.launcher.supersede.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        @MainActor final class LoadGate {
            var connected = true
            var epoch = 1
            var requestedMethods: [String] = []
            var heldCompletions: [(@MainActor @Sendable (Any?) -> Void)] = []
            var startedCont: CheckedContinuation<Void, Never>?
        }
        let gate = LoadGate()

        let transport = AgentLauncherService.Transport(
            hasCapability: { _, cap in cap == "agent-launcher" },
            isConnected: { _ in gate.connected },
            connectionEpoch: { _ in gate.epoch },
            requestAsync: { obj, _, _, completion in
                if let method = obj as? String {
                    gate.requestedMethods.append(method)
                }
                gate.heldCompletions.append(completion)
                gate.startedCont?.resume()
                gate.startedCont = nil
            },
            cachedPresets: { _ in [] },
            paneInfo: { _ in nil },
            gridMetrics: { _ in (120, 36, 8, 16) },
            prepareWorktree: { _, _, _, _ in self.sampleTaskRecord() },
            cleanupWorktreeTask: { _, _ in nil },
            setTaskPane: { _, _ in },
            openLaunchedPaneInChat: { _, _ in },
            surfacePromptOutcomeInDestination: { _, _, _ in true },
            dispatchInitialPrompt: { _, _, _ in .delivered }
        )
        let service = AgentLauncherService(transport: transport, preferences: AgentLauncherPreferences(defaults: defaults))
        let state = AgentLauncherState()

        var task1: Task<Void, Never>?
        var task2: Task<Void, Never>?
        defer {
            let remaining = gate.heldCompletions
            gate.heldCompletions.removeAll()
            for complete in remaining {
                complete(nil)
            }
        }

        // Start epoch-1 load (held in flight).
        await withCheckedContinuation { cont in
            gate.startedCont = cont
            task1 = Task { @MainActor in
                defer {
                    gate.startedCont?.resume()
                    gate.startedCont = nil
                }
                await state.loadOptions(for: testHost, service: service)
            }
        }
        XCTAssertTrue(state.isLoadingOptions)
        XCTAssertEqual(gate.heldCompletions.count, 1)

        // Reconnect bumps epoch to 2 while epoch-1 load is still in flight -> must NOT exit early!
        gate.epoch = 2
        await withCheckedContinuation { cont in
            gate.startedCont = cont
            task2 = Task { @MainActor in
                defer {
                    gate.startedCont?.resume()
                    gate.startedCont = nil
                }
                await state.loadOptions(for: testHost, service: service)
            }
        }
        guard gate.heldCompletions.count == 2 else {
            XCTFail("Reconnect loadOptions must supersede in-flight load instead of exiting early (got \(gate.heldCompletions.count) requests)")
            let remaining = gate.heldCompletions
            gate.heldCompletions.removeAll()
            for complete in remaining { complete(nil) }
            await task1?.value
            await task2?.value
            return
        }

        // Epoch-2 reply lands first -> applies fresh options and epoch 2.
        let complete1 = gate.heldCompletions.removeFirst()
        let complete2 = gate.heldCompletions.removeFirst()
        complete2([
            "AgentLaunchOptions": [[
                "kind": "codex",
                "name": "Codex",
                "preset": "codex",
                "available": true,
                "default_model": "gpt-5.4",
                "models": ["gpt-5.4"],
                "modes": ["standard"],
            ]],
        ])
        await task2?.value
        XCTAssertEqual(state.options.map(\.preset), ["codex"])
        XCTAssertEqual(state.loadedConnectionEpoch, 2)
        XCTAssertFalse(state.isLoadingOptions)

        // Stale epoch-1 reply lands later -> ignored, must NOT overwrite epoch-2 options.
        complete1([
            "AgentLaunchOptions": [[
                "kind": "claude",
                "name": "Claude",
                "preset": "claude",
                "available": true,
                "default_model": "sonnet",
                "models": ["sonnet"],
                "modes": ["standard"],
            ]],
        ])
        await task1?.value
        XCTAssertEqual(state.options.map(\.preset), ["codex"], "Stale loadOptions reply must not overwrite newer reconnect options")
        XCTAssertEqual(state.loadedConnectionEpoch, 2)

        // Disconnect while a new epoch-3 load is in flight: failed ListAgentLaunchOptions must NOT send
        // ListAgentPresets fallback AND must NOT stamp loadedConnectionEpoch=3 or overwrite existing options.
        gate.epoch = 3
        gate.requestedMethods.removeAll()
        var task3: Task<Void, Never>?
        await withCheckedContinuation { cont in
            gate.startedCont = cont
            task3 = Task { @MainActor in
                defer {
                    gate.startedCont?.resume()
                    gate.startedCont = nil
                }
                await state.loadOptions(for: testHost, service: service)
            }
        }
        guard gate.heldCompletions.count == 1 else {
            XCTFail("Expected in-flight epoch-3 request")
            await task3?.value
            return
        }
        gate.connected = false
        let complete3 = gate.heldCompletions.removeFirst()
        complete3(nil)
        await task3?.value
        XCTAssertEqual(gate.requestedMethods, ["ListAgentLaunchOptions"], "Disconnected fetchOptions must bail before ListAgentPresets fallback")
        XCTAssertFalse(state.isLoadingOptions)
        XCTAssertEqual(state.loadedConnectionEpoch, 2, "Stale epoch-3 load after disconnect must not stamp loadedConnectionEpoch")
        XCTAssertEqual(state.options.map(\.preset), ["codex"], "Stale epoch-3 load after disconnect must not overwrite options")

        // Connected epoch bump while an epoch-4 load is in flight (transport stays connected, epoch advances to 5):
        // failed ListAgentLaunchOptions must ALSO bail before ListAgentPresets fallback and never overwrite options.
        gate.connected = true
        gate.epoch = 4
        gate.requestedMethods.removeAll()
        var task4: Task<Void, Never>?
        await withCheckedContinuation { cont in
            gate.startedCont = cont
            task4 = Task { @MainActor in
                defer {
                    gate.startedCont?.resume()
                    gate.startedCont = nil
                }
                await state.loadOptions(for: testHost, service: service)
            }
        }
        guard gate.heldCompletions.count == 1 else {
            XCTFail("Expected in-flight epoch-4 request")
            await task4?.value
            return
        }
        gate.epoch = 5
        let complete4 = gate.heldCompletions.removeFirst()
        complete4(nil)
        await task4?.value
        XCTAssertEqual(gate.requestedMethods, ["ListAgentLaunchOptions"], "Connected epoch-bumped fetchOptions must bail before ListAgentPresets fallback")
        XCTAssertFalse(state.isLoadingOptions)
        XCTAssertEqual(state.loadedConnectionEpoch, 2, "Epoch-bumped load must not stamp stale epoch")
        XCTAssertEqual(state.options.map(\.preset), ["codex"], "Epoch-bumped load must not overwrite options")
    }

    func testAgentPromptQueuePostDisconnectResumeSeedsStatusAndSendNextNowClearsPauseImmediately() throws {
        let queue = AgentPromptQueue.shared
        let pane = PaneKey(testHost, 9410)
        var status: AgentStatus = .working
        var permission: UInt64? = nil
        var connected = true
        var sent: [String] = []
        var refreshCalls = 0
        var heldCompletion: (@MainActor @Sendable (Result<Void, Error>) -> Void)?
        var holdSubmit = false
        let prevRefresh = queue.refreshPaneInfo
        defer { queue.refreshPaneInfo = prevRefresh }

        queue.isConnected = { _ in connected }
        queue.agentForPane = { _ in
            AgentState(name: "Claude", kind: "claude", status: status, permission: permission)
        }
        queue.refreshPaneInfo = { _ in refreshCalls += 1 }
        queue.submitPrompt = { _, text, _, completion in
            if holdSubmit {
                heldCompletion = { res in
                    if case .success = res { sent.append(text) }
                    completion(res)
                }
            } else {
                sent.append(text)
                completion(.success(()))
            }
        }

        // 1. handleDisconnect clears lastObservedStatus -> resumeQueue on .error seeds .error so next .error tick does NOT re-pause.
        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L1", promptText: "Err item 1", singleLineFallback: "Err item 1")
        queue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L2", promptText: "Err item 2", singleLineFallback: "Err item 2")
        connected = false
        queue.handleDisconnect(host: testHost)
        XCTAssertTrue(queue.state(for: pane).isPaused)

        connected = true
        status = .error
        queue.resumeQueue(for: pane)
        XCTAssertEqual(sent, ["Err item 1"])
        XCTAssertFalse(queue.state(for: pane).isPaused)
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Error"))
        XCTAssertFalse(queue.state(for: pane).isPaused, "Seeded .error status after reconnect resume must prevent repeated .error tick from re-pausing")

        // 2. handleDisconnect -> resumeQueue while .working seeds .working so subsequent .idle drains resumed queue.
        connected = false
        queue.handleDisconnect(host: testHost)
        connected = true
        status = .working
        queue.resumeQueue(for: pane)
        XCTAssertFalse(queue.state(for: pane).isPaused)
        XCTAssertEqual(sent, ["Err item 1"])
        status = .idle
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Idle"))
        XCTAssertEqual(sent, ["Err item 1", "Err item 2"], "Seeded .working status must allow subsequent .idle to drain resumed queue")

        // 3. Paused 1-item queue -> sendNextNow clears isPaused immediately so concurrent enqueue while in-flight does not stay stuck paused.
        status = .working
        queue.enqueueOrSend(pane: pane, locationLabel: "b.swift:L1", promptText: "In-flight item", singleLineFallback: "In-flight item")
        queue.pauseQueue(for: pane)
        XCTAssertTrue(queue.state(for: pane).isPaused)
        holdSubmit = true
        queue.sendNextNow(for: pane)
        XCTAssertFalse(queue.state(for: pane).isPaused, "sendNextNow emptying queue must clear isPaused immediately")
        queue.enqueueOrSend(pane: pane, locationLabel: "b.swift:L2", promptText: "Concurrent follow-up", singleLineFallback: "Concurrent follow-up")
        heldCompletion?(.success(()))
        heldCompletion = nil
        XCTAssertFalse(queue.state(for: pane).isPaused, "Concurrent enqueue during sendNextNow must not stay stuck paused after success")
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["Concurrent follow-up"])

        // 4. Busy race during paused sendNextNow restores wasPaused when re-inserting at front.
        queue.pauseQueue(for: pane)
        XCTAssertTrue(queue.state(for: pane).isPaused)
        queue.sendNextNow(for: pane)
        XCTAssertFalse(queue.state(for: pane).isPaused)
        heldCompletion?(.failure(NSError(domain: "test", code: 2, userInfo: [NSLocalizedDescriptionKey: "the agent is working"])))
        heldCompletion = nil
        XCTAssertTrue(queue.state(for: pane).isPaused, "Busy-race re-insert from paused sendNextNow must restore wasPaused")
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["Concurrent follow-up"])

        // 5. Explicit user Resume while a paused multi-item sendNextNow is in flight clears in-flight wasPaused so
        //    a subsequent busy failure does NOT undo Resume.
        queue.enqueueOrSend(pane: pane, locationLabel: "b.swift:L3", promptText: "Second paused item", singleLineFallback: "Second paused item")
        XCTAssertTrue(queue.state(for: pane).isPaused)
        queue.sendNextNow(for: pane)
        XCTAssertTrue(queue.state(for: pane).isPaused)
        queue.resumeQueue(for: pane)
        XCTAssertFalse(queue.state(for: pane).isPaused)
        heldCompletion?(.failure(NSError(domain: "test", code: 2, userInfo: [NSLocalizedDescriptionKey: "the agent is working"])))
        heldCompletion = nil
        XCTAssertFalse(queue.state(for: pane).isPaused, "Busy recovery must not undo an explicit Resume issued while sendNextNow was in flight")
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["Concurrent follow-up", "Second paused item"])

        // 6. Enqueue while agent is busy with unseeded lastObservedStatus (cold restore / post-disconnect) seeds status
        //    so subsequent .idle transition drains cleanly.
        queue.clearPane(pane)
        holdSubmit = false
        sent.removeAll()
        status = .working
        permission = nil
        queue.enqueueOrSend(pane: pane, locationLabel: "c.swift:L1", promptText: "Seeded on enqueue", singleLineFallback: "Seeded on enqueue")
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["Seeded on enqueue"])
        status = .idle
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Idle"))
        XCTAssertEqual(sent, ["Seeded on enqueue"], "enqueueOrSend must seed lastObservedStatus when unseeded so .working -> .idle drains")

        // 7. dispatch() busy-race failure with unseeded lastObservedStatus seeds busy status/permission without scheduling refreshPaneInfo.
        queue.clearPane(pane)
        sent.removeAll()
        refreshCalls = 0
        status = .idle
        permission = nil
        holdSubmit = true
        queue.enqueueOrSend(pane: pane, locationLabel: "d.swift:L1", promptText: "Busy race unseeded", singleLineFallback: "Busy race unseeded")
        status = .working
        heldCompletion?(.failure(NSError(domain: "test", code: 2, userInfo: [NSLocalizedDescriptionKey: "the agent is working"])))
        heldCompletion = nil
        XCTAssertEqual(refreshCalls, 0, "Known busy agent on dispatch() busy failure must seed baseline instead of refreshing")
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["Busy race unseeded"])
        holdSubmit = false
        status = .idle
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Idle"))
        XCTAssertEqual(sent, ["Busy race unseeded"], "Seeded .working from dispatch() busy failure must allow subsequent .idle to drain")

        // 8a. Stale non-busy baseline (.idle) in lastObservedStatus while agentForPane reports .needsInput
        //     with permission == nil: both enqueueOrSend and dispatch() busy failure must overwrite
        //     lastObservedStatus so a subsequent .idle event auto-drains without calling refreshPaneInfo.
        queue.clearPane(pane)
        sent.removeAll()
        refreshCalls = 0
        status = .idle
        permission = nil
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Idle"))
        status = .needsInput
        permission = nil
        queue.enqueueOrSend(pane: pane, locationLabel: "e.swift:L1", promptText: "Stale idle needsInput enqueue", singleLineFallback: "Stale idle needsInput enqueue")
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["Stale idle needsInput enqueue"])
        status = .idle
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Idle"))
        XCTAssertEqual(sent, ["Stale idle needsInput enqueue"], "enqueueOrSend must overwrite stale .idle baseline when status is .needsInput")

        queue.clearPane(pane)
        sent.removeAll()
        refreshCalls = 0
        status = .idle
        permission = nil
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Idle"))
        holdSubmit = true
        queue.enqueueOrSend(pane: pane, locationLabel: "f.swift:L1", promptText: "Stale idle needsInput dispatch", singleLineFallback: "Stale idle needsInput dispatch")
        status = .needsInput
        permission = nil
        heldCompletion?(.failure(NSError(domain: "test", code: 2, userInfo: [NSLocalizedDescriptionKey: "the agent is working"])))
        heldCompletion = nil
        XCTAssertEqual(refreshCalls, 0)
        holdSubmit = false
        status = .idle
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Idle"))
        XCTAssertEqual(sent, ["Stale idle needsInput dispatch"], "dispatch() busy failure must overwrite stale .idle baseline when status is .needsInput")

        // 8b. Stale non-busy baseline (.idle) while agentForPane reports status == .idle with a pending
        //     permission: both enqueueOrSend and dispatch() busy failure must recognize knownIsBusy and sync
        //     lastObservedPermission so clearing the permission triggers auto-drain without refreshPaneInfo.
        queue.clearPane(pane)
        sent.removeAll()
        refreshCalls = 0
        status = .idle
        permission = nil
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Idle"))
        status = .idle
        permission = 42
        queue.enqueueOrSend(pane: pane, locationLabel: "g.swift:L1", promptText: "Stale idle perm enqueue", singleLineFallback: "Stale idle perm enqueue")
        XCTAssertEqual(queue.state(for: pane).queued.map(\.promptText), ["Stale idle perm enqueue"])
        permission = nil
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Idle"))
        XCTAssertEqual(sent, ["Stale idle perm enqueue"], "enqueueOrSend must sync lastObservedPermission when status is .idle with pending permission")

        queue.clearPane(pane)
        sent.removeAll()
        refreshCalls = 0
        status = .idle
        permission = nil
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Idle"))
        holdSubmit = true
        queue.enqueueOrSend(pane: pane, locationLabel: "h.swift:L1", promptText: "Stale idle perm dispatch", singleLineFallback: "Stale idle perm dispatch")
        status = .idle
        permission = 77
        heldCompletion?(.failure(NSError(domain: "test", code: 2, userInfo: [NSLocalizedDescriptionKey: "the agent is working"])))
        heldCompletion = nil
        XCTAssertEqual(refreshCalls, 0, "dispatch() busy failure with status == .idle and pending permission must sync baseline instead of refreshing")
        holdSubmit = false
        permission = nil
        queue.handlePaneInfoUpdated(try makePaneInfo(id: 9410, status: "Idle"))
        XCTAssertEqual(sent, ["Stale idle perm dispatch"], "dispatch() busy failure must sync lastObservedPermission so clearedPermission drains")
    }

    func testAgentStreamStoreHostResyncDeferredErrorResumeAndOverlappingSendTokens() throws {
        let store = AgentStreamStore.shared
        let host = HostId("r6-store-host-\(UUID().uuidString)")
        let paneA = PaneKey(host, 9501)
        let paneB = PaneKey(host, 9502)
        defer {
            store.clearPane(paneA)
            store.clearPane(paneB)
            store.noteHostResynced(host)
            SessionManager.shared.panes.removeValue(forKey: paneA)
            SessionManager.shared.panes.removeValue(forKey: paneB)
        }

        var submitted: [String] = []
        var heldCompletions: [(@MainActor @Sendable (Any?) -> Void)] = []
        var holdNext = false
        store.isConnected = { _ in true }
        store.connectionEpoch = { _ in 2 }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submitted.append(text)
                if holdNext {
                    heldCompletions.append(completion)
                } else {
                    completion(["AgentPrompt": "Submitted"])
                }
                return
            }
            completion(nil)
        }

        // 1. After clearHost, noteHostResynced clears hostsRequiringFreshPaneInfo so newly restored panes
        //    written to SessionManager.shared.panes work without waiting for a live PaneActivity event.
        store.clearHost(host)
        SessionManager.shared.panes[paneA] = try makePaneInfo(host: host, id: 9501, status: "Idle", sessionId: "sess-a")
        store.queuePrompt(pane: paneA, text: "After resync", attachments: [])
        store.pauseQueue(for: paneA, reason: .user)
        XCTAssertFalse(store.canResumeQueue(for: paneA), "Must stay gated before noteHostResynced")

        store.noteHostResynced(host)
        XCTAssertTrue(store.canResumeQueue(for: paneA), "noteHostResynced must unlock fresh SessionManager.shared.panes metadata")
        XCTAssertTrue(store.canSendQueuedPromptNow(for: paneA))
        store.resumeQueue(for: paneA)
        XCTAssertEqual(submitted, ["After resync"])

        // 2. Deferred error-state resume during inline editing drains immediately when editing ends on .error.
        store.notePaneInfoUpdated(try makePaneInfo(host: host, id: 9501, status: "Working", sessionId: "sess-a"))
        store.queuePrompt(pane: paneA, text: "Edit during error", attachments: [])
        let editID = try XCTUnwrap(store.promptQueue(for: paneA).items.first?.id)
        store.notePaneInfoUpdated(try makePaneInfo(host: host, id: 9501, status: "Error", sessionId: "sess-a"))
        XCTAssertTrue(store.promptQueue(for: paneA).isPaused)

        store.setEditingQueuedPrompt(true, for: paneA)
        store.resumeQueue(for: paneA)
        XCTAssertFalse(store.promptQueue(for: paneA).isPaused)
        XCTAssertEqual(submitted, ["After resync"], "Must defer dispatch until inline edit finishes")

        XCTAssertTrue(store.updateQueuedPrompt(id: editID, text: "Edited during error", for: paneA))
        store.setEditingQueuedPrompt(false, for: paneA)
        XCTAssertEqual(submitted, ["After resync", "Edited during error"], "Ending inline edit after deferred error resume must drain immediately on .error")

        // 3. Overlapping same-epoch sendPrompt calls keep sendingPanes/isSending true until BOTH complete.
        holdNext = true
        let paneBState = store.paneState(for: paneB)
        store.sendPrompt(pane: paneB, text: "Overlap 1", attachments: []) { _ in }
        store.sendPrompt(pane: paneB, text: "Overlap 2", attachments: []) { _ in }
        XCTAssertEqual(heldCompletions.count, 2)
        XCTAssertTrue(store.sendingPanes.contains(paneB))
        XCTAssertTrue(paneBState.isSending)

        // Newer send completes first -> older send is still in flight, so isSending MUST remain true!
        let completeFirst = heldCompletions[0]
        let completeSecond = heldCompletions[1]
        completeSecond(["AgentPrompt": "Submitted"])
        XCTAssertTrue(store.sendingPanes.contains(paneB), "Completing newer overlapping send must not clear sendingPanes while earlier send is still in flight")
        XCTAssertTrue(paneBState.isSending)

        // Earlier send completes -> now sendingPanes/isSending clear cleanly.
        completeFirst(["AgentPrompt": "Submitted"])
        XCTAssertFalse(store.sendingPanes.contains(paneB))
        XCTAssertFalse(paneBState.isSending)

        // 4. Post-resync .error resume via SessionManager.shared.panes (when lastKnownPaneInfo is nil) seeds
        //    lastKnownPaneInfo so a subsequent repeated .error notePaneInfoUpdated does NOT spuriously re-pause.
        holdNext = false
        let paneC = PaneKey(host, 9503)
        defer {
            store.clearPane(paneC)
            SessionManager.shared.panes.removeValue(forKey: paneC)
        }
        store.clearHost(host)
        SessionManager.shared.panes[paneC] = try makePaneInfo(host: host, id: 9503, status: "Error", sessionId: "sess-c")
        store.noteHostResynced(host)
        store.queuePrompt(pane: paneC, text: "Post-resync err 1", attachments: [])
        store.queuePrompt(pane: paneC, text: "Post-resync err 2", attachments: [])
        store.pauseQueue(for: paneC, reason: .turnError)

        store.resumeQueue(for: paneC)
        XCTAssertTrue(submitted.contains("Post-resync err 1"))
        XCTAssertFalse(store.promptQueue(for: paneC).isPaused)

        store.notePaneInfoUpdated(try makePaneInfo(host: host, id: 9503, status: "Error", sessionId: "sess-c"))
        XCTAssertFalse(
            store.promptQueue(for: paneC).isPaused,
            "resumeQueue must seed lastKnownPaneInfo so repeated .error tick after resync does not re-pause remaining items"
        )
    }

    func testLauncherPreservesPlanModeAcrossDisconnectRequiresCurrentEpochAndNeverEscalatesPlan() async throws {
        let suiteName = "thurm.test.launcher.mode-disconnect.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let host: HostId = "mode-reconnect-host"
        let pane = PaneKey(host, 9601)
        let coldPane = PaneKey(host, 9602)
        let store = AgentStreamStore.shared
        defer {
            store.clearPane(pane)
            store.clearPane(coldPane)
            store.discardTerminalDrafts(for: host)
            store.noteHostResynced(host)
        }
        store.notePaneInfoUpdated(try makePaneInfo(host: host, id: 9601, agentKind: nil, cwd: "/srv/repo", gitRoot: "/srv/repo"))
        store.notePaneInfoUpdated(try makePaneInfo(host: host, id: 9602, agentKind: nil, cwd: "/srv/repo", gitRoot: "/srv/repo"))

        @MainActor final class ModeReconnectState {
            var connected = true
            var epoch = 1
            var advertisePlanMode = true
            var listPresetsCalls = 0
            var createPaneCalls = 0
        }
        let state = ModeReconnectState()

        let transport = AgentLauncherService.Transport(
            hasCapability: { _, cap in cap == "agent-launcher" },
            isConnected: { _ in state.connected },
            connectionEpoch: { _ in state.epoch },
            requestAsync: { req, _, _, completion in
                if (req as? String) == "ListAgentLaunchOptions" {
                    state.listPresetsCalls += 1
                    let modes = state.advertisePlanMode ? ["standard", "plan"] : ["standard"]
                    completion([
                        "AgentLaunchOptions": [
                            [
                                "kind": "claude",
                                "name": "Claude",
                                "preset": "claude",
                                "available": true,
                                "default_model": "sonnet",
                                "models": ["sonnet"],
                                "modes": modes,
                            ],
                        ],
                    ])
                } else if (req as? [String: Any])?["CreatePane"] != nil {
                    state.createPaneCalls += 1
                    completion(["PaneCreated": ["pane": NSNumber(value: UInt64(9699))]])
                } else {
                    completion(nil)
                }
            },
            cachedPresets: { _ in
                [AgentPreset(name: "Claude", command: ["claude"])]
            },
            paneInfo: { p in try? self.makePaneInfo(host: host, id: p.id, agentKind: nil, cwd: "/srv/repo", gitRoot: "/srv/repo") },
            gridMetrics: { _ in (120, 36, 8, 16) },
            prepareWorktree: { _, _, _, _ in self.sampleTaskRecord() },
            cleanupWorktreeTask: { _, _ in nil },
            setTaskPane: { _, _ in },
            openLaunchedPaneInChat: { _, _ in },
            surfacePromptOutcomeInDestination: { _, _, _ in true },
            dispatchInitialPrompt: { _, _, _ in .delivered }
        )
        let prefs = AgentLauncherPreferences(defaults: defaults)
        let service = AgentLauncherService(transport: transport, preferences: prefs)

        // 0. Cold offline start: loadOptions while disconnected caches offline fallback presets
        //    (loadedConnectionEpoch == nil, loadedViaOfflineFallback == true). launchAgentFromDraft
        //    must stay gated while offline AND after connecting at epoch 1 until epoch-1 options load.
        state.connected = false
        let coldVM = AgentChatPaneViewModel(pane: coldPane, store: store)
        await coldVM.launcherState.loadOptions(for: host, service: service)
        XCTAssertNil(coldVM.launcherState.loadedConnectionEpoch)
        XCTAssertTrue(coldVM.launcherState.loadedViaOfflineFallback)
        XCTAssertNil(coldVM.launchAgentFromDraft(service: service), "Cold offline start must block launch while disconnected")

        state.connected = true
        state.epoch = 1
        XCTAssertFalse(coldVM.launcherState.hasOptionsForCurrentEpoch(1))
        XCTAssertNil(coldVM.launchAgentFromDraft(service: service), "Cold offline start must block launch until epoch-1 options load")
        XCTAssertEqual(state.createPaneCalls, 0)

        await coldVM.launcherState.loadOptions(for: host, service: service)
        XCTAssertFalse(coldVM.launcherState.loadedViaOfflineFallback)
        XCTAssertEqual(coldVM.launcherState.loadedConnectionEpoch, 1)
        XCTAssertTrue(coldVM.launcherState.hasOptionsForCurrentEpoch(1))

        let vm = AgentChatPaneViewModel(pane: pane, store: store)

        // 1. Connected at epoch 1: load options and select Plan mode.
        await vm.launcherState.loadOptions(for: host, service: service)
        XCTAssertEqual(vm.launcherState.loadedConnectionEpoch, 1)
        XCTAssertTrue(vm.launcherState.hasOptionsForCurrentEpoch(1))
        vm.launcherState.selectMode(.plan)
        XCTAssertEqual(vm.launcherState.selectedMode, .plan)
        XCTAssertTrue(vm.launcherState.isSelectedModeSupported)

        // 2. Host disconnects: loadOptions must NOT overwrite connected options with cached
        //    mode-less fallback presets (which would reset .plan to .standard), and Start is blocked.
        state.connected = false
        let listCallsBeforeDisconnect = state.listPresetsCalls
        await vm.launcherState.loadOptions(for: host, service: service)
        XCTAssertEqual(state.listPresetsCalls, listCallsBeforeDisconnect)
        XCTAssertEqual(vm.launcherState.selectedMode, .plan, "Disconnect must preserve selected Plan mode")
        XCTAssertEqual(vm.launcherState.loadedConnectionEpoch, 1)
        XCTAssertFalse(vm.launcherState.hasOptionsForCurrentEpoch(nil))
        XCTAssertFalse(AgentChatLauncherEligibility.canStart(
            isLaunching: false,
            selectedOptionAvailable: true,
            hasAttachments: false,
            workspaceMode: .currentDirectory,
            canUseWorktree: true,
            hasCurrentEpochOptions: vm.launcherState.hasOptionsForCurrentEpoch(nil),
            modeSupported: vm.launcherState.isSelectedModeSupported
        ))
        XCTAssertNil(vm.launchAgentFromDraft(service: service), "Must not launch while disconnected")

        // 3. Reconnect at epoch 2 BEFORE epoch-2 options reload: launch must stay gated on epoch-2 options.
        state.connected = true
        state.epoch = 2
        XCTAssertFalse(vm.launcherState.hasOptionsForCurrentEpoch(2))
        XCTAssertNil(vm.launchAgentFromDraft(service: service), "Must wait for epoch-2 options before launching")
        XCTAssertEqual(state.createPaneCalls, 0)

        // 4. Epoch-2 options reload with Plan still supported -> .plan remains selected and Start unblocks.
        await vm.launcherState.loadOptions(for: host, service: service)
        XCTAssertEqual(vm.launcherState.loadedConnectionEpoch, 2)
        XCTAssertTrue(vm.launcherState.hasOptionsForCurrentEpoch(2))
        XCTAssertEqual(vm.launcherState.selectedMode, .plan, "Reconnect must keep user's Plan mode")
        XCTAssertTrue(vm.launcherState.isSelectedModeSupported)

        // 5. Reconnect at epoch 3 where host NO LONGER advertises Plan mode -> NEVER silently escalate
        //    .plan to .standard; keep .plan selected, flag unsupported, and fail closed in UI & service.
        state.epoch = 3
        state.advertisePlanMode = false
        await vm.launcherState.loadOptions(for: host, service: service)
        XCTAssertEqual(vm.launcherState.loadedConnectionEpoch, 3)
        XCTAssertEqual(vm.launcherState.selectedMode, .plan, "Must never silently escalate .plan to .standard")
        XCTAssertFalse(vm.launcherState.isSelectedModeSupported)
        XCTAssertFalse(AgentChatLauncherEligibility.canStart(
            isLaunching: false,
            selectedOptionAvailable: true,
            hasAttachments: false,
            workspaceMode: .currentDirectory,
            canUseWorktree: true,
            hasCurrentEpochOptions: vm.launcherState.hasOptionsForCurrentEpoch(3),
            modeSupported: vm.launcherState.isSelectedModeSupported
        ))
        XCTAssertNil(vm.launchAgentFromDraft(service: service), "Unsupported Plan mode must fail closed in view model")
        XCTAssertEqual(state.createPaneCalls, 0)
        XCTAssertEqual(
            vm.launcherState.errorMessage,
            AgentLauncherError.unsupportedMode(.plan, "Claude").localizedDescription
        )

        let optWithoutPlan = try XCTUnwrap(vm.launcherState.selectedOption)
        do {
            _ = try await service.launch(
                sourcePane: pane,
                option: optWithoutPlan,
                model: "sonnet",
                mode: .plan,
                workspace: .currentDirectory,
                initialPrompt: nil
            )
            XCTFail("Expected unsupportedMode when launching .plan on option without .plan")
        } catch let err as AgentLauncherError {
            XCTAssertEqual(err, .unsupportedMode(.plan, "Claude"))
        }

        // 6. Explicitly choosing Standard mode recovers cleanly and clears errorMessage.
        vm.launcherState.selectMode(.standard)
        XCTAssertEqual(vm.launcherState.selectedMode, .standard)
        XCTAssertTrue(vm.launcherState.isSelectedModeSupported)
        XCTAssertNil(vm.launcherState.errorMessage, "Selecting a supported recovery mode must clear stale errorMessage")

        // 7. Empty reload ([claude(.plan)] -> [] -> [claude([.standard])]) and automatic preset fallback
        //    (claude unavailable -> codex([.standard])) must NEVER silently escalate read-only .plan to .standard,
        //    while .fullAccess DOES reset to .standard on preset fallback.
        let claudeWithPlan = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, modes: [.standard, .plan, .fullAccess])
        let claudeStandardOnly = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, modes: [.standard])
        let claudeUnavailable = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: false, modes: [.standard, .plan])
        let codexStandardOnly = AgentLaunchOption(kind: "codex", name: "Codex", preset: "codex", available: true, modes: [.standard])

        let reloadState = AgentLauncherState()
        reloadState.applyOptions([claudeWithPlan], host: host, preferences: prefs)
        reloadState.selectMode(.plan)
        XCTAssertEqual(reloadState.selectedMode, .plan)

        // Empty reload -> non-empty single-mode reload must preserve .plan and flag unsupported.
        reloadState.applyOptions([], host: host, preferences: prefs)
        XCTAssertEqual(reloadState.selectedMode, .plan)
        reloadState.applyOptions([claudeStandardOnly], host: host, preferences: prefs)
        XCTAssertEqual(reloadState.selectedMode, .plan, "Empty reload followed by single-mode reload must never silently escalate .plan to .standard")
        XCTAssertFalse(reloadState.isSelectedModeSupported)

        // Automatic fallback from unavailable claude to codex must also preserve .plan.
        reloadState.applyOptions([claudeWithPlan], host: host, preferences: prefs)
        reloadState.selectMode(.plan)
        reloadState.applyOptions([claudeUnavailable, codexStandardOnly], host: host, preferences: prefs)
        XCTAssertEqual(reloadState.selectedPreset, "codex")
        XCTAssertEqual(reloadState.selectedMode, .plan, "Automatic preset fallback must never silently escalate .plan to .standard")
        XCTAssertFalse(reloadState.isSelectedModeSupported)

        // By contrast, .fullAccess DOES still reset to .standard when preset falls back even when
        // the fallback preset itself allows .fullAccess.
        let codexWithFullAccess = AgentLaunchOption(kind: "codex", name: "Codex", preset: "codex", available: true, modes: [.standard, .fullAccess])
        reloadState.applyOptions([claudeWithPlan], host: host, preferences: prefs)
        reloadState.selectMode(.fullAccess)
        XCTAssertEqual(reloadState.selectedMode, .fullAccess)
        reloadState.applyOptions([claudeUnavailable, codexWithFullAccess], host: host, preferences: prefs)
        XCTAssertEqual(reloadState.selectedPreset, "codex")
        XCTAssertEqual(reloadState.selectedMode, .standard, "Automatic preset fallback must explicitly reset .fullAccess to .standard even if fallback supports .fullAccess")
    }

    func testRemoteWorktreeLauncherStateRequiresExplicitLocalCheckoutAndResetsOnHostSwitch() throws {
        let suiteName = "thurm.test.launcher.remote-wt-state.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let prefs = AgentLauncherPreferences(defaults: defaults)
        let state = AgentLauncherState()
        let opt = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, modes: [.standard])
        let remoteA = PaneKey("ssh-a", 101)
        let remoteB = PaneKey("ssh-b", 102)
        let localPane = PaneKey.local(103)

        state.applyOptions([opt], host: remoteA.host, preferences: prefs)
        XCTAssertFalse(
            state.canUseWorktree(for: remoteA, gitRoot: "/srv/remote-repo"),
            "Remote pane must not allow worktree creation until user picks an explicit local checkout"
        )
        XCTAssertTrue(
            state.canUseWorktree(for: localPane, gitRoot: "/Users/dev/local-repo"),
            "Local pane with gitRoot allows worktree creation"
        )
        XCTAssertFalse(
            state.canUseWorktree(for: localPane, gitRoot: nil),
            "Local pane without gitRoot disallows worktree creation"
        )

        state.explicitLocalRepositoryPath = "/Users/dev/chosen-local-repo "
        XCTAssertTrue(state.canUseWorktree(for: remoteA, gitRoot: nil))

        // Switching hosts clears explicitLocalRepositoryPath so a checkout picked for ssh-a never leaks to ssh-b.
        state.applyOptions([opt], host: remoteB.host, preferences: prefs)
        XCTAssertNil(state.explicitLocalRepositoryPath)
        XCTAssertFalse(state.canUseWorktree(for: remoteB, gitRoot: "/srv/other-repo"))
    }

    func testDiscardTerminalDraftsOnHostRemovalClearsQueuesAndKeepsMetadataGateClosedUntilResync() throws {
        let host: HostId = "removed-and-readded-host"
        let otherHost: HostId = "unrelated-surviving-host"
        let pane = PaneKey(host, 9701)
        let paneDirect = PaneKey(host, 9702)
        let otherPane = PaneKey(otherHost, 9703)
        let store = AgentStreamStore.shared
        let promptQueue = AgentPromptQueue.shared

        var connected = true
        var epoch = 1
        var submitted: [String] = []
        let prevRequest = store.requestAsync
        let prevConnected = store.isConnected
        let prevEpoch = store.connectionEpoch
        store.isConnected = { $0 == host ? connected : false }
        store.connectionEpoch = { $0 == host ? epoch : 0 }
        store.requestAsync = { obj, _, _, completion in
            if let dict = obj as? [String: Any],
               let payload = dict["AgentPrompt"] as? [String: Any],
               let text = payload["text"] as? String {
                submitted.append(text)
                completion(["AgentPrompt": "Submitted"])
                return
            }
            completion(nil)
        }
        defer {
            store.requestAsync = prevRequest
            store.isConnected = prevConnected
            store.connectionEpoch = prevEpoch
            store.clearPane(pane)
            store.clearPane(paneDirect)
            store.discardTerminalDrafts(for: host)
            store.noteHostResynced(host)
            promptQueue.clearHost(host)
            promptQueue.clearHost(otherHost)
            SessionManager.shared.panes.removeValue(forKey: pane)
            SessionManager.shared.panes.removeValue(forKey: paneDirect)
        }

        // 1. Mount a registered AgentChatPaneViewModel BEFORE clearHost + discardTerminalDrafts,
        //    seed a busy pane, and queue two prompts on the original host.
        let mountedVM = AgentChatPaneViewModel(pane: pane, store: store)
        store.registerStreamObserver(mountedVM, for: pane)
        defer { store.unregisterStreamObserver(mountedVM, for: pane) }
        store.notePaneInfoUpdated(try makePaneInfo(host: host, id: 9701, status: "Working", sessionId: "orig-s1"))
        store.queuePrompt(pane: pane, text: "Old host prompt 1", attachments: [])
        store.queuePrompt(pane: pane, text: "Old host prompt 2", attachments: [])
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 2)
        XCTAssertEqual(mountedVM.paneState.promptQueue.items.count, 2)

        // 2. Permanent host removal (clearHost followed by discardTerminalDrafts) must clear all queued
        //    prompts AND rebind the mounted viewModel's paneState via livePaneState so no ghost queue remains.
        connected = false
        store.clearHost(host)
        XCTAssertEqual(mountedVM.paneState.promptQueue.items.count, 2, "Transient disconnect preserves paused queue")
        store.discardTerminalDrafts(for: host)
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty, "Permanent host removal must discard queued prompts")
        XCTAssertNil(store.queuedPrompts[pane])
        XCTAssertTrue(
            mountedVM.paneState.promptQueue.isEmpty,
            "discardTerminalDrafts after clearHost must rebind mounted AgentChatPaneViewModel observers to an empty queue"
        )

        // 2b. Direct discardTerminalDrafts WITHOUT a prior clearHost must also clear mounted observer state.
        let directVM = AgentChatPaneViewModel(pane: paneDirect, store: store)
        store.registerStreamObserver(directVM, for: paneDirect)
        defer { store.unregisterStreamObserver(directVM, for: paneDirect) }
        connected = true
        store.noteHostResynced(host)
        store.notePaneInfoUpdated(try makePaneInfo(host: host, id: 9702, status: "Working", sessionId: "orig-s2"))
        store.queuePrompt(pane: paneDirect, text: "Direct discard prompt", attachments: [])
        XCTAssertEqual(directVM.paneState.promptQueue.items.count, 1)
        store.discardTerminalDrafts(for: host)
        XCTAssertTrue(directVM.paneState.promptQueue.isEmpty, "Direct discardTerminalDrafts must clear mounted paneState queue")

        // 2c. Sibling AgentPromptQueue.clearHost(host) purges diff review queues, fails in-flight dispatches
        //     with "Host removed", and leaves unrelated hosts untouched.
        var inFlightResult: AgentPromptQueue.EnqueueResult?
        var queueBusy = false
        promptQueue.isConnected = { _ in true }
        promptQueue.agentForPane = { p in
            AgentState(name: "Claude", kind: "claude", status: (p == otherPane || queueBusy) ? .working : .idle)
        }
        promptQueue.submitPrompt = { _, _, _, _ in
            // Hold in-flight to verify clearHost rejects it with "Host removed".
        }
        promptQueue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L1", promptText: "In-flight review", singleLineFallback: "In-flight review") { result in
            inFlightResult = result
        }
        queueBusy = true
        promptQueue.enqueueOrSend(pane: pane, locationLabel: "a.swift:L2", promptText: "Queued review", singleLineFallback: "Queued review")
        promptQueue.enqueueOrSend(pane: otherPane, locationLabel: "b.swift:L1", promptText: "Surviving host review", singleLineFallback: "Surviving host review")
        XCTAssertTrue(promptQueue.state(for: pane).isSending)
        XCTAssertEqual(promptQueue.state(for: pane).queued.count, 1)
        XCTAssertEqual(promptQueue.state(for: otherPane).queued.count, 1)

        promptQueue.clearHost(host)
        XCTAssertEqual(inFlightResult, .rejected("Host removed"))
        XCTAssertTrue(promptQueue.state(for: pane).queued.isEmpty)
        XCTAssertFalse(promptQueue.state(for: pane).isSending)
        XCTAssertNil(promptQueue.state(for: pane).failedPrompt)
        XCTAssertEqual(promptQueue.state(for: otherPane).queued.map(\.promptText), ["Surviving host review"])

        // 3. Re-add a replacement host under the same HostId: SessionManager.shared.panes has Idle
        //    metadata, but noteHostResynced has NOT fired yet -> queue dispatch MUST stay gated!
        connected = true
        epoch = 2
        SessionManager.shared.panes[pane] = try makePaneInfo(host: host, id: 9701, status: "Idle", sessionId: "new-s1")
        store.queuePrompt(pane: pane, text: "Replacement host prompt", attachments: [])
        store.pauseQueue(for: pane, reason: .user)
        XCTAssertFalse(
            store.canResumeQueue(for: pane),
            "Replacement host reusing same HostId must remain gated until noteHostResynced"
        )
        XCTAssertFalse(store.canSendQueuedPromptNow(for: pane))
        XCTAssertTrue(submitted.isEmpty)

        // 4. Once noteHostResynced fires for the replacement host, the gate opens cleanly.
        store.noteHostResynced(host)
        XCTAssertTrue(store.canResumeQueue(for: pane))
        XCTAssertTrue(store.canSendQueuedPromptNow(for: pane))
        store.resumeQueue(for: pane)
        XCTAssertEqual(submitted, ["Replacement host prompt"])
    }

    func testConfigDrivenHostRemovalPurgesAgentQueuesOnlyWhenConfigLoadedCleanly() throws {
        let host: HostId = "config-removed-host-\(UUID().uuidString)"
        let pane = PaneKey(host, 9711)
        let store = AgentStreamStore.shared
        let promptQueue = AgentPromptQueue.shared
        let remotes = Remotes.shared

        var inFlightResult: AgentPromptQueue.EnqueueResult?
        let prevConnected = store.isConnected
        let prevEpoch = store.connectionEpoch
        store.isConnected = { $0 == host }
        store.connectionEpoch = { _ in 1 }
        promptQueue.isConnected = { _ in true }
        var queueBusy = false
        promptQueue.agentForPane = { _ in
            AgentState(name: "Claude", kind: "claude", status: queueBusy ? .working : .idle)
        }
        promptQueue.submitPrompt = { _, _, _, _ in }

        let mountedVM = AgentChatPaneViewModel(pane: pane, store: store)
        store.registerStreamObserver(mountedVM, for: pane)

        defer {
            store.unregisterStreamObserver(mountedVM, for: pane)
            store.isConnected = prevConnected
            store.connectionEpoch = prevEpoch
            store.clearPane(pane)
            store.discardTerminalDrafts(for: host)
            store.noteHostResynced(host)
            promptQueue.clearHost(host)
            remotes.setStatusForTesting(nil, for: host)
            SessionManager.shared.panes.removeValue(forKey: pane)
        }

        // Seed remote status, mounted composer draft, queued chat prompt, and diff-review queue.
        remotes.setStatusForTesting(RemoteStatus(name: host, host: host, phase: "connected", socket: ""), for: host)
        store.notePaneInfoUpdated(try makePaneInfo(host: host, id: 9711, status: "Working", sessionId: "cfg-s1"))
        mountedVM.composerDraft.draftText = "Unsent draft"
        store.queuePrompt(pane: pane, text: "Queued chat prompt", attachments: [])
        promptQueue.enqueueOrSend(pane: pane, locationLabel: "x.swift:L1", promptText: "In-flight review", singleLineFallback: "In-flight review") { res in
            inFlightResult = res
        }
        queueBusy = true
        promptQueue.enqueueOrSend(pane: pane, locationLabel: "x.swift:L2", promptText: "Queued review", singleLineFallback: "Queued review")
        XCTAssertEqual(mountedVM.paneState.promptQueue.items.count, 1)
        XCTAssertEqual(promptQueue.state(for: pane).queued.count, 1)

        // 1. Broken settings.toml reload (configLoadError != nil) must disconnect (pause) WITHOUT purging queues or drafts.
        remotes.reconcileRemovedHosts(remainingNames: [], configLoadError: "syntax error at line 4")
        XCTAssertEqual(mountedVM.composerDraft.draftText, "Unsent draft", "Broken config load must preserve mounted draft")
        XCTAssertEqual(store.promptQueue(for: pane).items.count, 1, "Broken config load must not purge queued chat prompts")
        XCTAssertEqual(mountedVM.paneState.promptQueue.items.count, 1)
        XCTAssertEqual(promptQueue.state(for: pane).queued.count, 1, "Broken config load must not purge diff review queue")
        XCTAssertEqual(inFlightResult, .rejected("Disconnected"))

        // 2. Clean config-driven removal (e.g. `thurm remote remove`, configLoadError == nil) MUST purge
        //    AgentStreamStore queues/drafts (rebinding mounted observers), keep resync gate closed, and clear AgentPromptQueue.
        inFlightResult = nil
        remotes.setStatusForTesting(RemoteStatus(name: host, host: host, phase: "connected", socket: ""), for: host)
        promptQueue.clearHost(host)
        queueBusy = false
        promptQueue.enqueueOrSend(pane: pane, locationLabel: "y.swift:L1", promptText: "In-flight review 2", singleLineFallback: "In-flight review 2") { res in
            inFlightResult = res
        }
        queueBusy = true
        promptQueue.enqueueOrSend(pane: pane, locationLabel: "y.swift:L2", promptText: "Queued review 2", singleLineFallback: "Queued review 2")

        remotes.reconcileRemovedHosts(remainingNames: [], configLoadError: nil)
        XCTAssertTrue(mountedVM.composerDraft.draftText.isEmpty, "Clean config-driven removal must clear mounted draft")
        XCTAssertTrue(store.promptQueue(for: pane).isEmpty, "Clean config-driven removal must purge chat prompt queue")
        XCTAssertTrue(mountedVM.paneState.promptQueue.isEmpty, "Clean config-driven removal must rebind mounted observer to empty queue")
        XCTAssertTrue(promptQueue.state(for: pane).queued.isEmpty, "Clean config-driven removal must purge diff review queue")
        XCTAssertNil(promptQueue.state(for: pane).failedPrompt)
        XCTAssertFalse(promptQueue.state(for: pane).isSending)
        // Note: Core.disconnect runs before clearHost, so in-flight rejects with Disconnected and failedPrompt is then purged by clearHost.
        XCTAssertNotNil(inFlightResult)
    }

    func testRemoteCheckoutPickerUsesFilePanelServiceAndGuardsLateCallbacks() {
        @MainActor final class MockLauncherPanelPresenter: FilePanelPresenting {
            var openCalls: [(options: FilePanelService.OpenOptions, completion: @MainActor ([URL]?) -> Void)] = []
            func presentOpen(
                options: FilePanelService.OpenOptions,
                mode: FilePanelService.PresentationMode,
                completion: @escaping @MainActor ([URL]?) -> Void
            ) {
                openCalls.append((options: options, completion: completion))
            }
            func presentSave(
                options: FilePanelService.SaveOptions,
                mode: FilePanelService.PresentationMode,
                completion: @escaping @MainActor (URL?) -> Void
            ) {
                completion(nil)
            }
        }

        let suiteName = "thurm.test.launcher.picker.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defer { defaults.removePersistentDomain(forName: suiteName) }

        // 1. Verify OpenOptions defaults and pre-populated directoryURL.
        let emptyOpts = AgentMacNewChatLauncherView.explicitLocalRepositoryOpenOptions(currentPath: nil)
        XCTAssertTrue(emptyOpts.canChooseDirectories)
        XCTAssertFalse(emptyOpts.canChooseFiles)
        XCTAssertFalse(emptyOpts.allowsMultipleSelection)
        XCTAssertNil(emptyOpts.directoryURL)

        let existingOpts = AgentMacNewChatLauncherView.explicitLocalRepositoryOpenOptions(currentPath: "/Users/dev/existing-repo ")
        XCTAssertEqual(existingOpts.directoryURL, URL(fileURLWithPath: "/Users/dev/existing-repo "))

        let presenter = MockLauncherPanelPresenter()
        let filePanelService = FilePanelService(presenter: presenter, keyWindowProvider: { nil })
        let launcherState = AgentLauncherState()
        let hostA: HostId = "picker-host-a"
        let hostB: HostId = "picker-host-b"
        let opt = AgentLaunchOption(kind: "claude", name: "Claude", preset: "claude", available: true, modes: [.standard])
        launcherState.applyOptions([opt], host: hostA, preferences: AgentLauncherPreferences(defaults: defaults))
        launcherState.errorMessage = AgentLauncherError.unverifiedRemoteRepositoryRoot.localizedDescription

        let view = AgentMacNewChatLauncherView(
            pane: PaneKey(hostA, 101),
            cwd: "/srv/repo",
            gitRoot: "/srv/repo",
            launcherState: launcherState,
            chrome: SessionManager.shared.config.chrome,
            typography: AgentChatTypography(baseSize: AgentChatTypography.defaultBaseSize),
            onRefreshOptions: {}
        )

        // 2. Normal directory selection sets explicitLocalRepositoryPath and clears errorMessage.
        view.chooseExplicitLocalRepository(using: filePanelService)
        XCTAssertEqual(presenter.openCalls.count, 1)
        XCTAssertTrue(presenter.openCalls[0].options.canChooseDirectories)
        XCTAssertFalse(presenter.openCalls[0].options.canChooseFiles)
        presenter.openCalls[0].completion([URL(fileURLWithPath: "/Users/dev/picked-repo ")])
        XCTAssertEqual(launcherState.explicitLocalRepositoryPath, "/Users/dev/picked-repo ")
        XCTAssertNil(launcherState.errorMessage)

        // 3. Cancel (nil) leaves existing path and errorMessage untouched.
        launcherState.errorMessage = "Keep this error on cancel"
        view.chooseExplicitLocalRepository(using: filePanelService)
        XCTAssertEqual(presenter.openCalls.count, 2)
        XCTAssertEqual(presenter.openCalls[1].options.directoryURL, URL(fileURLWithPath: "/Users/dev/picked-repo "))
        presenter.openCalls[1].completion(nil)
        XCTAssertEqual(launcherState.explicitLocalRepositoryPath, "/Users/dev/picked-repo ")
        XCTAssertEqual(launcherState.errorMessage, "Keep this error on cancel")

        // 4. Late callback while isLaunching == true is ignored.
        view.chooseExplicitLocalRepository(using: filePanelService)
        XCTAssertEqual(presenter.openCalls.count, 3)
        launcherState.isLaunching = true
        presenter.openCalls[2].completion([URL(fileURLWithPath: "/Users/dev/late-while-launching")])
        XCTAssertEqual(launcherState.explicitLocalRepositoryPath, "/Users/dev/picked-repo ", "Late panel callback during launch must be ignored")
        XCTAssertEqual(launcherState.errorMessage, "Keep this error on cancel")
        launcherState.isLaunching = false

        // 5. Late callback after loadedHost switched to another host is ignored.
        view.chooseExplicitLocalRepository(using: filePanelService)
        XCTAssertEqual(presenter.openCalls.count, 4)
        launcherState.applyOptions([opt], host: hostB, preferences: AgentLauncherPreferences(defaults: defaults))
        XCTAssertNil(launcherState.explicitLocalRepositoryPath)
        presenter.openCalls[3].completion([URL(fileURLWithPath: "/Users/dev/late-wrong-host")])
        XCTAssertNil(launcherState.explicitLocalRepositoryPath, "Late panel callback after switching hosts must be ignored")
    }
}
