import Foundation

// MARK: - Task Orchestrator Models (mirrors crates/thurm-remote/src/task.rs)

/// Effective worktree backend recorded on a `TaskRecord`.
enum TaskBackendKind: String, Codable, CaseIterable, Sendable, Equatable {
    case apfsCow = "apfs-cow"
    case gitWorktree = "git-worktree"
    case jjWorkspace = "jj-workspace"
    case remoteHandoff = "remote-handoff"

    var label: String {
        switch self {
        case .apfsCow: return "APFS CoW"
        case .gitWorktree: return "Git Worktree"
        case .jjWorkspace: return "jj Workspace"
        case .remoteHandoff: return "Remote Handoff"
        }
    }
}

/// Requested or `.thurm.toml`-configured local worktree backend (`thurm_config::project::TaskBackend`).
enum TaskBackendPreference: String, Codable, CaseIterable, Sendable, Equatable, Identifiable {
    case auto = "auto"
    case cow = "cow"
    case gitWorktree = "git-worktree"
    case jjWorkspace = "jj-workspace"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .auto: return "Auto"
        case .cow: return "APFS CoW"
        case .gitWorktree: return "Git Worktree"
        case .jjWorkspace: return "jj Workspace"
        }
    }
}

enum TaskStatus: String, Codable, Sendable, Equatable {
    case active
    case completed
    case merged
    case failed

    var label: String {
        switch self {
        case .active: return "Active"
        case .completed: return "Completed"
        case .merged: return "Merged"
        case .failed: return "Failed"
        }
    }
}

enum MergeStrategy: String, Codable, CaseIterable, Sendable, Equatable, Identifiable {
    case merge = "merge"
    case squash = "squash"
    case ffOnly = "ff-only"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .merge: return "Merge Commit"
        case .squash: return "Squash"
        case .ffOnly: return "Fast-Forward Only"
        }
    }
}

struct TaskRecord: Codable, Identifiable, Equatable, Sendable {
    let id: String
    let host: String
    let repo: String
    let repoId: String
    let slug: String
    let branch: String
    let worktree: String
    let base: String
    let wip: Bool
    let backend: TaskBackendKind
    var preset: String?
    var prompt: String?
    var pane: UInt64?
    var compareGroup: String?
    var handoffId: String?
    let created: UInt64
    var status: TaskStatus
    var pendingCleanup: Bool

    private enum CodingKeys: String, CodingKey {
        case id, host, repo, slug, branch, worktree, base, wip, backend, preset, prompt, pane, created, status
        case repoId = "repo_id"
        case compareGroup = "compare_group"
        case handoffId = "handoff_id"
        case pendingCleanup = "pending_cleanup"
    }

    init(
        id: String,
        host: String,
        repo: String,
        repoId: String,
        slug: String,
        branch: String,
        worktree: String,
        base: String,
        wip: Bool,
        backend: TaskBackendKind,
        preset: String? = nil,
        prompt: String? = nil,
        pane: UInt64? = nil,
        compareGroup: String? = nil,
        handoffId: String? = nil,
        created: UInt64,
        status: TaskStatus = .active,
        pendingCleanup: Bool = false
    ) {
        self.id = id
        self.host = host
        self.repo = repo
        self.repoId = repoId
        self.slug = slug
        self.branch = branch
        self.worktree = worktree
        self.base = base
        self.wip = wip
        self.backend = backend
        self.preset = preset
        self.prompt = prompt
        self.pane = pane
        self.compareGroup = compareGroup
        self.handoffId = handoffId
        self.created = created
        self.status = status
        self.pendingCleanup = pendingCleanup
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        host = try c.decode(String.self, forKey: .host)
        repo = try c.decode(String.self, forKey: .repo)
        repoId = try c.decode(String.self, forKey: .repoId)
        slug = try c.decode(String.self, forKey: .slug)
        branch = try c.decode(String.self, forKey: .branch)
        worktree = try c.decode(String.self, forKey: .worktree)
        base = try c.decode(String.self, forKey: .base)
        wip = try c.decode(Bool.self, forKey: .wip)
        backend = try c.decode(TaskBackendKind.self, forKey: .backend)
        preset = try c.decodeIfPresent(String.self, forKey: .preset)
        prompt = try c.decodeIfPresent(String.self, forKey: .prompt)
        pane = try c.decodeIfPresent(UInt64.self, forKey: .pane)
        compareGroup = try c.decodeIfPresent(String.self, forKey: .compareGroup)
        handoffId = try c.decodeIfPresent(String.self, forKey: .handoffId)
        created = try c.decode(UInt64.self, forKey: .created)
        status = try c.decodeIfPresent(TaskStatus.self, forKey: .status) ?? .active
        pendingCleanup = try c.decodeIfPresent(Bool.self, forKey: .pendingCleanup) ?? false
    }

    var paneKey: PaneKey? {
        pane.map { PaneKey(host, $0) }
    }
}

