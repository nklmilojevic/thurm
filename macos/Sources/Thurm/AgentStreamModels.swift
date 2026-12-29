import Combine
import CryptoKit
import Foundation
import os

/// Decodes a JSON numeric value into `UInt32`, clamping negative or overflowing values rather than trapping.
func jsonClampedUInt32(_ value: Any?) -> UInt32 {
    jsonOptionalClampedUInt32(value) ?? 0
}

func jsonOptionalClampedUInt32(_ v: Any?) -> UInt32? {
    if let n = v as? NSNumber {
        if CFGetTypeID(n) == CFBooleanGetTypeID() { return nil }
        let d = n.doubleValue
        guard d.isFinite else { return nil }
        if d <= 0 { return 0 }
        if d >= Double(UInt32.max) { return UInt32.max }
        return UInt32(d.rounded(.towardZero))
    }
    if let i = v as? Int { return UInt32(clamping: i) }
    if let u = v as? UInt64 { return UInt32(clamping: u) }
    return nil
}

/// Decodes a JSON numeric value into `UInt64`, rejecting booleans and non-finite values,
/// and clamping negative or overflowing numbers rather than trapping.
func jsonOptionalClampedUInt64(_ v: Any?) -> UInt64? {
    if let n = v as? NSNumber {
        if CFGetTypeID(n) == CFBooleanGetTypeID() { return nil }
        let objCType = String(cString: n.objCType)
        switch objCType {
        case "Q", "L":
            return n.uint64Value
        case "q", "i", "l", "s", "c":
            let s = n.int64Value
            return s <= 0 ? 0 : UInt64(s)
        case "B":
            return nil
        default:
            let d = n.doubleValue
            guard d.isFinite else { return nil }
            if d <= 0 { return 0 }
            if d >= Double(UInt64.max) { return UInt64.max }
            return UInt64(d.rounded(.towardZero))
        }
    }
    if let i = v as? Int { return UInt64(clamping: i) }
    if let i = v as? Int64 { return UInt64(clamping: i) }
    if let u = v as? UInt64 { return u }
    return nil
}

/// Thread-safe FIFO-bounded value cache keyed by any `Hashable & Sendable` key.
///
/// Replaces bare dictionaries on streaming render paths (`SyntaxHighlightCache`,
/// `MarkdownRenderCache`, etc.) so arbitrarily long transcripts cannot grow process memory
/// without bound. Reads do not promote entries, avoiding per-scroll lock churn.
final class BoundedValueCache<Key: Hashable & Sendable, Value: Sendable>: @unchecked Sendable {
    private struct State {
        var entries: [Key: Value] = [:]
        var order: [Key] = []
    }

    let maxEntries: Int
    private let lock = OSAllocatedUnfairLock<State>(initialState: State())

    init(maxEntries: Int) {
        self.maxEntries = max(1, maxEntries)
    }

    var entryCount: Int { lock.withLock { $0.entries.count } }
    var count: Int { entryCount }

    func getOrCompute(_ key: Key, compute: () -> Value) -> Value {
        value(forKey: key, compute: compute)
    }

    func value(forKey key: Key, compute: () -> Value) -> Value {
        if let cached = lock.withLock({ $0.entries[key] }) {
            return cached
        }
        let computed = compute()
        lock.withLock { state in
            if state.entries[key] == nil {
                state.entries[key] = computed
                state.order.append(key)
                while state.order.count > maxEntries {
                    let oldest = state.order.removeFirst()
                    state.entries.removeValue(forKey: oldest)
                }
            }
        }
        return computed
    }

    func removeAll() {
        lock.withLock { state in
            state.entries.removeAll()
            state.order.removeAll()
        }
    }
}

/// Default primary surface when opening an agent-backed pane on compact screens (iPhone).
enum AgentDefaultView: String, CaseIterable, Codable, Sendable, Identifiable {
    case chat
    case terminal

    var id: String { rawValue }

    var title: String { label }

    var label: String {
        switch self {
        case .chat: "Chat"
        case .terminal: "Terminal"
        }
    }
}

/// Mode presented inside a pane container (`Chat`, `Diff`, `Tasks`, `Terminal`).
enum PaneViewMode: String, CaseIterable, Equatable, Hashable, Sendable {
    case chat
    case diff
    case todo
    case terminal

    var title: String { label }
    var symbol: String { systemImage }

    var label: String {
        switch self {
        case .chat: "Chat"
        case .diff: "Diff"
        case .todo: "Tasks"
        case .terminal: "Terminal"
        }
    }

    var systemImage: String {
        switch self {
        case .chat: "bubble.left.and.text.bubble.right"
        case .diff: "doc.text.magnifyingglass"
        case .todo: "checklist"
        case .terminal: "terminal"
        }
    }

    static func defaultMode(
        hasAgent: Bool,
        isRegular: Bool,
        supportsAgentStream: Bool,
        streamSupported: Bool?,
        defaultAgentView: AgentDefaultView = .chat
    ) -> PaneViewMode {
        guard !isRegular, hasAgent, supportsAgentStream else { return .terminal }
        if streamSupported == false { return .terminal }
        return defaultAgentView == .terminal ? .terminal : .chat
    }
}

/// Tracks the user's mode choice across pane navigation on a compact pane surface.
///
/// Leaving `preferred` as `nil` preserves each pane's default (Chat or Terminal per
/// `AgentDefaultView` for supported agents, Terminal for shells). Explicitly tapping another mode
/// sticks across sibling panes where that mode is available.
struct PaneModePolicy: Equatable, Sendable {
    var preferred: PaneViewMode? = nil
    /// Panes where the user explicitly tapped `Chat` even when `streamSupported == false` or `defaultAgentView == .terminal`.
    var forcedChatPanes: Set<UInt64> = []

    mutating func select(_ mode: PaneViewMode, for pane: UInt64, availableModes: [PaneViewMode]) {
        switch mode {
        case .chat:
            preferred = nil
            forcedChatPanes.insert(pane)
        case .diff:
            preferred = .diff
            forcedChatPanes.removeAll()
        case .todo:
            preferred = .todo
            forcedChatPanes.removeAll()
        case .terminal:
            forcedChatPanes.removeAll()
            if availableModes.contains(.chat) {
                preferred = .terminal
            } else if preferred == .diff || preferred == .todo {
                preferred = nil
            }
        }
    }

    func resolve(
        hasAgent: Bool,
        paneID: UInt64,
        isRegular: Bool,
        availableModes: [PaneViewMode],
        supportsAgentStream: Bool,
        streamSupported: Bool?,
        defaultAgentView: AgentDefaultView = .chat
    ) -> PaneViewMode {
        if forcedChatPanes.contains(paneID), availableModes.contains(.chat) {
            return .chat
        }
        if let preferred, availableModes.contains(preferred) {
            return preferred
        }
        return PaneViewMode.defaultMode(
            hasAgent: hasAgent,
            isRegular: isRegular,
            supportsAgentStream: supportsAgentStream,
            streamSupported: streamSupported,
            defaultAgentView: defaultAgentView
        )
    }
}

// MARK: - Raster Media Validation & Wire References

enum AgentMediaPolicy: Sendable {
    /// Hard wire & disk payload cap matching `thurm_proto::AGENT_MEDIA_MAX_BYTES` (24 MiB).
    static let maxBytes: UInt64 = 24 * 1024 * 1024

    /// Strictly allowed raster MIME types (explicitly excludes `image/svg+xml`).
    static let allowedMimeTypes: Set<String> = [
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
        "image/heic",
    ]

    /// Strictly allowed raster file extensions (explicitly excludes `.svg`, `.svgz`, `.pdf`, etc.).
    static let allowedExtensions: Set<String> = [
        "png",
        "jpg",
        "jpeg",
        "webp",
        "gif",
        "heic",
    ]

    static func isValidMediaID(_ id: String) -> Bool {
        guard !id.isEmpty, id.count <= 128 else { return false }
        return id.unicodeScalars.allSatisfy { scalar in
            (scalar.value >= 0x30 && scalar.value <= 0x39)
                || (scalar.value >= 0x41 && scalar.value <= 0x5A)
                || (scalar.value >= 0x61 && scalar.value <= 0x7A)
                || scalar == "-" || scalar == "_"
        }
    }

    static func normalizedMimeType(_ raw: String?) -> String? {
        guard let raw else { return nil }
        let base = raw
            .split(separator: ";", maxSplits: 1, omittingEmptySubsequences: false)
            .first?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased() ?? ""
        return allowedMimeTypes.contains(base) ? base : nil
    }

    static func isAllowedMimeType(_ raw: String?) -> Bool {
        normalizedMimeType(raw) != nil
    }

    static func mimeType(forPathOrURL source: String) -> String? {
        guard let ext = cleanExtension(forPathOrURL: source) else { return nil }
        switch ext {
        case "png": return "image/png"
        case "jpg", "jpeg": return "image/jpeg"
        case "webp": return "image/webp"
        case "gif": return "image/gif"
        case "heic": return "image/heic"
        default: return nil
        }
    }

    static func isAllowedImageReference(_ source: String) -> Bool {
        let trimmed = source.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return false }
        let lower = trimmed.lowercased()
        if lower.hasPrefix("http://")
            || lower.hasPrefix("https://")
            || lower.hasPrefix("data:")
            || lower.hasPrefix("javascript:")
            || lower.hasPrefix("vbscript:")
        {
            return false
        }
        if lower.hasPrefix("file://"), trimmed.dropFirst("file://".count).isEmpty {
            return false
        }
        guard let ext = cleanExtension(forPathOrURL: trimmed) else { return false }
        return allowedExtensions.contains(ext)
    }

    private static func cleanExtension(forPathOrURL source: String) -> String? {
        let trimmed = source.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let noFragment = trimmed.split(separator: "#", maxSplits: 1, omittingEmptySubsequences: false).first.map(String.init) ?? trimmed
        let noQuery = noFragment.split(separator: "?", maxSplits: 1, omittingEmptySubsequences: false).first.map(String.init) ?? noFragment
        let ext = URL(fileURLWithPath: noQuery).pathExtension.lowercased()
        return ext.isEmpty ? nil : ext
    }
}

/// Wire media reference emitted on `AgentItemV2` in `thurm-proto`.
enum AgentMediaRef: Equatable, Hashable, Sendable, Identifiable {
    case inline(id: String, mime: String, width: UInt32?, height: UInt32?, byteLen: UInt64, alt: String?)
    case path(id: String, path: String, cwd: String?, mime: String?, alt: String?)

    var id: String { mediaID }

    var mediaID: String {
        switch self {
        case .inline(let id, _, _, _, _, _): id
        case .path(let id, _, _, _, _): id
        }
    }

    var mimeType: String? {
        switch self {
        case .inline(_, let mime, _, _, _, _):
            AgentMediaPolicy.normalizedMimeType(mime)
        case .path(_, let path, _, let mime, _):
            AgentMediaPolicy.normalizedMimeType(mime) ?? AgentMediaPolicy.mimeType(forPathOrURL: path)
        }
    }

    var altText: String? {
        switch self {
        case .inline(_, _, _, _, _, let alt): alt
        case .path(_, _, _, _, let alt): alt
        }
    }

    var filePath: String? {
        switch self {
        case .inline: nil
        case .path(_, let path, _, _, _): path
        }
    }

    var cwdPath: String? {
        switch self {
        case .inline: nil
        case .path(_, _, let cwd, _, _): cwd
        }
    }

    var pixelWidth: UInt32? {
        switch self {
        case .inline(_, _, let width, _, _, _): width
        case .path: nil
        }
    }

    var pixelHeight: UInt32? {
        switch self {
        case .inline(_, _, _, let height, _, _): height
        case .path: nil
        }
    }

    var byteLen: UInt64? {
        switch self {
        case .inline(_, _, _, _, let byteLen, _): byteLen
        case .path: nil
        }
    }

    var displayTitle: String {
        if let alt = altText?.trimmingCharacters(in: .whitespacesAndNewlines), !alt.isEmpty {
            return alt
        }
        if let filePath {
            let last = (filePath as NSString).lastPathComponent
            if !last.isEmpty { return last }
        }
        return "image-\(mediaID.prefix(8))"
    }

    /// Deterministic SHA-256 hex digest helper (shared between macOS and iOS cache/ID logic).
    static func deterministicDigest(_ material: String) -> String {
        let digest = SHA256.hash(data: Data(material.utf8))
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    /// Matches a markdown image `![alt](source)` target against daemon-provided `attachments`,
    /// mirroring `AgentMarkdownImageBlockView` so V2 `ReadAgentMedia` IDs resolve cleanly.
    static func matchingAttachment(forMarkdownSource source: String, in attachments: [AgentMediaRef]) -> AgentMediaRef? {
        let normalizedSource = ImageReferenceExtractor.normalizedLocalPath(source) ?? source
        let sourceName = (normalizedSource as NSString).lastPathComponent
        if let exact = attachments.first(where: { ref in
            guard let path = ref.filePath else { return false }
            return path == normalizedSource || path == source
        }) {
            return exact
        }
        guard !sourceName.isEmpty else { return nil }
        return attachments.first { ref in
            guard let path = ref.filePath else { return false }
            return (path as NSString).lastPathComponent == sourceName
        }
    }

    /// Returns wire `attachments` not already represented by a markdown `.image` block.
    static func unmatchedAttachments(notReferencedIn sources: [String], from attachments: [AgentMediaRef]) -> [AgentMediaRef] {
        guard !attachments.isEmpty else { return [] }
        let referencedSources = sources.map { ImageReferenceExtractor.normalizedLocalPath($0) ?? $0 }
        guard !referencedSources.isEmpty else { return attachments }
        return attachments.filter { ref in
            guard let path = ref.filePath else { return true }
            let fileName = (path as NSString).lastPathComponent
            let isMatched = referencedSources.contains { src in
                src == path || (!fileName.isEmpty && (src as NSString).lastPathComponent == fileName)
            }
            return !isMatched
        }
    }

    /// Resolves a `.path` media reference to a standardized absolute path when possible,
    /// so transcript continuity checks do not mistake a changed `cwd` on the same absolute path
    /// for a rewritten transcript.
    nonisolated var resolvedAbsolutePathForContinuity: String? {
        guard case .path(_, let path, let cwd, _, _) = self else { return nil }
        if path.hasPrefix("/") {
            return (path as NSString).standardizingPath
        }
        if let cwd, cwd.hasPrefix("/") {
            return ((cwd as NSString).appendingPathComponent(path) as NSString).standardizingPath
        }
        return nil
    }

    /// Compares stable attachment content for transcript continuity checks.
    /// For `.path` references resolving to the same absolute path, ignores `cwd` and the
    /// `cwd`-derived media `id` while still checking the resolved path, `mime`, and `alt`.
    nonisolated func isContinuityEquivalent(to other: AgentMediaRef) -> Bool {
        switch (self, other) {
        case let (.inline(idA, mimeA, wA, hA, lenA, altA), .inline(idB, mimeB, wB, hB, lenB, altB)):
            return idA == idB && mimeA == mimeB && wA == wB && hA == hB && lenA == lenB && altA == altB
        case let (.path(idA, pathA, cwdA, mimeA, altA), .path(idB, pathB, cwdB, mimeB, altB)):
            guard mimeA == mimeB && altA == altB else { return false }
            if let absA = resolvedAbsolutePathForContinuity,
               let absB = other.resolvedAbsolutePathForContinuity {
                return absA == absB
            }
            return idA == idB && pathA == pathB && cwdA == cwdB
        default:
            return false
        }
    }

    /// Deterministic version fingerprint for disk/thumbnail cache invalidation when media metadata changes.
    var versionKey: String {
        switch self {
        case .inline(let id, let mime, let w, let h, let byteLen, _):
            return "inline:\(id):\(mime):\(w ?? 0)x\(h ?? 0):\(byteLen)"
        case .path(let id, let path, let cwd, let mime, _):
            return "path:\(id):\(mime ?? ""):\(Self.deterministicDigest("\(cwd ?? "")\n\(path)"))"
        }
    }

    init?(json: Any?) {
        guard let v = JSON.variant(json), let d = v.payload as? [String: Any] else { return nil }
        switch v.name {
        case "Inline":
            guard let id = jsonString(d["id"]),
                  AgentMediaPolicy.isValidMediaID(id),
                  let rawMime = jsonString(d["mime"]),
                  let mime = AgentMediaPolicy.normalizedMimeType(rawMime),
                  let byteLen = jsonUInt64(d["byte_len"]),
                  byteLen > 0,
                  byteLen <= AgentMediaPolicy.maxBytes else {
                return nil
            }
            self = .inline(
                id: id,
                mime: mime,
                width: jsonOptionalClampedUInt32(d["width"]),
                height: jsonOptionalClampedUInt32(d["height"]),
                byteLen: byteLen,
                alt: jsonString(d["alt"])
            )
        case "Path":
            guard let id = jsonString(d["id"]),
                  AgentMediaPolicy.isValidMediaID(id),
                  let path = jsonString(d["path"]),
                  !path.isEmpty else {
                return nil
            }
            let lowerPath = path.lowercased()
            if lowerPath.hasPrefix("http://") || lowerPath.hasPrefix("https://") || lowerPath.hasPrefix("data:") {
                return nil
            }
            let rawMime = jsonString(d["mime"])
            if let rawMime {
                guard AgentMediaPolicy.isAllowedMimeType(rawMime) else { return nil }
            } else {
                guard AgentMediaPolicy.mimeType(forPathOrURL: path) != nil else { return nil }
            }
            // Also block SVG path extensions even if mime was absent or spoofed.
            let ext = (path as NSString).pathExtension.lowercased()
            if !ext.isEmpty && !AgentMediaPolicy.allowedExtensions.contains(ext) {
                return nil
            }
            self = .path(
                id: id,
                path: path,
                cwd: jsonString(d["cwd"]),
                mime: AgentMediaPolicy.normalizedMimeType(rawMime),
                alt: jsonString(d["alt"])
            )
        default:
            return nil
        }
    }
}

/// Extracts local raster image references from user prompts and markdown when structured
/// `attachments` are unavailable (e.g. V1 daemon compatibility) or when resolving `.image` blocks.
enum ImageReferenceExtractor: Sendable {
    struct Reference: Equatable, Hashable, Sendable {
        let alt: String?
        let source: String
    }

