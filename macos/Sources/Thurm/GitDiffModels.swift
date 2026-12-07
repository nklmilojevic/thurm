import Foundation
import os
import SwiftUI

// MARK: - Git Diff Models & Protocol Decoding

enum GitFileStatus: String, Sendable {
    case modified
    case added
    case deleted
    case renamed
    case untracked
    case unmerged
    case copied
    case typeChanged = "type_changed"
    case other

    var badge: String {
        switch self {
        case .modified: return "M"
        case .added: return "A"
        case .deleted: return "D"
        case .renamed: return "R"
        case .untracked: return "?"
        case .unmerged: return "U"
        case .copied: return "C"
        case .typeChanged: return "T"
        case .other: return "·"
        }
    }

    var label: String {
        switch self {
        case .modified: return "Modified"
        case .added: return "Added"
        case .deleted: return "Deleted"
        case .renamed: return "Renamed"
        case .untracked: return "Untracked"
        case .unmerged: return "Conflicted"
        case .copied: return "Copied"
        case .typeChanged: return "Type Changed"
        case .other: return "Changed"
        }
    }

    func color(_ chrome: ChromeColors) -> Color {
        switch self {
        case .modified, .typeChanged:
            return chrome.warning.map(Color.init(chrome:)) ?? .orange
        case .added, .untracked:
            return chrome.success.map(Color.init(chrome:)) ?? .green
        case .deleted, .unmerged:
            return chrome.danger.map(Color.init(chrome:)) ?? .red
        case .renamed, .copied:
            return chrome.info.map(Color.init(chrome:)) ?? .blue
        case .other:
            return Color(chrome: chrome.contentSecondary)
        }
    }
}

struct GitDiffFile: Identifiable, Equatable, Sendable {
    var path: String
    var oldPath: String?
    var status: GitFileStatus
    var added: UInt32
    var removed: UInt32
    var patch: String
    var binary: Bool
    var truncated: Bool

    var id: String { path }

    var filename: String { (path as NSString).lastPathComponent }

    var directory: String? {
        let dir = (path as NSString).deletingLastPathComponent
        return dir.isEmpty || dir == "." ? nil : dir
    }

    init(
        path: String,
        oldPath: String? = nil,
        status: GitFileStatus,
        added: UInt32 = 0,
        removed: UInt32 = 0,
        patch: String = "",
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

    init?(json: Any) {
        guard let d = json as? [String: Any],
              let path = jsonString(d["path"]),
              let rawStatus = jsonString(d["status"]) else { return nil }
        self.path = path
        self.oldPath = jsonString(d["old_path"])
        self.status = GitFileStatus(rawValue: rawStatus) ?? .other
        self.added = jsonClampedUInt32(d["added"])
        self.removed = jsonClampedUInt32(d["removed"])
        self.patch = jsonString(d["patch"]) ?? ""
        self.binary = jsonBool(d["binary"]) ?? false
        self.truncated = jsonBool(d["truncated"]) ?? false
    }
}

struct GitDiff: Equatable, Sendable {
    var root: String
    var branch: String
    var files: [GitDiffFile]
    var truncated: Bool

    var totalAdded: UInt32 {
        files.reduce(0) { Self.saturatingAdd($0, $1.added) }
    }

    var totalRemoved: UInt32 {
        files.reduce(0) { Self.saturatingAdd($0, $1.removed) }
    }

    private static func saturatingAdd(_ lhs: UInt32, _ rhs: UInt32) -> UInt32 {
        let (sum, overflow) = lhs.addingReportingOverflow(rhs)
        return overflow ? UInt32.max : sum
    }

    init(root: String, branch: String, files: [GitDiffFile], truncated: Bool = false) {
        self.root = root
        self.branch = branch
        self.files = files
        self.truncated = truncated
    }

    /// Decodes either `{"GitDiff": {...}}` (a `Response`) or the inner object.
    init?(json: Any?) {
        guard let outer = json as? [String: Any] else { return nil }
        let d = (outer["GitDiff"] as? [String: Any]) ?? outer
        guard let root = jsonString(d["root"]),
              let branch = jsonString(d["branch"]) else { return nil }
        self.root = root
        self.branch = branch
        self.files = (d["files"] as? [Any])?.compactMap(GitDiffFile.init(json:)) ?? []
        self.truncated = jsonBool(d["truncated"]) ?? false
    }
}

enum GitDiffScope: Hashable, Sendable {
    case working
    case staged
    case unstaged
    case commit(rev: String?)