struct TaskDiffResult: Codable, Equatable, Sendable {
    let task: TaskRecord
    let diff: WireGitDiff
    let commits: [WireGitCommitInfo]
    let dirty: Bool
    let ahead: UInt32

    var gitDiff: GitDiff { diff.toGitDiff() }
    var gitCommits: [GitCommitInfo] { commits.map { $0.toGitCommitInfo() } }
}

struct TaskMergeOutcome: Codable, Equatable, Sendable {
    let merged: Bool
    let targetBranch: String
    let strategy: MergeStrategy
    let commit: String?
    let message: String

    private enum CodingKeys: String, CodingKey {
        case merged, strategy, commit, message
        case targetBranch = "target_branch"
    }
}

struct TaskCleanupOutcome: Codable, Equatable, Sendable {
    let branchDeleted: Bool
    let message: String
    var deferred: Bool

    private enum CodingKeys: String, CodingKey {
        case branchDeleted = "branch_deleted"
        case message
        case deferred
    }

    init(branchDeleted: Bool, message: String, deferred: Bool = false) {
        self.branchDeleted = branchDeleted
        self.message = message
        self.deferred = deferred
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        branchDeleted = try c.decode(Bool.self, forKey: .branchDeleted)
        message = try c.decode(String.self, forKey: .message)
        deferred = try c.decodeIfPresent(Bool.self, forKey: .deferred) ?? false
    }
}

/// `.thurm.toml` project trust & bootstrap inspection result (`task_trust_project`).
struct ProjectBootstrapInfo: Codable, Equatable, Sendable {
    let hasConfig: Bool
    let trusted: Bool
    let sha256: String?
    let backend: TaskBackendPreference
    let base: String?
    let setup: [String]
    let teardown: [String]
    let cacheSymlinks: [String]
    let warnings: [String]

    private enum CodingKeys: String, CodingKey {
        case trusted, sha256, backend, base, setup, teardown, warnings
        case hasConfig = "has_config"
        case cacheSymlinks = "cache_symlinks"
    }

    var hasHookCommands: Bool {
        !setup.isEmpty || !teardown.isEmpty
    }

    var requiresTrustDecision: Bool {
        hasConfig && hasHookCommands && !trusted
    }

    static let empty = ProjectBootstrapInfo(
        hasConfig: false,
        trusted: true,
        sha256: nil,
        backend: .auto,
        base: nil,
        setup: [],
        teardown: [],
        cacheSymlinks: [],
        warnings: []
    )
}

// MARK: - Explicit Rust-Wire DTOs (matching thurm_proto & handoff_bundle externally-tagged serde JSON)

enum WireAgentItemKind: Equatable, Sendable, Codable {
    case user(text: String)
    case assistant(text: String)
    case thinking(text: String)
    case toolCall(callId: String, name: String, summary: String, detail: String?, isDiff: Bool)
    case toolResult(callId: String, name: String?, output: String, isError: Bool, truncated: Bool)
    case notice(text: String, isError: Bool)
    case other(label: String, text: String)

    private enum VariantKey: String, CodingKey {
        case User, Assistant, Thinking, ToolCall, ToolResult, Notice, Other
    }

    private enum TextPayloadKeys: String, CodingKey {
        case text
    }

    private enum ToolCallKeys: String, CodingKey {
        case callId = "call_id"
        case name, summary, detail
        case isDiff = "is_diff"
    }

    private enum ToolResultKeys: String, CodingKey {
        case callId = "call_id"
        case name, output
        case isError = "is_error"
        case truncated
    }

    private enum NoticeKeys: String, CodingKey {
        case text
        case isError = "is_error"
    }

    private enum OtherKeys: String, CodingKey {
        case label, text
    }

