import Foundation

#if os(macOS)
/// Isolates macOS UI/renderer classes on `@MainActor` while staying nonisolated on iOS.
@MainActor
protocol MacOSMainActor {}
#else
protocol MacOSMainActor {}
#endif

// MARK: - Logging

/// NSLog wrapper that never interprets the message as a format string.
func tlog(_ message: String) {
    NSLog("%@", "Thurm: " + message)
}

// MARK: - Panes

/// A daemon the app talks to: this Mac's (`localHost`) or a `[[remote]]` host's, by name.
typealias HostId = String

/// This Mac's own daemon.
let localHost: HostId = "local"

/// A pane is identified by its daemon and that daemon's id: two daemons number their panes
/// independently, so ids alone collide.
struct PaneKey: Hashable, CustomStringConvertible, Sendable {
    let host: HostId
    let id: UInt64

    init(_ host: HostId, _ id: UInt64) {
        self.host = host
        self.id = id
    }

    static func local(_ id: UInt64) -> PaneKey { PaneKey(localHost, id) }

    var isRemote: Bool { host != localHost }
    /// The id as request payloads carry it.
    var number: NSNumber { NSNumber(value: id) }
    var description: String { isRemote ? "\(host):\(id)" : "\(id)" }
    /// What "Copy Pane ID" copies: the bare id on this Mac, or the `thurm` arguments that name a
    /// remote pane (`--remote` takes the `[[remote]]` name, which is the host id; the `=` form keeps
    /// a name starting with `-` a value rather than another option).
    var copyText: String { isRemote ? "--remote=\(host) --pane \(id)" : "\(id)" }
}

// MARK: - Constants mirrored from thurm.h
//
// The C enums in thurm.h are anonymous, which Swift imports with platform dependent integer
// types. Mirroring the values here keeps the Swift code free of casts.

enum CellFlag {
    static let bold: UInt16 = 1 << 0
    static let italic: UInt16 = 1 << 1
    static let underline: UInt16 = 1 << 2
    static let doubleUnderline: UInt16 = 1 << 3
    static let undercurl: UInt16 = 1 << 4
    static let dottedUnderline: UInt16 = 1 << 5
    static let dashedUnderline: UInt16 = 1 << 6
    static let strikeout: UInt16 = 1 << 7
    static let wide: UInt16 = 1 << 8
    static let wideSpacer: UInt16 = 1 << 9
    static let hidden: UInt16 = 1 << 10
    static let selected: UInt16 = 1 << 11
    static let searchMatch: UInt16 = 1 << 12
    static let defaultBackground: UInt16 = 1 << 13
    static let dim: UInt16 = 1 << 14
    static let searchFocus: UInt16 = 1 << 15
}

/// `THURM_NO_COLOR`: underline color "use fg".
let kNoColor: UInt32 = 0xFF00_0000

enum TermMode {
    static let showCursor: UInt32 = 1 << 0
    static let appCursor: UInt32 = 1 << 1
    static let mouseReportClick: UInt32 = 1 << 3
    static let bracketedPaste: UInt32 = 1 << 4
    static let mouseMotion: UInt32 = 1 << 6
    static let focusInOut: UInt32 = 1 << 11
    static let altScreen: UInt32 = 1 << 12
    static let mouseDrag: UInt32 = 1 << 13
    static let mouseAny: UInt32 = (1 << 3) | (1 << 6) | (1 << 13)
    static let kittyKeyboardProtocol: UInt32 = (1 << 18) | (1 << 19) | (1 << 20) | (1 << 21) | (1 << 22)
}

enum CursorShapeCode {
    static let block: UInt8 = 0
    static let underline: UInt8 = 1
    static let beam: UInt8 = 2
    static let hollowBlock: UInt8 = 3
    static let hidden: UInt8 = 4
}

enum KeyMods {
    static let shift: UInt8 = 1
    static let alt: UInt8 = 2
    static let ctrl: UInt8 = 4
    static let superKey: UInt8 = 8
    static let capsLock: UInt8 = 64
}

enum KeyActionCode {
    static let press: UInt8 = 0
    static let repeating: UInt8 = 1
    static let release: UInt8 = 2
}

enum KeyKind {
    static let text: UInt32 = 0
    static let named: UInt32 = 1
}

enum MouseKindCode {
    static let press: UInt8 = 0
    static let release: UInt8 = 1
    static let move: UInt8 = 2
}

enum MouseButtonCode {
    static let left: UInt8 = 0
    static let middle: UInt8 = 1
    static let right: UInt8 = 2
    static let back: UInt8 = 3
    static let forward: UInt8 = 4
    static let none: UInt8 = 5
}

// MARK: - JSON helpers

/// An externally tagged serde enum value split into variant name and payload.
struct Variant {
    let name: String
    let payload: Any?
}

enum JSON {
    /// Serializes a JSONSerialization-compatible value (use NSNull for `null`).
    static func encode(_ object: Any, sorted: Bool = false) -> String {
        let options: JSONSerialization.WritingOptions = sorted ? [.fragmentsAllowed, .sortedKeys] : .fragmentsAllowed
        guard let data = try? JSONSerialization.data(withJSONObject: object, options: options),
              let text = String(data: data, encoding: .utf8)
        else {
            tlog("could not encode JSON object \(object)")
            return "null"
        }
        return text
    }

    static func decode(_ text: String) -> Any? {
        guard let data = text.data(using: .utf8) else { return nil }
        return try? JSONSerialization.jsonObject(with: data, options: [.fragmentsAllowed])
    }

    /// `"Ok"` → ("Ok", nil); `{"PaneCreated":{"pane":1}}` → ("PaneCreated", {...}).
    static func variant(_ value: Any?) -> Variant? {
        if let name = value as? String {
            return Variant(name: name, payload: nil)
        }
        if let dict = value as? [String: Any], dict.count == 1, let first = dict.first {
            return Variant(name: first.key, payload: first.value)
        }
        return nil
    }
}

func jsonUInt64(_ value: Any?) -> UInt64? { (value as? NSNumber)?.uint64Value }
func jsonInt(_ value: Any?) -> Int? { (value as? NSNumber)?.intValue }
func jsonDouble(_ value: Any?) -> Double? { (value as? NSNumber)?.doubleValue }

/// A finite number from JSON, clamped to `lo...hi`; nil when missing or not finite.
func clamped(_ value: Any?, _ lo: Double, _ hi: Double) -> Double? {
    guard let v = jsonDouble(value), v.isFinite else { return nil }
    return min(hi, max(lo, v))
}
func jsonBool(_ value: Any?) -> Bool? { (value as? NSNumber)?.boolValue }
func jsonString(_ value: Any?) -> String? { value as? String }

/// Returns `value` or NSNull, for building request dictionaries.
func orNull(_ value: Any?) -> Any { value ?? NSNull() }

// MARK: - Pane metadata

enum AgentStatus: String, Sendable {
    case working = "Working"
    case idle = "Idle"
    case needsInput = "NeedsInput"
    /// Finished a turn the user hasn't looked at (hooks only).
    case done = "Done"
    /// Failed and stopped, and the user hasn't looked (program status reports).
    case error = "Error"

    /// Higher is more urgent (used to summarize a tab), like tty7: waiting > failed > working > done.
    var urgency: Int {
        switch self {
        case .idle: return 0
        case .done: return 1
        case .working: return 2
        case .error: return 3
        case .needsInput: return 4
        }
    }
}

struct AgentState: Equatable, Sendable {
    var updatedAtMs: UInt64? = nil
    /// When the current status run began (Unix ms), from `PaneStatus` (`CAP_AGENT_STATUS_SINCE`).
    /// Nil on older daemons.
    var statusSinceMs: UInt64? = nil
    var name: String
    var kind: String
    var status: AgentStatus
    /// From the agent's hooks.
    var sessionId: String?
    var message: String?
    var turnMs: UInt64?
    var turns: Int = 0
    var hooked = false
    /// What the session is about (the agent's own session title).
    var topic: String? = nil
    /// The permission prompt showing, while a notification can still answer it.
    var permission: UInt64? = nil
}

extension AgentState {
    /// The agent of a `PaneInfo`, or of a `PaneActivity` (`{"info": PaneInfo, "updated_at_ms"}`),
    /// as the JSON the core hands over; nil when the pane runs none.
    init?(paneJSON payload: [String: Any]) {
        let d = payload["info"] as? [String: Any] ?? payload
        guard let a = d["agent"] as? [String: Any],
              let statusName = jsonString(a["status"]),
              let status = AgentStatus(rawValue: statusName) else { return nil }
        self.init(updatedAtMs: Self.activityTimestamp(payload["updated_at_ms"]),
                  statusSinceMs: Self.activityTimestamp(payload["status_since_ms"]),
                  name: jsonString(a["name"]) ?? "Agent",
                  kind: jsonString(a["kind"]) ?? "",
                  status: status,
                  sessionId: jsonString(a["session_id"]),
                  message: jsonString(a["message"]),
                  turnMs: jsonUInt64(a["turn_ms"]),
                  turns: jsonInt(a["turns"]) ?? 0,
                  hooked: jsonBool(a["hooked"]) ?? false,
                  topic: jsonString(a["topic"]),
                  permission: jsonUInt64(a["permission"]))
    }

    private static func activityTimestamp(_ value: Any?) -> UInt64? {
        guard let number = value as? NSNumber, CFGetTypeID(number) != CFBooleanGetTypeID(),
              let timestamp = UInt64(number.stringValue), timestamp > 0 else { return nil }
        return timestamp
    }
}

/// How an agent reads in lists (the Mac's activity list and pickers, the iOS app's).
extension AgentState {
    /// What the agent works on: its session topic, the topic in the title it sets (`paneTitle`),
    /// or its name.
    func title(paneTitle: String, cwd: String? = nil) -> String {
        topic ?? Self.programTopic(paneTitle, agent: name, kind: kind, cwd: cwd) ?? name
    }

    /// The age of the daemon's last reported change. Missing timestamps show no age.
    func activityAge(now: Date = Date()) -> String? {
        guard let updated = updatedAtMs, updated > 0 else { return nil }
        let seconds = max(0, now.timeIntervalSince1970 - Double(updated) / 1000)
        if seconds < 1 { return "updated now" }
        if seconds < 60 { return "updated \(Int(seconds))s ago" }
        if seconds < 3600 { return "updated \(Int(seconds / 60))m ago" }
        if seconds < 86400 { return "updated \(Int(seconds / 3600))h ago" }
        return "updated \(Int(seconds / 86400))d ago"
    }