    static func normalizedLocalPath(_ raw: String) -> String? {
        var s = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if (s.hasPrefix("<") && s.hasSuffix(">")) || (s.hasPrefix("`") && s.hasSuffix("`")) {
            s = String(s.dropFirst().dropLast()).trimmingCharacters(in: .whitespacesAndNewlines)
        }
        if (s.hasPrefix("\"") && s.hasSuffix("\"")) || (s.hasPrefix("'") && s.hasSuffix("'")) {
            s = String(s.dropFirst().dropLast()).trimmingCharacters(in: .whitespacesAndNewlines)
        }
        guard AgentMediaPolicy.isAllowedImageReference(s) else { return nil }
        if s.lowercased().hasPrefix("file://") {
            guard let url = URL(string: s), url.isFileURL else { return nil }
            let path = url.path
            return path.isEmpty ? nil : path
        }
        return s
    }

    static func extract(from text: String) -> [Reference] {
        guard !text.isEmpty else { return [] }
        var seen: Set<String> = []
        var result: [Reference] = []

        func appendUnique(alt: String?, rawSource: String) {
            guard let normalized = normalizedLocalPath(rawSource) else { return }
            guard seen.insert(normalized).inserted else { return }
            let cleanAlt = alt?.trimmingCharacters(in: .whitespacesAndNewlines)
            result.append(Reference(alt: (cleanAlt?.isEmpty == false) ? cleanAlt : nil, source: normalized))
        }

        // 1. Markdown image links `![alt](source)`.
        for token in scanMarkdownImages(in: text) {
            appendUnique(alt: token.alt, rawSource: token.source)
        }

        // 2. Bracketed `[Image: path]` or standalone path lines (`file:///...`, `/...png`, `~/...png`, etc.).
        let lines = text.replacingOccurrences(of: "\r\n", with: "\n")
            .split(separator: "\n", omittingEmptySubsequences: false)
        for lineSub in lines {
            let trimmed = lineSub.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else { continue }
            if let bracketed = parseBracketedImageLine(trimmed) {
                appendUnique(alt: nil, rawSource: bracketed)
                continue
            }
            if trimmed.hasPrefix("/") || trimmed.hasPrefix("~/") || trimmed.hasPrefix("./")
                || trimmed.hasPrefix("../") || trimmed.lowercased().hasPrefix("file://")
            {
                if !trimmed.contains(" ") || trimmed.hasPrefix("\"") || trimmed.hasPrefix("'") {
                    appendUnique(alt: nil, rawSource: trimmed)
                }
            } else if !trimmed.contains(" "), trimmed.contains("/") || trimmed.contains(".") {
                appendUnique(alt: nil, rawSource: trimmed)
            }
        }

        return result
    }

    static func scanMarkdownImages(in line: String) -> [(alt: String, source: String, range: Range<String.Index>)] {
        var matches: [(alt: String, source: String, range: Range<String.Index>)] = []
        var idx = line.startIndex
        var openTicks = 0

        while idx < line.endIndex {
            let ch = line[idx]
            if ch == "\\" && openTicks == 0 {
                let next = line.index(after: idx)
                idx = next < line.endIndex ? line.index(after: next) : line.endIndex
                continue
            }
            if ch == "`" {
                var runEnd = idx
                while runEnd < line.endIndex && line[runEnd] == "`" {
                    runEnd = line.index(after: runEnd)
                }
                let runCount = line.distance(from: idx, to: runEnd)
                if openTicks == 0 {
                    openTicks = runCount
                } else if runCount == openTicks {
                    openTicks = 0
                }
                idx = runEnd
                continue
            }
            if openTicks == 0, ch == "!" {
                let openBracket = line.index(after: idx)
                if openBracket < line.endIndex, line[openBracket] == "[" {
                    if let parsed = parseMarkdownImageAt(line: line, bangIndex: idx) {
                        matches.append(parsed)
                        idx = parsed.range.upperBound
                        continue
                    }
                }
            }
            idx = line.index(after: idx)
        }
        return matches
    }

    private static func parseMarkdownImageAt(
        line: String,
        bangIndex: String.Index
    ) -> (alt: String, source: String, range: Range<String.Index>)? {
        let altStart = line.index(bangIndex, offsetBy: 2)
        var cursor = altStart
        var altEnd: String.Index?
        while cursor < line.endIndex {
            let c = line[cursor]
            if c == "\\" {
                let next = line.index(after: cursor)
                cursor = next < line.endIndex ? line.index(after: next) : line.endIndex
                continue
            }
            if c == "[" {
                return nil
            }
            if c == "]" {
                altEnd = cursor
                break
            }
            cursor = line.index(after: cursor)
        }
        guard let altEnd else { return nil }
        let openParen = line.index(after: altEnd)
        guard openParen < line.endIndex, line[openParen] == "(" else { return nil }

        var p = line.index(after: openParen)
        var depth = 1
        var closeParen: String.Index?
        while p < line.endIndex {
            let c = line[p]
            if c == "\\" {
                let next = line.index(after: p)
                p = next < line.endIndex ? line.index(after: next) : line.endIndex
                continue
            }
            if c == "(" {
                depth += 1
            } else if c == ")" {
                depth -= 1
                if depth == 0 {
                    closeParen = p
                    break
                }
            }
            p = line.index(after: p)
        }
        guard let closeParen else { return nil }

        let alt = String(line[altStart..<altEnd])
        let innerRaw = String(line[line.index(after: openParen)..<closeParen])
        guard let source = extractURLDestination(innerRaw),
              AgentMediaPolicy.isAllowedImageReference(source) else {
            return nil
        }
        let end = line.index(after: closeParen)
        return (alt: alt, source: source, range: bangIndex..<end)
    }

    private static func extractURLDestination(_ raw: String) -> String? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        if trimmed.hasPrefix("<"), let close = trimmed.firstIndex(of: ">") {
            let dest = String(trimmed[trimmed.index(after: trimmed.startIndex)..<close])
                .trimmingCharacters(in: .whitespacesAndNewlines)
            return dest.isEmpty ? nil : dest
        }
        // Strip optional trailing title (`path/to/img.png "caption"` or `'caption'`).
        let dest = trimmed.split(whereSeparator: \.isWhitespace).first.map(String.init) ?? ""
        return dest.isEmpty ? nil : dest
    }

    private static func parseBracketedImageLine(_ trimmed: String) -> String? {
        guard trimmed.hasPrefix("["), trimmed.hasSuffix("]") else { return nil }
        let inner = String(trimmed.dropFirst().dropLast()).trimmingCharacters(in: .whitespacesAndNewlines)
        let lower = inner.lowercased()
        guard lower.hasPrefix("image:") else { return nil }
        let rest = String(inner.dropFirst("image:".count)).trimmingCharacters(in: .whitespacesAndNewlines)
        return rest.isEmpty ? nil : rest
    }
}

// MARK: - Normalized Agent Transcript Models

enum AgentItemKind: Equatable, Sendable {
    case user(text: String)
    case assistant(text: String)
    case thinking(text: String)
    case toolCall(callId: String, name: String, summary: String, detail: String?, isDiff: Bool)
    case toolResult(callId: String, name: String?, output: String, isError: Bool, truncated: Bool)
    case notice(text: String, isError: Bool)
    case other(label: String, text: String)

    init?(json: Any?) {
        guard let v = JSON.variant(json), let d = v.payload as? [String: Any] else { return nil }
        switch v.name {
        case "User":
            guard let text = jsonString(d["text"]) else { return nil }
            self = .user(text: text)
        case "Assistant":
            guard let text = jsonString(d["text"]) else { return nil }
            self = .assistant(text: text)
        case "Thinking":
            guard let text = jsonString(d["text"]) else { return nil }
            self = .thinking(text: text)
        case "ToolCall":
            guard let callId = jsonString(d["call_id"]),
                  let name = jsonString(d["name"]),
                  let summary = jsonString(d["summary"]) else { return nil }
            self = .toolCall(
                callId: callId,
                name: name,
                summary: summary,
                detail: jsonString(d["detail"]),
                isDiff: jsonBool(d["is_diff"]) ?? false
            )
        case "ToolResult":
            guard let callId = jsonString(d["call_id"]),
                  let output = jsonString(d["output"]) else { return nil }
            self = .toolResult(
                callId: callId,
                name: jsonString(d["name"]),
                output: output,
                isError: jsonBool(d["is_error"]) ?? false,
                truncated: jsonBool(d["truncated"]) ?? false
            )
        case "Notice":
            guard let text = jsonString(d["text"]) else { return nil }
            self = .notice(text: text, isError: jsonBool(d["is_error"]) ?? false)
        case "Other":
            let label = jsonString(d["label"]) ?? "Event"
            let text = jsonString(d["text"]) ?? ""
            self = .other(label: label, text: text)
        default:
            if let text = jsonString(d["text"]) {
                self = .other(label: v.name, text: text)
            } else {
                return nil
            }
        }
    }
}

struct AgentItem: Identifiable, Equatable, Sendable {
    var seq: UInt64
    var timestampMs: UInt64?
    var kind: AgentItemKind
    var attachments: [AgentMediaRef]

    var id: UInt64 { seq }

    /// Compares stable item content for transcript continuity verification, ignoring `cwd`-derived
    /// media ID churn for `.path` attachments that resolve to the same absolute path.
    nonisolated func isContinuityEquivalent(to other: AgentItem) -> Bool {
        guard seq == other.seq,
              timestampMs == other.timestampMs,
              kind == other.kind,
              attachments.count == other.attachments.count else {
            return false
        }
        for (a, b) in zip(attachments, other.attachments) {
            if !a.isContinuityEquivalent(to: b) {
                return false
            }
        }
        return true
    }

    init(
        seq: UInt64,
        timestampMs: UInt64? = nil,
        kind: AgentItemKind,
        attachments: [AgentMediaRef] = []
    ) {
        self.seq = seq
        self.timestampMs = timestampMs
        self.kind = kind
        self.attachments = attachments
    }

    init?(json: Any) {
        guard let d = json as? [String: Any],
              let seq = jsonUInt64(d["seq"]),
              let kind = AgentItemKind(json: d["kind"]) else { return nil }
        self.seq = seq
        self.timestampMs = jsonUInt64(d["timestamp_ms"])
        self.kind = kind
        self.attachments = (d["attachments"] as? [Any])?.compactMap(AgentMediaRef.init(json:)) ?? []
    }
}

struct AgentStreamSnapshot: Equatable, Sendable {
    var pane: UInt64
    var supported: Bool
    var agentKind: String?
    var sessionId: String?
    var items: [AgentItem]
    var hasMore: Bool
    var totalItems: UInt64

    init(
        pane: UInt64,
        supported: Bool,
        agentKind: String? = nil,
        sessionId: String? = nil,
        items: [AgentItem] = [],
        hasMore: Bool = false,
        totalItems: UInt64 = 0
    ) {
        self.pane = pane
        self.supported = supported
        self.agentKind = agentKind
        self.sessionId = sessionId
        self.items = items
        self.hasMore = hasMore
        self.totalItems = totalItems
    }

    /// Decodes V1 (`AgentStream`), V2 (`AgentStreamV2`), or the inner snapshot object.
    init?(json: Any?) {
        guard let outer = json as? [String: Any] else { return nil }
        let d = (outer["AgentStreamV2"] as? [String: Any])
            ?? (outer["AgentStream"] as? [String: Any])
            ?? outer
        guard let pane = jsonUInt64(d["pane"]),
              let supported = jsonBool(d["supported"]) else { return nil }
        self.pane = pane
        self.supported = supported
        self.agentKind = jsonString(d["agent_kind"])
        self.sessionId = jsonString(d["session_id"])
        self.items = (d["items"] as? [Any])?.compactMap(AgentItem.init) ?? []
        self.hasMore = jsonBool(d["has_more"]) ?? false
        self.totalItems = jsonUInt64(d["total_items"]) ?? UInt64(self.items.count)
    }
}

struct AgentStreamDelta: Equatable, Sendable {
    var pane: UInt64
    var supported: Bool
    var agentKind: String?
    var sessionId: String?
    var reset: Bool
    var items: [AgentItem]
    var hasMore: Bool
    var totalItems: UInt64

    init(
        pane: UInt64,
        supported: Bool,
        agentKind: String? = nil,
        sessionId: String? = nil,
        reset: Bool = false,
        items: [AgentItem] = [],
        hasMore: Bool = false,
        totalItems: UInt64 = 0
    ) {
        self.pane = pane
        self.supported = supported
        self.agentKind = agentKind
        self.sessionId = sessionId
        self.reset = reset
        self.items = items
        self.hasMore = hasMore
        self.totalItems = totalItems
    }

