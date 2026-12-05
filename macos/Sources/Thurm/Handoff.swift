import AppKit
import Foundation

// MARK: - Handoff Payload (`com.thurm.view-pane`, shared with `thurm-ios`)

struct HandoffPayload: Equatable, Sendable {
    static let currentVersion = 1
    static let maxHostScalars = 253
    static let maxWorkspaceScalars = 128
    static let maxCwdScalars = 1024

    let host: String
    let pane: UInt64
    let workspace: String
    let cwd: String?

    init?(
        host: String,
        pane: UInt64,
        workspace: String = "",
        cwd: String? = nil,
        allowEmptyHost: Bool = false
    ) {
        guard Self.isValidHandoffHost(host, allowEmpty: allowEmptyHost) else { return nil }
        guard workspace.unicodeScalars.count <= Self.maxWorkspaceScalars,
              !AutomationValidation.containsDisallowedScalars(workspace)
        else {
            return nil
        }

        let validCwd: String?
        if let cwd {
            guard !cwd.isEmpty,
                  cwd.unicodeScalars.count <= Self.maxCwdScalars,
                  let checked = try? AutomationValidation.validatePathSyntax(cwd)
            else {
                return nil
            }
            validCwd = checked
        } else {
            validCwd = nil
        }

        self.host = host
        self.pane = pane
        self.workspace = workspace
        self.cwd = validCwd
    }

    static func isValidHandoffHost(_ host: String, allowEmpty: Bool = false) -> Bool {
        if host.isEmpty { return allowEmpty }
        guard host.unicodeScalars.count <= maxHostScalars else { return false }
        guard !AutomationValidation.containsDisallowedScalars(host) else { return false }
        // Reject leading/trailing whitespace-only hosts, slashes, colons, or non-ASCII-space whitespace.
        guard host.trimmingCharacters(in: .whitespacesAndNewlines) == host else { return false }
        for scalar in host.unicodeScalars {
            if scalar == "/" || scalar == ":" { return false }
            if scalar.properties.isWhitespace && scalar.value != 0x20 { return false }
        }
        return true
    }

    static func webpageURL(host: String, pane: UInt64) -> URL? {
        var comps = URLComponents()
        comps.scheme = "https"
        comps.host = "thurm.sh"
        comps.path = "/open"
        comps.queryItems = [
            URLQueryItem(name: "host", value: host),
            URLQueryItem(name: "pane", value: String(pane)),
        ]
        return comps.url
    }

    /// Encodes into `NSUserActivity` matching `thurm-ios` (`com.thurm.view-pane`) with privacy-safe defaults.
    func apply(to activity: NSUserActivity, isLocalOrigin: Bool = false) {
        activity.isEligibleForHandoff = true
        activity.isEligibleForSearch = false
        activity.isEligibleForPublicIndexing = false

        // Keep public/system title privacy-safe: never expose remote hostnames or filesystem paths.
        if isLocalOrigin || host == localHost {
            let safeWorkspace = AutomationValidation.sanitizeDisplayLabel(workspace, maxScalars: 48)
            activity.title = safeWorkspace.isEmpty ? "Thurm" : "Thurm — \(safeWorkspace)"
        } else {
            activity.title = "Thurm"
        }

        var info: [AnyHashable: Any] = [
            "host": host,
            "pane": NSNumber(value: pane),
        ]
        if !workspace.isEmpty {
            info["workspace"] = workspace
        }
        if let cwd {
            info["cwd"] = cwd
        }
        activity.userInfo = info
        activity.requiredUserInfoKeys = ["host", "pane"]
        activity.webpageURL = Self.webpageURL(host: host, pane: pane)
    }

    static func decode(from activity: NSUserActivity) -> HandoffPayload? {
        guard activity.activityType == HandoffCoordinator.activityType else {
            return nil
        }

        if let info = activity.userInfo, !info.isEmpty {
            if let rawVersion = info["version"] {
                guard let parsedVersion = parseExactInt(rawVersion), parsedVersion == currentVersion else {
                    return nil
                }
            }

            guard let host = info["host"] as? String else { return nil }
            guard let rawPane = info["pane"], let pane = parsePaneNumber(rawPane) else { return nil }

            let workspace: String
            if let rawWS = info["workspace"] {
                guard let ws = rawWS as? String else { return nil }
                workspace = ws
            } else {
                workspace = ""
            }

            let cwd: String?
            if let rawCwd = info["cwd"] {
                guard let cwdStr = rawCwd as? String else { return nil }
                cwd = cwdStr
            } else {
                cwd = nil
            }

            return HandoffPayload(
                host: host,
                pane: pane,
                workspace: workspace,
                cwd: cwd,
                allowEmptyHost: true
            )
        }

        if let url = activity.webpageURL {
            return decodeWebpageURL(url)
        }
        return nil
    }