    /// Its status in words ("Needs your permission to use Bash", "Done in 2m"). A permission prompt
    /// comes first, whatever the status says (hooks can report one while it still says the agent
    /// works or idles), and says what it asks, else "Needs permission".
    var statusDetail: String { statusDetail(blockedKind: nil) }

    /// Like `statusDetail`, using an OSC 7501 `BlockedKind` when `permission` is absent.
    func statusDetail(blockedKind: BlockedKind?) -> String {
        if permission != nil {
            let message = message?.trimmingCharacters(in: .whitespacesAndNewlines)
            return message.flatMap { $0.isEmpty ? nil : Self.shorten($0, agent: name) } ?? "Needs permission"
        }
        switch status {
        case .needsInput:
            let message = message?.trimmingCharacters(in: .whitespacesAndNewlines)
            let clean = message.flatMap { $0.isEmpty ? nil : Self.shorten($0, agent: name) }
            switch blockedKind {
            case .permission: return clean ?? "Needs permission"
            case .question: return clean ?? "Needs answer"
            case .auth: return clean ?? "Needs authentication"
            case nil: return clean ?? "Needs input"
            }
        case .working:
            let message = message?.trimmingCharacters(in: .whitespacesAndNewlines)
            return message.flatMap { $0.isEmpty ? nil : $0 } ?? "Working"
        case .done:
            let done = turnMs.map { "Done in \(formatDuration($0))" } ?? "Done"
            // The turn's summary (`ai.notifications`).
            return message.map { "\(done) · \($0)" } ?? done
        case .error: return message ?? "Failed"
        case .idle: return "Idle"
        }
    }

    /// The topic in the title the agent sets itself ("✳ Fix login bug", "⠐ Fix login bug"),
    /// without its status glyph; nil when it only names the agent or echoes its command and cwd.
    static func programTopic(_ title: String, agent: String, kind: String = "", cwd: String? = nil) -> String? {
        let t = String(title.drop { !$0.isLetter && !$0.isNumber })
            .trimmingCharacters(in: .whitespacesAndNewlines)
        if t.isEmpty
            || equalsIgnoreASCIICase(t, agent)
            || (!kind.isEmpty && equalsIgnoreASCIICase(t, kind))
            || (kind == "pi" && t == "π")
        {
            return nil
        }
        // Pi sets `π - <cwdBasename>` when unnamed, vs `π - <sessionName> - <cwdBasename>` when named.
        if kind == "pi",
           let rest = t.hasPrefix("π - ")
               ? Substring(t.dropFirst("π - ".count))
               : stripPrefixIgnoreASCIICase(t, "pi - "),
           !rest.contains(" - ")
        {
            return nil
        }
        // Shells like fish set `<command> <cwd>` (e.g. `agy ~/d/p/thurm`, `pi ~/d/p/thurm`).
        for candidate in [kind, agent] {
            if let rest = stripCommandPrefix(t, candidate),
               isGenericCommandRest(rest, cwd: cwd)
            {
                return nil
            }
        }
        return t
    }

    private static func isGenericCommandRest(_ rest: Substring, cwd: String?) -> Bool {
        if rest.isEmpty
            || rest == "~"
            || rest == "."
            || rest == ".."
            || rest.hasPrefix("~/")
            || rest.hasPrefix("/")
        {
            return true
        }
        if let cwd, !cwd.isEmpty {
            var cleanCwd = cwd
            while cleanCwd.count > 1 && cleanCwd.hasSuffix("/") {
                cleanCwd.removeLast()
            }
            let base = cwd.split(separator: "/").last.map(String.init) ?? cwd
            if rest == cwd || rest == cleanCwd || (!base.isEmpty && rest == base) {
                return true
            }
        }
        return false
    }

    private static func equalsIgnoreASCIICase(_ a: String, _ b: String) -> Bool {
        guard let rest = stripPrefixIgnoreASCIICase(a, b) else { return false }
        return rest.isEmpty
    }

    private static func stripCommandPrefix(_ s: String, _ prefix: String) -> Substring? {
        guard let after = stripPrefixIgnoreASCIICase(s, prefix) else { return nil }
        let trimmed = after.drop(while: \.isWhitespace)
        return trimmed.count < after.count ? trimmed : nil
    }

    private static func stripPrefixIgnoreASCIICase(_ s: String, _ prefix: String) -> Substring? {
        guard !prefix.isEmpty else { return nil }
        var si = s.unicodeScalars.startIndex
        var pi = prefix.unicodeScalars.startIndex
        while pi < prefix.unicodeScalars.endIndex {
            guard si < s.unicodeScalars.endIndex else { return nil }
            let sv = s.unicodeScalars[si].value
            let pv = prefix.unicodeScalars[pi].value
            let sa = (sv >= 65 && sv <= 90) ? sv + 32 : sv
            let pa = (pv >= 65 && pv <= 90) ? pv + 32 : pv
            guard sa == pa else { return nil }
            si = s.unicodeScalars.index(after: si)
            pi = prefix.unicodeScalars.index(after: pi)
        }
        return s[si...]
    }

    /// "Claude needs your permission to use Bash" → "Needs your permission to use Bash",
    /// "Claude is waiting for your input" → "Waiting for your input".
    private static func shorten(_ message: String, agent: String) -> String {
        guard let first = agent.split(separator: " ").first, message.hasPrefix(first + " ") else { return message }
        var rest = message.dropFirst(first.count + 1)
        if rest.hasPrefix("is ") { rest = rest.dropFirst(3) }
        return rest.prefix(1).uppercased() + rest.dropFirst()
    }
}

/// "42s", "3m 05s", "1h 02m" (same as the daemon's notifications).
func formatDuration(_ ms: UInt64) -> String {
    let s = ms / 1000
    if s < 60 { return "\(s)s" }
    if s < 3600 { return String(format: "%dm %02ds", s / 60, s % 60) }
    return String(format: "%dh %02dm", s / 3600, (s % 3600) / 60)
}

/// Swift view of `thurm_proto::GitInfo`.
struct GitInfo: Equatable, Sendable {
    var root: String
    var branch: String
    var added: UInt32
    var removed: UInt32
}

/// Swift view of `thurm_proto::Progress` (ConEmu OSC 9;4).
struct ProgressReport: Equatable, Sendable {
    enum State: String, Sendable {
        case normal, error, indeterminate, paused
    }
    var state: State
    /// 0-100, when the program gave one.
    var percent: Int?
}

/// Swift view of `thurm_proto::ProgramState` (OSC 7501).
enum ProgramState: String, Equatable, Sendable {
    case idle, working, done, blocked, error

    /// Matches `agents::program::rank` (`blocked > error > working > done > idle`).
    var rank: Int {
        switch self {
        case .idle: return 0
        case .done: return 1
        case .working: return 2
        case .error: return 3
        case .blocked: return 4
        }
    }
}

/// Swift view of `thurm_proto::BlockedKind` (OSC 7501).
enum BlockedKind: String, Equatable, Sendable {
    case permission, question, auth

    var label: String {
        switch self {
        case .permission: return "Needs permission"
        case .question: return "Question"
        case .auth: return "Authentication required"
        }
    }
}

/// Swift view of `thurm_proto::ProgramRecord` (OSC 7501).
struct ProgramRecord: Equatable, Sendable {
    var id: String
    var state: ProgramState
    var kind: BlockedKind?
    var progress: Int?
    var app: String?
    var title: String?
    var message: String?
    var seen: Bool

    init(
        id: String = "",
        state: ProgramState,
        kind: BlockedKind? = nil,
        progress: Int? = nil,
        app: String? = nil,
        title: String? = nil,
        message: String? = nil,
        seen: Bool = false
    ) {
        self.id = id
        self.state = state
        self.kind = kind
        self.progress = progress.map { min(100, max(0, $0)) }
        self.app = app
        self.title = title
        self.message = message
        self.seen = seen
    }

    init?(json: [String: Any]) {
        guard let stateName = jsonString(json["state"]),
              let state = ProgramState(rawValue: stateName)
        else { return nil }
        let progress: Int?
        if let number = json["progress"] as? NSNumber,
           CFGetTypeID(number) != CFBooleanGetTypeID(),
           number.doubleValue.isFinite {
            progress = Int(min(100.0, max(0.0, number.doubleValue)))
        } else {
            progress = nil
        }
        self.init(
            id: jsonString(json["id"]) ?? "",
            state: state,
            kind: jsonString(json["kind"]).flatMap(BlockedKind.init(rawValue:)),
            progress: progress,
            app: jsonString(json["app"]),
            title: jsonString(json["title"]),
            message: jsonString(json["message"]),
            seen: jsonBool(json["seen"]) ?? false
        )
    }

    /// Summary text mirroring `agents::program::lead` (`"Title: message"` for named sub-records).
    var displayText: String? {
        let cleanTitle = title?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
        let cleanMessage = message?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
        if !id.isEmpty, let cleanTitle, let cleanMessage {
            return "\(cleanTitle): \(cleanMessage)"
        }
        if !id.isEmpty, let cleanTitle {
            return cleanTitle
        }
        return cleanMessage ?? cleanTitle
    }
}

private extension String {
    var nilIfEmpty: String? { isEmpty ? nil : self }
}

/// Swift view of `thurm_proto::PaneInfo`.
/// A foreground process the daemon recognized (`[[programs.define]]`).
struct ProgramMatch: Hashable, Sendable {
    var id: String
    var name: String
    /// A kind of program ("editor"), a mark ("neovim"), or an SF Symbol name.
    var icon: String
    /// The sidebar tile's color (none: the neutral tile), and the icon's on it.
    var color: UInt32?
    var ink: UInt32?
}

struct PaneInfo: Sendable {
    var id: UInt64
    /// The daemon it came from.
    var host: HostId
    /// Non-reused per-pane session identifier (`CAP_PANE_UID`), nil on older daemons.
    var uid: String? = nil
    var title: String
    /// Raw terminal/shell title (OSC 0/2) preserved alongside generated agent topics when the
    /// daemon supports `pane-titles`.
    var shellTitle: String? = nil
    var cwd: String?
    /// The pane's process (its shell).
    var pid: UInt32?
    var foregroundName: String?
    /// The known program in the foreground (Neovim, Node).
    var program: ProgramMatch?
    var agent: AgentState?
    var alive: Bool
    var passwordInput: Bool
    var atPrompt: Bool
    var restored: Bool
    var progress: ProgressReport?
    var git: GitInfo?
    var programs: [ProgramRecord] = []

    static let singleVariantNames: Set<String> = ["PaneInfo", "PaneActivity", "PaneTitles", "PaneIdentity", "PaneStatus"]
    static let listVariantNames: Set<String> = ["Panes", "PanesWithActivity", "PanesWithTitles", "PanesWithIdentity", "PanesWithStatus"]