    var wireJSON: Any {
        switch self {
        case .working:
            return "working"
        case .staged:
            return "staged"
        case .unstaged:
            return "unstaged"
        case .commit(let rev):
            return ["commit": ["rev": rev as Any? ?? NSNull()]]
        }
    }

    var wireJSONString: String {
        JSON.encode(wireJSON)
    }

    var cacheKey: String {
        switch self {
        case .working: return "working"
        case .staged: return "staged"
        case .unstaged: return "unstaged"
        case .commit(let rev): return "commit:\(rev ?? "HEAD")"
        }
    }

    var label: String {
        switch self {
        case .working: return "Working"
        case .staged: return "Staged"
        case .unstaged: return "Unstaged"
        case .commit(let rev):
            if let rev, !rev.isEmpty {
                return String(rev.prefix(7))
            }
            return "HEAD"
        }
    }

    var emptyTitle: String {
        switch self {
        case .working: return "Working Tree Clean"
        case .staged: return "Nothing Staged"
        case .unstaged: return "No Unstaged Changes"
        case .commit: return "Empty Commit"
        }
    }

    func emptyMessage(branch: String) -> String {
        let displayBranch = branch.isEmpty ? "HEAD" : branch
        switch self {
        case .working:
            return "No uncommitted changes on \(displayBranch)."
        case .staged:
            return "No staged changes on \(displayBranch)."
        case .unstaged:
            return "No unstaged changes on \(displayBranch)."
        case .commit(let rev):
            let target = (rev?.isEmpty == false) ? String(rev!.prefix(7)) : "HEAD"
            return "No file changes in \(target)."
        }
    }

    /// Client-side mirror of `thurm-daemon`'s `validate_commit_ref`.
    static func validateCommitRef(_ rev: String?) -> String? {
        guard let rev else { return nil }
        let trimmed = rev.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        guard trimmed.utf8.count <= 256,
              !trimmed.hasPrefix("-"),
              !trimmed.contains("..") else {
            return nil
        }
        for scalar in trimmed.unicodeScalars {
            if scalar.value < 0x20
                || scalar.value == 0x7F
                || (scalar.value >= 0x80 && scalar.value <= 0x9F)
                || scalar.properties.generalCategory == .control
                || scalar.properties.isWhitespace {
                return nil
            }
        }
        return trimmed
    }

    static func isValidCommitRef(_ rev: String?) -> Bool {
        guard let rev else { return true }
        let trimmed = rev.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return true }
        return validateCommitRef(trimmed) != nil
    }
}

struct GitCommitInfo: Identifiable, Equatable, Sendable {
    var oid: String
    var shortOid: String
    var summary: String
    var author: String
    var timestamp: Int64

    var id: String { oid }

    init(oid: String, shortOid: String, summary: String, author: String, timestamp: Int64) {
        self.oid = oid
        self.shortOid = shortOid
        self.summary = summary
        self.author = author
        self.timestamp = timestamp
    }

    init?(json: Any) {
        guard let d = json as? [String: Any],
              let oid = jsonString(d["oid"]), !oid.isEmpty else { return nil }
        self.oid = oid
        self.shortOid = jsonString(d["short_oid"]) ?? String(oid.prefix(7))
        self.summary = jsonString(d["summary"]) ?? ""
        self.author = jsonString(d["author"]) ?? ""
        self.timestamp = (d["timestamp"] as? NSNumber)?.int64Value ?? 0
    }

    static func decodeList(from reply: Any?) -> [GitCommitInfo]? {
        if let list = reply as? [Any] {
            return list.compactMap(GitCommitInfo.init(json:))
        }
        guard let d = reply as? [String: Any],
              let rawList = d["GitCommits"] as? [Any] else { return nil }
        return rawList.compactMap(GitCommitInfo.init(json:))
    }

    func relativeTimestamp(now: Date = Date()) -> String {
        guard timestamp > 0 else { return "" }
        let delta = max(0, Int64(now.timeIntervalSince1970) - timestamp)
        if delta < 60 { return "now" }
        if delta < 3600 { return "\(delta / 60)m ago" }
        if delta < 86_400 { return "\(delta / 3600)h ago" }
        if delta < 86_400 * 30 { return "\(delta / 86_400)d ago" }
        let date = Date(timeIntervalSince1970: TimeInterval(timestamp))
        return Self.fallbackDateFormatter.string(from: date)
    }

    private static let fallbackDateFormatter: DateFormatter = {
        let df = DateFormatter()
        df.dateStyle = .short
        df.timeStyle = .none
        return df
    }()
}

// MARK: - Unified Diff Line Parser & Cache