    init(from itemKind: AgentItemKind) {
        switch itemKind {
        case .user(let text):
            self = .user(text: text)
        case .assistant(let text):
            self = .assistant(text: text)
        case .thinking(let text):
            self = .thinking(text: text)
        case .toolCall(let callId, let name, let summary, let detail, let isDiff):
            self = .toolCall(callId: callId, name: name, summary: summary, detail: detail, isDiff: isDiff)
        case .toolResult(let callId, let name, let output, let isError, let truncated):
            self = .toolResult(callId: callId, name: name, output: output, isError: isError, truncated: truncated)
        case .notice(let text, let isError):
            self = .notice(text: text, isError: isError)
        case .other(let label, let text):
            self = .other(label: label, text: text)
        }
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: VariantKey.self)
        if container.contains(.User) {
            let sub = try container.nestedContainer(keyedBy: TextPayloadKeys.self, forKey: .User)
            self = .user(text: try sub.decode(String.self, forKey: .text))
        } else if container.contains(.Assistant) {
            let sub = try container.nestedContainer(keyedBy: TextPayloadKeys.self, forKey: .Assistant)
            self = .assistant(text: try sub.decode(String.self, forKey: .text))
        } else if container.contains(.Thinking) {
            let sub = try container.nestedContainer(keyedBy: TextPayloadKeys.self, forKey: .Thinking)
            self = .thinking(text: try sub.decode(String.self, forKey: .text))
        } else if container.contains(.ToolCall) {
            let sub = try container.nestedContainer(keyedBy: ToolCallKeys.self, forKey: .ToolCall)
            self = .toolCall(
                callId: try sub.decode(String.self, forKey: .callId),
                name: try sub.decode(String.self, forKey: .name),
                summary: try sub.decode(String.self, forKey: .summary),
                detail: try sub.decodeIfPresent(String.self, forKey: .detail),
                isDiff: try sub.decodeIfPresent(Bool.self, forKey: .isDiff) ?? false
            )
        } else if container.contains(.ToolResult) {
            let sub = try container.nestedContainer(keyedBy: ToolResultKeys.self, forKey: .ToolResult)
            self = .toolResult(
                callId: try sub.decode(String.self, forKey: .callId),
                name: try sub.decodeIfPresent(String.self, forKey: .name),
                output: try sub.decode(String.self, forKey: .output),
                isError: try sub.decodeIfPresent(Bool.self, forKey: .isError) ?? false,
                truncated: try sub.decodeIfPresent(Bool.self, forKey: .truncated) ?? false
            )
        } else if container.contains(.Notice) {
            let sub = try container.nestedContainer(keyedBy: NoticeKeys.self, forKey: .Notice)
            self = .notice(
                text: try sub.decode(String.self, forKey: .text),
                isError: try sub.decodeIfPresent(Bool.self, forKey: .isError) ?? false
            )
        } else if container.contains(.Other) {
            let sub = try container.nestedContainer(keyedBy: OtherKeys.self, forKey: .Other)
            self = .other(
                label: try sub.decode(String.self, forKey: .label),
                text: try sub.decode(String.self, forKey: .text)
            )
        } else {
            throw DecodingError.dataCorrupted(
                DecodingError.Context(codingPath: decoder.codingPath, debugDescription: "Unknown AgentItemKind variant")
            )
        }
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: VariantKey.self)
        switch self {
        case .user(let text):
            var sub = container.nestedContainer(keyedBy: TextPayloadKeys.self, forKey: .User)
            try sub.encode(text, forKey: .text)
        case .assistant(let text):
            var sub = container.nestedContainer(keyedBy: TextPayloadKeys.self, forKey: .Assistant)
            try sub.encode(text, forKey: .text)
        case .thinking(let text):
            var sub = container.nestedContainer(keyedBy: TextPayloadKeys.self, forKey: .Thinking)
            try sub.encode(text, forKey: .text)
        case .toolCall(let callId, let name, let summary, let detail, let isDiff):
            var sub = container.nestedContainer(keyedBy: ToolCallKeys.self, forKey: .ToolCall)
            try sub.encode(callId, forKey: .callId)
            try sub.encode(name, forKey: .name)
            try sub.encode(summary, forKey: .summary)
            try sub.encode(detail, forKey: .detail)
            try sub.encode(isDiff, forKey: .isDiff)
        case .toolResult(let callId, let name, let output, let isError, let truncated):
            var sub = container.nestedContainer(keyedBy: ToolResultKeys.self, forKey: .ToolResult)
            try sub.encode(callId, forKey: .callId)
            try sub.encode(name, forKey: .name)
            try sub.encode(output, forKey: .output)
            try sub.encode(isError, forKey: .isError)
            try sub.encode(truncated, forKey: .truncated)
        case .notice(let text, let isError):
            var sub = container.nestedContainer(keyedBy: NoticeKeys.self, forKey: .Notice)
            try sub.encode(text, forKey: .text)
            try sub.encode(isError, forKey: .isError)
        case .other(let label, let text):
            var sub = container.nestedContainer(keyedBy: OtherKeys.self, forKey: .Other)
            try sub.encode(label, forKey: .label)
            try sub.encode(text, forKey: .text)
        }
    }
}

struct WireAgentItem: Codable, Equatable, Sendable {
    let seq: UInt64
    let timestampMs: UInt64?
    let kind: WireAgentItemKind

    private enum CodingKeys: String, CodingKey {
        case seq, kind
        case timestampMs = "timestamp_ms"
    }

    init(seq: UInt64, timestampMs: UInt64? = nil, kind: WireAgentItemKind) {
        self.seq = seq
        self.timestampMs = timestampMs
        self.kind = kind
    }

    init(from item: AgentItem) {
        self.seq = item.seq
        self.timestampMs = item.timestampMs
        self.kind = WireAgentItemKind(from: item.kind)
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(seq, forKey: .seq)
        try c.encode(timestampMs, forKey: .timestampMs)
        try c.encode(kind, forKey: .kind)
    }
}

