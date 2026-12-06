import AppKit
import Foundation

// MARK: - Handoff Payload (`com.thurm.view-pane`, shared with `thurm-ios`)

struct HandoffPayload: Equatable, Sendable {
    static let currentVersion = 1
    static let maxHostScalars = 253

    let host: String
    let pane: UInt64

    init?(host: String, pane: UInt64) {
        guard Self.isValidHandoffHost(host) else { return nil }
        self.host = host
        self.pane = pane
    }

    static func isValidHandoffHost(_ host: String) -> Bool {
        guard !host.isEmpty else { return false }
        guard host.unicodeScalars.count <= maxHostScalars else { return false }
        guard !AutomationValidation.containsDisallowedScalars(host) else { return false }
        guard AutomationValidation.trimASCIISpaces(host) == host else { return false }
        for scalar in host.unicodeScalars {
            if scalar.value == 0x2F || scalar.value == 0x3A { return false }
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
    func apply(to activity: NSUserActivity, isLocalOrigin: Bool = false, workspaceLabel: String? = nil) {
        activity.isEligibleForHandoff = true
        activity.isEligibleForSearch = false
        activity.isEligibleForPublicIndexing = false

        // Keep public/system title privacy-safe: never expose remote hostnames or filesystem paths.
        if isLocalOrigin || host == localHost, let workspaceLabel {
            let safeWorkspace = AutomationValidation.sanitizeDisplayLabel(workspaceLabel, maxScalars: 48)
            activity.title = safeWorkspace.isEmpty ? "Thurm" : "Thurm — \(safeWorkspace)"
        } else {
            activity.title = "Thurm"
        }

        activity.userInfo = [
            "host": host,
            "pane": NSNumber(value: pane),
        ]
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
            return HandoffPayload(host: host, pane: pane)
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
        guard Set(params.keys) == ["host", "pane"],
              let host = params["host"],
              let paneStr = params["pane"],
              let pane = AutomationValidation.parseStrictUInt64(paneStr)
        else {
            return nil
        }
        return HandoffPayload(host: host, pane: pane)
    }

    static func parseExactInt(_ value: Any) -> Int? {
        guard let num = value as? NSNumber,
              CFGetTypeID(num) != CFBooleanGetTypeID()
        else {
            return nil
        }
        if CFNumberIsFloatType(num) {
            return Int(exactly: num.doubleValue)
        }
        guard num.compare(NSNumber(value: Int.min)) != .orderedAscending,
              num.compare(NSNumber(value: Int.max)) != .orderedDescending
        else {
            return nil
        }
        return num.intValue
    }

    static func parsePaneNumber(_ value: Any) -> UInt64? {
        if let num = value as? NSNumber {
            guard CFGetTypeID(num) != CFBooleanGetTypeID() else { return nil }
            if CFNumberIsFloatType(num) {
                return UInt64(exactly: num.doubleValue)
            }
            guard num.compare(NSNumber(value: 0)) != .orderedAscending,
                  num.compare(NSNumber(value: UInt64.max)) != .orderedDescending
            else {
                return nil
            }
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
    }

    var bridge: AutomationBridge
    var isAppActive: () -> Bool
    private var localHostNamesOverride: (() -> LocalHostNames)?
    private var fetchLocalHostNamesAsync: (@escaping @Sendable (LocalHostNames) -> Void) -> Void
    private var cachedLocalHostNames: LocalHostNames?
    private var localHostFetchInFlight = false
    private(set) var pendingIncomingPayload: HandoffPayload?

    var isEnabled: Bool = true {
        didSet {
            if !isEnabled {
                pendingIncomingPayload = nil
                invalidate()
            }
        }
    }

    private(set) var currentActivity: NSUserActivity?
    private(set) var currentPayload: HandoffPayload?

    init(
        bridge: AutomationBridge = .shared,
        isAppActive: @escaping () -> Bool = { NSApp?.isActive ?? false },
        localHostNames: (() -> LocalHostNames)? = nil,
        fetchLocalHostNamesAsync: @escaping (@escaping @Sendable (LocalHostNames) -> Void) -> Void = { done in
            DispatchQueue.global(qos: .utility).async {
                let resolved = LocalHostNames(
                    localizedName: Host.current().localizedName,
                    hostName: ProcessInfo.processInfo.hostName
                )
                done(resolved)
            }
        }
    ) {
        self.bridge = bridge
        self.isAppActive = isAppActive
        self.localHostNamesOverride = localHostNames
        self.fetchLocalHostNamesAsync = fetchLocalHostNamesAsync
    }

    nonisolated static func canContinueActivityType(_ type: String) -> Bool {
        type == activityType
    }

    func warmLocalHostNames() {
        guard localHostNamesOverride == nil,
              cachedLocalHostNames == nil,
              !localHostFetchInFlight
        else {
            return
        }
        localHostFetchInFlight = true
        let coordinator = self
        fetchLocalHostNamesAsync { [weak coordinator] resolved in
            Task { @MainActor [weak coordinator] in
                guard let coordinator else { return }
                coordinator.localHostFetchInFlight = false
                coordinator.cachedLocalHostNames = resolved
                if let pending = coordinator.pendingIncomingPayload {
                    coordinator.pendingIncomingPayload = nil
                    _ = coordinator.continuePayload(pending)
                }
                coordinator.refreshFromSession()
            }
        }
    }

    private func currentLocalHostNames() -> LocalHostNames {
        if let override = localHostNamesOverride {
            return override()
        }
        if let cached = cachedLocalHostNames {
            return cached
        }
        warmLocalHostNames()
        return LocalHostNames(localizedName: nil, hostName: ProcessInfo.processInfo.hostName)
    }

    func publishedHostName(for host: HostId) -> String {
        guard host == localHost else { return host }
        let names = currentLocalHostNames()
        if let localized = names.localizedName.map(AutomationValidation.trimASCIISpaces),
           !localized.isEmpty,
           HandoffPayload.isValidHandoffHost(localized) {
            return localized
        }
        let hostName = AutomationValidation.trimASCIISpaces(names.hostName)
        if !hostName.isEmpty, HandoffPayload.isValidHandoffHost(hostName) {
            return hostName
        }
        return localHost
    }

    func resolveIncomingHost(_ rawHost: String) -> HostId? {
        guard !rawHost.isEmpty else { return nil }
        if rawHost.caseInsensitiveCompare(localHost) == .orderedSame {
            return localHost
        }

        // Configured remote host match takes precedence.
        let remotes = bridge.listRemoteHosts()
        if let remoteMatch = remotes.first(where: { $0.name == rawHost }) {
            return remoteMatch.name
        }

        // Match this Mac's localizedName or hostName (case-insensitive, with or without `.local`).
        let candidate = Self.stripDotLocal(rawHost)
        let names = currentLocalHostNames()
        if let localized = names.localizedName.map(AutomationValidation.trimASCIISpaces),
           !localized.isEmpty,
           Self.stripDotLocal(localized).caseInsensitiveCompare(candidate) == .orderedSame {
            return localHost
        }
        let hostName = AutomationValidation.trimASCIISpaces(names.hostName)
        if !hostName.isEmpty,
           Self.stripDotLocal(hostName).caseInsensitiveCompare(candidate) == .orderedSame {
            return localHost
        }

        return nil
    }

    private static func stripDotLocal(_ name: String) -> String {
        let trimmed = AutomationValidation.trimASCIISpaces(name)
        if trimmed.lowercased().hasSuffix(".local") {
            return String(trimmed.dropLast(".local".count))
        }
        return trimmed
    }

    func refreshFromSession() {
        guard isEnabled else {
            invalidate()
            return
        }
        guard let active = bridge.activePane(),
              active.active,
              active.isAlive,
              bridge.isHostConnected(active.host)
        else {
            invalidate()
            return
        }
        guard isAppActive() else {
            resignActive()
            return
        }

        let workspaceLabel = active.workspaceName ?? bridge.currentWorkspace()?.name
        let publishedHost = publishedHostName(for: active.host)
        guard let payload = HandoffPayload(host: publishedHost, pane: active.paneID) else {
            invalidate()
            return
        }
        publish(payload, isLocalOrigin: active.host == localHost, workspaceLabel: workspaceLabel)
    }

    func publish(_ payload: HandoffPayload, isLocalOrigin: Bool = false, workspaceLabel: String? = nil) {
        guard isEnabled else {
            invalidate()
            return
        }
        if currentPayload == payload, let existing = currentActivity {
            payload.apply(to: existing, isLocalOrigin: isLocalOrigin, workspaceLabel: workspaceLabel)
            existing.becomeCurrent()
            return
        }

        invalidate()

        let activity = NSUserActivity(activityType: Self.activityType)
        payload.apply(to: activity, isLocalOrigin: isLocalOrigin, workspaceLabel: workspaceLabel)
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
        guard isEnabled else { return false }
        guard let targetHost = resolveIncomingHost(payload.host) else {
            // On cold launch before the async localizedName lookup finishes, defer continuation
            // instead of dropping a valid iOS -> Mac handoff targeting the Mac's localizedName.
            if localHostNamesOverride == nil, cachedLocalHostNames == nil {
                pendingIncomingPayload = payload
                warmLocalHostNames()
                return true
            }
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