    /// Decodes V1 (`AgentStream`), V2 (`AgentStreamV2`), or the inner delta object.
    init?(json: Any?) {
        guard let outer = json as? [String: Any] else { return nil }
        let d = (outer["AgentStreamV2"] as? [String: Any])
            ?? (outer["AgentStream"] as? [String: Any])
            ?? outer
        guard let pane = jsonUInt64(d["pane"]),
              let supported = jsonBool(d["supported"]) else { return nil }
        self.pane = pane
        self.supported = supported
        self.agentKind = jsonString(d["agent_kind"])
        self.sessionId = jsonString(d["session_id"])
        self.reset = jsonBool(d["reset"]) ?? false
        self.items = (d["items"] as? [Any])?.compactMap(AgentItem.init) ?? []
        self.hasMore = jsonBool(d["has_more"]) ?? false
        self.totalItems = jsonUInt64(d["total_items"]) ?? UInt64(self.items.count)
    }
}

// MARK: - Timeline Grouping & Markdown Splitting

/// A tool call paired with its eventual result for one inspectable step.
struct AgentToolRun: Identifiable, Equatable, Sendable {
    var seq: UInt64
    var callId: String
    var name: String
    var summary: String
    var detail: String?
    var isDiff: Bool
    var output: String?
    var isError: Bool
    var truncated: Bool
    var completed: Bool
    var timestampMs: UInt64?

    mutating func mergeToolCall(
        name: String,
        summary: String,
        detail: String?,
        isDiff: Bool,
        timestampMs: UInt64?
    ) {
        if !name.isEmpty { self.name = name }
        if !summary.isEmpty { self.summary = summary }
        if let detail { self.detail = detail }
        if isDiff { self.isDiff = true }
        if self.timestampMs == nil { self.timestampMs = timestampMs }
    }

    var id: String { callId.isEmpty ? "tool-\(seq)" : "tool-\(seq)-\(callId)" }

    init(
        seq: UInt64,
        callId: String,
        name: String,
        summary: String,
        detail: String?,
        isDiff: Bool,
        output: String?,
        isError: Bool,
        truncated: Bool,
        completed: Bool,
        timestampMs: UInt64? = nil
    ) {
        self.seq = seq
        self.callId = callId
        self.name = name
        self.summary = summary
        self.detail = detail
        self.isDiff = isDiff
        self.output = output
        self.isError = isError
        self.truncated = truncated
        self.completed = completed
        self.timestampMs = timestampMs
    }
}

enum AgentTimelineEntry: Identifiable, Equatable, Sendable {
    case user(seq: UInt64, text: String, timestampMs: UInt64?)
    case assistant(seq: UInt64, text: String, timestampMs: UInt64?)
    case thinking(seq: UInt64, text: String)
    case tool(AgentToolRun)
    case notice(seq: UInt64, text: String, isError: Bool)
    case other(seq: UInt64, label: String, text: String)

    var id: String {
        switch self {
        case .user(let seq, _, _): "u-\(seq)"
        case .assistant(let seq, _, _): "a-\(seq)"
        case .thinking(let seq, _): "t-\(seq)"
        case .tool(let run): run.id
        case .notice(let seq, _, _): "n-\(seq)"
        case .other(let seq, _, _): "o-\(seq)"
        }
    }

    var seq: UInt64 {
        switch self {
        case .user(let s, _, _), .assistant(let s, _, _), .thinking(let s, _),
             .notice(let s, _, _), .other(let s, _, _): s
        case .tool(let run): run.seq
        }
    }

    /// Pairs tool calls with their matching tool results so each tool invocation renders as a
    /// single timeline step rather than two disconnected entries.
    static func build(from items: [AgentItem]) -> [AgentTimelineEntry] {
        var entries: [AgentTimelineEntry] = []
        var toolIndexByCallId: [String: Int] = [:]
        var openToolIndices: [Int] = []

        func settleOpenTools() {
            guard !openToolIndices.isEmpty else { return }
            for idx in openToolIndices {
                if case .tool(var run) = entries[idx], !run.completed {
                    run.completed = true
                    entries[idx] = .tool(run)
                }
            }
            openToolIndices.removeAll(keepingCapacity: true)
        }

        for item in items {
            switch item.kind {
            case .user(let text):
                settleOpenTools()
                entries.append(.user(seq: item.seq, text: text, timestampMs: item.timestampMs))
            case .assistant(let text):
                entries.append(.assistant(seq: item.seq, text: text, timestampMs: item.timestampMs))
            case .thinking(let text):
                entries.append(.thinking(seq: item.seq, text: text))
            case .toolCall(let callId, let name, let summary, let detail, let isDiff):
                if !callId.isEmpty, let idx = toolIndexByCallId[callId],
                   case .tool(var existing) = entries[idx] {
                    existing.mergeToolCall(
                        name: name,
                        summary: summary,
                        detail: detail,
                        isDiff: isDiff,
                        timestampMs: item.timestampMs
                    )
                    entries[idx] = .tool(existing)
                    continue
                }
                let run = AgentToolRun(
                    seq: item.seq,
                    callId: callId,
                    name: name,
                    summary: summary,
                    detail: detail,
                    isDiff: isDiff,
                    output: nil,
                    isError: false,
                    truncated: false,
                    completed: false,
                    timestampMs: item.timestampMs
                )
                let idx = entries.count
                if !callId.isEmpty {
                    toolIndexByCallId[callId] = idx
                }
                openToolIndices.append(idx)
                entries.append(.tool(run))
            case .toolResult(let callId, let name, let output, let isError, let truncated):
                if !callId.isEmpty, let idx = toolIndexByCallId[callId],
                   case .tool(var run) = entries[idx] {
                    run.output = output
                    run.isError = isError
                    run.truncated = truncated
                    run.completed = true
                    if run.name.isEmpty, let name { run.name = name }
                    if run.timestampMs == nil { run.timestampMs = item.timestampMs }
                    entries[idx] = .tool(run)
                    openToolIndices.removeAll { $0 == idx }
                } else {
                    let run = AgentToolRun(
                        seq: item.seq,
                        callId: callId,
                        name: name ?? "Tool",
                        summary: isError ? "Failed" : "Result",
                        detail: nil,
                        isDiff: false,
                        output: output,
                        isError: isError,
                        truncated: truncated,
                        completed: true,
                        timestampMs: item.timestampMs
                    )
                    entries.append(.tool(run))
                }
            case .notice(let text, let isError):
                entries.append(.notice(seq: item.seq, text: text, isError: isError))
            case .other(let label, let text):
                entries.append(.other(seq: item.seq, label: label, text: text))
            }
        }
        return entries
    }
}

/// One collapsed run of consecutive agent internal activity (thoughts and tool calls) between
/// conversation messages.
struct AgentChatActivityGroup: Identifiable, Equatable, Sendable {
    enum Step: Identifiable, Equatable, Sendable {
        case thinking(seq: UInt64, text: String)
        case tool(AgentToolRun)

        var id: String {
            switch self {
            case .thinking(let seq, _): "t-\(seq)"
            case .tool(let run): run.id
            }
        }

        var seq: UInt64 {
            switch self {
            case .thinking(let seq, _): seq
            case .tool(let run): run.seq
            }
        }
    }

    enum ToolCategory: Equatable, Sendable {
        case read
        case edit
        case search
        case command
        case plan
        case question
        case other
    }

    let firstSeq: UInt64
    private(set) var steps: [Step]
    private(set) var startedAtMs: UInt64?
    private(set) var endedAtMs: UInt64?

    init(
        firstSeq: UInt64,
        steps: [Step],
        startedAtMs: UInt64? = nil,
        endedAtMs: UInt64? = nil
    ) {
        self.firstSeq = firstSeq
        self.steps = steps
        let toolTimestamps = steps.compactMap { step -> UInt64? in
            guard case .tool(let run) = step else { return nil }
            return run.timestampMs
        }
        self.startedAtMs = startedAtMs ?? toolTimestamps.min()
        self.endedAtMs = endedAtMs ?? toolTimestamps.max()
    }

    fileprivate init(
        firstSeq: UInt64,
        steps: [Step],
        precomputedStartedAtMs: UInt64?,
        precomputedEndedAtMs: UInt64?
    ) {
        self.firstSeq = firstSeq
        self.steps = steps
        self.startedAtMs = precomputedStartedAtMs
        self.endedAtMs = precomputedEndedAtMs
    }

    fileprivate mutating func appendStep(_ step: Step, toolTimestampMs: UInt64?) -> Int {
        let stepIdx = steps.count
        steps.append(step)
        if let ts = toolTimestampMs {
            startedAtMs = startedAtMs.map { min($0, ts) } ?? ts
            endedAtMs = endedAtMs.map { max($0, ts) } ?? ts
        }
        return stepIdx
    }

    fileprivate mutating func updateTool(at stepIdx: Int, run: AgentToolRun, addedTimestampMs: UInt64?) {
        guard stepIdx < steps.count else { return }
        steps[stepIdx] = .tool(run)
        if let ts = addedTimestampMs {
            startedAtMs = startedAtMs.map { min($0, ts) } ?? ts
            endedAtMs = endedAtMs.map { max($0, ts) } ?? ts
        }
    }

    var id: String { "activity-\(firstSeq)" }

    var toolRuns: [AgentToolRun] {
        steps.compactMap {
            if case .tool(let run) = $0 { return run }
            return nil
        }
    }

    var thinkingCount: Int {
        steps.reduce(0) { acc, step in
            if case .thinking = step { return acc + 1 }
            return acc
        }
    }

    var failedToolCount: Int {
        toolRuns.filter { $0.completed && $0.isError }.count
    }

    var inFlightTool: AgentToolRun? {
        toolRuns.last { !$0.completed }
    }

    var hasInFlightTool: Bool { inFlightTool != nil }

    var elapsedDuration: TimeInterval? {
        guard let start = startedAtMs, let end = endedAtMs, end >= start else { return nil }
        return TimeInterval(end - start) / 1000.0
    }

    func editedFilePaths(gitRoot: String? = nil, cwd: String? = nil) -> [String] {
        var seen: Set<String> = []
        var result: [String] = []
        for run in toolRuns where run.isDiff || Self.category(for: run.name) == .edit {
            let short = Self.shortSummary(run.summary, gitRoot: gitRoot, cwd: cwd)
            guard !short.isEmpty, seen.insert(short).inserted else { continue }
            result.append(short)
        }
        return result
    }

    static func category(for toolName: String) -> ToolCategory {
        let lower = toolName.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        switch lower {
        case "read", "read_file", "view_file", "view_file_outline", "view_code_item",
             "cat", "list_dir", "find_by_name", "glob", "ls":
            return .read
        case "edit", "edit_file", "write", "write_file", "write_to_file",
             "replace_file_content", "multi_replace_file_content", "apply_patch",
             "notebookedit", "str_replace_editor":
            return .edit
        case "grep", "grep_search", "ripgrep", "rg", "search", "search_web",
             "websearch", "web_search", "webfetch", "read_url_content", "find":
            return .search
        case "bash", "run_command", "exec_command", "shell_command", "write_stdin",
             "shell", "exec", "command", "terminal", "execute":
            return .command
        case "update_steps", "todo", "todowrite", "task":
            return .plan
        case "ask_question", "askuserquestion":
            return .question
        default:
            if lower.contains("read") || lower.contains("list_") || lower.contains("view_") {
                return .read
            }
            if lower.contains("edit") || lower.contains("write") || lower.contains("patch") {
                return .edit
            }
            if lower.contains("search") || lower.contains("grep") || lower.contains("find") {
                return .search
            }
            if lower.contains("command") || lower.contains("bash") || lower.contains("shell") {
                return .command
            }
            return .other
        }
    }

    /// Shortens long absolute file paths in tool summaries so compact views show the file name.
    static func shortSummary(_ raw: String, gitRoot: String? = nil, cwd: String? = nil) -> String {
        let firstLine = raw
            .replacingOccurrences(of: "\r\n", with: "\n")
            .split(separator: "\n", maxSplits: 1, omittingEmptySubsequences: true)
            .first
            .map(String.init)?
            .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        guard !firstLine.isEmpty else { return "" }

        if !firstLine.contains(" "), firstLine.contains("/") {
            return shortenPathToken(firstLine, gitRoot: gitRoot, cwd: cwd)
        }
        return firstLine
    }

    private static func shortenPathToken(_ path: String, gitRoot: String?, cwd: String?) -> String {
        for base in [gitRoot, cwd].compactMap({ $0?.trimmingCharacters(in: .whitespacesAndNewlines) }) where !base.isEmpty {
            let normalized = base.hasSuffix("/") ? String(base.dropLast()) : base
            let prefix = normalized + "/"
            if path.hasPrefix(prefix) {
                let rel = String(path.dropFirst(prefix.count))
                if !rel.isEmpty {
                    let comps = rel.split(separator: "/")
                    if comps.count > 2 {
                        return comps.suffix(2).joined(separator: "/")
                    }
                    return rel
                }
            }
        }
        let comps = path.split(separator: "/")
        if path.hasPrefix("/") || path.hasPrefix("~/") {
            if comps.count >= 2 {
                return comps.suffix(2).joined(separator: "/")
            }
            return comps.last.map(String.init) ?? path
        }
        if comps.count > 2 {
            return comps.suffix(2).joined(separator: "/")
        }
        return path
    }

    static func actionLabel(
        for run: AgentToolRun,
        active: Bool,
        gitRoot: String? = nil,
        cwd: String? = nil
    ) -> String {
        let target = shortSummary(run.summary, gitRoot: gitRoot, cwd: cwd)
        switch category(for: run.name) {
        case .read:
            if target.isEmpty { return active ? "Reading files…" : "Read files" }
            return active ? "Reading \(target)" : "Read \(target)"
        case .edit:
            if target.isEmpty { return active ? "Editing files…" : "Edited files" }
            return active ? "Editing \(target)" : "Edited \(target)"
        case .search:
            if target.isEmpty { return active ? "Searching…" : "Searched" }
            return active ? "Searching \(target)" : "Searched \(target)"
        case .command:
            if target.isEmpty { return active ? "Running command…" : "Ran command" }
            return active ? "Running \(target)" : "Ran \(target)"
        case .plan:
            return active ? "Updating plan…" : "Updated plan"
        case .question:
            return active ? "Waiting for your answer" : "Asked a question"
        case .other:
            let cleanName = run.name.replacingOccurrences(of: "_", with: " ")
            if target.isEmpty { return active ? "\(cleanName)…" : cleanName }
            return "\(cleanName) · \(target)"
        }
    }

