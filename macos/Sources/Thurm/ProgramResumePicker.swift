import AppKit

/// One Program Resume v2 record returned by `Response::ResumeRecordsV2` (`CAP_PROGRAM_RESUME_V2`).
struct ProgramResumeRecord: Equatable, Sendable {
    let pid: UInt32
    let processName: String
    let argv: [String]
    let cwd: String?
    let cwdFromReport: Bool
    let firstProcess: Bool
    let reportedAt: UInt64
    let chosen: Bool
    let trusted: Bool
    let rule: String?
    let untrustedReason: String?
    let detected: Bool
    let envKeys: [String]

    init(
        pid: UInt32,
        processName: String,
        argv: [String],
        cwd: String?,
        cwdFromReport: Bool,
        firstProcess: Bool,
        reportedAt: UInt64,
        chosen: Bool,
        trusted: Bool,
        rule: String?,
        untrustedReason: String?,
        detected: Bool,
        envKeys: [String]
    ) {
        self.pid = pid
        self.processName = processName
        self.argv = argv
        self.cwd = cwd
        self.cwdFromReport = cwdFromReport
        self.firstProcess = firstProcess
        self.reportedAt = reportedAt
        self.chosen = chosen
        self.trusted = trusted
        self.rule = rule
        self.untrustedReason = untrustedReason
        self.detected = detected
        self.envKeys = envKeys
    }

    init?(json: Any?) {
        guard let d = json as? [String: Any],
              let processName = jsonString(d["process_name"]),
              let rawArgv = d["argv"] as? [Any]
        else { return nil }
        var argv: [String] = []
        argv.reserveCapacity(rawArgv.count)
        for item in rawArgv {
            guard let s = item as? String else { return nil }
            argv.append(s)
        }
        let envKeys: [String]
        if let rawEnv = d["env_keys"] as? [Any] {
            envKeys = rawEnv.compactMap { $0 as? String }
        } else {
            envKeys = []
        }
        self.pid = ProgramResumeJSON.clampUInt32(d["pid"]) ?? 0
        self.processName = processName
        self.argv = argv
        self.cwd = jsonString(d["cwd"])
        self.cwdFromReport = jsonBool(d["cwd_from_report"]) ?? false
        self.firstProcess = jsonBool(d["first_process"]) ?? false
        self.reportedAt = ProgramResumeJSON.clampUInt64(d["reported_at"]) ?? 0
        self.chosen = jsonBool(d["chosen"]) ?? false
        self.trusted = jsonBool(d["trusted"]) ?? false
        self.rule = jsonString(d["rule"])
        self.untrustedReason = jsonString(d["untrusted_reason"])
        self.detected = jsonBool(d["detected"]) ?? false
        self.envKeys = envKeys
    }
}

/// Program Resume v2 records held by the daemon for one pane.
struct PaneProgramResumeRecords: Equatable, Sendable {
    let pane: PaneKey
    let records: [ProgramResumeRecord]

    init(pane: PaneKey, records: [ProgramResumeRecord]) {
        self.pane = pane
        self.records = records
    }

    init?(json: Any?, host: HostId = localHost) {
        guard let d = json as? [String: Any],
              let paneID = ProgramResumeJSON.clampUInt64(d["pane"]),
              let rawRecords = d["records"] as? [Any]
        else { return nil }
        self.pane = PaneKey(host, paneID)
        self.records = rawRecords.compactMap(ProgramResumeRecord.init(json:))
    }

    static func decodeList(from responseJSON: Any?, host: HostId = localHost) -> [PaneProgramResumeRecords]? {
        guard let root = responseJSON as? [String: Any],
              let list = root["ResumeRecordsV2"] as? [Any]
        else { return nil }
        return list.compactMap { PaneProgramResumeRecords(json: $0, host: host) }
    }
}

enum ProgramResumeJSON {
    static func clampUInt32(_ value: Any?) -> UInt32? {
        guard let num = value as? NSNumber else { return nil }
        if CFGetTypeID(num) == CFBooleanGetTypeID() { return nil }
        let d = num.doubleValue
        if d.isNaN || d <= 0 { return 0 }
        if d >= Double(UInt32.max) { return UInt32.max }
        return UInt32(clamping: num.int64Value)
    }

    static func clampUInt64(_ value: Any?) -> UInt64? {
        guard let num = value as? NSNumber else { return nil }
        if CFGetTypeID(num) == CFBooleanGetTypeID() { return nil }
        let d = num.doubleValue
        if d.isNaN || d <= 0 { return 0 }
        if d >= 18446744073709551616.0 { return UInt64.max }
        if d >= 9223372036854775808.0 { return num.uint64Value }
        return UInt64(clamping: num.int64Value)
    }
}