    init?(json: Any?, host: HostId = localHost) {
        guard let payload = json as? [String: Any] else { return nil }
        let d = payload["info"] as? [String: Any] ?? payload
        guard let id = jsonUInt64(d["id"]) else { return nil }
        self.id = id
        self.host = host
        let rawUID = jsonString(payload["uid"]) ?? jsonString(d["uid"])
        uid = rawUID.flatMap { $0.isEmpty ? nil : $0 }
        title = jsonString(d["title"]) ?? ""
        shellTitle = jsonString(payload["shell_title"]) ?? jsonString(d["shell_title"])
        cwd = jsonString(d["cwd"])
        pid = (d["pid"] as? NSNumber)?.uint32Value
        if let fg = d["foreground"] as? [String: Any] {
            foregroundName = jsonString(fg["name"])
        } else {
            foregroundName = nil
        }
        if let p = d["program"] as? [String: Any], let id = jsonString(p["id"]) {
            program = ProgramMatch(id: id, name: jsonString(p["name"]) ?? id, icon: jsonString(p["icon"]) ?? "",
                                   color: (p["color"] as? NSNumber)?.uint32Value,
                                   ink: (p["ink"] as? NSNumber)?.uint32Value)
        } else {
            program = nil
        }
        agent = AgentState(paneJSON: payload)
        alive = jsonBool(d["alive"]) ?? true
        passwordInput = jsonBool(d["password_input"]) ?? false
        atPrompt = jsonBool(d["at_prompt"]) ?? false
        restored = jsonBool(d["restored"]) ?? false
        if let p = d["progress"] as? [String: Any],
           let state = jsonString(p["state"]).flatMap(ProgressReport.State.init(rawValue:)) {
            progress = ProgressReport(state: state, percent: jsonInt(p["percent"]))
        } else {
            progress = nil
        }
        if let g = d["git"] as? [String: Any], let root = jsonString(g["root"]) {
            git = GitInfo(root: root, branch: jsonString(g["branch"]) ?? "",
                          added: UInt32(clamping: jsonInt(g["added"]) ?? 0),
                          removed: UInt32(clamping: jsonInt(g["removed"]) ?? 0))
        } else {
            git = nil
        }
        if let list = d["programs"] as? [Any] {
            programs = list.compactMap { ($0 as? [String: Any]).flatMap(ProgramRecord.init(json:)) }
        } else {
            programs = []
        }
    }

    var key: PaneKey { PaneKey(host, id) }

    /// The leading OSC 7501 program record, mirroring `agents::program::lead`
    /// (unseen records only, highest rank wins, latest index breaks ties).
    var leadProgram: ProgramRecord? {
        var best: (rank: Int, index: Int, record: ProgramRecord)?
        for (index, record) in programs.enumerated() where !record.seen {
            let rank = record.state.rank
            if let current = best {
                if rank > current.rank || (rank == current.rank && index > current.index) {
                    best = (rank, index, record)
                }
            } else {
                best = (rank, index, record)
            }
        }
        return best?.record
    }

    /// What the leading `blocked` OSC 7501 record is waiting for, if any.
    var blockedKind: BlockedKind? {
        guard let lead = leadProgram, lead.state == .blocked else { return nil }
        return lead.kind
    }

    /// Title for tabs: program title, else the cwd's last path component.
    var displayTitle: String {
        let trimmed = title.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty { return trimmed }
        if let cwd = cwd, !cwd.isEmpty {
            let base = (cwd as NSString).lastPathComponent
            return base.isEmpty ? cwd : base
        }
        return "Thurm"
    }

    private static let shells: Set<String> = [
        "zsh", "bash", "fish", "sh", "dash", "tcsh", "csh", "ksh", "nu", "pwsh", "elvish", "xonsh", "login",
    ]

    /// Strips any leading `"-"` login marker and directory prefix from a foreground process name.
    static func normalizedExecutableName(_ raw: String?) -> String? {
        guard var name = raw, !name.isEmpty else { return nil }
        if name.hasPrefix("-") { name.removeFirst() }
        name = (name as NSString).lastPathComponent
        if name.hasPrefix("-") { name.removeFirst() }
        return name.isEmpty ? nil : name
    }

    /// True when the foreground process is something other than an idle shell.
    var hasRunningProcess: Bool {
        guard alive, let name = Self.normalizedExecutableName(foregroundName) else { return false }
        return !PaneInfo.shells.contains(name)
    }
}

// MARK: - Layout (mirrors crates/thurm-proto/src/layout.rs)

struct PluginBlockKey: Hashable, Equatable, Codable, Sendable {
    var host: HostId?
    var id: String

    init(host: HostId? = nil, id: String) {
        self.host = (host == localHost) ? nil : host
        self.id = id
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let rawHost = try c.decodeIfPresent(HostId.self, forKey: .host)
        self.host = (rawHost == localHost) ? nil : rawHost
        self.id = try c.decode(String.self, forKey: .id)
    }

    var effectiveHost: HostId { host ?? localHost }
}

enum SurfaceKey: Hashable, Equatable, Sendable {
    case pane(PaneKey)
    case browser(String)
    case pluginBlock(PluginBlockKey)

    var paneKey: PaneKey? {
        if case .pane(let key) = self { return key }
        return nil
    }

    var browserID: String? {
        if case .browser(let id) = self { return id }
        return nil
    }

    var pluginBlockKey: PluginBlockKey? {
        if case .pluginBlock(let key) = self { return key }
        return nil
    }

    var pluginBlockID: String? { pluginBlockKey?.id }

    var isBrowser: Bool { browserID != nil }
    var isPluginBlock: Bool { pluginBlockKey != nil }
    var isPane: Bool { paneKey != nil }
}

/// Pure Foundation specification for a full-pane Lua plugin block surface (shared with `thurm-ios`).
struct PluginBlockSpec: Codable, Equatable, Hashable, Sendable {
    var id: String
    var plugin: String
    var kind: String
    var title: String
    var icon: String?
    var host: HostId?
    var pane: UInt64?

    init(id: String, plugin: String, kind: String, title: String, icon: String? = nil, host: HostId? = nil, pane: UInt64? = nil) {
        self.id = id
        self.plugin = plugin
        self.kind = kind
        self.title = title
        self.icon = icon
        self.host = host
        self.pane = pane
    }

    var effectiveHost: HostId { host ?? localHost }
    var key: PluginBlockKey { PluginBlockKey(host: host, id: id) }
}

/// Mirrors `LayoutNode::Browser` in `crates/thurm-proto/src/layout.rs`.
struct BrowserSurfaceSpec: Codable, Equatable, Hashable, Sendable {
    var id: String
    var url: String
    var title: String?
    var host: HostId?
    var pane: UInt64?
    var hideAddressBar: Bool

    private enum CodingKeys: String, CodingKey {
        case id, url, title, host, pane
        case hideAddressBar = "hide_address_bar"
    }

    init(
        id: String,
        url: String,
        title: String? = nil,
        host: HostId? = nil,
        pane: UInt64? = nil,
        hideAddressBar: Bool = false
    ) {
        self.id = id
        self.url = url
        self.title = title
        self.host = host
        self.pane = pane
        self.hideAddressBar = hideAddressBar
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        url = try c.decode(String.self, forKey: .url)
        title = try c.decodeIfPresent(String.self, forKey: .title)
        host = try c.decodeIfPresent(HostId.self, forKey: .host)
        pane = try c.decodeIfPresent(UInt64.self, forKey: .pane)
        hideAddressBar = try c.decodeIfPresent(Bool.self, forKey: .hideAddressBar) ?? false
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(url, forKey: .url)
        try c.encodeIfPresent(title, forKey: .title)
        try c.encodeIfPresent(host, forKey: .host)
        try c.encodeIfPresent(pane, forKey: .pane)
        if hideAddressBar {
            try c.encode(true, forKey: .hideAddressBar)
        }
    }

    var effectiveHost: HostId { host ?? localHost }

    var pairedPaneKey: PaneKey? {
        pane.map { PaneKey(effectiveHost, $0) }
    }
}

/// Pure Foundation-only URL & ID validator matching `thurm_proto::validate_browser_url` /
/// `validate_browser_id` (shared with `thurm-ios`).
enum BrowserURLValidator {
    static let maxURLBytes = 8192
    static let maxIDBytes = 64

    static func isValidBrowserID(_ id: String) -> Bool {
        let utf8 = Array(id.utf8)
        guard !utf8.isEmpty, utf8.count <= maxIDBytes else { return false }
        return utf8.allSatisfy { b in
            (b >= 0x41 && b <= 0x5A)
                || (b >= 0x61 && b <= 0x7A)
                || (b >= 0x30 && b <= 0x39)
                || b == 0x5F
                || b == 0x2D
        }
    }

    static func hasUnsafeScalars(_ text: String) -> Bool {
        text.unicodeScalars.contains(where: isUnsafeScalar)
    }

    private static func isUnsafeScalar(_ scalar: UnicodeScalar) -> Bool {
        let v = scalar.value
        if v <= 0x1F || v == 0x7F || (0x80...0x9F).contains(v) {
            return true
        }
        if (0x0600...0x0605).contains(v)
            || v == 0x061C
            || (0x200B...0x200F).contains(v)
            || (0x2028...0x202E).contains(v)
            || (0x2060...0x206F).contains(v)
            || v == 0xFEFF {
            return true
        }
        switch scalar.properties.generalCategory {
        case .control, .format, .lineSeparator, .paragraphSeparator:
            return true
        default:
            return false
        }
    }

    private static func hexNibble(_ byte: UInt8) -> UInt8? {
        switch byte {
        case 0x30...0x39: return byte - 0x30
        case 0x41...0x46: return byte - 0x41 + 10
        case 0x61...0x66: return byte - 0x61 + 10
        default: return nil
        }
    }

    private static func isIPv4NumericPart(_ part: Substring) -> Bool {
        if part.hasPrefix("0x") || part.hasPrefix("0X") {
            let hex = part.dropFirst(2)
            return !hex.isEmpty && hex.utf8.allSatisfy { b in
                (b >= 0x30 && b <= 0x39) || (b >= 0x41 && b <= 0x46) || (b >= 0x61 && b <= 0x66)
            }
        }
        return !part.isEmpty && part.utf8.allSatisfy { $0 >= 0x30 && $0 <= 0x39 }
    }