enum WireTodoListKey: Codable, Equatable, Sendable {
    case pane(UInt64)
    case named(String)

    private enum CodingKeys: String, CodingKey {
        case pane, named
    }

    init(from key: TodoListKey) {
        switch key {
        case .pane(let id): self = .pane(id)
        case .named(let name): self = .named(name)
        }
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        if let id = try c.decodeIfPresent(UInt64.self, forKey: .pane) {
            self = .pane(id)
        } else if let name = try c.decodeIfPresent(String.self, forKey: .named) {
            self = .named(name)
        } else {
            throw DecodingError.dataCorrupted(
                DecodingError.Context(codingPath: decoder.codingPath, debugDescription: "Invalid TodoListKey")
            )
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .pane(let id): try c.encode(id, forKey: .pane)
        case .named(let name): try c.encode(name, forKey: .named)
        }
    }
}

struct WireTodoItem: Codable, Equatable, Sendable {
    let id: UInt64
    let text: String
    let status: TodoStatus

    init(id: UInt64, text: String, status: TodoStatus) {
        self.id = id
        self.text = text
        self.status = status
    }

    init(from item: TodoItem) {
        self.id = item.id
        self.text = item.text
        self.status = item.status
    }
}

struct WireTodoGroup: Codable, Equatable, Sendable {
    let title: String
    let progress: Double?
    let items: [WireTodoItem]

    init(title: String, progress: Double? = nil, items: [WireTodoItem]) {
        self.title = title
        self.progress = progress
        self.items = items
    }

    init(from group: TodoGroup) {
        self.title = group.title
        self.progress = group.progress
        self.items = group.items.map(WireTodoItem.init(from:))
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(title, forKey: .title)
        try c.encode(progress, forKey: .progress)
        try c.encode(items, forKey: .items)
    }

    private enum CodingKeys: String, CodingKey {
        case title, progress, items
    }
}

struct WireTodoList: Codable, Equatable, Sendable {
    let list: WireTodoListKey
    let groups: [WireTodoGroup]
    let nextId: UInt64
    let rev: UInt64
    let updatedAtMs: UInt64

    private enum CodingKeys: String, CodingKey {
        case list, groups, rev
        case nextId = "next_id"
        case updatedAtMs = "updated_at_ms"
    }

    init(
        list: WireTodoListKey,
        groups: [WireTodoGroup],
        nextId: UInt64 = 1,
        rev: UInt64 = 0,
        updatedAtMs: UInt64 = 0
    ) {
        self.list = list
        self.groups = groups
        self.nextId = nextId
        self.rev = rev
        self.updatedAtMs = updatedAtMs
    }

    init(from todo: TodoList) {
        self.list = WireTodoListKey(from: todo.list)
        self.groups = todo.groups.map(WireTodoGroup.init(from:))
        self.nextId = todo.nextID
        self.rev = todo.rev
        self.updatedAtMs = todo.updatedAtMs
    }
}

enum WireGitFileStatus: String, Codable, Equatable, Sendable {
    case modified
    case added
    case deleted
    case renamed
    case untracked
    case unmerged
    case copied
    case typeChanged = "type_changed"
    case other

    init(from status: GitFileStatus) {
        self = WireGitFileStatus(rawValue: status.rawValue) ?? .other
    }

    var gitFileStatus: GitFileStatus {
        GitFileStatus(rawValue: rawValue) ?? .other
    }
}

struct WireGitDiffLine: Codable, Equatable, Sendable {
    let kind: String
    let text: String
    let oldLine: Int?
    let newLine: Int?

    private enum CodingKeys: String, CodingKey {
        case kind, text
        case oldLine = "old_line"
        case newLine = "new_line"
    }

    init(kind: String, text: String, oldLine: Int? = nil, newLine: Int? = nil) {
        self.kind = kind
        self.text = text
        self.oldLine = oldLine
        self.newLine = newLine
    }

    init(from line: DiffLine) {
        let kindName: String
        switch line.kind {
        case .hunk: kindName = "hunk"
        case .added: kindName = "added"
        case .removed: kindName = "removed"
        case .context: kindName = "context"
        case .meta: kindName = "meta"
        }
        self.init(kind: kindName, text: line.text, oldLine: line.oldLine, newLine: line.newLine)
    }
}

struct WireGitDiffFile: Codable, Equatable, Sendable {
    let path: String
    let oldPath: String?
    let status: WireGitFileStatus
    let added: UInt32
    let removed: UInt32
    let patch: String
    let binary: Bool
    let truncated: Bool

    private enum CodingKeys: String, CodingKey {
        case path, status, added, removed, patch, binary, truncated
        case oldPath = "old_path"
    }

    init(
        path: String,
        oldPath: String? = nil,
        status: WireGitFileStatus,
        added: UInt32,
        removed: UInt32,
        patch: String,
        binary: Bool = false,
        truncated: Bool = false
    ) {
        self.path = path
        self.oldPath = oldPath
        self.status = status
        self.added = added
        self.removed = removed
        self.patch = patch
        self.binary = binary
        self.truncated = truncated
    }