struct DiffLine: Identifiable, Equatable, Sendable {
    enum Kind: Equatable, Sendable {
        case hunk
        case added
        case removed
        case context
        case meta
    }

    struct HunkHeaderInfo: Equatable, Sendable {
        let headerIndex: Int
        let header: String
        let oldRange: ClosedRange<Int>?
        let newRange: ClosedRange<Int>?
        let patchSlice: String
    }

    let id: Int
    let kind: Kind
    let text: String
    let oldLine: Int?
    let newLine: Int?
    let markerLength: Int

    init(
        id: Int,
        kind: Kind,
        text: String,
        oldLine: Int? = nil,
        newLine: Int? = nil,
        markerLength: Int = 0
    ) {
        self.id = id
        self.kind = kind
        self.text = text
        self.oldLine = oldLine
        self.newLine = newLine
        self.markerLength = markerLength
    }

    var isSelectable: Bool {
        kind == .added || kind == .removed || kind == .context
    }

    var splitMarkerAndCode: (marker: String, code: String) {
        guard markerLength > 0, !text.isEmpty else {
            return ("", text)
        }
        let count = min(markerLength, text.count)
        let splitIdx = text.index(text.startIndex, offsetBy: count)
        return (String(text[..<splitIdx]), String(text[splitIdx...]))
    }

    static func hunkHeaderAtCount(_ line: String) -> Int? {
        hunkHeaderAtCount(Substring(line))
    }

    fileprivate static func hunkHeaderAtCount(_ line: Substring) -> Int? {
        guard line.hasPrefix("@@") else { return nil }
        let atCount = line.prefix(while: { $0 == "@" }).count
        guard atCount >= 2 else { return nil }
        let rest = line.dropFirst(atCount)
        guard rest.first == " " || rest.first == "\t" else { return nil }
        return atCount
    }

    static func parseHunkHeaderStarts(_ line: String) -> (oldStart: Int?, newStart: Int)? {
        parseHunkHeaderStarts(Substring(line))
    }

    fileprivate static func parseHunkHeaderStarts(_ line: Substring) -> (oldStart: Int?, newStart: Int)? {
        guard let atCount = hunkHeaderAtCount(line) else { return nil }
        let afterAt = line.dropFirst(atCount).drop(while: { $0 == " " || $0 == "\t" })
        let closingToken = String(repeating: "@", count: atCount)
        let headerBody: Substring
        if let closeRange = afterAt.range(of: closingToken) {
            headerBody = afterAt[..<closeRange.lowerBound]
        } else {
            headerBody = afterAt
        }

        var oldStart: Int? = nil
        var newStart: Int? = nil
        for part in headerBody.split(whereSeparator: \.isWhitespace) {
            if part.hasPrefix("-"), atCount == 2, oldStart == nil {
                oldStart = parseStartNumber(part.dropFirst())
            } else if part.hasPrefix("+") {
                newStart = parseStartNumber(part.dropFirst())
            }
        }
        guard let resolvedNew = newStart else { return nil }
        return (atCount == 2 ? oldStart : nil, resolvedNew)
    }

    private static func parseStartNumber(_ token: Substring) -> Int? {
        let digits = token.prefix(while: { $0.isASCII && $0.isNumber })
        guard !digits.isEmpty else { return nil }
        return Int(digits)
    }

    static func hunkSlice(
        in lines: [DiffLine],
        startingAt index: Int,
        maxLines: Int = 60,
        maxBytes: Int = 8 * 1024
    ) -> String? {
        guard maxLines > 0, lines.indices.contains(index), lines[index].kind == .hunk else {
            return nil
        }
        var rawLines: [String] = [lines[index].text]
        var cursor = index + 1
        while cursor < lines.count {
            let line = lines[cursor]
            if line.kind == .hunk {
                break
            }
            if line.kind == .meta, !line.text.hasPrefix("\\ ") {
                break
            }
            rawLines.append(line.text)
            cursor += 1
        }
        return DiffReviewFormatter.capSnippetLines(rawLines, maxLines: maxLines, maxBytes: maxBytes)
    }