    private static func isCanonicalIPv4Part(_ part: Substring) -> Bool {
        guard !part.isEmpty else { return false }
        if part != "0" && part.hasPrefix("0") { return false }
        guard part.utf8.allSatisfy({ $0 >= 0x30 && $0 <= 0x39 }),
              let value = Int(part), (0...255).contains(value) else {
            return false
        }
        return true
    }

    private static func isValidIPv6Address(_ inner: String) -> Bool {
        guard !inner.isEmpty, !inner.contains("%") else { return false }
        let halves = inner.components(separatedBy: "::")
        guard halves.count <= 2 else { return false }

        func parseSide(_ side: String, allowTrailingIPv4: Bool) -> Int? {
            if side.isEmpty { return 0 }
            let parts = side.split(separator: ":", omittingEmptySubsequences: false)
            if parts.contains(where: \.isEmpty) { return nil }
            var groups = 0
            for (idx, part) in parts.enumerated() {
                if allowTrailingIPv4 && idx == parts.count - 1 && part.contains(".") {
                    let octets = part.split(separator: ".", omittingEmptySubsequences: false)
                    guard octets.count == 4 && octets.allSatisfy(isCanonicalIPv4Part) else { return nil }
                    groups += 2
                } else {
                    guard (1...4).contains(part.count),
                          part.utf8.allSatisfy({ hexNibble($0) != nil }) else { return nil }
                    groups += 1
                }
            }
            return groups
        }

        if halves.count == 1 {
            return parseSide(halves[0], allowTrailingIPv4: true) == 8
        }
        guard let left = parseSide(halves[0], allowTrailingIPv4: false),
              let right = parseSide(halves[1], allowTrailingIPv4: true) else {
            return false
        }
        return left + right < 8
    }

    private static func validateAuthority(_ authority: String) -> Bool {
        guard !authority.isEmpty else { return false }
        if authority.contains("@") || authority.contains("\\") || authority.contains("%") {
            return false
        }
        let host: String
        let portStr: String?
        if authority.hasPrefix("[") {
            guard let closeIdx = authority.firstIndex(of: "]") else { return false }
            let inner = String(authority[authority.index(after: authority.startIndex)..<closeIdx])
            guard isValidIPv6Address(inner) else { return false }
            let rest = authority[authority.index(after: closeIdx)...]
            if rest.isEmpty {
                portStr = nil
            } else {
                guard rest.hasPrefix(":") else { return false }
                portStr = String(rest.dropFirst())
            }
            host = "[\(inner)]"
        } else {
            if authority.contains("[") || authority.contains("]") { return false }
            if let colon = authority.firstIndex(of: ":") {
                let h = String(authority[..<colon])
                let p = String(authority[authority.index(after: colon)...])
                if p.contains(":") { return false }
                host = h
                portStr = p
            } else {
                host = authority
                portStr = nil
            }
        }

        if let portStr {
            guard !portStr.isEmpty,
                  portStr.utf8.allSatisfy({ $0 >= 0x30 && $0 <= 0x39 }),
                  let port = Int(portStr),
                  (1...65535).contains(port) else {
                return false
            }
        }

        guard !host.isEmpty else { return false }
        if !authority.hasPrefix("[") {
            let trimmed = host.hasSuffix(".") ? String(host.dropLast()) : host
            guard !trimmed.isEmpty else { return false }
            let parts = trimmed.split(separator: ".", omittingEmptySubsequences: false)
            if parts.contains(where: \.isEmpty) { return false }
            let invalidBytes: Set<UInt8> = [0x3C, 0x3E, 0x22, 0x60, 0x5E, 0x7B, 0x7D, 0x7C, 0x3B, 0x2C]
            if trimmed.utf8.contains(where: { invalidBytes.contains($0) }) { return false }
            if (1...4).contains(parts.count) && parts.allSatisfy(isIPv4NumericPart) {
                let isCanonical = !host.hasSuffix(".")
                    && parts.count == 4
                    && parts.allSatisfy(isCanonicalIPv4Part)
                if !isCanonical { return false }
            }
        }
        return true
    }

    static func validate(_ raw: String) -> String? {
        guard !raw.isEmpty, raw.utf8.count <= maxURLBytes else { return nil }
        for scalar in raw.unicodeScalars {
            if isUnsafeScalar(scalar) || scalar.properties.isWhitespace {
                return nil
            }
        }

        let bytes = Array(raw.utf8)
        var decoded: [UInt8] = []
        decoded.reserveCapacity(bytes.count)
        var i = 0
        while i < bytes.count {
            if bytes[i] == 0x25, i + 2 < bytes.count,
               let hi = hexNibble(bytes[i + 1]),
               let lo = hexNibble(bytes[i + 2]) {
                let val = (hi << 4) | lo
                if val < 0x20 || val == 0x7F {
                    return nil
                }
                decoded.append(val)
                i += 3
            } else {
                decoded.append(bytes[i])
                i += 1
            }
        }
        let decodedString = String(decoding: decoded, as: UTF8.self)
        if hasUnsafeScalars(decodedString) {
            return nil
        }

        guard let schemeRange = raw.range(of: "://") else { return nil }
        let scheme = String(raw[..<schemeRange.lowerBound])
        let after = String(raw[schemeRange.upperBound...])
        let lowerScheme = scheme.lowercased()
        guard lowerScheme == "http" || lowerScheme == "https" else { return nil }

        let endIdx = after.firstIndex(where: { $0 == "/" || $0 == "?" || $0 == "#" }) ?? after.endIndex
        let authority = String(after[..<endIdx])
        guard validateAuthority(authority) else { return nil }

        let normalized = "\(lowerScheme)://\(after)"
        guard let url = URL(string: normalized),
              let urlScheme = url.scheme?.lowercased(),
              urlScheme == "http" || urlScheme == "https",
              let urlHost = url.host, !urlHost.isEmpty else {
            return nil
        }
        return normalized
    }
}

enum SplitDirName: String, Codable, Sendable {
    case right, down, left, up
}

indirect enum LayoutNode: Codable, Equatable, Sendable {
    /// A pane of this Mac's daemon, or (with `host`) of a remote one's.
    case pane(PaneKey)
    /// A native `WKWebView` browser preview surface.
    case browser(BrowserSurfaceSpec)
    /// A full-pane declarative Lua plugin block surface.
    case pluginBlock(PluginBlockSpec)
    case split(dir: SplitDirName, ratio: Double, first: LayoutNode, second: LayoutNode)

    private enum CodingKeys: String, CodingKey {
        case type, id, host, dir, ratio, first, second, url, title, pane
        case hideAddressBar = "hide_address_bar"
        case plugin, kind, icon
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let type = try c.decode(String.self, forKey: .type)
        switch type {
        case "pane":
            let host = try c.decodeIfPresent(String.self, forKey: .host) ?? localHost
            self = .pane(PaneKey(host, try c.decode(UInt64.self, forKey: .id)))
        case "browser":
            let id = try c.decode(String.self, forKey: .id)
            let url = try c.decode(String.self, forKey: .url)
            let title = try c.decodeIfPresent(String.self, forKey: .title)
            let host = try c.decodeIfPresent(String.self, forKey: .host)
            let pane = try c.decodeIfPresent(UInt64.self, forKey: .pane)
            let hideAddressBar = try c.decodeIfPresent(Bool.self, forKey: .hideAddressBar) ?? false
            self = .browser(BrowserSurfaceSpec(
                id: id,
                url: url,
                title: title,
                host: host,
                pane: pane,
                hideAddressBar: hideAddressBar
            ))
        case "plugin_block":
            let id = try c.decode(String.self, forKey: .id)
            let plugin = try c.decode(String.self, forKey: .plugin)
            let kind = try c.decode(String.self, forKey: .kind)
            let title = try c.decodeIfPresent(String.self, forKey: .title) ?? kind
            let icon = try c.decodeIfPresent(String.self, forKey: .icon)
            let host = try c.decodeIfPresent(String.self, forKey: .host)
            let pane = try c.decodeIfPresent(UInt64.self, forKey: .pane)
            self = .pluginBlock(PluginBlockSpec(id: id, plugin: plugin, kind: kind, title: title, icon: icon, host: host, pane: pane))
        case "split":
            let dir = try c.decode(SplitDirName.self, forKey: .dir)
            let ratio = try c.decodeIfPresent(Double.self, forKey: .ratio) ?? 0.5
            let first = try c.decode(LayoutNode.self, forKey: .first)
            let second = try c.decode(LayoutNode.self, forKey: .second)
            self = .split(dir: dir, ratio: ratio, first: first, second: second)
        default:
            throw DecodingError.dataCorruptedError(forKey: .type, in: c,
                                                   debugDescription: "unknown layout node \(type)")
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .pane(let key):
            try c.encode("pane", forKey: .type)
            try c.encode(key.id, forKey: .id)
            if key.isRemote { try c.encode(key.host, forKey: .host) }
        case .browser(let spec):
            try c.encode("browser", forKey: .type)
            try c.encode(spec.id, forKey: .id)
            try c.encode(spec.url, forKey: .url)
            try c.encodeIfPresent(spec.title, forKey: .title)
            try c.encodeIfPresent(spec.host, forKey: .host)
            try c.encodeIfPresent(spec.pane, forKey: .pane)
            if spec.hideAddressBar {
                try c.encode(true, forKey: .hideAddressBar)
            }
        case .pluginBlock(let spec):
            try c.encode("plugin_block", forKey: .type)
            try c.encode(spec.id, forKey: .id)
            try c.encode(spec.plugin, forKey: .plugin)
            try c.encode(spec.kind, forKey: .kind)
            try c.encode(spec.title, forKey: .title)
            try c.encodeIfPresent(spec.icon, forKey: .icon)
            if let host = spec.host, host != localHost {
                try c.encode(host, forKey: .host)
            }
            try c.encodeIfPresent(spec.pane, forKey: .pane)
        case .split(let dir, let ratio, let first, let second):
            try c.encode("split", forKey: .type)
            try c.encode(dir, forKey: .dir)
            try c.encode(ratio, forKey: .ratio)
            try c.encode(first, forKey: .first)
            try c.encode(second, forKey: .second)
        }
    }

    var panes: [PaneKey] {
        switch self {
        case .pane(let key):
            return [key]
        case .browser, .pluginBlock:
            return []
        case .split(_, _, let first, let second):
            return first.panes + second.panes
        }
    }

    var browsers: [BrowserSurfaceSpec] {
        switch self {
        case .pane, .pluginBlock:
            return []
        case .browser(let spec):
            return [spec]
        case .split(_, _, let first, let second):
            return first.browsers + second.browsers
        }
    }

    var pluginBlocks: [PluginBlockSpec] {
        switch self {
        case .pane, .browser:
            return []
        case .pluginBlock(let spec):
            return [spec]
        case .split(_, _, let first, let second):
            return first.pluginBlocks + second.pluginBlocks
        }
    }

    var browserIDs: [String] {
        browsers.map(\.id)
    }

    var pluginBlockIDs: [String] {
        pluginBlocks.map(\.id)
    }

    var surfaces: [SurfaceKey] {
        switch self {
        case .pane(let key):
            return [.pane(key)]
        case .browser(let spec):
            return [.browser(spec.id)]
        case .pluginBlock(let spec):
            return [.pluginBlock(spec.key)]
        case .split(_, _, let first, let second):
            return first.surfaces + second.surfaces
        }
    }

    /// Drops panes, browsers, or plugin blocks for which the predicate is false, collapsing splits. Nil when nothing is left.
    func retaining(
        retainingBrowsers keepBrowser: (String) -> Bool = { _ in true },
        retainingPluginBlocks keepPluginBlock: (PluginBlockSpec) -> Bool = { _ in true },
        _ keep: (PaneKey) -> Bool
    ) -> LayoutNode? {
        switch self {
        case .pane(let key):
            return keep(key) ? self : nil
        case .browser(let spec):
            return keepBrowser(spec.id) ? self : nil
        case .pluginBlock(let spec):
            return keepPluginBlock(spec) ? self : nil
        case .split(let dir, let ratio, let first, let second):
            let a = first.retaining(retainingBrowsers: keepBrowser, retainingPluginBlocks: keepPluginBlock, keep)
            let b = second.retaining(retainingBrowsers: keepBrowser, retainingPluginBlocks: keepPluginBlock, keep)
            if let a = a, let b = b { return .split(dir: dir, ratio: ratio, first: a, second: b) }
            return a ?? b
        }
    }

    func sanitizingBrowsers() -> LayoutNode? {
        switch self {
        case .pane, .pluginBlock:
            return self
        case .browser(var spec):
            guard BrowserURLValidator.isValidBrowserID(spec.id),
                  let normalized = BrowserURLValidator.validate(spec.url) else {
                return nil
            }
            spec.url = normalized
            return .browser(spec)
        case .split(let dir, let ratio, let first, let second):
            let a = first.sanitizingBrowsers()
            let b = second.sanitizingBrowsers()
            if let a, let b { return .split(dir: dir, ratio: ratio, first: a, second: b) }
            return a ?? b
        }
    }

    func updatingBrowser(_ spec: BrowserSurfaceSpec, matchingHost: HostId? = nil) -> LayoutNode {
        let expectedHost = matchingHost ?? spec.effectiveHost
        switch self {
        case .pane, .pluginBlock:
            return self
        case .browser(let existing):
            return (existing.id == spec.id && existing.effectiveHost == expectedHost) ? .browser(spec) : self
        case .split(let dir, let ratio, let first, let second):
            return .split(
                dir: dir,
                ratio: ratio,
                first: first.updatingBrowser(spec, matchingHost: expectedHost),
                second: second.updatingBrowser(spec, matchingHost: expectedHost)
            )
        }
    }
}