    init(from file: GitDiffFile) {
        self.path = file.path
        self.oldPath = file.oldPath
        self.status = WireGitFileStatus(from: file.status)
        self.added = file.added
        self.removed = file.removed
        self.patch = file.patch
        self.binary = file.binary
        self.truncated = file.truncated
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(path, forKey: .path)
        try c.encode(oldPath, forKey: .oldPath)
        try c.encode(status, forKey: .status)
        try c.encode(added, forKey: .added)
        try c.encode(removed, forKey: .removed)
        try c.encode(patch, forKey: .patch)
        try c.encode(binary, forKey: .binary)
        try c.encode(truncated, forKey: .truncated)
    }

    func toGitDiffFile() -> GitDiffFile {
        GitDiffFile(
            path: path,
            oldPath: oldPath,
            status: status.gitFileStatus,
            added: added,
            removed: removed,
            patch: patch,
            binary: binary,
            truncated: truncated
        )
    }
}

struct WireGitDiff: Codable, Equatable, Sendable {
    let root: String
    let branch: String
    let files: [WireGitDiffFile]
    let truncated: Bool

    init(root: String, branch: String, files: [WireGitDiffFile], truncated: Bool = false) {
        self.root = root
        self.branch = branch
        self.files = files
        self.truncated = truncated
    }

    init(from diff: GitDiff) {
        self.root = diff.root
        self.branch = diff.branch
        self.files = diff.files.map(WireGitDiffFile.init(from:))
        self.truncated = diff.truncated
    }

    func toGitDiff() -> GitDiff {
        GitDiff(root: root, branch: branch, files: files.map { $0.toGitDiffFile() }, truncated: truncated)
    }
}

struct WireGitCommitInfo: Codable, Equatable, Sendable {
    let oid: String
    let shortOid: String
    let summary: String
    let author: String
    let timestamp: UInt64

    private enum CodingKeys: String, CodingKey {
        case oid, summary, author, timestamp
        case shortOid = "short_oid"
    }

    init(oid: String, shortOid: String, summary: String, author: String, timestamp: UInt64) {
        self.oid = oid
        self.shortOid = shortOid
        self.summary = summary
        self.author = author
        self.timestamp = timestamp
    }

    init(from commit: GitCommitInfo) {
        self.oid = commit.oid
        self.shortOid = commit.shortOid
        self.summary = commit.summary
        self.author = commit.author
        self.timestamp = commit.timestamp >= 0 ? UInt64(commit.timestamp) : 0
    }

    func toGitCommitInfo() -> GitCommitInfo {
        let clamped = timestamp > UInt64(Int64.max) ? Int64.max : Int64(timestamp)
        return GitCommitInfo(oid: oid, shortOid: shortOid, summary: summary, author: author, timestamp: clamped)
    }
}

enum WireHandoffMode: String, Codable, Equatable, Sendable {
    case review
    case `continue`

    var label: String {
        switch self {
        case .review: return "Review"
        case .continue: return "Continue"
        }
    }
}

struct HandoffBundleInput: Codable, Equatable, Sendable {
    var mode: WireHandoffMode
    var sourceAgent: String?
    var targetAgent: String
    var paneTitle: String?
    var cwd: String?
    var branch: String?
    var instruction: String?
    var transcriptItems: [WireAgentItem]
    var todo: WireTodoList?
    var diff: WireGitDiff?
    var commits: [WireGitCommitInfo]

    private enum CodingKeys: String, CodingKey {
        case mode, cwd, branch, instruction, todo, diff, commits
        case sourceAgent = "source_agent"
        case targetAgent = "target_agent"
        case paneTitle = "pane_title"
        case transcriptItems = "transcript_items"
    }

    init(
        mode: WireHandoffMode = .continue,
        sourceAgent: String? = nil,
        targetAgent: String,
        paneTitle: String? = nil,
        cwd: String? = nil,
        branch: String? = nil,
        instruction: String? = nil,
        transcriptItems: [WireAgentItem] = [],
        todo: WireTodoList? = nil,
        diff: WireGitDiff? = nil,
        commits: [WireGitCommitInfo] = []
    ) {
        self.mode = mode
        self.sourceAgent = sourceAgent
        self.targetAgent = targetAgent
        self.paneTitle = paneTitle
        self.cwd = cwd
        self.branch = branch
        self.instruction = instruction
        self.transcriptItems = transcriptItems
        self.todo = todo
        self.diff = diff
        self.commits = commits
    }
}

struct HandoffBundleOutput: Codable, Equatable, Sendable {
    let prompt: String
    let byteLen: Int
    let omittedSecretFiles: Int
    let truncated: Bool

    private enum CodingKeys: String, CodingKey {
        case prompt, truncated
        case byteLen = "byte_len"
        case omittedSecretFiles = "omitted_secret_files"
    }
}

