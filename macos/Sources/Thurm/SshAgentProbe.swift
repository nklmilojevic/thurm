import Darwin
import Foundation

/// Supported SSH agent providers matching `ssh_agent` in `thurm-config`.
enum SshAgentKind: String, CaseIterable, Sendable {
    case system
    case onePassword = "1password"
    case secretive
    case bitwarden
    case yubikeyAgent = "yubikey_agent"
    case gpgAgent = "gpg_agent"
    case custom

    var label: String {
        switch self {
        case .system: return "System"
        case .onePassword: return "1Password"
        case .secretive: return "Secretive"
        case .bitwarden: return "Bitwarden"
        case .yubikeyAgent: return "YubiKey Agent"
        case .gpgAgent: return "GPG Agent"
        case .custom: return "Custom"
        }
    }
}

/// Environment inputs for resolving SSH agent socket paths (injectable for tests).
struct SshAgentEnvironment: Sendable {
    let homeDirectory: String
    let xdgRuntimeDir: String?
    let sshAuthSock: String?

    static func current() -> SshAgentEnvironment {
        let env = ProcessInfo.processInfo.environment
        return SshAgentEnvironment(
            homeDirectory: FileManager.default.homeDirectoryForCurrentUser.path,
            xdgRuntimeDir: env["XDG_RUNTIME_DIR"].flatMap { $0.isEmpty ? nil : $0 },
            sshAuthSock: env["SSH_AUTH_SOCK"].flatMap { $0.isEmpty ? nil : $0 }
        )
    }
}

/// Result of probing an SSH agent socket path.
enum SshAgentAvailability: Equatable, Sendable {
    case available(path: String)
    case notFound(path: String?)
    case unsafePermissions(path: String, reason: String)
    case invalid(reason: String)

    var statusText: String {
        switch self {
        case .available: return "Available"
        case .notFound: return "Not Found"
        case .unsafePermissions: return "Unsafe Permissions"
        case .invalid: return "Invalid Path"
        }
    }

    var detailText: String? {
        switch self {
        case .available(let path):
            return path
        case .notFound(let path):
            return path.map { "Not found at \($0)" } ?? "SSH_AUTH_SOCK is not set"
        case .unsafePermissions(let path, let reason):
            return "\(reason): \(path)"
        case .invalid(let reason):
            return reason
        }
    }
}

enum SshAgentProbeError: Error, Equatable, Sendable {
    case invalid(String)
}

/// Pure filesystem/POSIX SSH agent socket resolver and verifier.
///
/// Always run `probe(...)` off `@MainActor` (e.g. via `SshAgentStatusModel`) so Settings UI
/// never blocks the main thread on filesystem stats.
enum SshAgentProbe {
    /// Rejects control, quote, line/paragraph separator, and format scalars using `unicodeScalars`
    /// so combining/format characters cannot bypass character-level checks.
    static func containsUnsafeScalar(_ value: String) -> Bool {
        for scalar in value.unicodeScalars {
            if scalar == "\"" {
                return true
            }
            if scalar.value == 0x2028 || scalar.value == 0x2029 || scalar.value == 0x180E {
                return true
            }
            let cat = scalar.properties.generalCategory
            if cat == .control || cat == .format {
                return true
            }
        }
        return false
    }

    static func expandCustomSocket(_ raw: String, homeDirectory: String) -> Result<String, SshAgentProbeError> {
        if raw.isEmpty {
            return .failure(.invalid("Custom socket path is empty"))
        }
        if containsUnsafeScalar(raw) {
            return .failure(.invalid("Socket path contains unsafe control, quote, or format characters"))
        }
        let scalars = raw.unicodeScalars
        let isAbsolute = scalars.starts(with: "/".unicodeScalars)
        let isHomeRelative = scalars.starts(with: "~/".unicodeScalars)
        guard isAbsolute || isHomeRelative else {
            return .failure(.invalid("Socket path must be an absolute path or start with ~/"))
        }
        if raw == "/" || raw == "~/" {
            return .failure(.invalid("Socket path must point to a socket file"))
        }
        let expanded: String
        if isHomeRelative {
            let suffix = String(scalars.dropFirst(2))
            let trimmedHome = homeDirectory.hasSuffix("/") ? String(homeDirectory.dropLast()) : homeDirectory
            expanded = "\(trimmedHome)/\(suffix)"
        } else {
            expanded = raw
        }
        if containsUnsafeScalar(expanded) || !expanded.unicodeScalars.starts(with: "/".unicodeScalars) {
            return .failure(.invalid("Expanded socket path is invalid"))
        }
        return .success(expanded)
    }