/// `thurm_proto::FloatingBrowser`: a browser preview surface floating above `root`.
struct FloatingBrowser: Codable, Equatable, Sendable {
    var id: String
    var url: String
    var title: String? = nil
    var host: HostId? = nil
    var pane: UInt64? = nil
    var hideAddressBar = false
    /// `[x, y, width, height]` as fractions of the tab's area, from its top left corner.
    var frame: [Double]
    var zoomed = false
    var minimized = false
    var chip: [Double]? = nil

    private enum CodingKeys: String, CodingKey {
        case id, url, title, host, pane, frame, zoomed, minimized, chip
        case hideAddressBar = "hide_address_bar"
    }

    init(
        id: String,
        url: String,
        title: String? = nil,
        host: HostId? = nil,
        pane: UInt64? = nil,
        hideAddressBar: Bool = false,
        frame: [Double],
        zoomed: Bool = false,
        minimized: Bool = false,
        chip: [Double]? = nil
    ) {
        self.id = id
        self.url = url
        self.title = title
        self.host = host
        self.pane = pane
        self.hideAddressBar = hideAddressBar
        self.frame = frame
        self.zoomed = zoomed
        self.minimized = minimized
        self.chip = chip
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        url = try c.decode(String.self, forKey: .url)
        title = try c.decodeIfPresent(String.self, forKey: .title)
        host = try c.decodeIfPresent(String.self, forKey: .host)
        pane = try c.decodeIfPresent(UInt64.self, forKey: .pane)
        hideAddressBar = try c.decodeIfPresent(Bool.self, forKey: .hideAddressBar) ?? false
        frame = try c.decode([Double].self, forKey: .frame)
        zoomed = try c.decodeIfPresent(Bool.self, forKey: .zoomed) ?? false
        minimized = try c.decodeIfPresent(Bool.self, forKey: .minimized) ?? false
        chip = try c.decodeIfPresent([Double].self, forKey: .chip).flatMap { $0.count == 2 ? $0 : nil }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(url, forKey: .url)
        try c.encodeIfPresent(title, forKey: .title)
        try c.encodeIfPresent(host, forKey: .host)
        try c.encodeIfPresent(pane, forKey: .pane)
        if hideAddressBar { try c.encode(true, forKey: .hideAddressBar) }
        try c.encode(frame, forKey: .frame)
        if zoomed { try c.encode(true, forKey: .zoomed) }
        if minimized { try c.encode(true, forKey: .minimized) }
        if let chip { try c.encode(chip, forKey: .chip) }
    }

    var spec: BrowserSurfaceSpec {
        BrowserSurfaceSpec(
            id: id,
            url: url,
            title: title,
            host: host,
            pane: pane,
            hideAddressBar: hideAddressBar
        )
    }

    var effectiveHost: HostId { host ?? localHost }
}

/// `thurm_proto::FloatingPluginBlock`: a full-pane plugin block surface floating above `root`.
struct FloatingPluginBlock: Codable, Equatable, Sendable {
    var id: String
    var plugin: String
    var kind: String
    var title: String
    var icon: String? = nil
    var host: HostId? = nil
    var pane: UInt64? = nil
    /// `[x, y, width, height]` as fractions of the tab's area, from its top left corner.
    var frame: [Double]
    var zoomed = false
    var minimized = false
    var chip: [Double]? = nil

    private enum CodingKeys: String, CodingKey {
        case id, plugin, kind, title, icon, host, pane, frame, zoomed, minimized, chip
    }

    init(
        id: String,
        plugin: String,
        kind: String,
        title: String,
        icon: String? = nil,
        host: HostId? = nil,
        pane: UInt64? = nil,
        frame: [Double],
        zoomed: Bool = false,
        minimized: Bool = false,
        chip: [Double]? = nil
    ) {
        self.id = id
        self.plugin = plugin
        self.kind = kind
        self.title = title
        self.icon = icon
        self.host = host
        self.pane = pane
        self.frame = frame
        self.zoomed = zoomed
        self.minimized = minimized
        self.chip = chip
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        plugin = try c.decode(String.self, forKey: .plugin)
        kind = try c.decode(String.self, forKey: .kind)
        title = try c.decodeIfPresent(String.self, forKey: .title) ?? kind
        icon = try c.decodeIfPresent(String.self, forKey: .icon)
        host = try c.decodeIfPresent(String.self, forKey: .host)
        pane = try c.decodeIfPresent(UInt64.self, forKey: .pane)
        frame = try c.decode([Double].self, forKey: .frame)
        zoomed = try c.decodeIfPresent(Bool.self, forKey: .zoomed) ?? false
        minimized = try c.decodeIfPresent(Bool.self, forKey: .minimized) ?? false
        chip = try c.decodeIfPresent([Double].self, forKey: .chip).flatMap { $0.count == 2 ? $0 : nil }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(plugin, forKey: .plugin)
        try c.encode(kind, forKey: .kind)
        try c.encode(title, forKey: .title)
        try c.encodeIfPresent(icon, forKey: .icon)
        if let host, host != localHost {
            try c.encode(host, forKey: .host)
        }
        try c.encodeIfPresent(pane, forKey: .pane)
        try c.encode(frame, forKey: .frame)
        if zoomed { try c.encode(true, forKey: .zoomed) }
        if minimized { try c.encode(true, forKey: .minimized) }
        if let chip { try c.encode(chip, forKey: .chip) }
    }

    var spec: PluginBlockSpec {
        PluginBlockSpec(id: id, plugin: plugin, kind: kind, title: title, icon: icon, host: host, pane: pane)
    }

    var effectiveHost: HostId { host ?? localHost }
    var key: PluginBlockKey { PluginBlockKey(host: host, id: id) }
}

/// Identifies a floating card in `TabLayout.floatingOrder` (back to front).
/// Matches Rust `thurm_proto::layout::FloatingSurfaceRef`.
enum FloatingSurfaceRef: Codable, Equatable, Hashable, Sendable {
    case pane(PaneKey)
    case browser(String)
    case pluginBlock(PluginBlockKey)

    private enum CodingKeys: String, CodingKey {
        case type, id, host
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let type = try c.decode(String.self, forKey: .type)
        switch type {
        case "pane":
            let id = try c.decode(UInt64.self, forKey: .id)
            let host = try c.decodeIfPresent(String.self, forKey: .host)
            self = .pane(PaneKey(host ?? localHost, id))
        case "browser":
            let id = try c.decode(String.self, forKey: .id)
            self = .browser(id)
        case "plugin_block":
            let id = try c.decode(String.self, forKey: .id)
            let host = try c.decodeIfPresent(String.self, forKey: .host)
            self = .pluginBlock(PluginBlockKey(host: host, id: id))
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .type,
                in: c,
                debugDescription: "unknown floating surface ref type: \(type)"
            )
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .pane(let key):
            try c.encode("pane", forKey: .type)
            try c.encode(key.id, forKey: .id)
            if key.host != localHost {
                try c.encode(key.host, forKey: .host)
            }
        case .browser(let id):
            try c.encode("browser", forKey: .type)
            try c.encode(id, forKey: .id)
        case .pluginBlock(let key):
            try c.encode("plugin_block", forKey: .type)
            try c.encode(key.id, forKey: .id)
            if let host = key.host, host != localHost {
                try c.encode(host, forKey: .host)
            }
        }
    }

    var surfaceKey: SurfaceKey {
        switch self {
        case .pane(let k): return .pane(k)
        case .browser(let id): return .browser(id)
        case .pluginBlock(let k): return .pluginBlock(k)
        }
    }
}