// MARK: - Store & Errors

enum TaskStoreError: LocalizedError, Equatable, Sendable {
    case ffiUnavailable
    case encodingFailed
    case remoteError(String)
    case invalidResponse(String)

    var errorDescription: String? {
        switch self {
        case .ffiUnavailable:
            return "Thurm FFI did not return a response."
        case .encodingFailed:
            return "Could not encode task request."
        case .remoteError(let msg):
            return msg
        case .invalidResponse(let detail):
            return "Unexpected task response: \(detail)"
        }
    }
}

private struct RemoteErrorEnvelope: Decodable {
    let error: String
}

private struct TrustProjectRequest: Encodable {
    let op = "task_trust_project"
    let path: String
}

private struct SetTrustedRequest: Encodable {
    let op = "task_set_trusted"
    let path: String
    let sha256: String
}

private struct TaskPrepareRequest: Encodable {
    let op = "task_prepare"
    let host: String
    let path: String
    let branch: String?
    let base: String?
    let backend: TaskBackendPreference?
    let preset: String?
    let prompt: String?
    let compareGroup: String?
    let trust: Bool
    let noSetup: Bool

    private enum CodingKeys: String, CodingKey {
        case op, host, path, branch, base, backend, preset, prompt, trust
        case compareGroup = "compare_group"
        case noSetup = "no_setup"
    }
}

private struct TaskSetPaneRequest: Encodable {
    let op = "task_set_pane"
    let id: String
    let pane: UInt64?

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(op, forKey: .op)
        try c.encode(id, forKey: .id)
        try c.encode(pane, forKey: .pane)
    }

    private enum CodingKeys: String, CodingKey {
        case op, id, pane
    }
}

private struct TaskListRequest: Encodable {
    let op = "task_list"
}

private struct TaskIdRequest: Encodable {
    let op: String
    let id: String
}

private struct TaskMergeRequest: Encodable {
    let op = "task_merge"
    let id: String
    let strategy: MergeStrategy
    let targetBranch: String?
    let force: Bool

    private enum CodingKeys: String, CodingKey {
        case op, id, strategy, force
        case targetBranch = "target_branch"
    }
}

private struct TaskCleanupRequest: Encodable {
    let op = "task_cleanup"
    let id: String
    let force: Bool
    let runTeardown: Bool
    let deferOnOffline: Bool

    private enum CodingKeys: String, CodingKey {
        case op, id, force
        case runTeardown = "run_teardown"
        case deferOnOffline = "defer_on_offline"
    }
}

private struct HandoffBundleBuildRequest: Encodable {
    let op = "handoff_bundle_build"
    let input: HandoffBundleInput
}

/// Central reactive store for unified local & remote worktree tasks (`tasks.json` via `thurm_remote_call`).
///
/// All blocking FFI / git / SSH calls run off `@MainActor`; published state updates happen on `@MainActor`.
@MainActor
final class TasksStore: ObservableObject {
    static let shared = TasksStore()

    @Published private(set) var tasks: [TaskRecord] = []
    @Published private(set) var isLoading = false
    @Published private(set) var lastError: String?

    private let remoteCallRaw: @Sendable (String) -> String?

    init(remoteCallRaw: @escaping @Sendable (String) -> String? = { Core.shared.remoteCallRaw($0) }) {
        self.remoteCallRaw = remoteCallRaw
    }

    // MARK: - Queries

    func task(for pane: PaneKey) -> TaskRecord? {
        tasks.last { $0.host == pane.host && $0.pane == pane.id }
    }

    func compareGroup(for panes: [PaneKey]) -> String? {
        guard !panes.isEmpty else { return nil }
        let paneSet = Set(panes)
        let matching = tasks.filter { rec in
            guard let key = rec.paneKey, let group = rec.compareGroup, !group.isEmpty else { return false }
            return paneSet.contains(key)
        }
        guard !matching.isEmpty else { return nil }
        let counts = Dictionary(grouping: matching.compactMap(\.compareGroup), by: { $0 }).mapValues(\.count)
        return counts.max(by: { $0.value < $1.value })?.key
    }

    func tasks(inCompareGroup group: String) -> [TaskRecord] {
        guard !group.isEmpty else { return [] }
        return tasks
            .filter { $0.compareGroup == group }
            .sorted { $0.created < $1.created }
    }

    // MARK: - Lifecycle & FFI Operations

    func reload() {
        isLoading = true
        lastError = nil
        Task { [weak self] in
            guard let self else { return }
            do {
                _ = try await self.listTasks()
            } catch {
                self.lastError = error.localizedDescription
            }
            self.isLoading = false
        }
    }

    @discardableResult
    func listTasks() async throws -> [TaskRecord] {
        let fetched: [TaskRecord] = try await invoke(TaskListRequest())
        tasks = fetched
        lastError = nil
        return fetched
    }