    /// Single-line label for this activity group: shows what the agent is currently doing when
    /// active, or a compact summary of completed steps when done.
    func headline(
        isLive: Bool,
        statusDetail: String? = nil,
        gitRoot: String? = nil,
        cwd: String? = nil
    ) -> String {
        if isLive {
            if let activeRun = inFlightTool {
                return Self.actionLabel(for: activeRun, active: true, gitRoot: gitRoot, cwd: cwd)
            }
            if let last = steps.last {
                switch last {
                case .thinking:
                    return "Thinking…"
                case .tool(let run):
                    return Self.actionLabel(for: run, active: true, gitRoot: gitRoot, cwd: cwd)
                }
            }
            if let detail = statusDetail?.trimmingCharacters(in: .whitespacesAndNewlines), !detail.isEmpty {
                return detail
            }
            return "Working…"
        }

        let runs = toolRuns
        if runs.isEmpty {
            return thinkingCount > 1 ? "Thought (\(thinkingCount))" : "Thought"
        }
        if runs.count == 1 {
            return Self.actionLabel(for: runs[0], active: false, gitRoot: gitRoot, cwd: cwd)
        }

        var reads = 0
        var edits = 0
        var searches = 0
        var commands = 0
        var other = 0
        for run in runs {
            switch Self.category(for: run.name) {
            case .read: reads += 1
            case .edit: edits += 1
            case .search: searches += 1
            case .command: commands += 1
            case .plan, .question: break
            case .other: other += 1
            }
        }

        var parts: [String] = []
        if reads > 0 { parts.append(reads == 1 ? "1 read" : "\(reads) reads") }
        if edits > 0 { parts.append(edits == 1 ? "1 edit" : "\(edits) edits") }
        if commands > 0 { parts.append(commands == 1 ? "1 command" : "\(commands) commands") }
        if searches > 0 { parts.append(searches == 1 ? "1 search" : "\(searches) searches") }
        if other > 0, parts.count < 2 {
            parts.append(other == 1 ? "1 tool" : "\(other) tools")
        }

        if parts.isEmpty {
            return "Ran \(runs.count) steps"
        }
        return parts.prefix(3).joined(separator: " · ")
    }
}

/// Summary metadata for a completed turn shown on the assistant footer (`N steps · Xs · M files · tokens`).
struct AgentTurnSummary: Equatable, Sendable {
    let stepCount: Int
    let elapsedSeconds: TimeInterval?
    let editedFiles: [String]
    let tokenSummary: String?

    init(
        stepCount: Int,
        elapsedSeconds: TimeInterval?,
        editedFiles: [String],
        tokenSummary: String? = nil
    ) {
        self.stepCount = stepCount
        self.elapsedSeconds = elapsedSeconds
        self.editedFiles = editedFiles
        self.tokenSummary = tokenSummary
    }

    var hasContent: Bool {
        stepCount > 0 || !editedFiles.isEmpty || (tokenSummary?.isEmpty == false)
    }

    var formattedLabel: String {
        var parts: [String] = []
        if stepCount > 0 {
            parts.append(stepCount == 1 ? "1 step" : "\(stepCount) steps")
        }
        if let elapsedSeconds, elapsedSeconds >= 1 {
            parts.append(formatDuration(UInt64((elapsedSeconds * 1000.0).rounded())))
        }
        if !editedFiles.isEmpty {
            parts.append(editedFiles.count == 1 ? "1 file" : "\(editedFiles.count) files")
        }
        if let tokenSummary, !tokenSummary.isEmpty {
            parts.append(tokenSummary)
        }
        return parts.joined(separator: " · ")
    }
}

/// Display-level chat timeline items produced by collapsing consecutive internal agent thoughts
/// and tool calls into a single `AgentChatActivityGroup`.
enum AgentChatDisplayItem: Identifiable, Equatable, Sendable {
    case user(seq: UInt64, text: String, timestampMs: UInt64?)
    case assistant(seq: UInt64, text: String, timestampMs: UInt64?)
    case activity(AgentChatActivityGroup)
    case notice(seq: UInt64, text: String, isError: Bool)
    case other(seq: UInt64, label: String, text: String)

    var id: String {
        switch self {
        case .user(let seq, _, _): "u-\(seq)"
        case .assistant(let seq, _, _): "a-\(seq)"
        case .activity(let group): group.id
        case .notice(let seq, _, _): "n-\(seq)"
        case .other(let seq, _, _): "o-\(seq)"
        }
    }

    var seq: UInt64 {
        switch self {
        case .user(let s, _, _): s
        case .assistant(let s, _, _): s
        case .activity(let group): group.firstSeq
        case .notice(let s, _, _): s
        case .other(let s, _, _): s
        }
    }

    fileprivate var isActivity: Bool {
        if case .activity = self { return true }
        return false
    }

    static func group(from timeline: [AgentTimelineEntry]) -> [AgentChatDisplayItem] {
        var result: [AgentChatDisplayItem] = []
        var pendingSteps: [AgentChatActivityGroup.Step] = []

        func flushActivity() {
            guard let first = pendingSteps.first else { return }
            result.append(.activity(AgentChatActivityGroup(firstSeq: first.seq, steps: pendingSteps)))
            pendingSteps.removeAll(keepingCapacity: true)
        }

        for entry in timeline {
            switch entry {
            case .thinking(let seq, let text):
                pendingSteps.append(.thinking(seq: seq, text: text))
            case .tool(let run):
                pendingSteps.append(.tool(run))
            case .user(let seq, let text, let ts):
                flushActivity()
                result.append(.user(seq: seq, text: text, timestampMs: ts))
            case .assistant(let seq, let text, let ts):
                flushActivity()
                result.append(.assistant(seq: seq, text: text, timestampMs: ts))
            case .notice(let seq, let text, let isError):
                flushActivity()
                result.append(.notice(seq: seq, text: text, isError: isError))
            case .other(let seq, let label, let text):
                flushActivity()
                result.append(.other(seq: seq, label: label, text: text))
            }
        }
        flushActivity()
        return result
    }

    /// Fold state for `AgentChatDisplayItem.turnSummaries`, enabling O(tail) incremental updates
    /// when only trailing items of `displayItems` change during live streaming.
    struct TurnSummaryFoldState: Sendable {
        var summaries: [String: AgentTurnSummary] = [:]
        var turnStartMs: UInt64?
        var turnSteps = 0
        var turnFiles: [String] = []
        var seenFiles: Set<String> = []
        var lastGroupStartMs: UInt64?
        var lastGroupEndMs: UInt64?
        var turnTokenSummary: String?

        private mutating func resetTurn(startMs: UInt64?) {
            turnStartMs = startMs
            turnSteps = 0
            turnFiles.removeAll(keepingCapacity: true)
            seenFiles.removeAll(keepingCapacity: true)
            lastGroupStartMs = nil
            lastGroupEndMs = nil
            turnTokenSummary = nil
        }

        mutating func consume(
            _ item: AgentChatDisplayItem,
            gitRoot: String?,
            cwd: String?
        ) {
            switch item {
            case .user(_, _, let ts):
                resetTurn(startMs: ts)
            case .activity(let group):
                turnSteps += group.steps.count
                if lastGroupStartMs == nil { lastGroupStartMs = group.startedAtMs }
                if let end = group.endedAtMs { lastGroupEndMs = end }
                for file in group.editedFilePaths(gitRoot: gitRoot, cwd: cwd) {
                    if seenFiles.insert(file).inserted {
                        turnFiles.append(file)
                    }
                }
            case .other(_, let label, let text):
                let lowerLabel = label.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
                let trimmedText = text.trimmingCharacters(in: .whitespacesAndNewlines)
                if (lowerLabel == "tokens" || lowerLabel == "usage"), !trimmedText.isEmpty {
                    turnTokenSummary = trimmedText
                }
            case .assistant(_, _, let assistantTs):
                guard turnSteps > 0 || !turnFiles.isEmpty || turnTokenSummary != nil else { return }
                let start = turnStartMs ?? lastGroupStartMs
                let end = assistantTs ?? lastGroupEndMs
                let elapsed: TimeInterval? = {
                    guard let start, let end, end >= start else { return nil }
                    return TimeInterval(end - start) / 1000.0
                }()
                summaries[item.id] = AgentTurnSummary(
                    stepCount: turnSteps,
                    elapsedSeconds: elapsed,
                    editedFiles: turnFiles,
                    tokenSummary: turnTokenSummary
                )
                resetTurn(startMs: assistantTs)
            case .notice:
                break
            }
        }
    }

    /// Computes turn summaries keyed by the terminating assistant `id` in `displayItems`.
    static func turnSummaries(
        in displayItems: [AgentChatDisplayItem],
        gitRoot: String? = nil,
        cwd: String? = nil
    ) -> [String: AgentTurnSummary] {
        var state = TurnSummaryFoldState()
        for item in displayItems {
            state.consume(item, gitRoot: gitRoot, cwd: cwd)
        }
        return state.summaries
    }
}

/// Splits assistant markdown into structured blocks (prose paragraphs, headings, GFM pipe tables,
/// lists, blockquotes, horizontal rules, raster images, and fenced code blocks) so each renders natively.
enum MarkdownBlock: Equatable, Sendable {
    enum TableAlignment: Equatable, Sendable {
        case leading
        case center
        case trailing
    }

    struct ListItem: Equatable, Sendable {
        var indent: Int
        var marker: String
        var checked: Bool?
        var text: String
    }

    case prose(String)
    case heading(level: Int, text: String)
    case code(language: String?, body: String)
    case table(headers: [String], alignments: [TableAlignment], rows: [[String]])
    case list([ListItem])
    case blockquote([MarkdownBlock])
    case image(alt: String, source: String)
    case rule

    static let maxBlockquoteDepth = 4

    static func split(_ text: String, depth: Int = 0) -> [MarkdownBlock] {
        let normalized = text.replacingOccurrences(of: "\r\n", with: "\n")
        let lines = normalized.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        var blocks: [MarkdownBlock] = []
        var proseLines: [String] = []

        func flushProse() {
            let joined = proseLines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
            if !joined.isEmpty {
                blocks.append(contentsOf: splitInlineImages(from: joined))
            }
            proseLines.removeAll(keepingCapacity: true)
        }

        var i = 0
        while i < lines.count {
            let line = lines[i]
            let trimmed = line.trimmingCharacters(in: .whitespaces)

            // Blank line ends the current prose paragraph.
            if trimmed.isEmpty {
                flushProse()
                i += 1
                continue
            }

            // Fenced code block (``` or ~~~, 3+ identical fence chars, up to 3 leading spaces).
            if let fence = parseFenceOpen(line) {
                flushProse()
                var codeLines: [String] = []
                i += 1
                while i < lines.count {
                    if isFenceClose(lines[i], char: fence.char, minLength: fence.length) {
                        i += 1
                        break
                    }
                    codeLines.append(lines[i])
                    i += 1
                }
                blocks.append(.code(language: fence.language, body: codeLines.joined(separator: "\n")))
                continue
            }

            // GFM pipe table: header row + delimiter row (`|---|---|`) + 0+ body rows.
            if i + 1 < lines.count,
               containsUnescapedPipe(line),
               let headers = splitTableRow(line), !headers.isEmpty,
               let alignments = parseTableDelimiter(lines[i + 1], expectedColumns: headers.count)
            {
                flushProse()
                var rows: [[String]] = []
                i += 2
                while i < lines.count {
                    let rowLine = lines[i]
                    let rowTrimmed = rowLine.trimmingCharacters(in: .whitespaces)
                    if rowTrimmed.isEmpty
                        || parseFenceOpen(rowLine) != nil
                        || parseHeading(rowLine) != nil
                        || isHorizontalRule(rowLine)
                        || parseBlockquoteLine(rowLine) != nil
                        || !containsUnescapedPipe(rowLine)
                    {
                        break
                    }
                    if var cells = splitTableRow(rowLine) {
                        if cells.count < headers.count {
                            cells.append(contentsOf: repeatElement("", count: headers.count - cells.count))
                        } else if cells.count > headers.count {
                            cells = Array(cells.prefix(headers.count))
                        }
                        rows.append(cells)
                    }
                    i += 1
                }
                blocks.append(.table(headers: headers, alignments: alignments, rows: rows))
                continue
            }

            // Standalone allowed raster markdown image line `![alt](path.png)`.
            if let standaloneImage = parseStandaloneImage(line) {
                flushProse()
                blocks.append(.image(alt: standaloneImage.alt, source: standaloneImage.source))
                i += 1
                continue
            }

            // ATX heading (`#` .. `######`).
            if let heading = parseHeading(line) {
                flushProse()
                blocks.append(.heading(level: heading.level, text: heading.text))
                i += 1
                continue
            }

            // Thematic break (`---`, `***`, `___`).
            if isHorizontalRule(line) {
                flushProse()
                blocks.append(.rule)
                i += 1
                continue
            }

            // Blockquote (`> ...`).
            if parseBlockquoteLine(line) != nil {
                flushProse()
                var quoteLines: [String] = []
                while i < lines.count, let q = parseBlockquoteLine(lines[i]) {
                    quoteLines.append(q)
                    i += 1
                }
                let joined = quoteLines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
                if !joined.isEmpty {
                    if depth < maxBlockquoteDepth {
                        let children = split(joined, depth: depth + 1)
                        if !children.isEmpty {
                            blocks.append(.blockquote(children))
                        }
                    } else {
                        blocks.append(.blockquote([.prose(joined)]))
                    }
                }
                continue
            }

            // Unordered, ordered, or GFM task list.
            if parseListItem(line) != nil {
                flushProse()
                var items: [ListItem] = []
                while i < lines.count {
                    let cur = lines[i]
                    let curTrimmed = cur.trimmingCharacters(in: .whitespaces)
                    if curTrimmed.isEmpty { break }
                    if parseFenceOpen(cur) != nil
                        || parseHeading(cur) != nil
                        || isHorizontalRule(cur)
                        || parseBlockquoteLine(cur) != nil
                    {
                        break
                    }
                    if i + 1 < lines.count,
                       containsUnescapedPipe(cur),
                       let hdr = splitTableRow(cur), !hdr.isEmpty,
                       parseTableDelimiter(lines[i + 1], expectedColumns: hdr.count) != nil
                    {
                        break
                    }
                    if let item = parseListItem(cur) {
                        items.append(item)
                        i += 1
                    } else if !items.isEmpty && cur.prefix(while: { $0 == " " || $0 == "\t" }).count >= 2 {
                        items[items.count - 1].text += " " + curTrimmed
                        i += 1
                    } else {
                        break
                    }
                }
                if !items.isEmpty {
                    blocks.append(.list(items))
                }
                continue
            }

            proseLines.append(line)
            i += 1
        }
        flushProse()
        return blocks
    }

    // MARK: - Block Parsing Helpers

    private static func splitInlineImages(from prose: String) -> [MarkdownBlock] {
        let images = ImageReferenceExtractor.scanMarkdownImages(in: prose)
        guard !images.isEmpty else { return [.prose(prose)] }
        var out: [MarkdownBlock] = []
        var cursor = prose.startIndex
        for image in images {
            let leading = String(prose[cursor..<image.range.lowerBound])
                .trimmingCharacters(in: .whitespacesAndNewlines)
            if !leading.isEmpty {
                out.append(.prose(leading))
            }
            out.append(.image(alt: image.alt, source: image.source))
            cursor = image.range.upperBound
        }
        let trailing = String(prose[cursor..<prose.endIndex])
            .trimmingCharacters(in: .whitespacesAndNewlines)
        if !trailing.isEmpty {
            out.append(.prose(trailing))
        }
        return out
    }

    private static func parseStandaloneImage(_ line: String) -> (alt: String, source: String)? {
        let (spaces, rest) = leadingIndent(line)
        guard spaces <= 3 else { return nil }
        let trimmed = String(rest).trimmingCharacters(in: .whitespaces)
        let matches = ImageReferenceExtractor.scanMarkdownImages(in: trimmed)
        guard matches.count == 1,
              matches[0].range.lowerBound == trimmed.startIndex,
              matches[0].range.upperBound == trimmed.endIndex else {
            return nil
        }
        return (matches[0].alt, matches[0].source)
    }