struct TabLayout: Codable, Equatable, Sendable {
    var title: String?
    var root: LayoutNode
    /// A pane id of `root` or of a floating pane (a tab's panes share one host).
    var focused: UInt64
    /// A pane id of `root`.
    var zoomed: UInt64?
    /// A handoff tab: the handoff's id (see `thurm handoff`).
    var handoff: String? = nil
    /// The agent wall: the tabs its agents came from (see AgentWall.swift).
    var wall: [WallOrigin]? = nil
    /// Panes floating above `root`, back to front (see FloatingPanes.swift). Nil rather than
    /// empty, so a tab without them is stored as before.
    var floating: [FloatingPane]? = nil
    /// Browser surfaces floating above `root`, back to front.
    var floatingBrowsers: [FloatingBrowser]? = nil
    /// Plugin block surfaces floating above `root`, back to front.
    var floatingPluginBlocks: [FloatingPluginBlock]? = nil
    /// Optional back-to-front stacking order across floating panes, browsers, and plugin blocks.
    var floatingOrder: [FloatingSurfaceRef]? = nil
    /// The floating panes are hidden (their programs keep running); nil when shown.
    var floatingHidden: Bool? = nil
    /// When set, names the focused browser surface in this tab (takes precedence over `focused`).
    var focusedBrowser: String? = nil
    /// Browser surface of `root` shown zoomed within the tab.
    var zoomedBrowser: String? = nil
    /// When set, names the focused plugin block surface in this tab.
    var focusedPluginBlock: String? = nil
    /// Optional host qualifier for `focusedPluginBlock` (`nil` = local or legacy layout).
    var focusedPluginBlockHost: String? = nil
    /// Plugin block surface of `root` shown zoomed within the tab.
    var zoomedPluginBlock: String? = nil
    /// Optional host qualifier for `zoomedPluginBlock` (`nil` = local or legacy layout).
    var zoomedPluginBlockHost: String? = nil
    var pinned: Bool? = nil
    var muted: Bool? = nil
    var unread: Bool? = nil

    private enum CodingKeys: String, CodingKey {
        case title, root, focused, zoomed, handoff, wall, floating, pinned, muted, unread
        case floatingBrowsers = "floating_browsers"
        case floatingPluginBlocks = "floating_plugin_blocks"
        case floatingOrder = "floating_order"
        case floatingHidden = "floating_hidden"
        case focusedBrowser = "focused_browser"
        case zoomedBrowser = "zoomed_browser"
        case focusedPluginBlock = "focused_plugin_block"
        case focusedPluginBlockHost = "focused_plugin_block_host"
        case zoomedPluginBlock = "zoomed_plugin_block"
        case zoomedPluginBlockHost = "zoomed_plugin_block_host"
    }

    /// The tab's panes: those of `root`, then the floating ones.
    var panes: [PaneKey] {
        root.panes + (floating ?? []).map(\.pane)
    }

    /// All browser surfaces in this tab (`root`, then `floatingBrowsers`).
    var allBrowsers: [BrowserSurfaceSpec] {
        root.browsers + (floatingBrowsers ?? []).map(\.spec)
    }

    mutating func updateBrowserSpec(_ spec: BrowserSurfaceSpec, matchingHost: HostId? = nil) -> Bool {
        let expectedHost = matchingHost ?? spec.effectiveHost
        var changed = false
        let updatedRoot = root.updatingBrowser(spec, matchingHost: expectedHost)
        if updatedRoot != root {
            root = updatedRoot
            changed = true
        }
        if var floating = floatingBrowsers {
            var floatingChanged = false
            for i in floating.indices
            where floating[i].id == spec.id && floating[i].effectiveHost == expectedHost {
                let next = FloatingBrowser(
                    id: spec.id,
                    url: spec.url,
                    title: spec.title,
                    host: spec.host,
                    pane: spec.pane,
                    hideAddressBar: spec.hideAddressBar,
                    frame: floating[i].frame,
                    zoomed: floating[i].zoomed,
                    minimized: floating[i].minimized,
                    chip: floating[i].chip
                )
                if floating[i] != next {
                    floating[i] = next
                    floatingChanged = true
                }
            }
            if floatingChanged {
                floatingBrowsers = floating
                changed = true
            }
        }
        return changed
    }

    /// All browser surface IDs in this tab.
    var browserIDs: [String] {
        allBrowsers.map(\.id)
    }

    /// All plugin block surfaces in this tab (`root`, then `floatingPluginBlocks`).
    var allPluginBlocks: [PluginBlockSpec] {
        root.pluginBlocks + (floatingPluginBlocks ?? []).map(\.spec)
    }

    /// All plugin block surface IDs in this tab.
    var pluginBlockIDs: [String] {
        allPluginBlocks.map(\.id)
    }

    /// All surfaces in this tab (tiled + floating panes + floating browsers + floating plugin blocks).
    var surfaces: [SurfaceKey] {
        root.surfaces
            + (floating ?? []).map { .pane($0.pane) }
            + (floatingBrowsers ?? []).map { .browser($0.id) }
            + (floatingPluginBlocks ?? []).map { .pluginBlock($0.key) }
    }

    /// The panes that `focused` and `zoomed` name.
    var focusedKey: PaneKey {
        let panes = panes
        return panes.first { $0.id == focused } ?? panes.first ?? .local(focused)
    }

    var zoomedKey: PaneKey? {
        zoomed.flatMap { z in root.panes.first { $0.id == z } }
    }

    var focusedSurface: SurfaceKey {
        if let fpb = focusedPluginBlock {
            let match: PluginBlockSpec?
            if let host = focusedPluginBlockHost {
                let target = PluginBlockKey(host: host, id: fpb)
                match = allPluginBlocks.first(where: { $0.key == target })
            } else {
                match = allPluginBlocks.first(where: { $0.id == fpb && $0.effectiveHost == localHost })
                    ?? allPluginBlocks.first(where: { $0.id == fpb })
            }
            if let spec = match {
                return .pluginBlock(spec.key)
            }
        }
        if let fb = focusedBrowser, browserIDs.contains(fb) {
            return .browser(fb)
        }
        return .pane(focusedKey)
    }

    var zoomedSurface: SurfaceKey? {
        if let zpb = zoomedPluginBlock {
            let match: PluginBlockSpec?
            if let host = zoomedPluginBlockHost {
                let target = PluginBlockKey(host: host, id: zpb)
                match = root.pluginBlocks.first(where: { $0.key == target })
            } else {
                match = root.pluginBlocks.first(where: { $0.id == zpb && $0.effectiveHost == localHost })
                    ?? root.pluginBlocks.first(where: { $0.id == zpb })
            }
            if let spec = match {
                return .pluginBlock(spec.key)
            }
        }
        if let zb = zoomedBrowser, root.browserIDs.contains(zb) {
            return .browser(zb)
        }
        return zoomedKey.map { .pane($0) }
    }

    func sanitizingBrowsers() -> TabLayout? {
        var tab = self
        var validFloatingBrowsers: [FloatingBrowser] = (tab.floatingBrowsers ?? []).compactMap { fb in
            guard BrowserURLValidator.isValidBrowserID(fb.id),
                  let normalized = BrowserURLValidator.validate(fb.url),
                  fb.frame.count == 4,
                  fb.frame.allSatisfy(\.isFinite),
                  fb.frame[2] > 0, fb.frame[3] > 0,
                  (fb.chip.map { $0.count == 2 && $0.allSatisfy(\.isFinite) } ?? true) else {
                return nil
            }
            var copy = fb
            copy.url = normalized
            return copy
        }
        var validFloatingBlocks: [FloatingPluginBlock] = (tab.floatingPluginBlocks ?? []).filter { fp in
            !fp.id.isEmpty && !fp.plugin.isEmpty && !fp.kind.isEmpty
                && fp.frame.count == 4
                && fp.frame.allSatisfy({ $0.isFinite && (0.0...1.0).contains($0) })
                && fp.frame[2] > 0 && fp.frame[3] > 0
                && (fp.chip.map { $0.count == 2 && $0.allSatisfy({ $0.isFinite && (0.0...1.0).contains($0) }) } ?? true)
        }
        var floatingPanes = tab.floating ?? []
        let sanitizedRoot = tab.root.sanitizingBrowsers()
            ?? floatingPanes.popLast().map { .pane($0.pane) }
            ?? validFloatingBrowsers.popLast().map { .browser($0.spec) }
            ?? validFloatingBlocks.popLast().map { .pluginBlock($0.spec) }
        guard let root = sanitizedRoot else { return nil }

        let tiledPanes = root.panes.map(\.id)
        if !tiledPanes.contains(tab.focused) && !floatingPanes.contains(where: { $0.pane.id == tab.focused }) {
            tab.focused = tiledPanes.first ?? floatingPanes.first?.pane.id ?? 0
        }
        if let z = tab.zoomed, !tiledPanes.contains(z) { tab.zoomed = nil }

        let allBIDs = Set(root.browserIDs + validFloatingBrowsers.map(\.id))
        if let fb = tab.focusedBrowser, !allBIDs.contains(fb) { tab.focusedBrowser = nil }
        if let zb = tab.zoomedBrowser, !root.browserIDs.contains(zb) { tab.zoomedBrowser = nil }

        let allBlockKeys = Set(root.pluginBlocks.map(\.key) + validFloatingBlocks.map(\.key))
        let tiledBlockKeys = Set(root.pluginBlocks.map(\.key))
        if let fpb = tab.focusedPluginBlock {
            if let host = tab.focusedPluginBlockHost {
                if !allBlockKeys.contains(PluginBlockKey(host: host, id: fpb)) {
                    tab.focusedPluginBlock = nil
                    tab.focusedPluginBlockHost = nil
                }
            } else if !allBlockKeys.contains(where: { $0.id == fpb }) {
                tab.focusedPluginBlock = nil
            }
        } else {
            tab.focusedPluginBlockHost = nil
        }
        if let zpb = tab.zoomedPluginBlock {
            if let host = tab.zoomedPluginBlockHost {
                if !tiledBlockKeys.contains(PluginBlockKey(host: host, id: zpb)) {
                    tab.zoomedPluginBlock = nil
                    tab.zoomedPluginBlockHost = nil
                }
            } else if !tiledBlockKeys.contains(where: { $0.id == zpb }) {
                tab.zoomedPluginBlock = nil
            }
        } else {
            tab.zoomedPluginBlockHost = nil
        }

        let survivingFloatingKeys = Set(
            floatingPanes.map { SurfaceKey.pane($0.pane) }
                + validFloatingBrowsers.map { SurfaceKey.browser($0.id) }
                + validFloatingBlocks.map { SurfaceKey.pluginBlock($0.key) }
        )
        let filteredOrder = tab.floatingOrder?.filter { survivingFloatingKeys.contains($0.surfaceKey) }
        tab.floatingOrder = (filteredOrder?.isEmpty == false) ? filteredOrder : nil
        tab.root = root
        tab.floating = floatingPanes.isEmpty ? nil : floatingPanes
        tab.floatingBrowsers = validFloatingBrowsers.isEmpty ? nil : validFloatingBrowsers
        tab.floatingPluginBlocks = validFloatingBlocks.isEmpty ? nil : validFloatingBlocks
        if floatingPanes.isEmpty && validFloatingBrowsers.isEmpty && validFloatingBlocks.isEmpty {
            tab.floatingHidden = nil
        }
        tab.wall = tab.wall.map { origins in
            origins.compactMap { o in
                o.tab.sanitizingBrowsers().map { WallOrigin(index: o.index, after: o.after, tab: $0) }
            }
        }
        return tab
    }
}