/// Scalar-safe display sanitization and shell command quoting for Program Resume records.
enum ProgramResumeDisplay {
    private static let rejectedShellCategories: Set<Unicode.GeneralCategory> = [
        .control, .format, .lineSeparator, .paragraphSeparator,
    ]

    static func isRejectedScalar(_ scalar: Unicode.Scalar) -> Bool {
        let v = scalar.value
        if v <= 0x1F || v == 0x7F || (0x80...0x9F).contains(v) {
            return true
        }
        if (0x202A...0x202E).contains(v) || (0x2066...0x2069).contains(v) || v == 0x200C || v == 0x200D {
            return true
        }
        return rejectedShellCategories.contains(scalar.properties.generalCategory)
    }

    private static func isSafeFishASCII(_ scalar: Unicode.Scalar) -> Bool {
        switch scalar.value {
        case 0x30...0x39, 0x41...0x5A, 0x61...0x7A, 0x2F, 0x2E, 0x5F, 0x2D:
            return true
        default:
            return false
        }
    }

    /// Strips control, format (bidi overrides, ZWJ/ZWNJ), and line/paragraph-separator scalars,
    /// replacing tabs and line breaks with spaces. Iterates `unicodeScalars` strictly.
    static func sanitized(_ s: String) -> String {
        var out = ""
        out.unicodeScalars.reserveCapacity(s.unicodeScalars.count)
        for scalar in s.unicodeScalars {
            if scalar == "\t" || scalar == "\n" || scalar == "\r" {
                out.unicodeScalars.append(" ")
            } else if isRejectedScalar(scalar) {
                continue
            } else {
                out.unicodeScalars.append(scalar)
            }
        }
        return out
    }

    /// Quotes `argv` for pasting into a shell, failing closed (`nil`) if `argv` is empty,
    /// `argv[0]` is invalid (`""`, `"-..."`, `"."`, `".."`), or any argument contains control,
    /// format, or line/paragraph-separator scalars.
    ///
    /// Uses `fish` single-quoting (`\` -> `\\`, `'` -> `\'`) ONLY when `shellPath`'s basename is
    /// `"fish"`. Otherwise (including `shellPath == nil`), delegates to
    /// `TerminalTextInputLogic.shellEscape` (backslash-escaping per `unicodeScalars`, safe in both
    /// POSIX shells and `fish`; never POSIX single-quoting).
    static func safeShellCommand(argv: [String], shellPath: String? = nil) -> String? {
        guard let program = argv.first, !program.isEmpty else { return nil }
        guard program.unicodeScalars.first != "-", program != ".", program != ".." else { return nil }
        for arg in argv {
            if arg.unicodeScalars.contains(where: isRejectedScalar) {
                return nil
            }
        }

        let isFish: Bool = {
            guard let shellPath, !shellPath.isEmpty else { return false }
            guard !shellPath.unicodeScalars.contains(where: isRejectedScalar) else { return false }
            return (shellPath as NSString).lastPathComponent == "fish"
        }()

        var parts: [String] = []
        parts.reserveCapacity(argv.count)
        for arg in argv {
            if arg.isEmpty {
                parts.append("''")
                continue
            }
            if isFish {
                if arg.unicodeScalars.allSatisfy(isSafeFishASCII) {
                    parts.append(arg)
                } else {
                    var quoted = "'"
                    for scalar in arg.unicodeScalars {
                        if scalar == "\\" || scalar == "'" {
                            quoted.unicodeScalars.append("\\")
                        }
                        quoted.unicodeScalars.append(scalar)
                    }
                    quoted.append("'")
                    parts.append(quoted)
                }
            } else {
                guard let escaped = TerminalTextInputLogic.shellEscape(arg) else { return nil }
                parts.append(escaped)
            }
        }
        return parts.joined(separator: " ")
    }

    static func canRunInPane(record: ProgramResumeRecord, info: PaneInfo?) -> Bool {
        guard record.trusted, let info, info.alive, !info.hasRunningProcess else { return false }
        return safeShellCommand(argv: record.argv) != nil
    }

    static func commandTitle(for record: ProgramResumeRecord) -> String {
        let joined = record.argv.isEmpty ? record.processName : record.argv.joined(separator: " ")
        let clean = sanitized(joined).trimmingCharacters(in: .whitespaces)
        return clean.isEmpty ? sanitized(record.processName) : clean
    }