    static func hunkInfo(
        in lines: [DiffLine],
        startingAt index: Int,
        maxLines: Int = 60,
        maxBytes: Int = 8 * 1024
    ) -> HunkHeaderInfo? {
        guard lines.indices.contains(index), lines[index].kind == .hunk else {
            return nil
        }
        var oldMin: Int? = nil
        var oldMax: Int? = nil
        var newMin: Int? = nil
        var newMax: Int? = nil
        var rawLines: [String] = [lines[index].text]
        var cursor = index + 1
        while cursor < lines.count {
            let line = lines[cursor]
            if line.kind == .hunk {
                break
            }
            if line.kind == .meta, !line.text.hasPrefix("\\ ") {
                break
            }
            if let o = line.oldLine {
                oldMin = oldMin.map { min($0, o) } ?? o
                oldMax = oldMax.map { max($0, o) } ?? o
            }
            if let n = line.newLine {
                newMin = newMin.map { min($0, n) } ?? n
                newMax = newMax.map { max($0, n) } ?? n
            }
            rawLines.append(line.text)
            cursor += 1
        }
        let slice = DiffReviewFormatter.capSnippetLines(rawLines, maxLines: maxLines, maxBytes: maxBytes)
        let oldRange: ClosedRange<Int>? = (oldMin != nil && oldMax != nil) ? (oldMin!...oldMax!) : nil
        let newRange: ClosedRange<Int>? = (newMin != nil && newMax != nil) ? (newMin!...newMax!) : nil
        return HunkHeaderInfo(
            headerIndex: index,
            header: lines[index].text,
            oldRange: oldRange,
            newRange: newRange,
            patchSlice: slice
        )
    }

    static func firstChangedLine(in lines: [DiffLine]) -> Int? {
        guard let firstHunkIdx = lines.firstIndex(where: { $0.kind == .hunk }) else {
            return nil
        }
        var firstContextLine: Int? = nil
        var cursor = firstHunkIdx + 1
        while cursor < lines.count {
            let line = lines[cursor]
            if line.kind == .hunk { break }
            if line.kind == .added, let n = line.newLine {
                return n
            }
            if line.kind == .context, firstContextLine == nil, let n = line.newLine {
                firstContextLine = n
            }
            cursor += 1
        }
        return firstContextLine
    }

    static func parse(_ patch: String) -> [DiffLine] {
        ParsedDiffDocument.parse(patch).lines
    }
}

struct ParsedDiffDocument: Sendable {
    let contentFingerprint: UInt64
    let patchByteCount: Int
    let lines: [DiffLine]
    let totalCodeBytes: Int
    let hasLineNumbers: Bool
    let gutterDigits: Int
    let longestLineIndex: Int?
    let maxLineUTF16Length: Int
    let maxExpandedColumns: Int
    let hunkHeaderIndices: [Int]

    static let empty = ParsedDiffDocument.parse("")