/// `thurm_proto::FloatingPane`: a pane lifted out of a tab's splits, shown as a card above them.
struct FloatingPane: Codable, Equatable, Sendable {
    var pane: PaneKey
    /// `[x, y, width, height]` as fractions of the tab's area, from its top left corner.
    var frame: [Double]
    /// Shown over the whole tab.
    var zoomed = false
    /// Its terminal's size, for a card placed in cells: the card keeps it whatever the tab's size
    /// (only its position follows `frame`), stored as `[cols, rows]`.
    var cells: CardCells? = nil
    var minimized = false
    /// `[x, y]`: where its chip sits while minimized, dragged out of the row of chips: the chip's
    /// top left corner as fractions of the tab's area. `nil` in the row.
    var chip: [Double]? = nil

    private enum CodingKeys: String, CodingKey {
        case id, host, frame, zoomed, cells, minimized, chip
    }

    init(pane: PaneKey, frame: [Double], zoomed: Bool = false, cells: CardCells? = nil, minimized: Bool = false,
         chip: [Double]? = nil) {
        self.pane = pane
        self.frame = frame
        self.zoomed = zoomed
        self.cells = cells
        self.minimized = minimized
        self.chip = chip
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let host = try c.decodeIfPresent(String.self, forKey: .host) ?? localHost
        pane = PaneKey(host, try c.decode(UInt64.self, forKey: .id))
        frame = try c.decode([Double].self, forKey: .frame)
        zoomed = try c.decodeIfPresent(Bool.self, forKey: .zoomed) ?? false
        cells = try c.decodeIfPresent([Int].self, forKey: .cells).flatMap(CardCells.init(array:))
        minimized = try c.decodeIfPresent(Bool.self, forKey: .minimized) ?? false
        chip = try c.decodeIfPresent([Double].self, forKey: .chip).flatMap { $0.count == 2 ? $0 : nil }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(pane.id, forKey: .id)
        if pane.isRemote { try c.encode(pane.host, forKey: .host) }
        try c.encode(frame, forKey: .frame)
        if zoomed { try c.encode(true, forKey: .zoomed) }
        if let cells { try c.encode([cells.cols, cells.rows], forKey: .cells) }
        if minimized { try c.encode(true, forKey: .minimized) }
        if let chip { try c.encode(chip, forKey: .chip) }
    }
}

/// A card's terminal size in cells: at least 2 columns (the terminal's least) by 1 row.
struct CardCells: Equatable, Sendable {
    var cols: Int
    var rows: Int

    init?(cols: Int, rows: Int) {
        guard cols >= 2, rows >= 1 else { return nil }
        self.cols = cols
        self.rows = rows
    }

    init?(array: [Int]) {
        guard array.count == 2 else { return nil }
        self.init(cols: array[0], rows: array[1])
    }
}

/// `thurm_proto::FloatPlace`: where a floating pane goes.
enum FloatPlace: Equatable, Sendable {
    /// Fractions of the tab's area, from its top left corner.
    case fraction(CGRect)
    /// A terminal of `size`, its first cell (`col`, `row`) cells from `anchor`'s.
    case cells(anchor: UInt64, col: Int, row: Int, size: CardCells)

    /// From serde's JSON: `{"Fraction":[x,y,w,h]}` or `{"Cells":{"anchor":…}}`.
    init?(json: Any?) {
        guard let v = JSON.variant(json) else { return nil }
        switch v.name {
        case "Fraction":
            guard let a = v.payload as? [Any], a.count == 4 else { return nil }
            let f = a.compactMap { clamped($0, 0, 1) }
            guard f.count == 4, f[2] > 0, f[3] > 0 else { return nil }
            self = .fraction(CGRect(x: f[0], y: f[1], width: f[2], height: f[3]))
        case "Cells":
            guard let d = v.payload as? [String: Any], let anchor = jsonUInt64(d["anchor"]),
                  let col = jsonInt(d["col"]), let row = jsonInt(d["row"]),
                  let cols = jsonInt(d["cols"]), let rows = jsonInt(d["rows"]),
                  let size = CardCells(cols: cols, rows: rows) else { return nil }
            self = .cells(anchor: anchor, col: col, row: row, size: size)
        default:
            return nil
        }
    }
}

/// `thurm_proto::WallOrigin`: a tab the agent wall took agents from, its place among the
/// window's tabs and how it looked.
struct WallOrigin: Codable, Equatable, Sendable {
    var index: Int
    /// A pane of the tab before it (nil: it was the first), which places it among tabs opened
    /// since; `index` when that pane is gone.
    var after: UInt64? = nil
    var tab: TabLayout
}

struct WindowLayout: Codable, Equatable, Sendable {
    var frame: [Double]?
    var tabs: [TabLayout]
    var selectedTab: Int
    var fullscreen: Bool
    /// The workspace the window shows (0 = none yet).
    var workspace: UInt64 = 0

    private enum CodingKeys: String, CodingKey {
        case frame, tabs
        case selectedTab = "selected_tab"
        case fullscreen, workspace
    }

    init(frame: [Double]?, tabs: [TabLayout], selectedTab: Int, fullscreen: Bool, workspace: UInt64 = 0) {
        self.frame = frame
        self.tabs = tabs
        self.selectedTab = selectedTab
        self.fullscreen = fullscreen
        self.workspace = workspace
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        frame = try c.decodeIfPresent([Double].self, forKey: .frame)
        tabs = try c.decodeIfPresent([TabLayout].self, forKey: .tabs) ?? []
        selectedTab = try c.decodeIfPresent(Int.self, forKey: .selectedTab) ?? 0
        fullscreen = try c.decodeIfPresent(Bool.self, forKey: .fullscreen) ?? false
        workspace = try c.decodeIfPresent(UInt64.self, forKey: .workspace) ?? 0
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        if let frame = frame {
            try c.encode(frame, forKey: .frame)
        } else {
            try c.encodeNil(forKey: .frame)
        }
        try c.encode(tabs, forKey: .tabs)
        try c.encode(selectedTab, forKey: .selectedTab)
        try c.encode(fullscreen, forKey: .fullscreen)
        try c.encode(workspace, forKey: .workspace)
    }
}

/// `thurm_proto::Workspace`: tabs are only stored here while no window shows it.
struct WorkspaceLayout: Codable, Equatable, Sendable {
    var id: UInt64
    var name: String
    var lastActive: UInt64
    var tabs: [TabLayout]
    var selectedTab: Int
    /// A remote workspace's host (nil: this Mac's).
    var host: String? = nil

    private enum CodingKeys: String, CodingKey {
        case id, name, tabs, host
        case lastActive = "last_active"
        case selectedTab = "selected_tab"
    }

    init(id: UInt64, name: String, lastActive: UInt64, tabs: [TabLayout], selectedTab: Int, host: String? = nil) {
        self.id = id
        self.name = name
        self.lastActive = lastActive
        self.tabs = tabs
        self.selectedTab = selectedTab
        self.host = host
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(UInt64.self, forKey: .id)
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? ""
        lastActive = try c.decodeIfPresent(UInt64.self, forKey: .lastActive) ?? 0
        tabs = try c.decodeIfPresent([TabLayout].self, forKey: .tabs) ?? []
        selectedTab = try c.decodeIfPresent(Int.self, forKey: .selectedTab) ?? 0
        host = try c.decodeIfPresent(String.self, forKey: .host)
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encode(name, forKey: .name)
        try c.encode(lastActive, forKey: .lastActive)
        try c.encode(tabs, forKey: .tabs)
        try c.encode(selectedTab, forKey: .selectedTab)
        try c.encodeIfPresent(host, forKey: .host)
    }
}

/// Same semantics as `retain_tabs` on the Rust side.
func retainTabs(
    _ tabs: [TabLayout],
    retainingBrowsers keepBrowser: (String) -> Bool = { _ in true },
    retainingPluginBlocks keepPluginBlock: (PluginBlockSpec) -> Bool = { _ in true },
    _ keep: (PaneKey) -> Bool
) -> [TabLayout] {
    tabs.compactMap { tab in
        var tab = tab
        var floating = (tab.floating ?? []).filter { keep($0.pane) }
        var floatingBrowsers = (tab.floatingBrowsers ?? []).filter { keepBrowser($0.id) }
        var floatingPluginBlocks = (tab.floatingPluginBlocks ?? []).filter { keepPluginBlock($0.spec) }
        // The splits gone, the frontmost floating pane (or floating browser / plugin block) takes their place.
        guard let root = tab.root.retaining(retainingBrowsers: keepBrowser, retainingPluginBlocks: keepPluginBlock, keep)
            ?? floating.popLast().map({ .pane($0.pane) })
            ?? floatingBrowsers.popLast().map({ .browser($0.spec) })
            ?? floatingPluginBlocks.popLast().map({ .pluginBlock($0.spec) })
        else { return nil }
        let ids = root.panes.map(\.id)
        if !ids.contains(tab.focused), !floating.contains(where: { $0.pane.id == tab.focused }) {
            tab.focused = ids.first ?? floating.first?.pane.id ?? 0
        }
        if let z = tab.zoomed, !ids.contains(z) { tab.zoomed = nil }
        let browserIDs = Set(root.browserIDs + floatingBrowsers.map(\.id))
        if let fb = tab.focusedBrowser, !browserIDs.contains(fb) { tab.focusedBrowser = nil }
        if let zb = tab.zoomedBrowser, !root.browserIDs.contains(zb) { tab.zoomedBrowser = nil }
        let blockIDs = Set(root.pluginBlockIDs + floatingPluginBlocks.map(\.id))
        if let fpb = tab.focusedPluginBlock, !blockIDs.contains(fpb) { tab.focusedPluginBlock = nil }
        if let zpb = tab.zoomedPluginBlock, !root.pluginBlockIDs.contains(zpb) { tab.zoomedPluginBlock = nil }
        tab.root = root
        tab.floating = floating.isEmpty ? nil : floating
        tab.floatingBrowsers = floatingBrowsers.isEmpty ? nil : floatingBrowsers
        tab.floatingPluginBlocks = floatingPluginBlocks.isEmpty ? nil : floatingPluginBlocks
        if floating.isEmpty && floatingBrowsers.isEmpty && floatingPluginBlocks.isEmpty { tab.floatingHidden = nil }
        tab.wall = tab.wall.map { origins in
            origins.compactMap { o in
                retainTabs([o.tab], retainingBrowsers: keepBrowser, retainingPluginBlocks: keepPluginBlock, keep).first.map {
                    WallOrigin(index: o.index, after: o.after, tab: $0)
                }
            }
        }
        return tab
    }
}