    private static func leadingIndent(_ line: String) -> (spaces: Int, rest: Substring) {
        var spaces = 0
        var idx = line.startIndex
        while idx < line.endIndex {
            let ch = line[idx]
            if ch == " " {
                spaces += 1
            } else if ch == "\t" {
                spaces += 4
            } else {
                break
            }
            idx = line.index(after: idx)
        }
        return (spaces, line[idx...])
    }

    private static func parseFenceOpen(_ line: String) -> (char: Character, length: Int, language: String?)? {
        let (spaces, rest) = leadingIndent(line)
        guard spaces <= 3, let first = rest.first, first == "`" || first == "~" else { return nil }
        let fence = rest.prefix(while: { $0 == first })
        guard fence.count >= 3 else { return nil }
        let after = rest.dropFirst(fence.count).trimmingCharacters(in: .whitespaces)
        if first == "`" && after.contains("`") { return nil }
        let lang = after.split(whereSeparator: \.isWhitespace).first.map(String.init)
        return (first, fence.count, lang?.isEmpty == true ? nil : lang)
    }

    private static func isFenceClose(_ line: String, char: Character, minLength: Int) -> Bool {
        let (spaces, rest) = leadingIndent(line)
        guard spaces <= 3 else { return false }
        let fence = rest.prefix(while: { $0 == char })
        guard fence.count >= minLength else { return false }
        return rest.dropFirst(fence.count).trimmingCharacters(in: .whitespaces).isEmpty
    }

    private static func parseHeading(_ line: String) -> (level: Int, text: String)? {
        let (spaces, rest) = leadingIndent(line)
        guard spaces <= 3 else { return nil }
        let hashes = rest.prefix(while: { $0 == "#" })
        guard (1...6).contains(hashes.count) else { return nil }
        let afterHashes = rest.dropFirst(hashes.count)
        guard let next = afterHashes.first, next == " " || next == "\t" else { return nil }
        var body = afterHashes.trimmingCharacters(in: .whitespaces)
        if body.hasSuffix("#") {
            let trimmedRight = body.reversed().drop(while: { $0 == "#" })
            if trimmedRight.isEmpty {
                return nil
            }
            if let before = trimmedRight.first, before == " " || before == "\t" {
                body = String(trimmedRight.reversed()).trimmingCharacters(in: .whitespaces)
            }
        }
        guard !body.isEmpty else { return nil }
        return (hashes.count, body)
    }

    private static func isHorizontalRule(_ line: String) -> Bool {
        let (spaces, rest) = leadingIndent(line)
        guard spaces <= 3 else { return false }
        let stripped = rest.filter { $0 != " " && $0 != "\t" }
        guard stripped.count >= 3, let first = stripped.first,
              first == "-" || first == "*" || first == "_" else { return false }
        return stripped.allSatisfy { $0 == first }
    }

    private static func parseBlockquoteLine(_ line: String) -> String? {
        let (spaces, rest) = leadingIndent(line)
        guard spaces <= 3, rest.first == ">" else { return nil }
        var after = rest.dropFirst()
        if after.first == " " { after = after.dropFirst() }
        return String(after)
    }

    private static func parseListItem(_ line: String) -> ListItem? {
        let (spaces, rest) = leadingIndent(line)
        let indent = min(spaces / 2, 4)

        if let first = rest.first, first == "-" || first == "*" || first == "+" {
            let afterMarker = rest.dropFirst()
            guard let ws = afterMarker.first, ws == " " || ws == "\t" else { return nil }
            let body = afterMarker.dropFirst().trimmingCharacters(in: .whitespaces)
            if body.hasPrefix("[ ] ") {
                return ListItem(indent: indent, marker: "•", checked: false, text: String(body.dropFirst(4)))
            } else if body.hasPrefix("[x] ") || body.hasPrefix("[X] ") {
                return ListItem(indent: indent, marker: "•", checked: true, text: String(body.dropFirst(4)))
            }
            guard !body.isEmpty else { return nil }
            return ListItem(indent: indent, marker: "•", checked: nil, text: body)
        }

        let digits = rest.prefix(while: { $0.isASCII && $0.isNumber })
        if !digits.isEmpty && digits.count <= 9 {
            let afterDigits = rest.dropFirst(digits.count)
            if let punct = afterDigits.first, punct == "." || punct == ")" {
                let afterPunct = afterDigits.dropFirst()
                if let ws = afterPunct.first, ws == " " || ws == "\t" {
                    let body = afterPunct.dropFirst().trimmingCharacters(in: .whitespaces)
                    guard !body.isEmpty else { return nil }
                    return ListItem(indent: indent, marker: "\(digits).", checked: nil, text: body)
                }
            }
        }
        return nil
    }

    private static func matchingBacktickClose(in chars: [Character], from searchStart: Int, count run: Int) -> Int? {
        var j = searchStart
        while j < chars.count {
            if chars[j] == "`" {
                var closeRun = 0
                while j + closeRun < chars.count && chars[j + closeRun] == "`" {
                    closeRun += 1
                }
                if closeRun == run {
                    return j
                }
                j += closeRun
            } else {
                j += 1
            }
        }
        return nil
    }

    private static func containsUnescapedPipe(_ line: String) -> Bool {
        let chars = Array(line)
        var i = 0
        var openTicks = 0
        while i < chars.count {
            let ch = chars[i]
            if openTicks == 0 && ch == "\\" {
                i += 2
                continue
            }
            if ch == "`" {
                var run = 0
                while i + run < chars.count && chars[i + run] == "`" { run += 1 }
                if openTicks == 0 {
                    if matchingBacktickClose(in: chars, from: i + run, count: run) != nil {
                        openTicks = run
                    }
                } else if run == openTicks {
                    openTicks = 0
                }
                i += run
                continue
            }
            if ch == "|" && openTicks == 0 {
                return true
            }
            i += 1
        }
        return false
    }

    private static func splitTableRow(_ line: String) -> [String]? {
        var s = line.trimmingCharacters(in: .whitespaces)
        guard !s.isEmpty else { return nil }
        if s.hasPrefix("|") {
            s.removeFirst()
        }
        if s.hasSuffix("|") {
            let backslashes = s.dropLast().reversed().prefix(while: { $0 == "\\" }).count
            if backslashes % 2 == 0 {
                s.removeLast()
            }
        }
        let chars = Array(s)
        var cells: [String] = []
        var current = ""
        var openTicks = 0
        var i = 0
        while i < chars.count {
            let ch = chars[i]
            if openTicks == 0 && ch == "\\" {
                if i + 1 < chars.count {
                    if chars[i + 1] == "|" {
                        current.append("|")
                    } else {
                        current.append("\\")
                        current.append(chars[i + 1])
                    }
                    i += 2
                } else {
                    current.append("\\")
                    i += 1
                }
                continue
            }
            if ch == "`" {
                var run = 0
                while i + run < chars.count && chars[i + run] == "`" { run += 1 }
                for _ in 0..<run { current.append("`") }
                if openTicks == 0 {
                    if matchingBacktickClose(in: chars, from: i + run, count: run) != nil {
                        openTicks = run
                    }
                } else if run == openTicks {
                    openTicks = 0
                }
                i += run
                continue
            }
            if ch == "|" && openTicks == 0 {
                cells.append(current.trimmingCharacters(in: .whitespaces))
                current.removeAll(keepingCapacity: true)
            } else {
                current.append(ch)
            }
            i += 1
        }
        cells.append(current.trimmingCharacters(in: .whitespaces))
        return cells
    }

    private static func parseTableDelimiter(_ line: String, expectedColumns: Int) -> [TableAlignment]? {
        guard line.contains("|"),
              let cells = splitTableRow(line),
              cells.count == expectedColumns else { return nil }
        var alignments: [TableAlignment] = []
        alignments.reserveCapacity(cells.count)
        for cell in cells {
            let trimmed = cell.trimmingCharacters(in: .whitespaces)
            guard !trimmed.isEmpty else { return nil }
            let leftColon = trimmed.hasPrefix(":")
            let rightColon = trimmed.hasSuffix(":")
            var inner = Substring(trimmed)
            if leftColon { inner = inner.dropFirst() }
            if rightColon && !inner.isEmpty { inner = inner.dropLast() }
            guard !inner.isEmpty, inner.allSatisfy({ $0 == "-" }) else { return nil }
            if leftColon && rightColon {
                alignments.append(.center)
            } else if rightColon {
                alignments.append(.trailing)
            } else {
                alignments.append(.leading)
            }
        }
        return alignments
    }
}

/// Parses a captured terminal tail from an unstructured TUI approval / selection prompt
/// (e.g. Codex or Claude Code numbered choices) into clean context text plus labeled options.
struct TUIApprovalPrompt: Equatable, Sendable {
    struct Option: Identifiable, Equatable, Sendable {
        let key: String
        let label: String
        let isSelected: Bool
        var id: String { "\(key)-\(label)" }
    }

    let context: String
    let options: [Option]

    private static let benignBoxAndRuleChars: Set<Character> = [
        "─", "━", "═", "-", "╭", "╮", "╰", "╯", "┌", "┐", "└", "┘", "├", "┤", "│", "┃", "║", " ", "\t",
    ]

    private static let benignFooterPrefixes = [
        "press ",
        "enter to ",
        "enter ",
        "esc to ",
        "esc ",
        "escape to ",
        "escape ",
        "tab to ",
        "tab ",
        "space to ",
        "space ",
        "use arrow",
        "j/k",
        "↑",
        "↓",
        "←",
        "→",
        "ctrl+",
        "ctrl-",
        "shift+",
        "type to ",
        "select ",
        "navigate",
    ]

    private static let promptFramingKeywords = [
        "would you like",
        "do you want",
        "allow ",
        "approve",
        "proceed",
        "confirm",
        "permission",
        "select an option",
        "choose an option",
        "choose one",
        "trust this",
        "question ",
    ]

    static func parse(_ rawTail: String) -> TUIApprovalPrompt {
        let lines = rawTail
            .replacingOccurrences(of: "\r\n", with: "\n")
            .split(separator: "\n", omittingEmptySubsequences: false)
            .map { stripTrailingSpaces(stripBoxBorders(String($0))) }

        var groups: [(startLine: Int, endLine: Int, options: [Option])] = []
        var activeOptions: [Option] = []
        var activeStart: Int? = nil
        var activeEnd = 0
        var lastOptionRawLine = ""
        var sawBlankOrRuleSinceLastOption = false
        var sawFooterSinceLastOption = false

        func flushGroup() {
            if let start = activeStart, !activeOptions.isEmpty {
                groups.append((start, activeEnd, activeOptions))
            }
            activeOptions = []
            activeStart = nil
            activeEnd = 0
            lastOptionRawLine = ""
            sawBlankOrRuleSinceLastOption = false
            sawFooterSinceLastOption = false
        }

        func hasUpcomingNextOption(from index: Int, expectedKey: String) -> Bool {
            var nonBlankSeen = 0
            var cursor = index + 1
            while cursor < lines.count, nonBlankSeen < 5 {
                let candidate = lines[cursor]
                let trimmed = candidate.trimmingCharacters(in: .whitespaces)
                if trimmed.isEmpty || isRuleOrBoxLine(trimmed) {
                    cursor += 1
                    continue
                }
                if let nextOpt = parseOptionLine(candidate) {
                    return nextOpt.key == expectedKey
                }
                if isKeyHintFooter(trimmed) || looksLikeSeparatePromptLine(trimmed) {
                    return false
                }
                nonBlankSeen += 1
                cursor += 1
            }
            return false
        }

        for (idx, line) in lines.enumerated() {
            if let parsed = parseOptionLine(line) {
                if parsed.key == "1" && !activeOptions.isEmpty {
                    flushGroup()
                }
                if activeStart == nil { activeStart = idx }
                activeEnd = idx
                activeOptions.append(parsed)
                lastOptionRawLine = line
                sawBlankOrRuleSinceLastOption = false
                sawFooterSinceLastOption = false
            } else if !activeOptions.isEmpty {
                let trimmed = line.trimmingCharacters(in: .whitespaces)
                if trimmed.isEmpty || isRuleOrBoxLine(trimmed) {
                    sawBlankOrRuleSinceLastOption = true
                    continue
                }
                if isKeyHintFooter(trimmed) {
                    sawFooterSinceLastOption = true
                    continue
                }
                let indent = line.prefix(while: { $0 == " " || $0 == "\t" }).count
                let nextExpectedKey = String(activeOptions.count + 1)
                let isContinuation = !sawBlankOrRuleSinceLastOption
                    && !sawFooterSinceLastOption
                    && !looksLikeSeparatePromptLine(trimmed)
                    && (
                        indent >= 2
                            || hasUpcomingNextOption(from: idx, expectedKey: nextExpectedKey)
                            || looksLikeHardWrappedContinuation(previousRawLine: lastOptionRawLine, currentTrimmed: trimmed)
                    )
                if isContinuation {
                    let prev = activeOptions[activeOptions.count - 1]
                    activeOptions[activeOptions.count - 1] = Option(
                        key: prev.key,
                        label: joinWrappedText(prev.label, trimmed),
                        isSelected: prev.isSelected
                    )
                    activeEnd = idx
                    lastOptionRawLine = line
                } else {
                    flushGroup()
                }
            }
        }
        flushGroup()

        let validGroup = groups.last { group in
            let keys = group.options.map(\.key)
            guard group.options.count >= 2,
                  keys.enumerated().allSatisfy({ idx, k in k == String(idx + 1) }) else {
                return false
            }
            guard lines.dropFirst(group.endLine + 1).allSatisfy(isBenignTrailingLine) else {
                return false
            }
            let hasExplicitCursor = group.options.filter(\.isSelected).count == 1
            let precedingNonBlank = lines[..<group.startLine]
                .map { $0.trimmingCharacters(in: .whitespaces) }
                .filter { !$0.isEmpty && !isRuleOrBoxLine($0) }
                .suffix(4)
            let hasPromptFraming = precedingNonBlank.contains(where: looksLikePromptFraming)
            return hasExplicitCursor || hasPromptFraming
        }

        guard let menu = validGroup else {
            return TUIApprovalPrompt(
                context: trimEdgeBlankAndRuleLines(lines).suffix(20).joined(separator: "\n"),
                options: []
            )
        }

        let before = trimEdgeBlankAndRuleLines(Array(lines[..<menu.startLine]))
        let contextLines = Array(before.suffix(14))
        return TUIApprovalPrompt(
            context: reflowPromptContext(contextLines),
            options: menu.options
        )
    }

    private static func stripTrailingSpaces(_ line: String) -> String {
        line.replacingOccurrences(of: "\\s+$", with: "", options: .regularExpression)
    }

    private static func stripBoxBorders(_ line: String) -> String {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        guard let first = trimmed.first, first == "│" || first == "┃" || first == "║" else {
            return line
        }
        var inner = trimmed.dropFirst()
        if let last = inner.last, last == "│" || last == "┃" || last == "║" {
            inner = inner.dropLast()
        }
        if inner.first == " " {
            inner = inner.dropFirst()
        }
        return String(inner)
    }

    private static func joinWrappedText(_ previous: String, _ next: String) -> String {
        guard !previous.isEmpty else { return next }
        if previous.hasSuffix("-"), let first = next.first, first.isLetter || first.isNumber {
            return previous + next
        }
        return previous + " " + next
    }

