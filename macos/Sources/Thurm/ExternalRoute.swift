import Foundation

/// What a `thurm://` URL or a Finder open asks Thurm to do. A request only chooses where a new
/// shell starts or which existing workspace/session to focus: any app can open a URL, so no
/// request carries a command or input for a pane.
enum ExternalRequest: Equatable {
    case tab(cwd: String?)
    case split(cwd: String?, direction: SplitDirName)
    case newWorkspace(cwd: String?)
    case settings
    case workspace(name: String)
    case session(PaneKey)
}

/// Where a request lands in the window. A local path never lands in a remote workspace or
/// splits a remote pane.
enum Placement: Equatable {
    /// `local`: a tab on this Mac's daemon, in the local workspace, revealed.
    case tab(cwd: String?, local: Bool)
    case split(cwd: String?, direction: SplitDirName)
    case newWorkspace(cwd: String?)
    case settings
    case workspace(name: String)
    case session(PaneKey)
}

enum ItemKind {
    case directory, file
}

/// Parses `thurm://` URLs and files or folders opened from Finder. The file system is asked
/// through `kind`, so the rules can be tested without touching the disk.
enum ExternalRoute {
    static let scheme = "thurm"
    static let maxSessionHostLength = 253

    enum SessionLinkResolution: Equatable, Sendable {
        case focus(PaneKey)
        case notFound(message: String)
    }

    static func localKind(of path: String) -> ItemKind? {
        var isDirectory: ObjCBool = false
        guard FileManager.default.fileExists(atPath: path, isDirectory: &isDirectory) else { return nil }
        return isDirectory.boolValue ? .directory : .file
    }

    /// Canonical `thurm://session` link for a live pane: omits `host` for local panes and
    /// includes `host=<name>` for remote panes. Returns nil for sentinel pane ID 0 or invalid hosts.
    static func sessionURL(for pane: PaneKey) -> URL? {
        guard pane.id > 0, isValidSessionHost(pane.host) else { return nil }
        var components = URLComponents()
        components.scheme = scheme
        components.host = "session"
        if pane.isRemote {
            components.queryItems = [
                URLQueryItem(name: "host", value: pane.host),
                URLQueryItem(name: "pane", value: String(pane.id)),
            ]
        } else {
            components.queryItems = [
                URLQueryItem(name: "pane", value: String(pane.id)),
            ]
        }
        return components.url
    }

    /// The request for a `thurm://` URL, or nil when the route is unknown or a part of it is
    /// invalid. Unknown parameters make the whole URL invalid, so `cmd=` is refused, not ignored.
    static func parse(_ url: URL, kind: (String) -> ItemKind? = ExternalRoute.localKind) -> ExternalRequest? {
        guard url.scheme?.lowercased() == scheme,
              let components = URLComponents(url: url, resolvingAgainstBaseURL: false),
              components.user == nil, components.password == nil, components.port == nil,
              components.fragment == nil,
              let route = components.host?.lowercased()
        else { return nil }
        var params: [String: String] = [:]
        for item in components.queryItems ?? [] {
            guard params[item.name] == nil else { return nil }
            params[item.name] = item.value ?? ""
        }
        let names = Set(params.keys)
        let path = params["path"]
        let pathValid = path.map { isDirectory($0, kind) } ?? true
        let noSubpath = components.path.isEmpty
        switch route {
        case "open" where noSubpath && names.isSubset(of: ["path"]) && pathValid:
            return .tab(cwd: path)
        case "new-workspace" where noSubpath && names.isSubset(of: ["path"]) && pathValid:
            return .newWorkspace(cwd: path)
        case "split" where noSubpath && names.isSubset(of: ["path", "direction"]) && pathValid:
            switch params["direction"] ?? "right" {
            case "right": return .split(cwd: path, direction: .right)
            case "down": return .split(cwd: path, direction: .down)
            default: return nil
            }
        case "settings" where noSubpath && names.isEmpty:
            return .settings
        case "workspace" where names.isEmpty && components.path.hasPrefix("/"):
            let name = String(components.path.dropFirst())
            guard !name.isEmpty, !name.contains("/") else { return nil }
            return .workspace(name: name)
        case "session" where noSubpath && names.isSubset(of: ["host", "pane"]):
            guard let rawPane = params["pane"], let paneID = parseSessionPaneID(rawPane) else { return nil }
            let host: HostId
            if let rawHost = params["host"] {
                guard isValidSessionHost(rawHost) else { return nil }
                host = rawHost.caseInsensitiveCompare(localHost) == .orderedSame ? localHost : rawHost
            } else {
                host = localHost
            }
            return .session(PaneKey(host, paneID))
        default:
            return nil
        }
    }