struct Layout: Codable, Equatable, Sendable {
    var windows: [WindowLayout]
    var workspaces: [WorkspaceLayout] = []
    /// The quick terminal's tab (see QuickTerminal.swift).
    var quick: TabLayout?

    private enum CodingKeys: String, CodingKey {
        case windows, workspaces, quick
    }

    init(windows: [WindowLayout], workspaces: [WorkspaceLayout] = [], quick: TabLayout? = nil) {
        self.windows = windows
        self.workspaces = workspaces
        self.quick = quick
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        windows = try c.decodeIfPresent([WindowLayout].self, forKey: .windows) ?? []
        workspaces = try c.decodeIfPresent([WorkspaceLayout].self, forKey: .workspaces) ?? []
        quick = try c.decodeIfPresent(TabLayout.self, forKey: .quick)
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(windows, forKey: .windows)
        try c.encode(workspaces, forKey: .workspaces)
        try c.encodeIfPresent(quick, forKey: .quick)
    }

    var panes: [PaneKey] {
        (windows.flatMap { $0.tabs } + workspaces.flatMap { $0.tabs } + (quick.map { [$0] } ?? []))
            .flatMap { $0.panes }
    }

    var allBrowsers: [BrowserSurfaceSpec] {
        (windows.flatMap { $0.tabs } + workspaces.flatMap { $0.tabs } + (quick.map { [$0] } ?? []))
            .flatMap { $0.allBrowsers }
    }

    mutating func sanitizeBrowsers() {
        for wi in windows.indices {
            windows[wi].tabs = windows[wi].tabs.compactMap { $0.sanitizingBrowsers() }
            if windows[wi].selectedTab >= windows[wi].tabs.count {
                windows[wi].selectedTab = max(0, windows[wi].tabs.count - 1)
            }
        }
        windows.removeAll { $0.tabs.isEmpty }
        for i in workspaces.indices {
            workspaces[i].tabs = workspaces[i].tabs.compactMap { $0.sanitizingBrowsers() }
            if workspaces[i].selectedTab >= workspaces[i].tabs.count {
                workspaces[i].selectedTab = max(0, workspaces[i].tabs.count - 1)
            }
        }
        let shown = Set(windows.map { $0.workspace })
        workspaces.removeAll { $0.tabs.isEmpty && !shown.contains($0.id) }
        quick = quick?.sanitizingBrowsers()
    }

    /// Same semantics as `Layout::retain_panes` on the Rust side (which only sees its own).
    mutating func retainPanes(_ keep: (PaneKey) -> Bool) {
        for wi in windows.indices {
            windows[wi].tabs = retainTabs(windows[wi].tabs, keep)
            if windows[wi].selectedTab >= windows[wi].tabs.count {
                windows[wi].selectedTab = max(0, windows[wi].tabs.count - 1)
            }
        }
        windows.removeAll { $0.tabs.isEmpty }
        for i in workspaces.indices {
            workspaces[i].tabs = retainTabs(workspaces[i].tabs, keep)
            if workspaces[i].selectedTab >= workspaces[i].tabs.count {
                workspaces[i].selectedTab = max(0, workspaces[i].tabs.count - 1)
            }
        }
        let shown = Set(windows.map { $0.workspace })
        workspaces.removeAll { $0.tabs.isEmpty && !shown.contains($0.id) }
        quick = retainTabs(quick.map { [$0] } ?? [], keep).first
    }

    func jsonString() -> String? {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        guard let data = try? encoder.encode(self) else { return nil }
        return String(data: data, encoding: .utf8)
    }

    static func from(json: String) -> Layout? {
        guard let data = json.data(using: .utf8) else { return nil }
        do {
            return try JSONDecoder().decode(Layout.self, from: data)
        } catch {
            tlog("could not decode stored layout: \(error)")
            return nil
        }
    }
}

// MARK: - Semantic Command Blocks (OSC 133 / 633)

/// `config.terminal.command_blocks_gutter`: when command block left gutter rails render.
enum CommandBlockGutterMode: String, Sendable {
    case quiet, always, off
}

/// `config.terminal.command_blocks_sticky_header`: when the sticky command header docks at the top edge.
enum CommandBlockStickyHeaderMode: String, Sendable {
    case scrollback, always, off
}

enum CommandBlockPhase: String, Codable, Equatable, Sendable {
    case prompt
    case running
    case finished
}

struct CommandBlockInfo: Codable, Equatable, Sendable, Identifiable {
    let id: UInt64
    let daemonId: UInt64?
    let phase: CommandBlockPhase
    let command: String
    let exitCode: Int32?
    let durationMs: UInt64?
    let folded: Bool
    let totalOutputLines: UInt32
    let hiddenOutputLines: UInt32
    let promptAbsRow: Int
    let commandAbsRow: Int
    let outputAbsRow: Int
    let endAbsRow: Int
    let viewportPromptRow: Int?
    let viewportEndRow: Int?

    enum CodingKeys: String, CodingKey {
        case id, phase, command, folded
        case daemonId = "daemon_id"
        case exitCode = "exit_code"
        case durationMs = "duration_ms"
        case totalOutputLines = "total_output_lines"
        case hiddenOutputLines = "hidden_output_lines"
        case promptAbsRow = "prompt_abs_row"
        case commandAbsRow = "command_abs_row"
        case outputAbsRow = "output_abs_row"
        case endAbsRow = "end_abs_row"
        case viewportPromptRow = "viewport_prompt_row"
        case viewportEndRow = "viewport_end_row"
    }

    init(
        id: UInt64,
        daemonId: UInt64? = nil,
        phase: CommandBlockPhase,
        command: String = "",
        exitCode: Int32? = nil,
        durationMs: UInt64? = nil,
        folded: Bool = false,
        totalOutputLines: UInt32 = 0,
        hiddenOutputLines: UInt32 = 0,
        promptAbsRow: Int = 0,
        commandAbsRow: Int = 0,
        outputAbsRow: Int = 0,
        endAbsRow: Int = 0,
        viewportPromptRow: Int? = nil,
        viewportEndRow: Int? = nil
    ) {
        self.id = id
        self.daemonId = daemonId
        self.phase = phase
        self.command = command
        self.exitCode = exitCode
        self.durationMs = durationMs
        self.folded = folded
        self.totalOutputLines = totalOutputLines
        self.hiddenOutputLines = hiddenOutputLines
        self.promptAbsRow = promptAbsRow
        self.commandAbsRow = commandAbsRow
        self.outputAbsRow = outputAbsRow
        self.endAbsRow = endAbsRow
        self.viewportPromptRow = viewportPromptRow
        self.viewportEndRow = viewportEndRow
    }
}

struct CommandBlockFailureContext: Codable, Equatable, Sendable {
    let id: UInt64
    let command: String
    let exitCode: Int32?
    let durationMs: UInt64?
    let cwd: String?
    let outputTail: String
    let truncated: Bool

    enum CodingKeys: String, CodingKey {
        case id, command, cwd, truncated
        case exitCode = "exit_code"
        case durationMs = "duration_ms"
        case outputTail = "output_tail"
    }

    init(
        id: UInt64,
        command: String,
        exitCode: Int32? = nil,
        durationMs: UInt64? = nil,
        cwd: String? = nil,
        outputTail: String = "",
        truncated: Bool = false
    ) {
        self.id = id
        self.command = command
        self.exitCode = exitCode
        self.durationMs = durationMs
        self.cwd = cwd
        self.outputTail = outputTail
        self.truncated = truncated
    }
}

enum CommandBlockDurationFormatter {
    /// Minimum duration (ms) before a successful command surfaces a duration badge,
    /// keeping trivial instant commands/prompts uncluttered. Failed commands (`exitCode != 0`)
    /// always surface their status badge regardless of duration.
    static let minimumDisplayMilliseconds: UInt64 = 100

    static func shouldShowBadge(phase: CommandBlockPhase, exitCode: Int32?, durationMs: UInt64?) -> Bool {
        guard phase == .finished else { return false }
        if let exitCode, exitCode != 0 { return true }
        guard let durationMs else { return false }
        return durationMs >= minimumDisplayMilliseconds
    }

    static func format(milliseconds ms: UInt64) -> String {
        if ms < 10 {
            return "<10ms"
        }
        if ms < 1000 {
            return "\(ms)ms"
        }
        if ms < 60_000 {
            let tenths = (ms + 50) / 100
            if tenths >= 600 {
                return "1m 00s"
            }
            return "\(tenths / 10).\(tenths % 10)s"
        }
        let totalSeconds = ms / 1000
        if totalSeconds < 3600 {
            return String(format: "%dm %02ds", totalSeconds / 60, totalSeconds % 60)
        }
        return String(format: "%dh %02dm", totalSeconds / 3600, (totalSeconds % 3600) / 60)
    }

    /// Formats the compact badge label for a finished command block, or `nil` when trivial.
    static func badgeText(phase: CommandBlockPhase, exitCode: Int32?, durationMs: UInt64?) -> String? {
        guard shouldShowBadge(phase: phase, exitCode: exitCode, durationMs: durationMs) else {
            return nil
        }
        if let exitCode, exitCode != 0 {
            if let durationMs, durationMs >= minimumDisplayMilliseconds {
                return "✗ \(exitCode) · \(format(milliseconds: durationMs))"
            }
            return "✗ \(exitCode)"
        }
        guard let durationMs else { return nil }
        return format(milliseconds: durationMs)
    }

    static func badgeText(for block: CommandBlockInfo) -> String? {
        badgeText(phase: block.phase, exitCode: block.exitCode, durationMs: block.durationMs)
    }
}
