import AppKit

/// Pure URL scheme validation, scalar sanitization, and trust-policy decision logic for links
/// clicked in terminal panes (Cmd+click, Cmd+Option+click, context menu, plugin `ui.open`).
///
/// Daemon-supplied URLs (`Tailscale.swift`, `PairPhone.swift`) and explicit local file-reference
/// paths (`TerminalFileReference.swift`) stay on their own stricter `http`/`https` or file-reveal
/// paths and do not go through custom scheme policies.
enum TerminalURLPolicy {
    enum DenyReason: Equatable, Sendable {
        case invalidURL
        case unsafeScalars
        case blockedScheme(String)
        case policyNever(String)
    }

    enum Decision: Equatable, Sendable {
        case allow(normalizedScheme: String)
        case deny(DenyReason)
        case prompt(scheme: String)
    }

    enum PromptOutcome: Equatable, Sendable {
        case cancel
        case openOnce
        case alwaysAllow
    }

    static let maxSchemeLength = 64
    static let maxDisplayLength = 240

    /// Dangerous schemes that must NEVER be opened or allowlisted from terminal links, even when
    /// `custom_url_schemes = "always"` or listed in `trusted_url_schemes`.
    static let blockedSchemes: Set<String> = [
        "javascript",
        "data",
        "vbscript",
        "blob",
        "about",
        "file",
        "applescript",
        "osascript",
        "shortcuts",
        "x-man-page",
        "scripteditor",
        "x-apple.scripteditor",
    ]

    /// Network-mount and remote-shell schemes that must NEVER be silently auto-opened under
    /// `custom_url_schemes = "always"` or added to `trusted_url_schemes`. They either deny under
    /// `"never"` or prompt interactively.
    static let promptOnlySchemes: Set<String> = [
        "smb",
        "afp",
        "nfs",
        "cifs",
        "ssh",
        "telnet",
        "vnc",
        "rdp",
    ]

    static let alwaysAllowedSchemes: Set<String> = ["http", "https"]

    /// Inspects `unicodeScalars` directly (per AGENTS.md, never `Character`) and returns `true` if
    /// any scalar is a control, format (bidi override/isolate, zero-width, Arabic prepend), or
    /// line/paragraph separator character.
    static func hasUnsafeScalars(_ text: String) -> Bool {
        hasUnsafeScalars(text, allowPercentDecodedWhitespace: false)
    }

    private static func hasUnsafeScalars(_ text: String, allowPercentDecodedWhitespace: Bool) -> Bool {
        for scalar in text.unicodeScalars {
            let v = scalar.value
            if allowPercentDecodedWhitespace && (v == 0x09 || v == 0x0A || v == 0x0D) {
                continue
            }
            if v <= 0x1F || v == 0x7F || (0x80...0x9F).contains(v) {
                return true
            }
            switch scalar.properties.generalCategory {
            case .control, .format, .lineSeparator, .paragraphSeparator:
                return true
            default:
                break
            }
        }
        return false
    }

    private static func hexNibble(_ byte: UInt8) -> UInt8? {
        switch byte {
        case 0x30...0x39: return byte - 0x30
        case 0x41...0x46: return byte - 0x41 + 10
        case 0x61...0x66: return byte - 0x61 + 10
        default: return nil
        }
    }

    /// Manually decodes `%XX` escapes into raw bytes so non-UTF-8 sequences like `%FF` cannot cause
    /// `removingPercentEncoding` to return `nil` and fail open on adjacent `%00`/`%07`/`%E2%80%AE`.
    private static func percentDecodedBytesLossy(_ raw: String) -> [UInt8] {
        let utf8 = Array(raw.utf8)
        var out: [UInt8] = []
        out.reserveCapacity(utf8.count)
        var i = 0
        while i < utf8.count {
            if utf8[i] == 0x25, i + 2 < utf8.count,
               let hi = hexNibble(utf8[i + 1]),
               let lo = hexNibble(utf8[i + 2]) {
                out.append((hi << 4) | lo)
                i += 3
            } else {
                out.append(utf8[i])
                i += 1
            }
        }
        return out
    }