    private static func looksLikeHardWrappedContinuation(previousRawLine: String, currentTrimmed: String) -> Bool {
        guard !currentTrimmed.isEmpty else { return false }
        let prevTrimmed = previousRawLine.trimmingCharacters(in: .whitespaces)
        let openParens = prevTrimmed.filter { $0 == "(" }.count
        let closeParens = prevTrimmed.filter { $0 == ")" }.count
        if openParens > closeParens { return true }
        if let last = prevTrimmed.last, ["-", "(", "/", ",", "+", "—", "–"].contains(last) {
            return true
        }
        return false
    }

    private static func looksLikeSeparatePromptLine(_ trimmed: String) -> Bool {
        let lower = trimmed.lowercased()
        if lower.contains("[y/n]") || lower.contains("(y/n)") || lower.contains("[y/n/") {
            return true
        }
        if trimmed.hasSuffix("?") || trimmed.hasSuffix(":") {
            return true
        }
        if lower.hasPrefix("proceed ") || lower.hasPrefix("enter passphrase")
            || lower.hasPrefix("password") || lower.hasPrefix("passphrase")
            || lower.hasPrefix("confirm ")
        {
            return true
        }
        return false
    }

    private static func isRuleOrBoxLine(_ trimmed: String) -> Bool {
        !trimmed.isEmpty && trimmed.allSatisfy { benignBoxAndRuleChars.contains($0) }
    }

    private static func isKeyHintFooter(_ trimmed: String) -> Bool {
        let stripped = trimmed
            .trimmingCharacters(in: CharacterSet(charactersIn: "│┃║ \t"))
            .lowercased()
        guard !stripped.isEmpty else { return false }
        if benignFooterPrefixes.contains(where: { stripped.hasPrefix($0) }) {
            return true
        }
        if stripped.contains(" · ") && (
            stripped.contains("enter") || stripped.contains("esc") || stripped.contains("navigate")
                || stripped.contains("select") || stripped.contains("toggle") || stripped.contains("cancel")
        ) {
            return true
        }
        return false
    }

    private static func isBenignTrailingLine(_ line: String) -> Bool {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        if trimmed.isEmpty { return true }
        return isRuleOrBoxLine(trimmed) || isKeyHintFooter(trimmed)
    }

    private static func looksLikePromptFraming(_ trimmedLine: String) -> Bool {
        if trimmedLine.hasSuffix("?") { return true }
        let lower = trimmedLine.lowercased()
        return promptFramingKeywords.contains { lower.contains($0) }
    }

    private static func trimEdgeBlankAndRuleLines(_ lines: [String]) -> [String] {
        var slice = lines[...]
        while let first = slice.first {
            let t = first.trimmingCharacters(in: .whitespaces)
            if t.isEmpty || isRuleOrBoxLine(t) {
                slice = slice.dropFirst()
            } else {
                break
            }
        }
        while let last = slice.last {
            let t = last.trimmingCharacters(in: .whitespaces)
            if t.isEmpty || isRuleOrBoxLine(t) {
                slice = slice.dropLast()
            } else {
                break
            }
        }
        return Array(slice)
    }

    private static func reflowPromptContext(_ lines: [String]) -> String {
        var paragraphs: [String] = []
        var current = ""

        func flush() {
            if !current.isEmpty {
                paragraphs.append(current)
                current = ""
            }
        }

        for line in lines {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed.isEmpty || isRuleOrBoxLine(trimmed) {
                flush()
                continue
            }
            let indent = line.prefix(while: { $0 == " " || $0 == "\t" }).count
            let startsBlock = indent >= 2
                || trimmed.hasPrefix("$ ")
                || trimmed.hasPrefix("- ")
                || trimmed.hasPrefix("• ")
                || trimmed.hasPrefix("* ")
            if startsBlock {
                flush()
                paragraphs.append(line)
            } else if current.isEmpty {
                current = trimmed
            } else {
                current = joinWrappedText(current, trimmed)
            }
        }
        flush()
        return paragraphs.joined(separator: "\n")
    }

    private static func parseOptionLine(_ line: String) -> Option? {
        var rest = Substring(line).drop(while: { $0 == " " || $0 == "\t" })
        var selected = false
        if let first = rest.first, first == "›" || first == "❯" || first == ">" || first == "▶" {
            selected = true
            rest = rest.dropFirst().drop(while: { $0 == " " || $0 == "\t" })
        }
        guard let digit = rest.first, digit.isASCII, digit.isNumber, digit != "0" else { return nil }
        let afterDigit = rest.dropFirst()
        guard let punct = afterDigit.first, punct == "." || punct == ")" else { return nil }
        let afterPunct = afterDigit.dropFirst()
        guard let ws = afterPunct.first, ws == " " || ws == "\t" else { return nil }
        let label = afterPunct.dropFirst().trimmingCharacters(in: .whitespaces)
        guard !label.isEmpty else { return nil }
        return Option(key: String(digit), label: label, isSelected: selected)
    }
}

// MARK: - Live Per-Pane Agent Stream State

@MainActor
final class PaneAgentStream: ObservableObject {
    enum SupportState: Equatable, Sendable {
        case unknown
        case pending
        case supported
        case unsupported
    }

    nonisolated static let defaultMaxItems = 1500
    nonisolated static let transcriptCapableAgentKinds: Set<String> = ["claude", "codex", "pi", "agy", "opencode"]

    nonisolated static func isTranscriptCapable(agentKind: String?) -> Bool {
        guard let kind = agentKind?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
              !kind.isEmpty else { return false }
        return transcriptCapableAgentKinds.contains(kind)
    }

    let maxItems: Int
    /// Temporarily raises `applyDelta`'s pruning ceiling from `maxItems` to `maxItems * 3` while
    /// a resume history backfill is in flight so live bursts do not prune past the backfill join point.
    var retainHistoryCeilingDuringBackfill: Bool = false
    /// Highest authoritative item bound (`max(totalItems, lastSeq)`) established by a supported
    /// snapshot or `reset: true` delta for the current stream lineage. Distinguishes a lagging
    /// initial/resync snapshot racing with earlier live deltas from a true same-session truncation.
    private var lastSnapshotMaxSeq: UInt64 = 0

    private struct DerivedToolLocation {
        let timelineIdx: Int
        let displayIdx: Int
        let stepIdx: Int
        #if os(macOS)
        var lastMergeSeq: UInt64?
        #endif
    }

    // A group can lose timeline steps without losing its display row.
    // Absolute locations keep retained tools valid across both shifts.
    private struct DerivedBase {
        var timeline = 0
        var display = 0
    }
    private var derivedBase = DerivedBase()
    #if os(macOS)
    struct HeadTrim {
        let revision: UInt64
        let removedRows: Int
        let removedAssistantIDs: [String]
        var firstTailMutation: Int
    }
    private(set) var lastHeadTrim: HeadTrim?
    #endif

    /// Auxiliary indexes mirroring `AgentTimelineEntry.build` + `AgentChatDisplayItem.group`
    /// so tail-only live deltas update `timeline`, `displayItems`, and `attachmentsBySeq` in O(k).
    private var derivedToolLocByCallId: [String: DerivedToolLocation] = [:]
    private var derivedOpenTools: [DerivedToolLocation] = []
    /// Recent `(revision, minMutatedDisplayIndex)` log for incremental `AgentTurnSummaryCache`.
    private var displayMutationLog: [(revision: UInt64, minIndex: Int)] = []
    private static let maxDisplayMutationLog = 64

    @Published private(set) var supportState: SupportState = .unknown
    @Published private(set) var supported: Bool? = nil
    @Published private(set) var agentKind: String? = nil
    @Published private(set) var sessionId: String? = nil
    private(set) var items: [AgentItem] = []
    private(set) var timeline: [AgentTimelineEntry] = []
    private(set) var displayItems: [AgentChatDisplayItem] = []
    /// Monotonic counter bumped whenever `displayItems` changes so caches (`AgentTurnSummaryCache`)
    /// can check staleness in O(1) without deep array comparison.
    private(set) var displayItemsRevision: UInt64 = 0
    /// Monotonic counter bumped only on full `rebuildDerivedViews` (snapshot, reset, or trim).
    private(set) var displayItemsRebuildGeneration: UInt64 = 0
    /// Only a snapshot or reset delta that replaces an existing first row
    /// invalidates its layout. Appending at the history cap can also move the head.
    private(set) var firstRowReplacementGeneration: UInt64 = 0

    /// Returns the smallest `displayItems` index mutated strictly after `revision` within the
    /// current `displayItemsRebuildGeneration`, or `nil` if the caller must perform a full scan.
    func earliestMutatedDisplayIndex(after revision: UInt64, rebuildGeneration: UInt64) -> Int? {
        guard rebuildGeneration == displayItemsRebuildGeneration else { return nil }
        guard revision <= displayItemsRevision else { return nil }
        if revision == displayItemsRevision { return displayItems.count }
        guard let oldest = displayMutationLog.first, oldest.revision <= revision + 1 else {
            return nil
        }
        var minIdx = Int.max
        for entry in displayMutationLog where entry.revision > revision {
            if entry.minIndex < minIdx { minIdx = entry.minIndex }
        }
        return minIdx == Int.max ? displayItems.count : minIdx
    }
    #if os(macOS)
    @Published private(set) var cachedTranscriptPlan: [AgentPlanStep]? = nil
    #endif
    private(set) var attachmentsBySeq: [UInt64: [AgentMediaRef]] = [:]
    @Published private(set) var hasMore = false
    @Published private(set) var totalItems: UInt64 = 0
    @Published private(set) var liveUpdateRevision: UInt64 = 0
    @Published var isLoading = false
    @Published var isLoadingOlder = false
    @Published var error: String? = nil

    init(maxItems: Int = PaneAgentStream.defaultMaxItems) {
        self.maxItems = max(1, maxItems)
    }

    var earliestSeq: UInt64? { items.first?.seq }

    func attachments(forSeq seq: UInt64) -> [AgentMediaRef] {
        attachmentsBySeq[seq] ?? []
    }

    /// The latest in-flight tool call (if any) in the active turn.
    var activeToolRun: AgentToolRun? {
        for entry in timeline.reversed() {
            if case .tool(let run) = entry, !run.completed {
                return run
            }
            if case .user = entry { break }
        }
        return nil
    }

    /// The latest in-flight tool call label (if any), for the live working indicator.
    var activeToolLabel: String? {
        guard let run = activeToolRun else { return nil }
        return run.summary.isEmpty ? run.name : "\(run.name) · \(run.summary)"
    }

    /// Formatted action label for the active in-flight tool call, with paths shortened relative to
    /// `gitRoot`/`cwd`.
    func activeToolLabel(gitRoot: String? = nil, cwd: String? = nil) -> String? {
        guard let run = activeToolRun else { return nil }
        return AgentChatActivityGroup.actionLabel(for: run, active: true, gitRoot: gitRoot, cwd: cwd)
    }

    nonisolated static func dedupSorted(_ list: [AgentItem]) -> [AgentItem] {
        Dictionary(list.map { ($0.seq, $0) }, uniquingKeysWith: { _, new in new })
            .values
            .sorted { $0.seq < $1.seq }
    }

    private nonisolated static func strictlyIncreasingAfter(
        _ list: [AgentItem],
        lastSeq: UInt64
    ) -> Bool {
        var prev = lastSeq
        for item in list {
            if item.seq <= prev { return false }
            prev = item.seq
        }
        return true
    }

    @discardableResult
    private static func applyItems(
        _ newItems: [AgentItem],
        toTimeline entries: inout [AgentTimelineEntry],
        toDisplayItems display: inout [AgentChatDisplayItem],
        toAttachments attachments: inout [UInt64: [AgentMediaRef]],
        toolLocByCallId: inout [String: DerivedToolLocation],
        openTools: inout [DerivedToolLocation],
        base: DerivedBase = DerivedBase()
    ) -> Int {
        var minMutatedDisplayIdx = display.count

        func noteDisplayMutation(_ idx: Int) {
            if idx < minMutatedDisplayIdx { minMutatedDisplayIdx = idx }
        }

        func appendActivityStep(
            _ step: AgentChatActivityGroup.Step,
            toolTimestampMs: UInt64?
        ) -> (displayIdx: Int, stepIdx: Int) {
            if !display.isEmpty, display[display.count - 1].isActivity {
                var removed = display.removeLast()
                if case .activity(var group) = removed {
                    removed = .notice(seq: 0, text: "", isError: false)
                    let stepIdx = group.appendStep(step, toolTimestampMs: toolTimestampMs)
                    let displayIdx = display.count
                    noteDisplayMutation(displayIdx)
                    display.append(.activity(group))
                    return (displayIdx, stepIdx)
                }
                display.append(removed)
            }
            let displayIdx = display.count
            noteDisplayMutation(displayIdx)
            display.append(.activity(AgentChatActivityGroup(
                firstSeq: step.seq,
                steps: [step],
                precomputedStartedAtMs: toolTimestampMs,
                precomputedEndedAtMs: toolTimestampMs
            )))
            return (displayIdx, 0)
        }

        func updateToolInDisplay(
            at loc: DerivedToolLocation,
            run: AgentToolRun,
            addedTimestampMs: UInt64?
        ) {
            let index = loc.displayIdx - base.display
            guard display.indices.contains(index), display[index].isActivity else { return }
            let placeholder: AgentChatDisplayItem = .notice(seq: 0, text: "", isError: false)
            var slot = placeholder
            swap(&display[index], &slot)
            if case .activity(var group) = slot {
                slot = placeholder
                // Only the first group can be clipped. Its steps start at timeline index zero.
                let step = index == 0 ? loc.timelineIdx - base.timeline : loc.stepIdx
                if group.steps.indices.contains(step) {
                    noteDisplayMutation(index)
                    group.updateTool(at: step, run: run, addedTimestampMs: addedTimestampMs)
                }
                display[index] = .activity(group)
            } else {
                display[index] = slot
            }
        }

        func settleOpenTools() {
            guard !openTools.isEmpty else { return }
            for loc in openTools {
                let index = loc.timelineIdx - base.timeline
                if entries.indices.contains(index),
                   case .tool(var run) = entries[index],
                   !run.completed {
                    run.completed = true
                    entries[index] = .tool(run)
                    updateToolInDisplay(at: loc, run: run, addedTimestampMs: nil)
                }
            }
            openTools.removeAll(keepingCapacity: true)
        }

        func mergeLocation(for id: String, seq: UInt64) -> (DerivedToolLocation, Int)? {
            guard !id.isEmpty, let loc = toolLocByCallId[id] else { return nil }
            let index = loc.timelineIdx - base.timeline
            guard entries.indices.contains(index) else { return nil }
            #if os(macOS)
            toolLocByCallId[id]?.lastMergeSeq = seq
            #endif
            return (loc, index)
        }

        for item in newItems {
            if !item.attachments.isEmpty {
                attachments[item.seq] = item.attachments
            }
            switch item.kind {
            case .user(let text):
                settleOpenTools()
                noteDisplayMutation(display.count)
                entries.append(.user(seq: item.seq, text: text, timestampMs: item.timestampMs))
                display.append(.user(seq: item.seq, text: text, timestampMs: item.timestampMs))
            case .assistant(let text):
                noteDisplayMutation(display.count)
                entries.append(.assistant(seq: item.seq, text: text, timestampMs: item.timestampMs))
                display.append(.assistant(seq: item.seq, text: text, timestampMs: item.timestampMs))
            case .thinking(let text):
                entries.append(.thinking(seq: item.seq, text: text))
                _ = appendActivityStep(.thinking(seq: item.seq, text: text), toolTimestampMs: nil)
            case .toolCall(let callId, let name, let summary, let detail, let isDiff):
                if let (loc, index) = mergeLocation(for: callId, seq: item.seq),
                   case .tool(var existing) = entries[index] {
                    let oldTs = existing.timestampMs
                    existing.mergeToolCall(
                        name: name,
                        summary: summary,
                        detail: detail,
                        isDiff: isDiff,
                        timestampMs: item.timestampMs
                    )
                    let addedTs = oldTs == nil ? existing.timestampMs : nil
                    entries[index] = .tool(existing)
                    updateToolInDisplay(at: loc, run: existing, addedTimestampMs: addedTs)
                    continue
                }
                let run = AgentToolRun(
                    seq: item.seq,
                    callId: callId,
                    name: name,
                    summary: summary,
                    detail: detail,
                    isDiff: isDiff,
                    output: nil,
                    isError: false,
                    truncated: false,
                    completed: false,
                    timestampMs: item.timestampMs
                )
                let timelineIdx = entries.count
                entries.append(.tool(run))
                let (displayIdx, stepIdx) = appendActivityStep(.tool(run), toolTimestampMs: run.timestampMs)
                let loc = DerivedToolLocation(
                    timelineIdx: base.timeline + timelineIdx, displayIdx: base.display + displayIdx, stepIdx: stepIdx
                )
                if !callId.isEmpty {
                    toolLocByCallId[callId] = loc
                }
                openTools.append(loc)
            case .toolResult(let callId, let name, let output, let isError, let truncated):
                if let (loc, index) = mergeLocation(for: callId, seq: item.seq),
                   case .tool(var run) = entries[index] {
                    run.output = output
                    run.isError = isError
                    run.truncated = truncated
                    run.completed = true
                    if run.name.isEmpty, let name { run.name = name }
                    var addedTs: UInt64? = nil
                    if run.timestampMs == nil, let ts = item.timestampMs {
                        run.timestampMs = ts
                        addedTs = ts
                    }
                    entries[index] = .tool(run)
                    updateToolInDisplay(at: loc, run: run, addedTimestampMs: addedTs)
                    openTools.removeAll { $0.timelineIdx == loc.timelineIdx }
                } else {
                    let run = AgentToolRun(
                        seq: item.seq,
                        callId: callId,
                        name: name ?? "Tool",
                        summary: isError ? "Failed" : "Result",
                        detail: nil,
                        isDiff: false,
                        output: output,
                        isError: isError,
                        truncated: truncated,
                        completed: true,
                        timestampMs: item.timestampMs
                    )
                    entries.append(.tool(run))
                    _ = appendActivityStep(.tool(run), toolTimestampMs: run.timestampMs)
                }
            case .notice(let text, let isError):
                noteDisplayMutation(display.count)
                entries.append(.notice(seq: item.seq, text: text, isError: isError))
                display.append(.notice(seq: item.seq, text: text, isError: isError))
            case .other(let label, let text):
                noteDisplayMutation(display.count)
                entries.append(.other(seq: item.seq, label: label, text: text))
                display.append(.other(seq: item.seq, label: label, text: text))
            }
        }
        return minMutatedDisplayIdx
    }