    func trustProject(path: String) async throws -> ProjectBootstrapInfo {
        try await invoke(TrustProjectRequest(path: path))
    }

    func setTrusted(path: String, sha256: String) async throws {
        let ok: String = try await invoke(SetTrustedRequest(path: path, sha256: sha256))
        if ok != "Ok" {
            throw TaskStoreError.invalidResponse(ok)
        }
    }

    /// Pins the inspected `.thurm.toml` SHA-256 via `task_set_trusted` when `trustProject` is true
    /// and `noSetup` is false. No-ops when `bootstrap.sha256` is nil/empty (no `.thurm.toml`), so
    /// subsequent `prepare(..., trust: false)` calls fail closed if a config appeared on disk.
    func pinTrustIfNeeded(
        path: String,
        trustProject: Bool,
        noSetup: Bool,
        bootstrap: ProjectBootstrapInfo
    ) async throws {
        guard trustProject,
              !noSetup,
              let sha = bootstrap.sha256?.trimmingCharacters(in: .whitespacesAndNewlines),
              !sha.isEmpty else {
            return
        }
        try await setTrusted(path: path, sha256: sha)
    }

    func prepareWithPinnedTrust(
        host: String = localHost,
        path: String,
        branch: String? = nil,
        base: String? = nil,
        backend: TaskBackendPreference? = nil,
        preset: String? = nil,
        prompt: String? = nil,
        compareGroup: String? = nil,
        trustProject: Bool,
        noSetup: Bool,
        bootstrap: ProjectBootstrapInfo
    ) async throws -> TaskRecord {
        try await pinTrustIfNeeded(
            path: path,
            trustProject: trustProject,
            noSetup: noSetup,
            bootstrap: bootstrap
        )
        return try await prepare(
            host: host,
            path: path,
            branch: branch,
            base: base,
            backend: backend,
            preset: preset,
            prompt: prompt,
            compareGroup: compareGroup,
            trust: false,
            noSetup: noSetup
        )
    }

    func prepare(
        host: String = localHost,
        path: String,
        branch: String? = nil,
        base: String? = nil,
        backend: TaskBackendPreference? = nil,
        preset: String? = nil,
        prompt: String? = nil,
        compareGroup: String? = nil,
        trust: Bool = false,
        noSetup: Bool = false
    ) async throws -> TaskRecord {
        let req = TaskPrepareRequest(
            host: host,
            path: path,
            branch: branch,
            base: base,
            backend: backend,
            preset: preset,
            prompt: prompt,
            compareGroup: compareGroup,
            trust: trust,
            noSetup: noSetup
        )
        let record: TaskRecord = try await invoke(req)
        upsertTask(record)
        return record
    }

    @discardableResult
    func setPane(id: String, pane: UInt64?) async throws -> TaskRecord {
        let record: TaskRecord = try await invoke(TaskSetPaneRequest(id: id, pane: pane))
        upsertTask(record)
        return record
    }

    func diff(id: String) async throws -> TaskDiffResult {
        try await invoke(TaskIdRequest(op: "task_diff", id: id))
    }

    func merge(
        id: String,
        strategy: MergeStrategy = .merge,
        targetBranch: String? = nil,
        force: Bool = false
    ) async throws -> TaskMergeOutcome {
        let outcome: TaskMergeOutcome = try await invoke(
            TaskMergeRequest(id: id, strategy: strategy, targetBranch: targetBranch, force: force)
        )
        if outcome.merged, let idx = tasks.firstIndex(where: { $0.id == id }) {
            tasks[idx].status = .merged
        }
        return outcome
    }

    @discardableResult
    func cleanup(
        id: String,
        force: Bool = false,
        runTeardown: Bool = true,
        deferOnOffline: Bool = false
    ) async throws -> TaskCleanupOutcome {
        let outcome: TaskCleanupOutcome = try await invoke(
            TaskCleanupRequest(id: id, force: force, runTeardown: runTeardown, deferOnOffline: deferOnOffline)
        )
        if outcome.deferred {
            if let idx = tasks.firstIndex(where: { $0.id == id }) {
                tasks[idx].pendingCleanup = true
            }
        } else {
            tasks.removeAll { $0.id == id }
        }
        return outcome
    }

    func buildHandoffBundle(_ input: HandoffBundleInput) async throws -> HandoffBundleOutput {
        try await invoke(HandoffBundleBuildRequest(input: input))
    }

    func upsertTask(_ record: TaskRecord) {
        if let idx = tasks.firstIndex(where: { $0.id == record.id }) {
            tasks[idx] = record
        } else {
            tasks.append(record)
        }
    }