    static func recordDetail(pane: PaneKey, record: ProgramResumeRecord) -> String {
        let trustPart: String
        if record.trusted {
            if let rule = record.rule.map(sanitized), !rule.isEmpty {
                trustPart = "trusted (\(rule))"
            } else {
                trustPart = "trusted"
            }
        } else {
            let reason = record.untrustedReason.map(sanitized).flatMap { $0.isEmpty ? nil : $0 } ?? "untrusted"
            trustPart = "untrusted (\(reason))"
        }
        let sourcePart = record.detected ? "Detected" : "OSC 7577"
        var parts = ["Pane \(pane.id)", trustPart, sourcePart]
        if let cwd = record.cwd.map(sanitized), !cwd.isEmpty {
            parts.append(cwd)
        }
        let cleanEnv = record.envKeys.map(sanitized).filter { !$0.isEmpty }
        if !cleanEnv.isEmpty {
            parts.append("env: \(cleanEnv.joined(separator: ", "))")
        }
        return parts.joined(separator: " \u{00B7} ")
    }

    static func searchText(pane: PaneKey, record: ProgramResumeRecord) -> String {
        var tokens = [
            commandTitle(for: record),
            recordDetail(pane: pane, record: record),
            sanitized(record.processName),
            "pane \(pane.id)",
        ]
        if let rule = record.rule { tokens.append(sanitized(rule)) }
        if let reason = record.untrustedReason { tokens.append(sanitized(reason)) }
        if let cwd = record.cwd { tokens.append(sanitized(cwd)) }
        tokens += record.envKeys.map(sanitized)
        return tokens.joined(separator: " ")
    }
}

/// Pure, testable state for the post-reboot "Session restored" banner on local panes.
struct PostRebootResumeBannerState: Equatable, Sendable {
    private(set) var dismissedPanes: Set<PaneKey> = []
    private(set) var recordsByPane: [PaneKey: [ProgramResumeRecord]] = [:]
    private(set) var fetchedPanes: Set<PaneKey> = []

    func isDismissed(_ pane: PaneKey) -> Bool {
        dismissedPanes.contains(pane)
    }

    func hasFetched(_ pane: PaneKey) -> Bool {
        fetchedPanes.contains(pane)
    }

    func records(for pane: PaneKey) -> [ProgramResumeRecord] {
        recordsByPane[pane] ?? []
    }

    func shouldShowBanner(for pane: PaneKey, info: PaneInfo?) -> Bool {
        guard pane.host == localHost, let info, info.restored else { return false }
        return !dismissedPanes.contains(pane)
    }

    func bannerText(for pane: PaneKey) -> String {
        let count = records(for: pane).count
        guard count > 0 else { return "Session restored" }
        return "Session restored \u{00B7} \(count) resumable program\(count == 1 ? "" : "s")"
    }

    mutating func recordFetchResult(pane: PaneKey, records: [ProgramResumeRecord]) {
        fetchedPanes.insert(pane)
        recordsByPane[pane] = records
    }

    mutating func markFetchFailed(pane: PaneKey) {
        fetchedPanes.insert(pane)
    }

    mutating func dismiss(pane: PaneKey) {
        dismissedPanes.insert(pane)
    }

    mutating func clearPane(_ pane: PaneKey) {
        dismissedPanes.remove(pane)
        recordsByPane.removeValue(forKey: pane)
        fetchedPanes.remove(pane)
    }

    mutating func clearHost(_ host: HostId) {
        dismissedPanes = dismissedPanes.filter { $0.host != host }
        recordsByPane = recordsByPane.filter { $0.key.host != host }
        fetchedPanes = fetchedPanes.filter { $0.host != host }
    }
}

@MainActor
final class PostRebootResumeBannerStore {
    static let shared = PostRebootResumeBannerStore()

    var state = PostRebootResumeBannerState()
    private var inFlightPanes: Set<PaneKey> = []

    func isInFlight(_ pane: PaneKey) -> Bool {
        inFlightPanes.contains(pane)
    }

    func beginFetch(_ pane: PaneKey) -> Bool {
        guard !state.hasFetched(pane), !inFlightPanes.contains(pane) else { return false }
        inFlightPanes.insert(pane)
        return true
    }

    func finishFetch(pane: PaneKey, records: [ProgramResumeRecord]?) {
        inFlightPanes.remove(pane)
        if let records {
            state.recordFetchResult(pane: pane, records: records)
        } else {
            state.markFetchFailed(pane: pane)
        }
    }

    func clearPane(_ pane: PaneKey) {
        inFlightPanes.remove(pane)
        state.clearPane(pane)
    }

    func clearHost(_ host: HostId) {
        inFlightPanes = inFlightPanes.filter { $0.host != host }
        state.clearHost(host)
    }
}