    static func parse(_ patch: String) -> ParsedDiffDocument {
        var hash: UInt64 = 0xcbf29ce484222325
        let fnvPrime: UInt64 = 0x100000001b3
        var patchByteCount = 0
        var hasCarriageReturn = false
        for byte in patch.utf8 {
            hash ^= UInt64(byte)
            hash &*= fnvPrime
            patchByteCount += 1
            if byte == 0x0D {
                hasCarriageReturn = true
            }
        }

        guard !patch.isEmpty else {
            return ParsedDiffDocument(
                contentFingerprint: hash,
                patchByteCount: 0,
                lines: [],
                totalCodeBytes: 0,
                hasLineNumbers: false,
                gutterDigits: 2,
                longestLineIndex: nil,
                maxLineUTF16Length: 0,
                maxExpandedColumns: 0,
                hunkHeaderIndices: []
            )
        }

        let normalized: String
        if hasCarriageReturn {
            normalized = patch.replacingOccurrences(of: "\r\n", with: "\n")
                .replacingOccurrences(of: "\r", with: "\n")
        } else {
            normalized = patch
        }
        var rawLines = normalized.split(separator: "\n", omittingEmptySubsequences: false)
        if rawLines.last?.isEmpty == true {
            rawLines.removeLast()
        }

        var result: [DiffLine] = []
        result.reserveCapacity(rawLines.count)
        var inHunk = false
        var prefixWidth = 1
        var nextOldLine: Int? = nil
        var nextNewLine: Int? = nil

        var totalCodeBytes = 0
        var hasLineNumbers = false
        var maxLineNum = 0
        var longestLineIndex: Int? = nil
        var longestLineUTF16 = 0
        var maxLineUTF16Length = 0
        var maxExpandedColumns = 0
        var hunkHeaderIndices: [Int] = []

        for (idx, line) in rawLines.enumerated() {
            let isFileBoundary = line.hasPrefix("diff --git ")
                || line.hasPrefix("diff --cc ")
                || line.hasPrefix("diff --combined ")
                || line.hasPrefix("*** Begin Patch")
                || line.hasPrefix("*** End Patch")
                || line.hasPrefix("*** Update File:")
                || line.hasPrefix("*** Add File:")
                || line.hasPrefix("*** Delete File:")
                || line.hasPrefix("*** Move to:")
                || line == "*** End of File"
                || ((line.hasPrefix("--- a/") || line == "--- /dev/null")
                    && idx + 1 < rawLines.count
                    && (rawLines[idx + 1].hasPrefix("+++ b/") || rawLines[idx + 1] == "+++ /dev/null"))

            let kind: DiffLine.Kind
            var lineOld: Int? = nil
            var lineNew: Int? = nil
            var markerLen = 0

            if isFileBoundary {
                inHunk = false
                prefixWidth = 1
                nextOldLine = nil
                nextNewLine = nil
                kind = .meta
            } else if let atCount = DiffLine.hunkHeaderAtCount(line) {
                inHunk = true
                prefixWidth = max(1, atCount - 1)
                let starts = DiffLine.parseHunkHeaderStarts(line)
                nextOldLine = starts?.oldStart
                nextNewLine = starts?.newStart
                kind = .hunk
                hunkHeaderIndices.append(idx)
            } else if inHunk {
                if line.hasPrefix("\\ ") || line == "\\" {
                    kind = .meta
                } else if prefixWidth > 1 {
                    markerLen = min(prefixWidth, line.count)
                    let colPrefix = line.prefix(prefixWidth)
                    let hasPlus = colPrefix.contains("+")
                    let hasMinus = colPrefix.contains("-")
                    if hasPlus {
                        kind = .added
                        if let n = nextNewLine {
                            lineNew = n
                            nextNewLine = n + 1
                        }
                    } else if hasMinus {
                        kind = .removed
                        if let o = nextOldLine {
                            lineOld = o
                            nextOldLine = o + 1
                        }
                    } else {
                        kind = .context
                        if let o = nextOldLine {
                            lineOld = o
                            nextOldLine = o + 1
                        }
                        if let n = nextNewLine {
                            lineNew = n
                            nextNewLine = n + 1
                        }
                    }
                } else if line.hasPrefix("+") {
                    kind = .added
                    markerLen = 1
                    if let n = nextNewLine {
                        lineNew = n
                        nextNewLine = n + 1
                    }
                } else if line.hasPrefix("-") {
                    kind = .removed
                    markerLen = 1
                    if let o = nextOldLine {
                        lineOld = o
                        nextOldLine = o + 1
                    }
                } else {
                    kind = .context
                    markerLen = line.hasPrefix(" ") ? 1 : 0
                    if let o = nextOldLine {
                        lineOld = o
                        nextOldLine = o + 1
                    }
                    if let n = nextNewLine {
                        lineNew = n
                        nextNewLine = n + 1
                    }
                }
            } else {
                kind = .meta
            }

            let lineString = String(line)
            totalCodeBytes += lineString.utf8.count
            if let o = lineOld {
                hasLineNumbers = true
                if o > maxLineNum { maxLineNum = o }
            }
            if let n = lineNew {
                hasLineNumbers = true
                if n > maxLineNum { maxLineNum = n }
            }

            let utf16Len = lineString.utf16.count
            if utf16Len > maxLineUTF16Length {
                maxLineUTF16Length = utf16Len
            }
            let expandedCols = expandedColumnWidth(lineString)
            if longestLineIndex == nil
                || expandedCols > maxExpandedColumns
                || (expandedCols == maxExpandedColumns && utf16Len > longestLineUTF16) {
                maxExpandedColumns = expandedCols
                longestLineIndex = idx
                longestLineUTF16 = utf16Len
            }

            result.append(DiffLine(
                id: idx,
                kind: kind,
                text: lineString,
                oldLine: lineOld,
                newLine: lineNew,
                markerLength: markerLen
            ))
        }

        return ParsedDiffDocument(
            contentFingerprint: hash,
            patchByteCount: patchByteCount,
            lines: result,
            totalCodeBytes: totalCodeBytes,
            hasLineNumbers: hasLineNumbers,
            gutterDigits: max(2, String(maxLineNum).count),
            longestLineIndex: longestLineIndex,
            maxLineUTF16Length: maxLineUTF16Length,
            maxExpandedColumns: maxExpandedColumns,
            hunkHeaderIndices: hunkHeaderIndices
        )
    }

    static func expandedColumnWidth(_ line: String) -> Int {
        var hasTab = false
        var hasNonASCII = false
        var utf8Count = 0
        for byte in line.utf8 {
            utf8Count += 1
            if byte == 0x09 {
                hasTab = true
            } else if byte >= 0x80 {
                hasNonASCII = true
            }
        }
        if !hasTab && !hasNonASCII {
            return utf8Count
        }
        var column = 0
        for ch in line {
            if ch == "\t" {
                column += 4 - (column % 4)
            } else {
                column += 1
            }
        }
        return column
    }
}