    private enum RebuildReason {
        case paginationOrAppend, snapshot, reset
    }

    private func rebuildDerivedViews(from nextItems: [AgentItem], reason: RebuildReason) {
        var nextTimeline: [AgentTimelineEntry] = []
        nextTimeline.reserveCapacity(nextItems.count)
        var nextDisplay: [AgentChatDisplayItem] = []
        nextDisplay.reserveCapacity(nextItems.count / 2 + 1)
        var nextAttachments: [UInt64: [AgentMediaRef]] = [:]
        var nextToolLocByCallId: [String: DerivedToolLocation] = [:]
        var nextOpenTools: [DerivedToolLocation] = []

        Self.applyItems(
            nextItems,
            toTimeline: &nextTimeline,
            toDisplayItems: &nextDisplay,
            toAttachments: &nextAttachments,
            toolLocByCallId: &nextToolLocByCallId,
            openTools: &nextOpenTools
        )

        derivedBase = DerivedBase()
        derivedToolLocByCallId = nextToolLocByCallId
        derivedOpenTools = nextOpenTools
        attachmentsBySeq = nextAttachments
        timeline = nextTimeline
        // A new transcript can reuse sequence numbers. Only compare content on a
        // reset, since snapshots may also extend an existing first activity group.
        if reason != .paginationOrAppend, let old = displayItems.first, let new = nextDisplay.first,
           old.id != new.id || (reason == .reset && old != new) {
            firstRowReplacementGeneration &+= 1
        }
        displayItems = nextDisplay
        displayItemsRevision &+= 1
        displayItemsRebuildGeneration &+= 1
        displayMutationLog.removeAll(keepingCapacity: true)
        #if os(macOS)
        let nextPlan = AgentPlanCardModel.parseLatestTranscriptPlan(in: nextItems)
        if cachedTranscriptPlan != nextPlan {
            cachedTranscriptPlan = nextPlan
        }
        #endif
    }

    #if os(macOS)
    /// Drop a raw prefix in one pass. A retained merge can move a tool to a
    /// different group, so only handle an immediately adjacent orphan in place.
    private func trimHead(_ evicted: [AgentItem]) -> Bool {
        guard let next = items.first else { return false }
        if cachedTranscriptPlan != nil, AgentPlanCardModel.parseLatestTranscriptPlan(in: evicted) != nil {
            return false
        }
        var cutoff = next.seq
        var orphan: AgentToolRun?
        for item in evicted {
            guard case .toolCall(let id, _, _, _, _) = item.kind,
                  let merged = derivedToolLocByCallId[id]?.lastMergeSeq, merged >= next.seq else { continue }
            guard item.seq == evicted.last?.seq, merged == next.seq, case .toolResult = next.kind,
                  case .tool(let run) = AgentTimelineEntry.build(from: [next]).first else { return false }
            cutoff = item.seq
            orphan = run
        }

        // Keep the call's slot when replacing it with its orphaned result.
        let entries = timeline.prefix { $0.seq < cutoff }.count
        var rows = 0
        var removedAssistantIDs: [String] = []
        for row in displayItems {
            guard row.seq < cutoff else { break }
            if case .activity(let group) = row, let last = group.steps.last, last.seq >= cutoff { break }
            if case .assistant = row { removedAssistantIDs.append(row.id) }
            rows += 1
        }

        for item in evicted {
            attachmentsBySeq.removeValue(forKey: item.seq)
            if case .toolCall(let id, _, _, _, _) = item.kind {
                derivedToolLocByCallId.removeValue(forKey: id)
            }
        }
        derivedBase.timeline += entries
        derivedBase.display += rows
        derivedOpenTools.removeAll { $0.timelineIdx < derivedBase.timeline }
        timeline.removeFirst(entries)
        displayItems.removeFirst(rows)
        if let orphan { timeline[0] = .tool(orphan) }
        if case .activity(let group) = displayItems.first, group.firstSeq < next.seq {
            var steps = Array(group.steps.drop { $0.seq < cutoff })
            if let orphan { steps[0] = .tool(orphan) }
            displayItems[0] = .activity(AgentChatActivityGroup(firstSeq: steps[0].seq, steps: steps))
        }
        lastHeadTrim = HeadTrim(
            revision: displayItemsRevision &+ 1, removedRows: rows,
            removedAssistantIDs: removedAssistantIDs, firstTailMutation: displayItems.count
        )
        return true
    }
    #endif

    private func appendDerivedViews(_ fresh: [AgentItem]) {
        var minMutated = Self.applyItems(
            fresh,
            toTimeline: &timeline,
            toDisplayItems: &displayItems,
            toAttachments: &attachmentsBySeq,
            toolLocByCallId: &derivedToolLocByCallId,
            openTools: &derivedOpenTools,
            base: derivedBase
        )
        displayItemsRevision &+= 1
        #if os(macOS)
        if lastHeadTrim?.revision == displayItemsRevision {
            lastHeadTrim?.firstTailMutation = minMutated
            minMutated = 0
        }
        #endif
        if displayMutationLog.count >= Self.maxDisplayMutationLog {
            displayMutationLog.removeFirst(displayMutationLog.count - Self.maxDisplayMutationLog + 1)
        }
        displayMutationLog.append((revision: displayItemsRevision, minIndex: minMutated))
        #if os(macOS)
        if let updatedPlan = AgentPlanCardModel.parseLatestTranscriptPlan(in: fresh) {
            if cachedTranscriptPlan != updatedPlan {
                cachedTranscriptPlan = updatedPlan
            }
        }
        #endif
    }

    private func setSupportState(_ newState: SupportState) {
        if supportState != newState {
            supportState = newState
        }
        let nextSupported: Bool? = switch newState {
        case .supported: true
        case .unsupported: false
        case .unknown, .pending: nil
        }
        if supported != nextSupported {
            supported = nextSupported
        }
    }

    enum SnapshotApplyOutcome: Equatable, Sendable {
        case applied(didReset: Bool)
        case appliedNeedsHistoryBackfill(previousItems: [AgentItem], targetEarliestSeq: UInt64)
    }

    /// Checks whether `incoming` is continuous with `cached` at shared sequence numbers.
    /// Returns `true` if at least one sequence overlaps and every shared sequence has identical
    /// stable content (`timestampMs`, `kind`, and continuity-equivalent `attachments`), `false`
    /// if any shared sequence disagrees (rewritten transcript), or `nil` if there is no overlap yet.
    nonisolated static func verifiedContinuity(
        cached: [AgentItem],
        incoming: [AgentItem]
    ) -> Bool? {
        guard !cached.isEmpty, !incoming.isEmpty else { return nil }
        let cachedBySeq = Dictionary(cached.map { ($0.seq, $0) }, uniquingKeysWith: { _, new in new })
        var overlapCount = 0
        for item in incoming {
            if let existing = cachedBySeq[item.seq] {
                overlapCount += 1
                if !existing.isContinuityEquivalent(to: item) {
                    return false
                }
            }
        }
        return overlapCount > 0 ? true : nil
    }

    @discardableResult
    func applySnapshot(
        _ snap: AgentStreamSnapshot,
        prepend: Bool,
        preserveHistory: Bool = false
    ) -> SnapshotApplyOutcome {
        if isLoading { isLoading = false }
        if isLoadingOlder { isLoadingOlder = false }
        if error != nil { error = nil }

        let previousItems = items
        let previousSessionId = sessionId
        let previousAgentKind = agentKind
        var didReset = false
        var backfillRequest: (previousItems: [AgentItem], targetEarliestSeq: UInt64)? = nil

        var nextHasMore = snap.hasMore
        var nextItems: [AgentItem]

        if prepend {
            setSupportState(snap.supported ? .supported : .unsupported)
            if !snap.supported { lastSnapshotMaxSeq = 0 }
            if agentKind != snap.agentKind { agentKind = snap.agentKind }
            if sessionId != snap.sessionId { sessionId = snap.sessionId }
            var bySeq: [UInt64: AgentItem] = Dictionary(
                items.map { ($0.seq, $0) },
                uniquingKeysWith: { _, new in new }
            )
            for item in snap.items { bySeq[item.seq] = item }
            nextItems = bySeq.values.sorted { $0.seq < $1.seq }
            let prependedCeiling = maxItems * 3
            if nextItems.count > prependedCeiling {
                nextItems.removeFirst(nextItems.count - prependedCeiling)
                nextHasMore = true
            }
        } else {
            if snap.supported {
                let sameSession = previousSessionId == nil || snap.sessionId == nil || previousSessionId == snap.sessionId
                let sameAgent = previousAgentKind == nil || snap.agentKind == nil || previousAgentKind == snap.agentKind
                let sortedSnap = Self.dedupSorted(snap.items)
                let snapLastSeq = sortedSnap.last?.seq ?? 0
                let snapBound = max(snap.totalItems, snapLastSeq)
                if sameSession && sameAgent && !items.isEmpty {
                    let snapFirstSeq = sortedSnap.first?.seq
                    let isResetByBounds = sortedSnap.isEmpty || (lastSnapshotMaxSeq > 0 && snapBound < lastSnapshotMaxSeq)
                    let continuity = Self.verifiedContinuity(cached: items, incoming: sortedSnap)
                    if isResetByBounds || continuity == false {
                        didReset = true
                        nextItems = sortedSnap
                    } else {
                        let trailingLive = items.filter { $0.seq > snapLastSeq }
                        nextItems = trailingLive.isEmpty ? sortedSnap : Self.dedupSorted(sortedSnap + trailingLive)
                        if preserveHistory,
                           let cachedFirst = previousItems.first?.seq,
                           let snapFirstSeq,
                           cachedFirst < snapFirstSeq {
                            if snap.hasMore && snapFirstSeq > 1 {
                                // Publish the fresh tail immediately and never retain an unverified
                                // cached prefix before `snapFirstSeq`; the store backfills and
                                // verifies older pages against `previousItems`.
                                backfillRequest = (previousItems: previousItems, targetEarliestSeq: cachedFirst)
                            } else {
                                didReset = true
                            }
                        }
                    }
                } else {
                    didReset = !items.isEmpty
                    nextItems = sortedSnap
                }
                lastSnapshotMaxSeq = didReset ? snapBound : max(lastSnapshotMaxSeq, snapBound)
            } else {
                didReset = !items.isEmpty
                nextItems = Self.dedupSorted(snap.items)
                lastSnapshotMaxSeq = 0
            }
            setSupportState(snap.supported ? .supported : .unsupported)
            if agentKind != snap.agentKind { agentKind = snap.agentKind }
            if sessionId != snap.sessionId { sessionId = snap.sessionId }
            if nextItems.count > maxItems {
                nextItems.removeFirst(nextItems.count - maxItems)
                nextHasMore = true
            }
        }

        let nextTotal = prepend
            ? max(totalItems, snap.totalItems, nextItems.last?.seq ?? 0)
            : max(snap.totalItems, nextItems.last?.seq ?? 0)
        if hasMore != nextHasMore { hasMore = nextHasMore }
        if totalItems != nextTotal { totalItems = nextTotal }
        if items != nextItems {
            objectWillChange.send()
            items = nextItems
            let reason: RebuildReason = prepend ? .paginationOrAppend : (didReset ? .reset : .snapshot)
            rebuildDerivedViews(from: nextItems, reason: reason)
            if !prepend {
                liveUpdateRevision &+= 1
            }
        }
        if let backfillRequest {
            return .appliedNeedsHistoryBackfill(
                previousItems: backfillRequest.previousItems,
                targetEarliestSeq: backfillRequest.targetEarliestSeq
            )
        }
        return .applied(didReset: didReset)
    }

