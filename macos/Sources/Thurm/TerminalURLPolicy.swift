import AppKit

/// Pure URL scheme validation, scalar sanitization, and trust-policy decision logic for links
/// clicked in terminal panes (Cmd+click, Cmd+Option+click, context menu).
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

    /// Checks both raw `url.absoluteString` and percent-decoded `url.absoluteString` so
    /// macOS 14+ `URL(string:)` auto-percent-encoding of bidi/format/line-separator scalars
    /// cannot smuggle unsafe characters past the check.
    static func hasUnsafeURLScalars(_ url: URL) -> Bool {
        let raw = url.absoluteString
        if hasUnsafeScalars(raw, allowPercentDecodedWhitespace: false) {
            return true
        }
        if let decoded = raw.removingPercentEncoding,
           hasUnsafeScalars(decoded, allowPercentDecodedWhitespace: true) {
            return true
        }
        return false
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

    /// Strict web-URL check (`http` / `https` only, no unsafe scalars).
    static func isAllowedWebURL(_ url: URL) -> Bool {
        guard let scheme = normalizedScheme(of: url) else { return false }
        return alwaysAllowedSchemes.contains(scheme)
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
            return .allow(normalizedScheme: scheme)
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

    var openURL: (URL) -> Bool = { NSWorkspace.shared.open($0) }

    var resolveHandlerAppName: (URL) -> String = { url in
        guard let appURL = NSWorkspace.shared.urlForApplication(toOpen: url) else {
            return "Unknown application"
        }
        let name = FileManager.default.displayName(atPath: appURL.path)
        if !name.isEmpty {
            return name
        }
        return appURL.deletingPathExtension().lastPathComponent.isEmpty
            ? "Unknown application"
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
        SessionManager.shared.config.trustedURLSchemes = updated
        _ = Core.shared.setSetting("terminal.trusted_url_schemes", value: updated)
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
                persistTrustedScheme(scheme)
                return openURL(url)
            }
        }
    }

    private static func presentPromptAlert(
        url: URL,
        scheme: String,
        handlerAppName: String,
        sourceHost: HostId?
    ) -> TerminalURLPolicy.PromptOutcome {
        let alert = NSAlert()
        alert.alertStyle = .warning
        if let sourceHost, sourceHost != localHost {
            alert.messageText = "Open \"\(scheme)://\" link from \(sourceHost)?"
        } else {
            alert.messageText = "Open \"\(scheme)://\" link?"
        }
        let displayURL = TerminalURLPolicy.sanitizedDisplayString(url.absoluteString)
        let displayApp = TerminalURLPolicy.sanitizedDisplayString(handlerAppName, maxScalars: 120)
        alert.informativeText = "\(displayURL)\n\nApplication: \(displayApp)"

        // Cancel is the safe default button (Return and Escape both cancel).
        let cancelButton = alert.addButton(withTitle: "Cancel")
        cancelButton.keyEquivalent = "\r"
        let openOnceButton = alert.addButton(withTitle: "Open Once")
        openOnceButton.keyEquivalent = ""
        let alwaysAllowButton = alert.addButton(withTitle: "Always Allow \(scheme)://")
        alwaysAllowButton.keyEquivalent = ""

        switch alert.runModal() {
        case .alertSecondButtonReturn:
            return .openOnce
        case .alertThirdButtonReturn:
            return .alwaysAllow
        default:
            return .cancel
        }
    }
}