    static func candidates(
        for agent: SshAgentKind,
        customSocket: String,
        environment: SshAgentEnvironment
    ) -> Result<[String], SshAgentProbeError> {
        let home = environment.homeDirectory.hasSuffix("/")
            ? String(environment.homeDirectory.dropLast())
            : environment.homeDirectory
        switch agent {
        case .system:
            guard let sock = environment.sshAuthSock, !sock.isEmpty else {
                return .success([])
            }
            if containsUnsafeScalar(sock) || !sock.unicodeScalars.starts(with: "/".unicodeScalars) {
                return .failure(.invalid("SSH_AUTH_SOCK is invalid"))
            }
            return .success([sock])
        case .onePassword:
            return .success(["\(home)/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock"])
        case .secretive:
            return .success(["\(home)/Library/Containers/com.maxgoedjen.Secretive.SecretAgent/Data/socket.ssh"])
        case .bitwarden:
            return .success([
                "\(home)/Library/Containers/com.bitwarden.desktop/Data/.bitwarden-ssh-agent.sock",
                "\(home)/.bitwarden-ssh-agent.sock",
            ])
        case .yubikeyAgent:
            var out = [
                "/opt/homebrew/var/run/yubikey-agent.sock",
                "/usr/local/var/run/yubikey-agent.sock",
            ]
            if let xdg = environment.xdgRuntimeDir {
                out.append("\(xdg)/yubikey-agent.sock")
            }
            return .success(out)
        case .gpgAgent:
            var out: [String] = []
            if let xdg = environment.xdgRuntimeDir {
                out.append("\(xdg)/gnupg/S.gpg-agent.ssh")
            }
            out.append("\(home)/.gnupg/S.gpg-agent.ssh")
            return .success(out)
        case .custom:
            return expandCustomSocket(customSocket, homeDirectory: home).map { [$0] }
        }
    }

    static func verifySocket(at path: String) -> SshAgentAvailability {
        if containsUnsafeScalar(path) || !path.unicodeScalars.starts(with: "/".unicodeScalars) {
            return .invalid(reason: "Socket path is invalid")
        }

        let euid = Darwin.geteuid()
        var lstatBuf = stat()
        if Darwin.lstat(path, &lstatBuf) != 0 {
            if errno == ENOENT {
                return .notFound(path: path)
            }
            return .unsafePermissions(path: path, reason: String(cString: strerror(errno)))
        }

        if (lstatBuf.st_mode & S_IFMT) == S_IFLNK && lstatBuf.st_uid != euid {
            return .unsafePermissions(path: path, reason: "Symlink is not owned by the current user")
        }

        guard let resolvedPtr = Darwin.realpath(path, nil) else {
            if errno == ENOENT {
                return .notFound(path: path)
            }
            return .unsafePermissions(path: path, reason: String(cString: strerror(errno)))
        }
        defer { Darwin.free(resolvedPtr) }
        let resolved = String(cString: resolvedPtr)
        if containsUnsafeScalar(resolved) || !resolved.unicodeScalars.starts(with: "/".unicodeScalars) {
            return .invalid(reason: "Resolved socket path is invalid")
        }

        var meta = stat()
        if Darwin.lstat(resolved, &meta) != 0 {
            if errno == ENOENT {
                return .notFound(path: path)
            }
            return .unsafePermissions(path: resolved, reason: String(cString: strerror(errno)))
        }

        guard (meta.st_mode & S_IFMT) == S_IFSOCK else {
            return .unsafePermissions(path: resolved, reason: "Not a Unix domain socket")
        }
        guard meta.st_uid == euid else {
            return .unsafePermissions(path: resolved, reason: "Not owned by current user")
        }

        let mode = meta.st_mode & 0o7777
        if (mode & 0o022) != 0 {
            let parent = (resolved as NSString).deletingLastPathComponent
            var parentMeta = stat()
            let parentPrivate = !parent.isEmpty
                && Darwin.lstat(parent, &parentMeta) == 0
                && (parentMeta.st_mode & S_IFMT) == S_IFDIR
                && parentMeta.st_uid == euid
                && (parentMeta.st_mode & 0o077) == 0
            if !parentPrivate {
                return .unsafePermissions(
                    path: resolved,
                    reason: "Socket permissions are too open (\(String(mode, radix: 8)))"
                )
            }
        }

        return .available(path: resolved)
    }

    static func probe(
        agent: SshAgentKind,
        customSocket: String,
        environment: SshAgentEnvironment = .current()
    ) -> SshAgentAvailability {
        let candidateList: [String]
        switch candidates(for: agent, customSocket: customSocket, environment: environment) {
        case .success(let list):
            candidateList = list
        case .failure(.invalid(let reason)):
            return .invalid(reason: reason)
        }

        if candidateList.isEmpty {
            return .notFound(path: nil)
        }

        var firstMissing: String?
        for candidate in candidateList {
            switch verifySocket(at: candidate) {
            case .available(let resolved):
                return .available(path: resolved)
            case .notFound(let missingPath):
                if firstMissing == nil {
                    firstMissing = missingPath ?? candidate
                }
            case .unsafePermissions(let path, let reason):
                return .unsafePermissions(path: path, reason: reason)
            case .invalid(let reason):
                return .invalid(reason: reason)
            }
        }

        return .notFound(path: firstMissing)
    }
}

/// Runs `SshAgentProbe` off `@MainActor` and publishes the latest availability state back to UI.
@MainActor
final class SshAgentStatusModel: ObservableObject {
    @Published private(set) var availability: SshAgentAvailability?
    @Published private(set) var isChecking = false
    private var probeTask: Task<Void, Never>?

    func refresh(
        agentRaw: String,
        customSocket: String,
        environment: SshAgentEnvironment = .current()
    ) {
        probeTask?.cancel()
        guard let agent = SshAgentKind(rawValue: agentRaw) else {
            availability = .invalid(reason: "Unknown SSH agent \(agentRaw)")
            isChecking = false
            return
        }
        isChecking = true
        probeTask = Task {
            let result = await Task.detached(priority: .utility) {
                SshAgentProbe.probe(
                    agent: agent,
                    customSocket: customSocket,
                    environment: environment
                )
            }.value
            guard !Task.isCancelled else { return }
            self.availability = result
            self.isChecking = false
        }
    }

    deinit {
        probeTask?.cancel()
    }
}