    func applyDelta(_ delta: AgentStreamDelta) {
        if isLoading { isLoading = false }
        if error != nil { error = nil }
        setSupportState(delta.supported ? .supported : .unsupported)
        if agentKind != delta.agentKind { agentKind = delta.agentKind }
        if sessionId != delta.sessionId { sessionId = delta.sessionId }

        var itemsChanged = false
        var incrementalAppended: [AgentItem]? = nil
        #if os(macOS)
        var evicted: [AgentItem]?
        #endif
        var nextHasMore = hasMore

        if delta.reset {
            var next = Self.dedupSorted(delta.items)
            nextHasMore = delta.hasMore
            if next.count > maxItems {
                next.removeFirst(next.count - maxItems)
                nextHasMore = true
            }
            if items != next || (timeline.isEmpty && !next.isEmpty) {
                objectWillChange.send()
                if items != next {
                    items = next
                }
                itemsChanged = true
            }
            lastSnapshotMaxSeq = delta.supported ? max(delta.totalItems, items.last?.seq ?? 0) : 0
        } else if !delta.items.isEmpty {
            if !delta.supported {
                lastSnapshotMaxSeq = 0
            }
            let lastSeq = items.last?.seq ?? 0
            let fresh: [AgentItem]
            if Self.strictlyIncreasingAfter(delta.items, lastSeq: lastSeq) {
                fresh = delta.items
            } else {
                fresh = Self.dedupSorted(delta.items.filter { $0.seq > lastSeq })
            }
            if !fresh.isEmpty {
                objectWillChange.send()
                let deltaCeiling = retainHistoryCeilingDuringBackfill ? (maxItems * 3) : maxItems
                if items.count + fresh.count <= deltaCeiling {
                    items.append(contentsOf: fresh)
                    incrementalAppended = fresh
                } else {
                    #if os(macOS)
                    let overflow = items.count + fresh.count - deltaCeiling
                    if overflow < items.count {
                        evicted = Array(items.prefix(overflow))
                        incrementalAppended = fresh
                    }
                    #endif
                    items.append(contentsOf: fresh)
                    items.removeFirst(items.count - deltaCeiling)
                    nextHasMore = true
                }
                itemsChanged = true
            }
        }

        let nextTotal = max(delta.totalItems, items.last?.seq ?? 0)
        if hasMore != nextHasMore { hasMore = nextHasMore }
        if totalItems != nextTotal { totalItems = nextTotal }
        if itemsChanged {
            #if os(macOS)
            if let evicted, !trimHead(evicted) { incrementalAppended = nil }
            #endif
            if let fresh = incrementalAppended {
                appendDerivedViews(fresh)
            } else {
                rebuildDerivedViews(from: items, reason: delta.reset ? .reset : .paginationOrAppend)
            }
            liveUpdateRevision &+= 1
        }
    }

    func markPendingTranscript() {
        if isLoading { isLoading = false }
        if isLoadingOlder { isLoadingOlder = false }
        if error != nil { error = nil }
        setSupportState(.pending)
    }

    func markTransientError(message: String?) {
        if isLoading { isLoading = false }
        if isLoadingOlder { isLoadingOlder = false }
        if error != message { error = message }
    }

    func markUnsupported(message: String? = nil) {
        if isLoading { isLoading = false }
        if isLoadingOlder { isLoadingOlder = false }
        lastSnapshotMaxSeq = 0
        setSupportState(.unsupported)
        if error != message { error = message }
    }
}

// MARK: - ACP (Agent Client Protocol) Models (Shared macOS + iOS)

/// Selectable option advertised by an ACP `session/request_permission` prompt.
struct AcpPermissionOption: Equatable, Hashable, Sendable, Identifiable {
    enum Kind: Equatable, Hashable, Sendable {
        case allowOnce
        case allowAlways
        case rejectOnce
        case rejectAlways
        case other(String)

        init(raw: String) {
            switch raw {
            case "allow_once": self = .allowOnce
            case "allow_always": self = .allowAlways
            case "reject_once": self = .rejectOnce
            case "reject_always": self = .rejectAlways
            default: self = .other(raw)
            }
        }

        var isAllow: Bool {
            switch self {
            case .allowOnce, .allowAlways: true
            case .rejectOnce, .rejectAlways, .other: false
            }
        }

        var isReject: Bool {
            switch self {
            case .rejectOnce, .rejectAlways: true
            case .allowOnce, .allowAlways, .other: false
            }
        }
    }

    let optionId: String
    let name: String
    let kind: Kind

    var id: String { optionId }

    init(optionId: String, name: String, kind: Kind) {
        self.optionId = optionId
        self.name = name
        self.kind = kind
    }

    init?(json: [String: Any]) {
        guard let optionId = json["option_id"] as? String, !optionId.isEmpty else { return nil }
        let name = (json["name"] as? String).flatMap { $0.isEmpty ? nil : $0 } ?? optionId
        let rawKind = json["kind"] as? String ?? ""
        self.init(optionId: optionId, name: name, kind: Kind(raw: rawKind))
    }
}

/// Delivery preference when submitting a prompt to an ACP session.
enum AcpPromptDelivery: String, Equatable, Hashable, Sendable {
    case interrupt
    case followUp = "follow_up"
}

/// Resolved delivery lane matching `thurm_acp::ext::Lane`.
enum AcpPromptLane: Equatable, Sendable {
    case steer
    case interrupt
    case queue
    case prompt
}

/// Pure state machine matching `thurm_acp::ext::PromptGate`.
struct AcpPromptGate: Equatable, Sendable {
    let session: Bool
    let turn: Bool
    let stopping: Bool
    let steering: Bool
    let steers: Bool

    func lane(delivery: AcpPromptDelivery) -> AcpPromptLane {
        guard session, !steering else { return .queue }
        guard turn else { return .prompt }
        if stopping || delivery == .followUp {
            return .queue
        }
        return steers ? .steer : .interrupt
    }

    var drains: Bool {
        session && !turn && !steering
    }
}

/// Live subagent entry reported by an ACP session.
struct AcpSubagentInfo: Equatable, Hashable, Sendable, Identifiable {
    let id: String
    let name: String
    let task: String
    let state: String

    init(id: String, name: String, task: String, state: String) {
        self.id = id
        self.name = name
        self.task = task
        self.state = state
    }

    init?(json: [String: Any]) {
        guard let id = json["id"] as? String, !id.isEmpty else { return nil }
        self.id = id
        self.name = json["name"] as? String ?? ""
        self.task = json["task"] as? String ?? ""
        self.state = json["state"] as? String ?? "running"
    }
}

/// A subscription replay can arrive after a replacement broadcast. Remember recent
/// sessions for this connection even after the transcript has caught up. A genuine
/// return to a retired ID must first be observed in the pane or transcript.
struct AcpNoticeHistory {
    struct Refresh: Sendable {
        let sessionId: String
        fileprivate let token = UUID()
        fileprivate let attempt: Int

        var retryDelay: TimeInterval { attempt == 1 ? 0.25 : 1 }
    }

    private var current: String?
    private var currentClosed = false
    private var retired: [String] = []
    private var needsRefresh = false
    private var inFlight: UUID?
    private var afterClose: AcpSessionState?

    mutating func accept(_ notice: AcpSessionState) -> Bool {
        if let id = notice.sessionId,
           retired.contains(id) || (currentClosed && id == current && !notice.closed) {
            // A notice can overtake both PaneInfo updates. Never apply it on
            // its own. Retain at most one candidate for pre-acp.state hosts.
            if currentClosed, !notice.closed { afterClose = notice }
            if notice.closed, afterClose?.sessionId == id { afterClose = nil }
            return false
        }
        inFlight = nil
        needsRefresh = false
        afterClose = nil
        if let id = notice.sessionId {
            if notice.closed {
                if id == current { currentClosed = true }
            } else {
                activate(id)
            }
        }
        return true
    }

    @discardableResult
    mutating func confirmPaneChange(from previous: String?, to next: String?) -> Refresh? {
        if inFlight != nil, next != current {
            inFlight = nil
            afterClose = nil
        }
        // Closing clears the agent before the next PaneInfo. Only a matching
        // close lets us bridge that gap, never an old transcript or notice.
        if currentClosed, previous == nil || previous == current, let next, !next.isEmpty {
            activate(next)
        } else {
            confirmChange(from: previous, to: next)
        }
        // A transcript reset may already have confirmed this transition.
        guard needsRefresh, let next, next == current, !currentClosed else { return nil }
        let request = Refresh(sessionId: next, attempt: 0)
        needsRefresh = false
        inFlight = request.token
        return request
    }

    mutating func confirmChange(from previous: String?, to next: String?) {
        // Unchanged or lagging pane metadata isn't evidence of a resume.
        guard let previous, previous == current, let next, !next.isEmpty, next != previous else { return }
        activate(next)
    }

    // Only the side-effect-free state lookup may be retried. A permission
    // decision, prompt or other mutation must never use this path.
    static func isTransientFailure(_ message: String) -> Bool {
        switch message.lowercased() {
        case "thurmd did not answer in time", "the host did not answer in time",
             "the daemon's answer could not be read", "connection to thurmd lost",
             "request timed out", "timed out", "timeout":
            return true
        default:
            return false
        }
    }

    func isCurrent(_ request: Refresh) -> Bool {
        inFlight == request.token && current == request.sessionId && !currentClosed
    }

    mutating func retryAfterTimeout(_ request: Refresh) -> Refresh? {
        guard isCurrent(request), request.attempt < 2 else { return nil }
        let retry = Refresh(sessionId: request.sessionId, attempt: request.attempt + 1)
        inFlight = retry.token
        return retry
    }

    mutating func recoveredState(
        for request: Refresh, pane: UInt64, agent: String, permission: UInt64?,
        response: AcpSessionState?, error: String?
    ) -> AcpSessionState? {
        guard inFlight == request.token else { return nil }
        inFlight = nil
        defer { afterClose = nil }
        // Older remote hosts reject unknown methods at the transport allowlist.
        // Both legacy replies can use only an already delivered, post-close
        // notice. A current host's client-specific denial remains terminal.
        let state: AcpSessionState?
        switch error {
        case nil: state = response
        case #"unknown method "acp.state""#,
             "acp.state is for this machine's own clients, not over the tailnet or WireGuard":
            state = afterClose
        default: return nil
        }
        guard let state, !state.closed, !currentClosed, current == request.sessionId,
              state.sessionId == request.sessionId, state.pane == pane,
              !agent.isEmpty, state.agent == agent, state.pendingPermissionId == permission else { return nil }
        return state
    }

    private mutating func activate(_ id: String) {
        inFlight = nil
        needsRefresh = retired.contains(id) || (currentClosed && id == current)
        if afterClose?.sessionId != id { afterClose = nil }
        currentClosed = false
        guard id != current else { return }
        retired.removeAll { $0 == id }
        if let current {
            if retired.count == 16 { retired.removeFirst() }
            retired.append(current)
        }
        current = id
    }
}

/// Live ACP session metadata pushed via `Event::Ext` `"acp.state_changed"`.
struct AcpSessionState: Equatable, Sendable {
    let pane: UInt64
    let agent: String
    let sessionId: String?
    let turnId: String?
    let supportsSteering: Bool
    let supportsFork: Bool
    let supportsMessageCut: Bool
    let turnActive: Bool
    let stopping: Bool
    let closed: Bool
    let queueCount: Int
    let pendingPermissionId: UInt64?
    let pendingPermissionTitle: String?
    let pendingPermissionRequest: String?
    let permissionOptions: [AcpPermissionOption]
    let subagents: [AcpSubagentInfo]
    let rewindableMessageIds: [String]
    let rewindMessageIdsBySeq: [UInt64: String]

    init(
        pane: UInt64,
        agent: String,
        sessionId: String? = nil,
        turnId: String? = nil,
        supportsSteering: Bool = false,
        supportsFork: Bool = false,
        supportsMessageCut: Bool = false,
        turnActive: Bool = false,
        stopping: Bool = false,
        closed: Bool = false,
        queueCount: Int = 0,
        pendingPermissionId: UInt64? = nil,
        pendingPermissionTitle: String? = nil,
        pendingPermissionRequest: String? = nil,
        permissionOptions: [AcpPermissionOption] = [],
        subagents: [AcpSubagentInfo] = [],
        rewindableMessageIds: [String] = [],
        rewindMessageIdsBySeq: [UInt64: String] = [:]
    ) {
        self.pane = pane
        self.agent = agent
        self.sessionId = sessionId
        self.turnId = turnId.flatMap { $0.isEmpty ? nil : $0 }
        self.supportsSteering = supportsSteering
        self.supportsFork = supportsFork
        self.supportsMessageCut = supportsMessageCut
        self.turnActive = turnActive
        self.stopping = stopping
        self.closed = closed
        self.queueCount = queueCount
        self.pendingPermissionId = pendingPermissionId
        self.pendingPermissionTitle = pendingPermissionTitle
        self.pendingPermissionRequest = pendingPermissionRequest
        self.permissionOptions = permissionOptions
        self.subagents = subagents
        self.rewindableMessageIds = rewindableMessageIds
        self.rewindMessageIdsBySeq = rewindMessageIdsBySeq
    }

    init?(json: [String: Any]) {
        guard let paneVal = jsonOptionalClampedUInt64(json["pane"]),
              let agent = json["agent"] as? String, !agent.isEmpty
        else { return nil }
        self.pane = paneVal
        self.agent = agent
        self.sessionId = (json["session_id"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        self.turnId = (json["turn_id"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        self.supportsSteering = json["supports_steering"] as? Bool ?? false
        self.supportsFork = json["supports_fork"] as? Bool ?? false
        self.supportsMessageCut = json["supports_message_cut"] as? Bool ?? false
        self.turnActive = json["turn_active"] as? Bool ?? false
        self.stopping = json["stopping"] as? Bool ?? false
        self.closed = json["closed"] as? Bool ?? false
        self.queueCount = Int(jsonClampedUInt32(json["queue_count"]))
        self.pendingPermissionId = jsonOptionalClampedUInt64(json["pending_permission_id"])
        self.pendingPermissionTitle = (json["pending_permission_title"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        self.pendingPermissionRequest = (json["pending_permission_request"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        self.permissionOptions = (json["permission_options"] as? [[String: Any]] ?? [])
            .compactMap(AcpPermissionOption.init(json:))
        self.subagents = (json["subagents"] as? [[String: Any]] ?? [])
            .compactMap(AcpSubagentInfo.init(json:))
        self.rewindableMessageIds = json["rewindable_message_ids"] as? [String] ?? []
        var bySeq: [UInt64: String] = [:]
        for entry in (json["rewind_targets"] as? [[String: Any]] ?? []) {
            if let seq = jsonOptionalClampedUInt64(entry["seq"]),
               let msgId = entry["message_id"] as? String,
               !msgId.isEmpty
            {
                bySeq[seq] = msgId
            }
        }
        self.rewindMessageIdsBySeq = bySeq
    }

    var canRewind: Bool {
        supportsFork && supportsMessageCut && (!rewindableMessageIds.isEmpty || !rewindMessageIdsBySeq.isEmpty)
    }

    var promptGate: AcpPromptGate {
        AcpPromptGate(
            session: sessionId != nil,
            turn: turnActive,
            stopping: stopping,
            steering: false,
            steers: supportsSteering
        )
    }

    func rewindMessageId(forUserSeq seq: UInt64) -> String? {
        rewindMessageIdsBySeq[seq]
    }

    func latestRewindableMessageId() -> String? {
        rewindableMessageIds.last
    }
}

enum AgentChatWorkspacePolicy {
    static func primaryDelivery(isWorking: Bool, acp: AcpSessionState?) -> AcpPromptLane {
        if let acp { return acp.promptGate.lane(delivery: .followUp) }
        return isWorking ? .queue : .prompt
    }

    static func secondaryDelivery(acp: AcpSessionState?) -> AcpPromptLane? {
        guard let acp, !acp.closed, acp.turnActive else { return nil }
        switch acp.promptGate.lane(delivery: .interrupt) {
        case .steer: return .steer
        case .interrupt: return .interrupt
        case .prompt, .queue: return nil
        }
    }
}