    static func decodeWebpageURL(_ url: URL) -> HandoffPayload? {
        guard let components = URLComponents(url: url, resolvingAgainstBaseURL: false),
              components.user == nil, components.password == nil, components.port == nil,
              components.fragment == nil
        else {
            return nil
        }
        let scheme = components.scheme?.lowercased()
        let hostComponent = components.host?.lowercased()
        let isThurm = scheme == "thurm" && hostComponent == "open" && components.path.isEmpty
        let isHTTPS = scheme == "https" && hostComponent == "thurm.sh" && components.path == "/open"
        guard isThurm || isHTTPS else { return nil }

        var params: [String: String] = [:]
        for item in components.queryItems ?? [] {
            guard params[item.name] == nil else { return nil }
            params[item.name] = item.value ?? ""
        }
        guard let host = params["host"],
              let paneStr = params["pane"],
              let pane = AutomationValidation.parseStrictUInt64(paneStr)
        else {
            return nil
        }
        return HandoffPayload(
            host: host,
            pane: pane,
            workspace: params["workspace"] ?? "",
            cwd: params["cwd"],
            allowEmptyHost: true
        )
    }

    private static func parseExactInt(_ value: Any) -> Int? {
        if let num = value as? NSNumber {
            guard CFGetTypeID(num) != CFBooleanGetTypeID() else { return nil }
            let d = num.doubleValue
            guard d.isFinite, d.rounded(.towardZero) == d,
                  d >= Double(Int.min), d <= Double(Int.max)
            else {
                return nil
            }
            return num.intValue
        }
        return nil
    }

    private static func parsePaneNumber(_ value: Any) -> UInt64? {
        if let num = value as? NSNumber {
            guard CFGetTypeID(num) != CFBooleanGetTypeID() else { return nil }
            let d = num.doubleValue
            guard d.isFinite, d >= 0, d.rounded(.towardZero) == d else { return nil }
            return num.uint64Value
        }
        if let str = value as? String {
            return AutomationValidation.parseStrictUInt64(str)
        }
        return nil
    }
}

// MARK: - Handoff Coordinator

@MainActor
final class HandoffCoordinator {
    static let shared = HandoffCoordinator()

    nonisolated static let activityType = "com.thurm.view-pane"

    struct LocalHostNames: Sendable {
        let localizedName: String?
        let hostName: String

        static func current() -> LocalHostNames {
            LocalHostNames(
                localizedName: Host.current().localizedName,
                hostName: ProcessInfo.processInfo.hostName
            )
        }
    }

    var bridge: AutomationBridge
    var isAppActive: () -> Bool
    var localHostNames: () -> LocalHostNames
    var isEnabled: Bool = true {
        didSet {
            if !isEnabled { invalidate() }
        }
    }

    private(set) var currentActivity: NSUserActivity?
    private(set) var currentPayload: HandoffPayload?

    init(
        bridge: AutomationBridge = .shared,
        isAppActive: @escaping () -> Bool = { NSApp.isActive },
        localHostNames: @escaping () -> LocalHostNames = { LocalHostNames.current() }
    ) {
        self.bridge = bridge
        self.isAppActive = isAppActive
        self.localHostNames = localHostNames
    }

    static func canContinueActivityType(_ type: String) -> Bool {
        type == activityType
    }

    func publishedHostName(for host: HostId) -> String {
        guard host == localHost else { return host }
        let names = localHostNames()
        if let localized = names.localizedName?.trimmingCharacters(in: .whitespacesAndNewlines),
           !localized.isEmpty,
           HandoffPayload.isValidHandoffHost(localized) {
            return localized
        }
        let hostName = names.hostName.trimmingCharacters(in: .whitespacesAndNewlines)
        if !hostName.isEmpty, HandoffPayload.isValidHandoffHost(hostName) {
            return hostName
        }
        return localHost
    }