    private func invoke<Req: Encodable, Resp: Decodable & Sendable>(_ request: Req) async throws -> Resp {
        let encoder = JSONEncoder()
        let payloadData: Data
        do {
            payloadData = try encoder.encode(request)
        } catch {
            throw TaskStoreError.encodingFailed
        }
        guard let payloadJSON = String(data: payloadData, encoding: .utf8) else {
            throw TaskStoreError.encodingFailed
        }

        let call = remoteCallRaw
        return try await withCheckedThrowingContinuation { continuation in
            // Run both the blocking FFI call and JSON decoding on a dedicated Foundation thread
            // rather than libdispatch's global pool or `@MainActor`, avoiding main-thread stalls
            // on multi-MB `TaskDiffResult` payloads and pool saturation under AppKit animations.
            Thread.detachNewThread {
                guard let raw = call(payloadJSON) else {
                    continuation.resume(throwing: TaskStoreError.ffiUnavailable)
                    return
                }
                do {
                    let decoded: Resp = try Self.decodeResponse(raw)
                    continuation.resume(returning: decoded)
                } catch {
                    continuation.resume(throwing: error)
                }
            }
        }
    }

    nonisolated static func decodeResponse<Resp: Decodable>(_ raw: String) throws -> Resp {
        guard let data = raw.data(using: .utf8) else {
            throw TaskStoreError.invalidResponse("Non-UTF-8 response")
        }
        let decoder = JSONDecoder()
        if let err = try? decoder.decode(RemoteErrorEnvelope.self, from: data) {
            throw TaskStoreError.remoteError(err.error)
        }
        do {
            return try decoder.decode(Resp.self, from: data)
        } catch {
            throw TaskStoreError.invalidResponse(error.localizedDescription)
        }
    }
}

// MARK: - Prompt Readiness Polling Dispatcher (never trusts WaitCondition::AgentFree)

enum TaskPromptDispatcher {
    typealias SubmitHandler = @MainActor @Sendable (
        _ pane: PaneKey,
        _ text: String,
        _ timeoutMs: UInt64,
        _ completion: @escaping @MainActor @Sendable (Result<Void, Error>) -> Void
    ) -> Void

    enum DispatchError: LocalizedError, Equatable, Sendable {
        case emptyPrompt
        case timedOut(pane: PaneKey, lastError: String)
        case fatal(String)

        var errorDescription: String? {
            switch self {
            case .emptyPrompt:
                return "Prompt cannot be empty."
            case .timedOut(let pane, let lastError):
                return "Timed out waiting for agent in pane \(pane) to become ready: \(lastError)"
            case .fatal(let msg):
                return msg
            }
        }
    }

    static func isFatalError(_ message: String) -> Bool {
        let lower = message.lowercased()
        return lower.contains("needs input")
            || lower.contains("input request")
            || lower.contains("already pending")
            || lower.hasPrefix("prompt must contain")
            || lower.hasPrefix("prompt timeout must be")
    }

    static func isTransientStartupError(_ message: String) -> Bool {
        let lower = message.lowercased()
        return lower.contains("pane is not ready")
            || lower.contains("cannot identify the foreground process")
            || lower.contains("foreground process is a shell")
            || lower.contains("no agent is running")
            || lower.contains("bracketed paste")
            || lower.contains("the agent is working")
    }

    /// Polls `Request::AgentPrompt` off the main thread up to `timeout` (default 30s), retrying
    /// transient agent startup errors and failing fast on fatal input-request/pending errors.
    static func sendWhenReady(
        pane: PaneKey,
        text: String,
        timeout: TimeInterval = 30,
        pollInterval: TimeInterval = 0.2,
        promptTimeoutMs: UInt64 = AgentStreamStore.defaultPromptTimeoutMs,
        submit: SubmitHandler? = nil
    ) async throws {
        let normalized = DiffReviewFormatter.sanitizePromptText(text)
        guard !normalized.isEmpty else {
            throw DispatchError.emptyPrompt
        }

        let effectiveSubmit: SubmitHandler = submit ?? { p, t, ms, done in
            Core.shared.submitAgentPromptAsync(p, text: t, timeoutMs: ms, completion: done)
        }
        let deadline = ContinuousClock.now + .milliseconds(Int64(max(0.05, timeout) * 1000))
        let sleepNs = UInt64(max(0.01, pollInterval) * 1_000_000_000)

        while true {
            try Task.checkCancellation()
            let attemptResult: Result<Void, Error> = await withCheckedContinuation { continuation in
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        effectiveSubmit(pane, normalized, promptTimeoutMs) { result in
                            continuation.resume(returning: result)
                        }
                    }
                }
            }

            switch attemptResult {
            case .success:
                return
            case .failure(let error):
                let msg = error.localizedDescription
                if isFatalError(msg) {
                    throw DispatchError.fatal(msg)
                }
                if isTransientStartupError(msg) {
                    if ContinuousClock.now >= deadline {
                        throw DispatchError.timedOut(pane: pane, lastError: msg)
                    }
                    try await Task.sleep(nanoseconds: sleepNs)
                    continue
                }
                throw DispatchError.fatal(msg)
            }
        }
    }
}