final class DiffLineCache: Sendable {
    static let shared = DiffLineCache()
    static let maxEntries = 128
    static let asyncParseThresholdBytes = 8_192
    static let maxTotalPatchBytes = 64 * 1024 * 1024

    private struct State: Sendable {
        var entries: [String: ParsedDiffDocument] = [:]
        var order: [String] = []
        var totalCachedBytes: Int = 0
    }

    let maxEntries: Int
    let maxTotalPatchBytes: Int
    private let lock = OSAllocatedUnfairLock<State>(initialState: State())

    init(
        maxEntries: Int = DiffLineCache.maxEntries,
        maxTotalPatchBytes: Int = DiffLineCache.maxTotalPatchBytes
    ) {
        self.maxEntries = max(1, maxEntries)
        self.maxTotalPatchBytes = max(1, maxTotalPatchBytes)
    }

    var entryCount: Int {
        lock.withLock { $0.entries.count }
    }

    var totalCachedBytes: Int {
        lock.withLock { $0.totalCachedBytes }
    }

    func removeAll() {
        lock.withLock { state in
            state.entries.removeAll()
            state.order.removeAll()
            state.totalCachedBytes = 0
        }
    }

    func lines(for patch: String) -> [DiffLine] {
        document(for: patch).lines
    }

    func cachedDocument(for patch: String) -> ParsedDiffDocument? {
        lock.withLock { $0.entries[patch] }
    }

    func document(for patch: String) -> ParsedDiffDocument {
        if let cached = cachedDocument(for: patch) {
            return cached
        }
        let parsed = ParsedDiffDocument.parse(patch)
        return store(parsed, for: patch)
    }

    func documentAsync(for patch: String) async -> ParsedDiffDocument {
        if let cached = cachedDocument(for: patch) {
            return cached
        }
        if patch.utf8.count <= Self.asyncParseThresholdBytes {
            return document(for: patch)
        }
        let parsed = await Task.detached(priority: .userInitiated) {
            ParsedDiffDocument.parse(patch)
        }.value
        return store(parsed, for: patch)
    }

    private func store(_ document: ParsedDiffDocument, for patch: String) -> ParsedDiffDocument {
        lock.withLock { state in
            if let existing = state.entries[patch] {
                return existing
            }
            state.entries[patch] = document
            state.order.append(patch)
            state.totalCachedBytes += document.patchByteCount
            while state.entries.count > 1
                    && (state.entries.count > maxEntries || state.totalCachedBytes > maxTotalPatchBytes) {
                let oldest = state.order.removeFirst()
                if let removed = state.entries.removeValue(forKey: oldest) {
                    state.totalCachedBytes -= removed.patchByteCount
                }
            }
            return document
        }
    }
}

// MARK: - Path Security

enum DiffPathSecurity: Sendable {
    enum PathError: LocalizedError, Equatable, Sendable {
        case emptyPath
        case unsafeCharacter
        case unsafeLeadingCharacter
        case pathTraversal
        case symlinkEscapesRoot
        case unreadableFile

        var errorDescription: String? {
            switch self {
            case .emptyPath:
                return "File path cannot be empty."
            case .unsafeCharacter:
                return "File path contains forbidden control or invisible characters."
            case .unsafeLeadingCharacter:
                return "File path must be relative to the repository root."
            case .pathTraversal:
                return "File path cannot contain '..' traversal segments."
            case .symlinkEscapesRoot:
                return "Target file resolves outside the repository root."
            case .unreadableFile:
                return "File does not exist or is not readable."
            }
        }
    }

    static func validateRelativePath(_ path: String) throws -> String {
        guard !path.isEmpty else {
            throw PathError.emptyPath
        }
        if path.hasPrefix("/") || path.hasPrefix("~") {
            throw PathError.unsafeLeadingCharacter
        }
        for scalar in path.unicodeScalars {
            if scalar.value == 0 || scalar.value < 0x20 || scalar.value == 0x7F {
                throw PathError.unsafeCharacter
            }
            if scalar.properties.isDefaultIgnorableCodePoint {
                throw PathError.unsafeCharacter
            }
            switch scalar.properties.generalCategory {
            case .control, .format, .lineSeparator, .paragraphSeparator:
                throw PathError.unsafeCharacter
            default:
                break
            }
        }
        let components = path.split(separator: "/", omittingEmptySubsequences: false)
        if components.contains("..") {
            throw PathError.pathTraversal
        }
        if path == "." || components.allSatisfy({ $0.isEmpty || $0 == "." }) {
            throw PathError.emptyPath
        }
        return path
    }