    func resolveIncomingHost(_ rawHost: String) -> HostId? {
        if rawHost.isEmpty || rawHost.caseInsensitiveCompare(localHost) == .orderedSame {
            return localHost
        }

        // Configured remote host match takes precedence if exact/case-exact.
        let remotes = bridge.listRemoteHosts()
        if let remoteMatch = remotes.first(where: { $0.name == rawHost }) {
            return remoteMatch.name
        }

        // Match this Mac's localizedName or hostName (case-insensitive, with or without `.local`).
        let candidate = Self.stripDotLocal(rawHost)
        let names = localHostNames()
        if let localized = names.localizedName?.trimmingCharacters(in: .whitespacesAndNewlines),
           !localized.isEmpty,
           Self.stripDotLocal(localized).caseInsensitiveCompare(candidate) == .orderedSame {
            return localHost
        }
        let hostName = names.hostName.trimmingCharacters(in: .whitespacesAndNewlines)
        if !hostName.isEmpty,
           Self.stripDotLocal(hostName).caseInsensitiveCompare(candidate) == .orderedSame {
            return localHost
        }

        return nil
    }

    private static func stripDotLocal(_ name: String) -> String {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.lowercased().hasSuffix(".local") {
            return String(trimmed.dropLast(".local".count))
        }
        return trimmed
    }

    func refreshFromSession() {
        guard isEnabled, isAppActive() else {
            if !isEnabled { invalidate() } else { resignActive() }
            return
        }
        guard let active = bridge.activePane(), active.isAlive else {
            invalidate()
            return
        }
        let workspaceName = active.workspaceName
            ?? bridge.currentWorkspace()?.name
            ?? ""
        let safeWorkspace = AutomationValidation.sanitizeDisplayLabel(
            workspaceName,
            maxScalars: HandoffPayload.maxWorkspaceScalars
        )
        let safeCwd: String?
        if let rawCwd = active.cwd,
           rawCwd.unicodeScalars.count <= HandoffPayload.maxCwdScalars,
           (try? AutomationValidation.validatePathSyntax(rawCwd)) != nil {
            safeCwd = rawCwd
        } else {
            safeCwd = nil
        }

        let publishedHost = publishedHostName(for: active.host)
        guard let payload = HandoffPayload(
            host: publishedHost,
            pane: active.paneID,
            workspace: safeWorkspace,
            cwd: safeCwd
        ) else {
            invalidate()
            return
        }
        publish(payload, isLocalOrigin: active.host == localHost)
    }

    func publish(_ payload: HandoffPayload, isLocalOrigin: Bool = false) {
        guard isEnabled else {
            invalidate()
            return
        }
        if currentPayload == payload, let existing = currentActivity {
            payload.apply(to: existing, isLocalOrigin: isLocalOrigin)
            existing.becomeCurrent()
            return
        }

        invalidate()

        let activity = NSUserActivity(activityType: Self.activityType)
        payload.apply(to: activity, isLocalOrigin: isLocalOrigin)
        activity.becomeCurrent()
        currentActivity = activity
        currentPayload = payload
    }

    func resignActive() {
        currentActivity?.isEligibleForHandoff = false
        currentActivity?.resignCurrent()
    }

    func invalidate() {
        if let existing = currentActivity {
            existing.isEligibleForHandoff = false
            existing.resignCurrent()
            existing.invalidate()
        }
        currentActivity = nil
        currentPayload = nil
    }

    @discardableResult
    func handleIncoming(_ activity: NSUserActivity) -> Bool {
        guard let payload = HandoffPayload.decode(from: activity) else {
            return false
        }
        return continuePayload(payload)
    }

    @discardableResult
    func continuePayload(_ payload: HandoffPayload) -> Bool {
        guard let targetHost = resolveIncomingHost(payload.host) else {
            return false
        }

        let targetKey = PaneKey(targetHost, payload.pane)
        if bridge.listPanes().contains(where: { $0.key == targetKey }) {
            do {
                try bridge.focusPane(targetKey, activate: true)
                return true
            } catch {
                return false
            }
        }

        if targetHost == localHost {
            if let cwd = payload.cwd,
               (try? AutomationValidation.validateLocalDirectory(cwd)) != nil,
               (try? bridge.openTerminal(directory: cwd, host: localHost, newWindow: false, activate: true)) != nil {
                return true
            }
            if !payload.workspace.isEmpty,
               (try? bridge.switchWorkspace(named: payload.workspace, activate: true)) != nil {
                return true
            }
            return (try? bridge.openTerminal(directory: nil, host: localHost, newWindow: false, activate: true)) != nil
        }

        do {
            try bridge.connectRemoteHost(named: targetHost, openNewTab: false, activate: true)
            return true
        } catch {
            return false
        }
    }
}