    /// Checks both raw `url.absoluteString` and manually percent-decoded bytes/UTF-8 scalars
    /// (failing closed on `%FF` + `%E2%80%AE` or `%FF/%00` smuggling).
    static func hasUnsafeURLScalars(_ url: URL) -> Bool {
        let raw = url.absoluteString
        if hasUnsafeScalars(raw, allowPercentDecodedWhitespace: false) {
            return true
        }
        let decodedBytes = percentDecodedBytesLossy(raw)
        for byte in decodedBytes {
            if byte == 0x09 || byte == 0x0A || byte == 0x0D {
                continue
            }
            if byte <= 0x1F || byte == 0x7F {
                return true
            }
        }
        let decodedString = String(decoding: decodedBytes, as: UTF8.self)
        return hasUnsafeScalars(decodedString, allowPercentDecodedWhitespace: true)
    }

    /// Strips control/format/bidi/line-separator scalars and truncates safely for alert UI display.
    static func sanitizedDisplayString(_ raw: String, maxScalars: Int = maxDisplayLength) -> String {
        var scalars: [UnicodeScalar] = []
        scalars.reserveCapacity(min(raw.unicodeScalars.count, maxScalars))
        var truncated = false
        for scalar in raw.unicodeScalars {
            let v = scalar.value
            if v == 0x09 || v == 0x0A || v == 0x0D {
                if scalars.count < maxScalars {
                    scalars.append(UnicodeScalar(0x20)!)
                } else {
                    truncated = true
                    break
                }
                continue
            }
            if v <= 0x1F || v == 0x7F || (0x80...0x9F).contains(v) {
                continue
            }
            switch scalar.properties.generalCategory {
            case .control, .format, .lineSeparator, .paragraphSeparator:
                continue
            default:
                if scalars.count < maxScalars {
                    scalars.append(scalar)
                } else {
                    truncated = true
                }
            }
            if truncated { break }
        }
        var out = String(String.UnicodeScalarView(scalars))
        if truncated { out += "\u{2026}" }
        return out
    }

    /// Formats approval review text so control, format, bidi, CR, and separator scalars are
    /// visibly escaped without dropping or truncating any content.
    static func escapedApprovalDisplayString(_ raw: String) -> (text: String, hadUnsafeScalars: Bool) {
        var out = String()
        out.reserveCapacity(raw.utf8.count)
        var hadUnsafe = false
        for scalar in raw.unicodeScalars {
            let v = scalar.value
            if v == 0x0A || v == 0x09 {
                out.unicodeScalars.append(scalar)
                continue
            }
            if v == 0x0D {
                out.append("\\r")
                hadUnsafe = true
                continue
            }
            let isUnsafe: Bool
            if v <= 0x1F || v == 0x7F || (0x80...0x9F).contains(v)
                || scalar.properties.isDefaultIgnorableCodePoint
            {
                isUnsafe = true
            } else {
                switch scalar.properties.generalCategory {
                case .control, .format, .lineSeparator, .paragraphSeparator:
                    isUnsafe = true
                default:
                    isUnsafe = false
                }
            }
            if isUnsafe {
                out.append(String(format: "\\u{%04X}", v))
                hadUnsafe = true
            } else {
                out.unicodeScalars.append(scalar)
            }
        }
        return (out, hadUnsafe)
    }

    /// Formats a scheme prefix matching authority (`vscode://`) vs non-authority (`mailto:`) URLs.
    static func formattedSchemePrefix(_ scheme: String, url: URL) -> String {
        url.absoluteString.lowercased().hasPrefix("\(scheme)://") ? "\(scheme)://" : "\(scheme):"
    }