    static func joinRoot(_ root: String, relativePath: String) throws -> String {
        let safeRel = try validateRelativePath(relativePath)
        guard !root.isEmpty else { return safeRel }
        let trimmedRoot = root.hasSuffix("/") && root.count > 1 ? String(root.dropLast()) : root
        return trimmedRoot == "/" ? "/\(safeRel)" : "\(trimmedRoot)/\(safeRel)"
    }

    static func resolveLocalFile(root: String, relativePath: String) throws -> URL {
        let safeRel = try validateRelativePath(relativePath)
        guard !root.isEmpty else { throw PathError.unreadableFile }

        let rootURL = URL(fileURLWithPath: root)
        let rootReal = rootURL.resolvingSymlinksInPath().standardizedFileURL
        let targetReal = rootReal.appendingPathComponent(safeRel).resolvingSymlinksInPath().standardizedFileURL

        let rootPrefix = rootReal.path == "/" ? "/" : rootReal.path + "/"
        guard targetReal.path == rootReal.path || targetReal.path.hasPrefix(rootPrefix) else {
            throw PathError.symlinkEscapesRoot
        }

        var isDir: ObjCBool = false
        let exists = FileManager.default.fileExists(atPath: targetReal.path, isDirectory: &isDir)
        guard exists, !isDir.boolValue, FileManager.default.isReadableFile(atPath: targetReal.path) else {
            throw PathError.unreadableFile
        }
        return targetReal
    }
}

// MARK: - Inline Review Target & Canonical Formatter

enum DiffReviewTarget: Equatable, Sendable {
    case file(path: String)
    case hunk(path: String, oldRange: ClosedRange<Int>?, newRange: ClosedRange<Int>?, header: String, patchSlice: String)
    case lineRange(path: String, startLine: Int, endLine: Int, side: LineSide, snippet: String)

    enum LineSide: String, Equatable, Sendable {
        case new
        case old
    }

    var path: String {
        switch self {
        case .file(let path),
             .hunk(let path, _, _, _, _),
             .lineRange(let path, _, _, _, _):
            return path
        }
    }

    var locationLabel: String {
        switch self {
        case .file(let path):
            return path
        case .lineRange(let path, let start, let end, let side, _):
            return Self.formatLineSpan(path: path, start: start, end: end, side: side)
        case .hunk(let path, let oldRange, let newRange, _, _):
            if let newRange {
                return Self.formatLineSpan(path: path, start: newRange.lowerBound, end: newRange.upperBound, side: .new)
            }
            if let oldRange {
                return Self.formatLineSpan(path: path, start: oldRange.lowerBound, end: oldRange.upperBound, side: .old)
            }
            return path
        }
    }

    private static func formatLineSpan(path: String, start: Int, end: Int, side: LineSide) -> String {
        let span = start == end ? "\(path):L\(start)" : "\(path):L\(start)-L\(end)"
        return side == .old ? "\(span) (old)" : span
    }
}

enum DiffReviewFormatter: Sendable {
    static let maxHunkSliceLines = 60
    static let maxLineRangeSnippetLines = 80
    static let maxSnippetBytes = 8 * 1024
    static let maxSingleLineChars = 512

    static func sanitizePromptText(_ text: String) -> String {
        let normalized = text
            .replacingOccurrences(of: "\r\n", with: "\n")
            .replacingOccurrences(of: "\r", with: "\n")
        var scalars = String.UnicodeScalarView()
        scalars.reserveCapacity(normalized.unicodeScalars.count)
        for scalar in normalized.unicodeScalars {
            if scalar == "\n" || scalar == "\t" {
                scalars.append(scalar)
                continue
            }
            if scalar.value < 0x20 || scalar.value == 0x7F || (scalar.value >= 0x80 && scalar.value <= 0x9F) {
                continue
            }
            if scalar.properties.generalCategory == .control {
                continue
            }
            scalars.append(scalar)
        }
        return String(scalars).trimmingCharacters(in: .whitespacesAndNewlines)
    }