    /// Where `request` lands, given whether the front window's focused pane is on a remote host
    /// and whether there is a window at all.
    static func placement(for request: ExternalRequest, focusedIsRemote: Bool, hasWindow: Bool) -> Placement {
        switch request {
        case .tab(let cwd):
            return .tab(cwd: cwd, local: cwd != nil)
        case .split(let cwd, let direction):
            guard hasWindow else { return .tab(cwd: cwd, local: cwd != nil) }
            if focusedIsRemote && cwd != nil { return .tab(cwd: cwd, local: true) }
            return .split(cwd: cwd, direction: direction)
        case .newWorkspace(let cwd):
            return .newWorkspace(cwd: cwd)
        case .settings:
            return .settings
        case .workspace(let name):
            return .workspace(name: name)
        case .session(let pane):
            return .session(pane)
        }
    }

    /// Pure routing decision for a parsed `thurm://session` target. Never auto-connects to an
    /// unconfigured or offline remote host.
    static func resolveSession(
        _ pane: PaneKey,
        hasPane: Bool,
        isHostConfigured: Bool,
        isHostConnected: Bool
    ) -> SessionLinkResolution {
        if hasPane {
            return .focus(pane)
        }
        if pane.isRemote {
            let label = displayHostLabel(pane.host)
            if !isHostConfigured {
                return .notFound(message: "Host \"\(label)\" is not configured")
            }
            if !isHostConnected {
                return .notFound(message: "Host \"\(label)\" is not connected")
            }
        }
        return .notFound(message: "Session not found")
    }

    /// The folder a shell starts in for a file or folder opened from Finder (Open With, a Dock
    /// drop, `open -a Thurm`): the folder itself, or the folder that holds the file.
    static func directory(forOpened url: URL, kind: (String) -> ItemKind? = ExternalRoute.localKind) -> String? {
        guard url.isFileURL else { return nil }
        switch kind(url.path) {
        case .directory?: return url.path
        case .file?: return (url.path as NSString).deletingLastPathComponent
        case nil: return nil
        }
    }

    private static func isDirectory(_ path: String, _ kind: (String) -> ItemKind?) -> Bool {
        path.hasPrefix("/") && !path.contains("\0") && kind(path) == .directory
    }

    private static func parseSessionPaneID(_ raw: String) -> UInt64? {
        guard !raw.isEmpty else { return nil }
        for scalar in raw.unicodeScalars {
            guard scalar.value >= 0x30 && scalar.value <= 0x39 else { return nil }
        }
        guard let value = UInt64(raw), value > 0 else { return nil }
        return value
    }

    private static func isValidSessionHost(_ host: String) -> Bool {
        let scalars = host.unicodeScalars
        guard !scalars.isEmpty, scalars.count <= maxSessionHostLength else { return false }
        for scalar in scalars {
            if scalar.value == 0 || scalar.value == 0x2F || scalar.value == 0x5C || scalar.value == 0x3A {
                return false
            }
            if scalar.properties.isWhitespace { return false }
            let category = scalar.properties.generalCategory
            if category == .control || category == .format
                || category == .lineSeparator || category == .paragraphSeparator {
                return false
            }
        }
        return true
    }

    private static func displayHostLabel(_ host: HostId, maxScalars: Int = 48) -> String {
        let scalars = host.unicodeScalars
        guard scalars.count > maxScalars else { return host }
        return String(String.UnicodeScalarView(scalars.prefix(maxScalars - 1))) + "…"
    }
}