/// Pure builder for Command Palette items in the Program Resume sub-picker.
enum ProgramResumePickerLogic {
    static func subPickerItems(
        pane: PaneKey,
        record: ProgramResumeRecord,
        paneInfo: PaneInfo?,
        openSettings: @escaping () -> Void,
        focusPane: @escaping () -> Void,
        copyCommand: @escaping (String) -> Void,
        pasteCommand: @escaping (PaneKey, String) -> Void,
        sendEnter: @escaping (PaneKey, Data) -> Void
    ) -> [CommandPalette.Item] {
        var items: [CommandPalette.Item] = [
            CommandPalette.Item(
                title: "Focus Pane \(pane.id)",
                detail: ProgramResumeDisplay.sanitized(paneInfo?.displayTitle ?? "Pane \(pane.id)"),
                navigate: openSettings,
                action: focusPane
            ),
        ]
        if let cmd = ProgramResumeDisplay.safeShellCommand(argv: record.argv) {
            items.append(CommandPalette.Item(
                title: "Copy Resume Command",
                detail: cmd,
                navigate: openSettings,
                action: { copyCommand(cmd) }
            ))
            // Untrusted records NEVER expose a one-click Run action.
            // Also gated on paneInfo?.alive == true and !paneInfo.hasRunningProcess.
            if ProgramResumeDisplay.canRunInPane(record: record, info: paneInfo) {
                items.append(CommandPalette.Item(
                    title: "Run in Pane \(pane.id)",
                    detail: cmd,
                    navigate: openSettings,
                    action: {
                        focusPane()
                        pasteCommand(pane, cmd)
                        sendEnter(pane, Data("\r".utf8))
                    }
                ))
            }
        }
        return items
    }
}

extension SessionManager {
    func showProgramResumePicker(forPane targetPane: PaneKey? = nil) {
        guard Core.shared.supportsProgramResumeV2() else {
            currentController?.content.focusedView?.showToast("Program Resume requires a newer daemon", duration: 3)
            return
        }
        let anchorWindow = currentController?.window
        Core.shared.resumeRecordsV2Async(pane: targetPane) { [weak self] paneList in
            guard let self, !self.isTerminating else { return }
            let openSettings: () -> Void = {
                SettingsWindow.shared.open(highlighting: "session.resume_programs")
            }
            let hostWindow = self.currentController?.window ?? anchorWindow
            guard let paneList else {
                self.currentController?.content.focusedView?.showToast("Could not load Program Resume records", duration: 3)
                return
            }

            var items: [CommandPalette.Item] = []
            for entry in paneList {
                let paneKey = entry.pane
                for record in entry.records {
                    let title = ProgramResumeDisplay.commandTitle(for: record)
                    let detail = ProgramResumeDisplay.recordDetail(pane: paneKey, record: record)
                    let searchText = ProgramResumeDisplay.searchText(pane: paneKey, record: record)
                    items.append(CommandPalette.Item(
                        title: title,
                        detail: detail,
                        searchText: searchText,
                        navigate: openSettings,
                        action: { [weak self] in
                            guard let self else { return }
                            let info = self.panes[paneKey]
                            let subItems = ProgramResumePickerLogic.subPickerItems(
                                pane: paneKey,
                                record: record,
                                paneInfo: info,
                                openSettings: openSettings,
                                focusPane: { [weak self] in
                                    self?.focusPane(paneKey, activate: true)
                                },
                                copyCommand: { [weak self] cmd in
                                    NSPasteboard.general.clearContents()
                                    NSPasteboard.general.setString(cmd, forType: .string)
                                    self?.currentController?.content.focusedView?.showToast("Copied resume command", duration: 2)
                                },
                                pasteCommand: { key, cmd in
                                    Core.shared.paste(key, text: cmd)
                                },
                                sendEnter: { key, data in
                                    Core.shared.sendInput(key, data: data)
                                }
                            )
                            CommandPalette.shared.show(
                                items: subItems,
                                over: self.currentController?.window ?? hostWindow,
                                placeholder: title,
                                footer: "\u{21A9} run \u{00B7} \u{2318}, settings"
                            )
                        }
                    ))
                }
            }

            if items.isEmpty {
                items.append(CommandPalette.Item(
                    title: "No resumable programs recorded",
                    detail: "Configure [session] resume_programs in Settings (\u{2318},)",
                    searchText: "No resumable programs session.resume_programs",
                    navigate: openSettings,
                    action: openSettings
                ))
            }

            CommandPalette.shared.show(
                items: items,
                over: hostWindow,
                placeholder: "Program Resume\u{2026}",
                footer: "\u{21A9} actions \u{00B7} \u{2318}, settings"
            )
        }
    }
}