    static func capSnippetLines(_ lines: [String], maxLines: Int, maxBytes: Int = maxSnippetBytes) -> String {
        var out: [String] = []
        var bytes = 0
        var truncated = false
        for line in lines {
            if out.count >= maxLines {
                truncated = true
                break
            }
            let lineBytes = line.utf8.count + (out.isEmpty ? 0 : 1)
            if !out.isEmpty && bytes + lineBytes > maxBytes {
                truncated = true
                break
            }
            out.append(line)
            bytes += lineBytes
        }
        if truncated {
            out.append("... (truncated)")
        }
        return out.joined(separator: "\n")
    }

    static func hunkTarget(path: String, lines: [DiffLine], hunkHeaderIndex: Int) -> DiffReviewTarget? {
        guard let info = DiffLine.hunkInfo(in: lines, startingAt: hunkHeaderIndex, maxLines: maxHunkSliceLines) else {
            return nil
        }
        return .hunk(
            path: path,
            oldRange: info.oldRange,
            newRange: info.newRange,
            header: info.header,
            patchSlice: info.patchSlice
        )
    }

    static func lineRangeTarget(
        path: String,
        lines: [DiffLine],
        startIndex: Int,
        endIndex: Int
    ) -> DiffReviewTarget? {
        guard !lines.isEmpty else { return nil }
        let lo = max(0, min(startIndex, endIndex))
        let hi = min(lines.count - 1, max(startIndex, endIndex))
        guard lo <= hi else { return nil }

        let selected = lines[lo...hi].filter(\.isSelectable)
        guard !selected.isEmpty else { return nil }

        let newNums = selected.compactMap(\.newLine)
        let startLine: Int
        let endLine: Int
        let side: DiffReviewTarget.LineSide

        if let minNew = newNums.min(), let maxNew = newNums.max() {
            startLine = minNew
            endLine = maxNew
            side = .new
        } else {
            let oldNums = selected.compactMap(\.oldLine)
            guard let minOld = oldNums.min(), let maxOld = oldNums.max() else {
                return nil
            }
            startLine = minOld
            endLine = maxOld
            side = .old
        }

        let snippet = capSnippetLines(selected.map(\.text), maxLines: maxLineRangeSnippetLines)
        return .lineRange(
            path: path,
            startLine: startLine,
            endLine: endLine,
            side: side,
            snippet: snippet
        )
    }

    private static func wrapDiffFence(_ body: String) -> String {
        var longestRun = 0
        var currentRun = 0
        for ch in body {
            if ch == "`" {
                currentRun += 1
                if currentRun > longestRun {
                    longestRun = currentRun
                }
            } else {
                currentRun = 0
            }
        }
        let fence = String(repeating: "`", count: max(3, longestRun + 1))
        return "\(fence)diff\n\(body)\n\(fence)"
    }

    static func format(target: DiffReviewTarget, comment: String) -> String {
        let body = sanitizePromptText(comment)
        let label = target.locationLabel
        switch target {
        case .file:
            if body.isEmpty {
                return "Please review and explain the changes in `\(label)`."
            }
            return "Review `\(label)`:\n\(body)"
        case .lineRange(_, _, _, _, let snippet):
            let instr = body.isEmpty ? "Please review the selected lines in `\(label)`." : body
            var parts = ["Review `\(label)`:\n\(instr)"]
            if !snippet.isEmpty {
                parts.append(wrapDiffFence(snippet))
            }
            return parts.joined(separator: "\n\n")
        case .hunk(_, _, _, _, let patchSlice):
            let instr = body.isEmpty ? "Please review this diff hunk in `\(label)`." : body
            var parts = ["Review `\(label)`:\n\(instr)"]
            if !patchSlice.isEmpty {
                parts.append(wrapDiffFence(patchSlice))
            }
            return parts.joined(separator: "\n\n")
        }
    }

    static func formatSingleLine(target: DiffReviewTarget, comment: String) -> String {
        let sanitized = sanitizePromptText(comment)
        let collapsed = sanitized
            .components(separatedBy: .whitespacesAndNewlines)
            .filter { !$0.isEmpty }
            .joined(separator: " ")
        let label = target.locationLabel
        let line: String
        switch target {
        case .file:
            line = collapsed.isEmpty
                ? "Please review and explain the changes in `\(label)`."
                : "Review `\(label)`: \(collapsed)"
        case .hunk:
            line = collapsed.isEmpty
                ? "Please review this diff hunk in `\(label)`."
                : "Review `\(label)`: \(collapsed)"
        case .lineRange:
            line = collapsed.isEmpty
                ? "Please review the selected lines in `\(label)`."
                : "Review `\(label)`: \(collapsed)"
        }
        if line.count <= maxSingleLineChars {
            return line
        }
        return String(line.prefix(maxSingleLineChars - 1)) + "…"
    }
}