    /// Validates `raw` against RFC 3986 scheme syntax (`[a-z][a-z0-9+.-]*`) using `unicodeScalars`,
    /// returning the lowercase ASCII scheme or `nil`.
    static func normalizeRFC3986Scheme(_ raw: String) -> String? {
        let scalars = Array(raw.unicodeScalars)
        guard !scalars.isEmpty, scalars.count <= maxSchemeLength else { return nil }
        guard scalars.allSatisfy({ $0.isASCII }) else { return nil }
        let first = scalars[0].value
        let firstAlpha = (first >= 0x41 && first <= 0x5A) || (first >= 0x61 && first <= 0x7A)
        guard firstAlpha else { return nil }
        for s in scalars.dropFirst() {
            let v = s.value
            let valid = (v >= 0x41 && v <= 0x5A)
                || (v >= 0x61 && v <= 0x7A)
                || (v >= 0x30 && v <= 0x39)
                || v == 0x2B || v == 0x2E || v == 0x2D
            guard valid else { return nil }
        }
        return raw.lowercased()
    }

    static func isBlockedScheme(_ scheme: String) -> Bool {
        guard let normalized = normalizeRFC3986Scheme(scheme) else { return true }
        return blockedSchemes.contains(normalized)
    }

    static func normalizedScheme(of url: URL) -> String? {
        guard !hasUnsafeURLScalars(url),
              let raw = url.scheme
        else { return nil }
        return normalizeRFC3986Scheme(raw)
    }

    /// Strict web-URL check (`http` / `https` only, non-empty host, no unsafe scalars).
    static func isAllowedWebURL(_ url: URL) -> Bool {
        guard let scheme = normalizedScheme(of: url),
              alwaysAllowedSchemes.contains(scheme),
              let host = url.host,
              !host.isEmpty
        else { return false }
        return true
    }

    /// Evaluates what to do for `url` given `policy` and `trustedSchemes`.
    static func evaluate(
        _ url: URL,
        policy: CustomURLSchemesPolicy,
        trustedSchemes: [String]
    ) -> Decision {
        if hasUnsafeURLScalars(url) {
            return .deny(.unsafeScalars)
        }
        guard let scheme = url.scheme.flatMap(normalizeRFC3986Scheme) else {
            return .deny(.invalidURL)
        }
        if blockedSchemes.contains(scheme) {
            return .deny(.blockedScheme(scheme))
        }
        if alwaysAllowedSchemes.contains(scheme) {
            guard let host = url.host, !host.isEmpty else {
                return .deny(.invalidURL)
            }
            return .allow(normalizedScheme: scheme)
        }
        if promptOnlySchemes.contains(scheme) {
            return policy == .never ? .deny(.policyNever(scheme)) : .prompt(scheme: scheme)
        }
        let trusted = Set(trustedSchemes.compactMap(normalizeRFC3986Scheme))
        if trusted.contains(scheme) {
            return .allow(normalizedScheme: scheme)
        }
        switch policy {
        case .never:
            return .deny(.policyNever(scheme))
        case .always:
            return .allow(normalizedScheme: scheme)
        case .ask:
            return .prompt(scheme: scheme)
        }
    }
}

/// Evaluates terminal URL links against `TerminalURLPolicy` and invokes `NSWorkspace.shared.open`
/// only after explicit allow / confirmation, with injectable seams for deterministic unit testing.
@MainActor
final class TerminalURLRouter {
    static let shared = TerminalURLRouter()
    static let unknownHandlerName = "Unknown application"

    var openURL: (URL) -> Bool = { NSWorkspace.shared.open($0) }

    var resolveHandlerAppName: (URL) -> String = { url in
        guard let appURL = NSWorkspace.shared.urlForApplication(toOpen: url) else {
            return TerminalURLRouter.unknownHandlerName
        }
        let name = FileManager.default.displayName(atPath: appURL.path)
        if !name.isEmpty {
            return name
        }
        return appURL.deletingPathExtension().lastPathComponent.isEmpty
            ? TerminalURLRouter.unknownHandlerName
            : appURL.deletingPathExtension().lastPathComponent
    }

    var confirmHandler: (
        _ url: URL,
        _ scheme: String,
        _ handlerAppName: String,
        _ sourceHost: HostId?
    ) -> TerminalURLPolicy.PromptOutcome = { url, scheme, handlerAppName, sourceHost in
        TerminalURLRouter.presentPromptAlert(
            url: url,
            scheme: scheme,
            handlerAppName: handlerAppName,
            sourceHost: sourceHost
        )
    }

    var persistTrustedScheme: (_ scheme: String) -> Void = { scheme in
        let existing = SessionManager.shared.config.trustedURLSchemes
        guard let updated = TrustedURLSchemeList.adding(scheme, to: existing) else { return }
        if let err = Core.shared.setSetting("terminal.trusted_url_schemes", value: updated) {
            tlog("failed to persist trusted URL scheme \(scheme): \(err)")
            return
        }
        SessionManager.shared.config.trustedURLSchemes = updated
        SettingsWindow.shared.reload()
    }

    @discardableResult
    func open(
        _ url: URL,
        sourceHost: HostId? = nil,
        config: AppConfig = SessionManager.shared.config
    ) -> Bool {
        let decision = TerminalURLPolicy.evaluate(
            url,
            policy: config.customURLSchemes,
            trustedSchemes: config.trustedURLSchemes
        )
        switch decision {
        case .allow:
            return openURL(url)
        case .deny:
            return false
        case .prompt(let scheme):
            let handlerName = resolveHandlerAppName(url)
            switch confirmHandler(url, scheme, handlerName, sourceHost) {
            case .cancel:
                return false
            case .openOnce:
                return openURL(url)
            case .alwaysAllow:
                guard !TerminalURLPolicy.promptOnlySchemes.contains(scheme),
                      handlerName != Self.unknownHandlerName else {
                    return openURL(url)
                }
                let opened = openURL(url)
                if opened {
                    persistTrustedScheme(scheme)
                }
                return opened
            }
        }
    }

    static func makePromptAlert(
        url: URL,
        scheme: String,
        handlerAppName: String,
        sourceHost: HostId?,
        allowAlwaysAllow: Bool = true
    ) -> (alert: NSAlert, includesAlwaysAllow: Bool) {
        let alert = NSAlert()
        alert.alertStyle = .warning
        let schemePrefix = TerminalURLPolicy.formattedSchemePrefix(scheme, url: url)
        if let sourceHost, sourceHost != localHost {
            let safeHost = TerminalURLPolicy.sanitizedDisplayString(sourceHost, maxScalars: 64)
            alert.messageText = "Open \"\(schemePrefix)\" link from \(safeHost)?"
        } else {
            alert.messageText = "Open \"\(schemePrefix)\" link?"
        }
        let displayURL = TerminalURLPolicy.sanitizedDisplayString(url.absoluteString)
        let displayApp = TerminalURLPolicy.sanitizedDisplayString(handlerAppName, maxScalars: 120)
        alert.informativeText = "\(displayURL)\n\nApplication: \(displayApp)"

        // Cancel is the first button and bound to Escape; action buttons have empty keyEquivalent
        // so accidental Return cannot open an untrusted link.
        let cancelButton = alert.addButton(withTitle: "Cancel")
        cancelButton.keyEquivalent = "\u{1B}"
        let openOnceButton = alert.addButton(withTitle: "Open Once")
        openOnceButton.keyEquivalent = ""

        let allowsAlways = allowAlwaysAllow
            && !TerminalURLPolicy.promptOnlySchemes.contains(scheme)
            && handlerAppName != unknownHandlerName
        if allowsAlways {
            let alwaysAllowButton = alert.addButton(withTitle: "Always Allow \(schemePrefix)")
            alwaysAllowButton.keyEquivalent = ""
        }
        return (alert, allowsAlways)
    }

    private static func presentPromptAlert(
        url: URL,
        scheme: String,
        handlerAppName: String,
        sourceHost: HostId?
    ) -> TerminalURLPolicy.PromptOutcome {
        let (alert, includesAlwaysAllow) = makePromptAlert(
            url: url,
            scheme: scheme,
            handlerAppName: handlerAppName,
            sourceHost: sourceHost
        )
        switch alert.runModal() {
        case .alertSecondButtonReturn:
            return .openOnce
        case .alertThirdButtonReturn where includesAlwaysAllow:
            return .alwaysAllow
        default:
            return .cancel
        }
    }
}
