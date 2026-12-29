import CoreGraphics
import Darwin
import Foundation
import WebKit

// `BrowserSurfaceSpec` lives in `Models.swift` (shared with `thurm-ios` / `LayoutNode.browser`).

/// Placement options when opening a browser preview surface via `browser.open`.
struct BrowserPlacement: Codable, Equatable, Sendable {
    var split: SplitDirName?
    var float: Bool
    var frame: [Double]?
    var minimized: Bool
    var tab: Bool
    var background: Bool
    var reuse: Bool

    init(
        split: SplitDirName? = nil,
        float: Bool = false,
        frame: [Double]? = nil,
        minimized: Bool = false,
        tab: Bool = false,
        background: Bool = false,
        reuse: Bool = false
    ) {
        self.split = split
        self.float = float
        self.frame = frame
        self.minimized = minimized
        self.tab = tab
        self.background = background
        self.reuse = reuse
    }

    var modeLabel: String {
        if float || minimized || frame != nil { return "float" }
        if tab { return "tab" }
        return "split"
    }
}

/// Strict URL scheme, scalar, authority, loopback, and navigation policy for browser surfaces.
enum BrowserURLPolicy {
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

    /// Rejects control scalars, line/paragraph separators, and Unicode format/bidi scalars.
    static func hasUnsafeScalars(_ text: String) -> Bool {
        for scalar in text.unicodeScalars {
            if isUnsafeScalar(scalar) {
                return true
            }
        }
        return false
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

    /// Strips unsafe control/format/bidi/line-separator scalars and truncates cleanly.
    static func sanitizedText(_ raw: String, maxScalars: Int = 8192) -> String {
        guard maxScalars > 0 else { return "" }
        var out: [UnicodeScalar] = []
        out.reserveCapacity(min(raw.unicodeScalars.count, maxScalars))
        var truncated = false
        for scalar in raw.unicodeScalars {
            let v = scalar.value
            if v == 0x09 || v == 0x0A || v == 0x0D {
                let replacement: UnicodeScalar = v == 0x0A ? scalar : UnicodeScalar(0x20)!
                if out.count < maxScalars {
                    out.append(replacement)
                } else {
                    truncated = true
                    break
                }
                continue
            }
            if isUnsafeScalar(scalar) {
                continue
            }
            if out.count < maxScalars {
                out.append(scalar)
            } else {
                truncated = true
                break
            }
        }
        var result = String(String.UnicodeScalarView(out))
        if truncated {
            result += "\u{2026}"
        }
        return result
    }

    private static func hexNibble(_ byte: UInt8) -> UInt8? {
        switch byte {
        case 0x30...0x39: return byte - 0x30
        case 0x41...0x46: return byte - 0x41 + 10
        case 0x61...0x66: return byte - 0x61 + 10
        default: return nil
        }
    }

    /// Validates and normalizes an `http://` or `https://` URL string, matching `thurm_proto::validate_browser_url`.
    static func validateWebURLString(_ raw: String) -> String? {
        guard !raw.isEmpty, raw.utf8.count <= maxURLBytes else { return nil }
        for scalar in raw.unicodeScalars {
            if isUnsafeScalar(scalar) || scalar.properties.isWhitespace {
                return nil
            }
        }

        // Manually decode %XX into bytes so malformed UTF-8 cannot cause nil bypasses.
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
              TerminalURLPolicy.isAllowedWebURL(url) else {
            return nil
        }
        return normalized
    }

    static func validateWebURL(_ raw: String) -> URL? {
        guard let normalized = validateWebURLString(raw) else { return nil }
        return URL(string: normalized)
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
        var addr = in6_addr()
        return inner.withCString { inet_pton(AF_INET6, $0, &addr) == 1 }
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

    private static func isValidDNSLabel(_ label: Substring) -> Bool {
        guard !label.isEmpty, label.count <= 63 else { return false }
        guard !label.hasPrefix("-"), !label.hasSuffix("-") else { return false }
        return label.utf8.allSatisfy { b in
            (b >= 0x41 && b <= 0x5A)
                || (b >= 0x61 && b <= 0x7A)
                || (b >= 0x30 && b <= 0x39)
                || b == 0x2D
        }
    }

    /// Mirrors Rust `thurm_remote::policy::is_loopback_host` (handles `localhost`, `localhost.`,
    /// `*.localhost`, canonical `127.0.0.0/8`, `0.0.0.0`, `[::1]`, `[::]`, and IPv4-mapped IPv6).
    static func isLoopbackHost(_ rawHost: String) -> Bool {
        guard !rawHost.isEmpty else { return false }
        if rawHost.hasPrefix("[") && rawHost.hasSuffix("]") {
            let inner = String(rawHost.dropFirst().dropLast())
            return isLoopbackIPv6(inner)
        }
        if rawHost.contains(":") {
            // Bare IPv6 string (such as `URL.host` without brackets)
            return isLoopbackIPv6(rawHost)
        }

        let parts = rawHost.split(separator: ".", omittingEmptySubsequences: false)
        if parts.count == 4 && parts.allSatisfy(isCanonicalIPv4Part) {
            let first = Int(parts[0])!
            let allZero = parts.allSatisfy { $0 == "0" }
            return first == 127 || allZero
        }
        // Reject non-canonical IPv4 numeric/octal/hex strings from matching loopback.
        if (1...4).contains(parts.count) && parts.allSatisfy(isIPv4NumericPart) {
            return false
        }

        let normalized = rawHost.hasSuffix(".") ? String(rawHost.dropLast()) : rawHost
        let lower = normalized.lowercased()
        if lower == "localhost" { return true }
        let suffix = ".localhost"
        if lower.count > suffix.count && lower.hasSuffix(suffix) {
            let prefix = normalized.dropLast(suffix.count)
            return prefix.split(separator: ".", omittingEmptySubsequences: false).allSatisfy(isValidDNSLabel)
        }
        return false
    }

    private static func isLoopbackIPv6(_ inner: String) -> Bool {
        guard !inner.isEmpty, !inner.contains("%") else { return false }
        var addr = in6_addr()
        guard inner.withCString({ inet_pton(AF_INET6, $0, &addr) == 1 }) else { return false }
        let bytes = withUnsafeBytes(of: &addr) { Array($0) }
        guard bytes.count == 16 else { return false }
        // ::1
        let prefixZero = bytes[0..<15].allSatisfy { $0 == 0 }
        if prefixZero && (bytes[15] == 1 || bytes[15] == 0) {
            return true
        }
        // ::ffff:A.B.C.D
        let isV4Mapped = bytes[0..<10].allSatisfy { $0 == 0 } && bytes[10] == 0xFF && bytes[11] == 0xFF
        if isV4Mapped {
            let a = bytes[12], b = bytes[13], c = bytes[14], d = bytes[15]
            return a == 127 || (a == 0 && b == 0 && c == 0 && d == 0)
        }
        return false
    }

    /// Parses `(scheme, host, port, rest)` from a validated `http`/`https` URL string.
    /// IPv6 hosts retain brackets (e.g. `[::1]`).
    static func parseAuthority(from raw: String) -> (scheme: String, host: String, port: Int, rest: String)? {
        guard let normalized = validateWebURLString(raw),
              let schemeRange = normalized.range(of: "://") else {
            return nil
        }
        let scheme = String(normalized[..<schemeRange.lowerBound])
        let after = String(normalized[schemeRange.upperBound...])
        let endIdx = after.firstIndex(where: { $0 == "/" || $0 == "?" || $0 == "#" }) ?? after.endIndex
        let authority = String(after[..<endIdx])
        let rest = String(after[endIdx...])
        let defaultPort = scheme == "https" ? 443 : 80

        let host: String
        let port: Int
        if authority.hasPrefix("[") {
            guard let closeIdx = authority.firstIndex(of: "]") else { return nil }
            host = String(authority[...closeIdx])
            let portPart = authority[authority.index(after: closeIdx)...]
            if portPart.isEmpty {
                port = defaultPort
            } else if portPart.hasPrefix(":"), let p = Int(portPart.dropFirst()) {
                port = p
            } else {
                return nil
            }
        } else if let colon = authority.firstIndex(of: ":") {
            host = String(authority[..<colon])
            guard let p = Int(authority[authority.index(after: colon)...]) else { return nil }
            port = p
        } else {
            host = authority
            port = defaultPort
        }
        return (scheme, host, port, rest)
    }

    static func parseAuthorityHostPort(_ url: URL) -> (host: String, port: Int)? {
        guard let parsed = parseAuthority(from: url.absoluteString) else { return nil }
        return (parsed.host, parsed.port)
    }

    /// Normalizes user-typed address bar text:
    /// - Rejects unsafe scalars and disallowed explicit schemes (`javascript:`, `file:`, `about:`, etc.).
    /// - `:port` shorthand -> `http://localhost:port`.
    /// - Exact authority host matching `isLoopbackHost` -> `http://`, otherwise `https://`.
    static func normalizeAddressBarInput(_ raw: String) -> URL? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !hasUnsafeScalars(trimmed) else { return nil }
        if trimmed.unicodeScalars.contains(where: { $0.properties.isWhitespace }) {
            return nil
        }

        if trimmed.contains("://") {
            return validateWebURL(trimmed)
        }
        // Check for explicit scheme without `://` (e.g. `javascript:alert(1)`, `data:...`, `about:blank`, `file:/etc/passwd`)
        // while still allowing bare `host:port` (where port is all digits) or `[::1]:port` or `:5173`.
        if trimmed.hasPrefix(":") {
            return validateWebURL("http://localhost\(trimmed)")
        }
        if !trimmed.hasPrefix("["),
           let colonIdx = trimmed.firstIndex(of: ":") {
            let prefix = String(trimmed[..<colonIdx])
            let suffix = trimmed[trimmed.index(after: colonIdx)...]
            let portEnd = suffix.firstIndex(where: { $0 == "/" || $0 == "?" || $0 == "#" }) ?? suffix.endIndex
            let afterColon = suffix[..<portEnd]
            let isPort = !afterColon.isEmpty && afterColon.utf8.allSatisfy { $0 >= 0x30 && $0 <= 0x39 }
            if !isPort && TerminalURLPolicy.normalizeRFC3986Scheme(prefix) != nil {
                // Explicit non-port scheme (e.g., javascript:, data:, about:, mailto:, file:)
                return nil
            }
        }

        let endIdx = trimmed.firstIndex(where: { $0 == "/" || $0 == "?" || $0 == "#" }) ?? trimmed.endIndex
        let authority = String(trimmed[..<endIdx])
        let hostCandidate: String
        if authority.hasPrefix("[") {
            guard let closeIdx = authority.firstIndex(of: "]") else { return nil }
            hostCandidate = String(authority[...closeIdx])
        } else if let colonIdx = authority.firstIndex(of: ":") {
            hostCandidate = String(authority[..<colonIdx])
        } else {
            hostCandidate = authority
        }

        let defaultScheme = isLoopbackHost(hostCandidate) ? "http" : "https"
        return validateWebURL("\(defaultScheme)://\(trimmed)")
    }

    /// Strict navigation policy for `WKNavigationDelegate.decidePolicyFor`.
    static func navigationDecision(
        url: URL?,
        isMainFrame: Bool,
        host: HostId,
        activeLocalPort: Int?
    ) -> WKNavigationActionPolicy {
        guard let url else { return .cancel }
        let raw = url.absoluteString
        guard !hasUnsafeScalars(raw) else { return .cancel }

        if isMainFrame {
            guard let parsed = parseAuthority(from: raw) else { return .cancel }
            if host != localHost && isLoopbackHost(parsed.host) {
                if let activeLocalPort,
                   (parsed.host.lowercased() == "localhost" || parsed.host == "127.0.0.1"),
                   parsed.port == activeLocalPort {
                    return .allow
                }
                return .cancel
            }
            return .allow
        }

        // Subframe rules
        let lower = raw.lowercased()
        if lower == "about:blank" {
            return .allow
        }
        if let scheme = url.scheme?.lowercased(), scheme == "about",
           (url as NSURL).resourceSpecifier?.lowercased() == "srcdoc" {
            return .allow
        }

        guard let parsed = parseAuthority(from: raw) else { return .cancel }
        if host != localHost && isLoopbackHost(parsed.host) {
            if let activeLocalPort,
               (parsed.host.lowercased() == "localhost" || parsed.host == "127.0.0.1"),
               parsed.port == activeLocalPort {
                return .allow
            }
            return .cancel
        }
        return .allow
    }

    /// Builds a `WKContentRuleList` JSON blocking subresource requests targeting loopback hosts
    /// on ports other than `activeLocalPort` (prevents remote pages from probing local Mac ports).
    static func remoteContentRuleListJSON(activeLocalPort: Int?) -> String {
        let subresourceTypes = ["image", "style-sheet", "script", "font", "raw", "svg-document", "media", "popup"]
        let loopbackHostPatterns = [
            "([^/?#]*@)?localhost\\.?([:/?#].*)?$",
            "([^/?#]*@)?[^/?#]+\\.localhost\\.?([:/?#].*)?$",
            "([^/?#]*@)?127\\.[0-9]+(\\.[0-9]+)?(\\.[0-9]+)?\\.?([:/?#].*)?$",
            "([^/?#]*@)?127\\.0x[0-9a-f]+(\\.[0-9a-fx]+)?(\\.[0-9a-fx]+)?\\.?([:/?#].*)?$",
            "([^/?#]*@)?0*177\\.[0-9]+(\\.[0-9]+)?(\\.[0-9]+)?\\.?([:/?#].*)?$",
            "([^/?#]*@)?0*177\\.0x[0-9a-f]+(\\.[0-9a-fx]+)?(\\.[0-9a-fx]+)?\\.?([:/?#].*)?$",
            "([^/?#]*@)?0+\\.[0-9]+(\\.[0-9]+)?(\\.[0-9]+)?\\.?([:/?#].*)?$",
            "([^/?#]*@)?[0-9]+\\.?([:/?#].*)?$",
            "([^/?#]*@)?0x[0-9a-f]+\\.?([:/?#].*)?$",
            "([^/?#]*@)?0x0*7f\\.[0-9a-fx]+(\\.[0-9a-fx]+)?(\\.[0-9a-fx]+)?\\.?([:/?#].*)?$",
            "([^/?#]*@)?0x0+\\.[0-9a-fx]+(\\.[0-9a-fx]+)?(\\.[0-9a-fx]+)?\\.?([:/?#].*)?$",
            "([^/?#]*@)?\\[[0:]*0*1?\\]([:/?#].*)?$",
            "([^/?#]*@)?\\[[0:]*ffff:127\\.[0-9]+(\\.[0-9]+)?(\\.[0-9]+)?\\]([:/?#].*)?$",
            "([^/?#]*@)?\\[[0:]*ffff:0+\\.0+\\.0+\\.0+\\]([:/?#].*)?$",
            "([^/?#]*@)?\\[[0:]*ffff:0*7f[0-9a-f][0-9a-f]:[0-9a-f]+\\]([:/?#].*)?$",
            "([^/?#]*@)?\\[[0:]*ffff:0+:0+\\]([:/?#].*)?$",
            "([^/?#]*@)?\\[[0:]*127\\.[0-9]+(\\.[0-9]+)?(\\.[0-9]+)?\\]([:/?#].*)?$",
            "([^/?#]*@)?\\[[0:]*7f[0-9a-f][0-9a-f]:[0-9a-f]+\\]([:/?#].*)?$",
        ]
        var rules: [[String: Any]] = []
        for schemePrefix in ["^https?://", "^wss?://"] {
            for hostPattern in loopbackHostPatterns {
                rules.append([
                    "trigger": [
                        "url-filter": "\(schemePrefix)\(hostPattern)",
                        "resource-type": subresourceTypes,
                    ],
                    "action": ["type": "block"],
                ])
            }
        }
        if let port = activeLocalPort, (1...65535).contains(port) {
            let allowPatterns = [
                "^https?://localhost:\(port)$",
                "^https?://localhost:\(port)[/?#]",
                "^https?://127\\.0\\.0\\.1:\(port)$",
                "^https?://127\\.0\\.0\\.1:\(port)[/?#]",
                "^wss?://localhost:\(port)$",
                "^wss?://localhost:\(port)[/?#]",
                "^wss?://127\\.0\\.0\\.1:\(port)$",
                "^wss?://127\\.0\\.0\\.1:\(port)[/?#]",
            ]
            for pattern in allowPatterns {
                rules.append([
                    "trigger": [
                        "url-filter": pattern,
                        "resource-type": subresourceTypes,
                    ],
                    "action": ["type": "ignore-previous-rules"],
                ])
            }
        }
        return JSON.encode(rules)
    }
}

// MARK: - Telemetry Entries & Bounded Ring Buffer

struct BrowserConsoleEntry: Codable, Equatable, Sendable {
    let level: String
    let message: String
    let source: String
    let line: Int
    let column: Int
    let timestampMs: UInt64

    static let allowedLevels: Set<String> = ["log", "info", "warn", "error", "debug"]

    init(level: String, message: String, source: String = "", line: Int = 0, column: Int = 0, timestampMs: UInt64 = 0) {
        self.level = Self.allowedLevels.contains(level) ? level : "log"
        self.message = BrowserURLPolicy.sanitizedText(message, maxScalars: 8192)
        self.source = BrowserURLPolicy.sanitizedText(source, maxScalars: 2048)
        self.line = max(0, min(line, 10_000_000))
        self.column = max(0, min(column, 10_000_000))
        self.timestampMs = timestampMs
    }

    init?(handlerBody: Any) {
        guard let dict = handlerBody as? [String: Any],
              let rawLevel = dict["level"] as? String,
              let rawMessage = dict["message"] as? String else {
            return nil
        }
        let level = rawLevel.lowercased()
        guard Self.allowedLevels.contains(level) else { return nil }
        let source = dict["source"] as? String ?? ""
        let line = (dict["line"] as? NSNumber)?.intValue ?? 0
        let column = (dict["column"] as? NSNumber)?.intValue ?? 0
        let ts = (dict["timestampMs"] as? NSNumber)?.uint64Value ?? UInt64(Date().timeIntervalSince1970 * 1000)
        self.init(level: level, message: rawMessage, source: source, line: line, column: column, timestampMs: ts)
    }

    var jsonObject: [String: Any] {
        [
            "level": level,
            "message": message,
            "source": source,
            "line": line,
            "column": column,
            "timestamp_ms": NSNumber(value: timestampMs),
        ]
    }
}

struct BrowserNetworkEntry: Codable, Equatable, Sendable {
    let method: String
    let url: String
    let status: Int
    let durationMs: Int
    let resourceType: String
    let error: String?
    let timestampMs: UInt64

    static let allowedResourceTypes: Set<String> = ["fetch", "xhr", "other"]

    init(
        method: String,
        url: String,
        status: Int,
        durationMs: Int,
        resourceType: String,
        error: String? = nil,
        timestampMs: UInt64 = 0
    ) {
        let cleanMethod = BrowserURLPolicy.sanitizedText(method.uppercased(), maxScalars: 32)
        self.method = cleanMethod.isEmpty ? "GET" : cleanMethod
        self.url = BrowserURLPolicy.sanitizedText(url, maxScalars: 8192)
        self.status = max(0, min(status, 999))
        self.durationMs = max(0, min(durationMs, 86_400_000))
        let lowerType = resourceType.lowercased()
        self.resourceType = Self.allowedResourceTypes.contains(lowerType) ? lowerType : "other"
        self.error = error.map { BrowserURLPolicy.sanitizedText($0, maxScalars: 1024) }.flatMap { $0.isEmpty ? nil : $0 }
        self.timestampMs = timestampMs
    }

    init?(handlerBody: Any) {
        guard let dict = handlerBody as? [String: Any],
              let rawMethod = dict["method"] as? String,
              let rawURL = dict["url"] as? String else {
            return nil
        }
        let status = (dict["status"] as? NSNumber)?.intValue ?? 0
        let durationDouble = (dict["durationMs"] as? NSNumber)?.doubleValue ?? 0
        let durationMs = durationDouble.isFinite ? Int(max(0, min(durationDouble.rounded(), 86_400_000))) : 0
        let resourceType = dict["resourceType"] as? String ?? "fetch"
        let error = dict["error"] as? String
        let ts = (dict["timestampMs"] as? NSNumber)?.uint64Value ?? UInt64(Date().timeIntervalSince1970 * 1000)
        self.init(
            method: rawMethod,
            url: rawURL,
            status: status,
            durationMs: durationMs,
            resourceType: resourceType,
            error: error,
            timestampMs: ts
        )
    }

    var jsonObject: [String: Any] {
        var out: [String: Any] = [
            "method": method,
            "url": url,
            "status": status,
            "duration_ms": durationMs,
            "resource_type": resourceType,
            "timestamp_ms": NSNumber(value: timestampMs),
        ]
        if let error {
            out["error"] = error
        }
        return out
    }
}

struct BrowserRingBuffer<T: Sendable>: Sendable {
    let capacity: Int
    private var storage: [T] = []

    init(capacity: Int = 500) {
        self.capacity = max(1, capacity)
    }

    var count: Int { storage.count }
    var isEmpty: Bool { storage.isEmpty }

    mutating func append(_ element: T) {
        if storage.count >= capacity {
            storage.removeFirst(storage.count - capacity + 1)
        }
        storage.append(element)
    }

    func snapshot(limit: Int? = nil) -> [T] {
        guard let limit else { return storage }
        let clamped = max(0, limit)
        if clamped == 0 { return [] }
        if clamped >= storage.count { return storage }
        return Array(storage.suffix(clamped))
    }

    mutating func clear() {
        storage.removeAll(keepingCapacity: true)
    }
}

// MARK: - Remote Forward Lease Tracker

/// Reference-counted tracker of remote loopback port forwards held by browser surfaces.
/// Preserves the user-entered `logicalHost` (`localhost`, `127.0.0.1`, `[::1]`, `sub.localhost`)
/// for display in the address bar and layout persistence while `WKWebView` loads `localhost:<localPort>`.
struct BrowserForwardLease: Equatable, Sendable {
    struct LeaseRecord: Equatable, Sendable {
        let forwardId: UInt64
        var refCount: Int
        var createdByBrowser: Bool
        let host: HostId
        var logicalHost: String
        let remotePort: Int
        let localPort: Int
    }

    struct SurfaceLease: Equatable, Sendable {
        let forwardId: UInt64
        let host: HostId
        var logicalHost: String
        let remotePort: Int
        let localPort: Int
    }

    private(set) var records: [UInt64: LeaseRecord] = [:]
    private(set) var surfaceLeases: [String: SurfaceLease] = [:]

    func lease(for surfaceID: String) -> SurfaceLease? {
        surfaceLeases[surfaceID]
    }

    func record(for forwardId: UInt64) -> LeaseRecord? {
        records[forwardId]
    }

    /// Binds `surfaceID` to `forward`. Returns any previously held `forwardId`s whose refcount
    /// dropped to zero and `createdByBrowser == true` (so the caller can close them off-main).
    @discardableResult
    mutating func acquire(
        surfaceID: String,
        forward: ForwardInfo,
        createdByBrowser: Bool,
        logicalHost: String
    ) -> [UInt64] {
        var toClose: [UInt64] = []
        if let existing = surfaceLeases[surfaceID] {
            if existing.forwardId == forward.id && existing.localPort == forward.localPort {
                surfaceLeases[surfaceID]?.logicalHost = logicalHost
                records[forward.id]?.logicalHost = logicalHost
                return []
            }
            if let closedId = release(surfaceID: surfaceID) {
                toClose.append(closedId)
            }
        }

        surfaceLeases[surfaceID] = SurfaceLease(
            forwardId: forward.id,
            host: forward.host,
            logicalHost: logicalHost,
            remotePort: forward.remotePort,
            localPort: forward.localPort
        )
        if var rec = records[forward.id] {
            rec.refCount += 1
            rec.createdByBrowser = rec.createdByBrowser || createdByBrowser
            rec.logicalHost = logicalHost
            records[forward.id] = rec
        } else {
            records[forward.id] = LeaseRecord(
                forwardId: forward.id,
                refCount: 1,
                createdByBrowser: createdByBrowser,
                host: forward.host,
                logicalHost: logicalHost,
                remotePort: forward.remotePort,
                localPort: forward.localPort
            )
        }
        return toClose
    }

    /// Releases `surfaceID`'s forward lease. Returns the `forwardId` to close iff it was created
    /// by a browser surface and its refcount reached zero.
    @discardableResult
    mutating func release(surfaceID: String) -> UInt64? {
        guard let existing = surfaceLeases.removeValue(forKey: surfaceID) else { return nil }
        guard var rec = records[existing.forwardId] else { return nil }
        rec.refCount -= 1
        if rec.refCount <= 0 {
            records.removeValue(forKey: existing.forwardId)
            return rec.createdByBrowser ? existing.forwardId : nil
        }
        records[existing.forwardId] = rec
        return nil
    }

    /// Reconciles active forwards from `Remotes.shared.forwards`. Drops any surface lease whose
    /// forward vanished or moved to a different local port, returning affected `surfaceID`s.
    mutating func reconcile(activeForwards: [ForwardInfo]) -> [String] {
        let byID = Dictionary(activeForwards.map { ($0.id, $0) }, uniquingKeysWith: { a, _ in a })
        var brokenSurfaces: [String] = []
        for (surfaceID, lease) in surfaceLeases {
            if let live = byID[lease.forwardId], live.localPort == lease.localPort, live.host == lease.host {
                continue
            }
            brokenSurfaces.append(surfaceID)
        }
        for surfaceID in brokenSurfaces {
            _ = release(surfaceID: surfaceID)
        }
        return brokenSurfaces.sorted()
    }

    /// Rewrites a logical loopback URL (`http://127.0.0.1:5173/app?a=1`) to `http://localhost:<localPort>/app?a=1`.
    static func logicalToForwardedURL(_ logicalURL: URL, localPort: Int) -> URL? {
        guard (1...65535).contains(localPort),
              let parsed = BrowserURLPolicy.parseAuthority(from: logicalURL.absoluteString),
              BrowserURLPolicy.isLoopbackHost(parsed.host) else {
            return nil
        }
        return URL(string: "\(parsed.scheme)://localhost:\(localPort)\(parsed.rest)")
    }

    /// Rewrites an active forwarded URL (`http://localhost:<localPort>/app`) back to its logical
    /// loopback host/port (`http://127.0.0.1:5173/app` or `http://[::1]:5173/app`).
    static func forwardedToLogicalURL(
        _ forwardedURL: URL,
        logicalHost: String,
        remotePort: Int,
        localPort: Int
    ) -> URL? {
        guard (1...65535).contains(remotePort),
              let parsed = BrowserURLPolicy.parseAuthority(from: forwardedURL.absoluteString) else {
            return nil
        }
        let lowerHost = parsed.host.lowercased()
        guard (lowerHost == "localhost" || lowerHost == "127.0.0.1") && parsed.port == localPort else {
            return nil
        }
        let defaultPort = parsed.scheme == "https" ? 443 : 80
        let portSuffix = remotePort == defaultPort ? "" : ":\(remotePort)"
        let normalizedHost: String
        if logicalHost.contains(":") && !logicalHost.hasPrefix("[") {
            normalizedHost = "[\(logicalHost)]"
        } else {
            normalizedHost = logicalHost
        }
        return URL(string: "\(parsed.scheme)://\(normalizedHost)\(portSuffix)\(parsed.rest)")
    }
}

// MARK: - Hardened JS Library

enum BrowserScriptLibrary {
    static let inspectorWorldName = "thurm-inspector"

    /// Injected at `.atDocumentStart` in `WKContentWorld.page` with `forMainFrameOnly: true`.
    /// Captures original APIs and message handlers upfront inside a closure before page scripts execute.
    static let consoleAndNetworkCaptureJS = #"""
(() => {
    if (window.__thurmTelemetryInstalled) return;
    try {
        Object.defineProperty(window, '__thurmTelemetryInstalled', { value: true, configurable: false, enumerable: false });
    } catch (_) {
        window.__thurmTelemetryInstalled = true;
    }

    const webkitRef = window.webkit;
    const handlersRef = webkitRef && webkitRef.messageHandlers;
    const consoleHandler = handlersRef && handlersRef.thurmConsole;
    const networkHandler = handlersRef && handlersRef.thurmNetwork;
    const postConsole = consoleHandler && typeof consoleHandler.postMessage === 'function'
        ? consoleHandler.postMessage.bind(consoleHandler)
        : null;
    const postNetwork = networkHandler && typeof networkHandler.postMessage === 'function'
        ? networkHandler.postMessage.bind(networkHandler)
        : null;

    const origStringify = JSON.stringify;
    const origDateNow = Date.now;
    const origPerfNow = (typeof performance !== 'undefined' && typeof performance.now === 'function')
        ? performance.now.bind(performance)
        : () => origDateNow();
    const OrigError = Error;
    const slice = Array.prototype.slice;

    const truncate = (str, maxLen) => {
        const s = String(str);
        return s.length > maxLen ? s.slice(0, maxLen) : s;
    };

    const formatArg = (arg) => {
        if (arg === null) return 'null';
        if (arg === undefined) return 'undefined';
        const t = typeof arg;
        if (t === 'string') return arg;
        if (t === 'number' || t === 'boolean' || t === 'bigint') return String(arg);
        if (arg instanceof OrigError) {
            return arg.stack || (arg.name + ': ' + arg.message);
        }
        try {
            const seen = new WeakSet();
            return origStringify(arg, (k, v) => {
                if (typeof v === 'object' && v !== null) {
                    if (seen.has(v)) return '[Circular]';
                    seen.add(v);
                }
                return v;
            });
        } catch (_) {
            try { return String(arg); } catch (_) { return '[Object]'; }
        }
    };

    const parseCallerLocation = () => {
        try {
            const stack = new OrigError().stack;
            if (!stack) return { source: '', line: 0, column: 0 };
            const lines = String(stack).split('\n');
            for (let i = 0; i < lines.length; i++) {
                const line = lines[i].trim();
                if (!line || line.includes('__thurmTelemetry') || line.includes('parseCallerLocation')) continue;
                const m = line.match(/(https?:\/\/[^\s)]+|@?[^\s@)]+):(\d+):(\d+)/);
                if (m) {
                    return {
                        source: truncate(m[1].replace(/^@/, ''), 1024),
                        line: Number(m[2]) || 0,
                        column: Number(m[3]) || 0,
                    };
                }
            }
        } catch (_) {}
        return { source: '', line: 0, column: 0 };
    };

    const emitConsole = (level, message, loc) => {
        if (!postConsole) return;
        try {
            postConsole({
                level: String(level),
                message: truncate(message, 8192),
                source: loc && loc.source ? truncate(loc.source, 1024) : '',
                line: (loc && Number(loc.line)) || 0,
                column: (loc && Number(loc.column)) || 0,
                timestampMs: origDateNow(),
            });
        } catch (_) {}
    };

    if (window.console) {
        for (const level of ['log', 'info', 'warn', 'error', 'debug']) {
            const orig = typeof window.console[level] === 'function' ? window.console[level].bind(window.console) : null;
            window.console[level] = function (...args) {
                try {
                    const msg = slice.call(args).map(formatArg).join(' ');
                    emitConsole(level, msg, parseCallerLocation());
                } catch (_) {}
                if (orig) return orig.apply(window.console, args);
            };
        }
    }

    window.addEventListener('error', (ev) => {
        try {
            const msg = ev && ev.message ? String(ev.message) : 'Uncaught error';
            emitConsole('error', msg, {
                source: (ev && ev.filename) || '',
                line: (ev && ev.lineno) || 0,
                column: (ev && ev.colno) || 0,
            });
        } catch (_) {}
    });

    window.addEventListener('unhandledrejection', (ev) => {
        try {
            const reason = ev && 'reason' in ev ? formatArg(ev.reason) : 'Unhandled rejection';
            emitConsole('error', 'Unhandled Promise Rejection: ' + reason, parseCallerLocation());
        } catch (_) {}
    });

    const sanitizeNetworkURL = (raw) => {
        try {
            const u = new URL(String(raw), window.location.href);
            u.username = '';
            u.password = '';
            return truncate(u.href, 4096);
        } catch (_) {
            return truncate(String(raw || ''), 4096);
        }
    };

    const emitNetwork = (entry) => {
        if (!postNetwork) return;
        try {
            postNetwork({
                method: truncate(String(entry.method || 'GET').toUpperCase(), 32),
                url: sanitizeNetworkURL(entry.url || ''),
                status: Number(entry.status) || 0,
                durationMs: Math.max(0, Math.round(Number(entry.durationMs) || 0)),
                resourceType: entry.resourceType === 'xhr' ? 'xhr' : 'fetch',
                error: entry.error ? truncate(String(entry.error), 1024) : null,
                timestampMs: origDateNow(),
            });
        } catch (_) {}
    };

    if (typeof window.fetch === 'function') {
        const origFetch = window.fetch.bind(window);
        window.fetch = function (input, init) {
            const start = origPerfNow();
            let method = 'GET';
            let reqURL = '';
            try {
                if (typeof input === 'string' || input instanceof URL) {
                    reqURL = String(input);
                } else if (input && typeof input === 'object') {
                    reqURL = input.url || '';
                    if (input.method) method = String(input.method);
                }
                if (init && init.method) method = String(init.method);
            } catch (_) {}

            return origFetch(input, init).then(
                (resp) => {
                    emitNetwork({
                        method,
                        url: resp && resp.url ? resp.url : reqURL,
                        status: resp ? resp.status : 0,
                        durationMs: origPerfNow() - start,
                        resourceType: 'fetch',
                        error: null,
                    });
                    return resp;
                },
                (err) => {
                    emitNetwork({
                        method,
                        url: reqURL,
                        status: 0,
                        durationMs: origPerfNow() - start,
                        resourceType: 'fetch',
                        error: err && err.message ? err.message : String(err),
                    });
                    throw err;
                }
            );
        };
    }

    if (typeof XMLHttpRequest !== 'undefined' && XMLHttpRequest.prototype) {
        const origOpen = XMLHttpRequest.prototype.open;
        const origSend = XMLHttpRequest.prototype.send;
        const xhrMeta = new WeakMap();

        XMLHttpRequest.prototype.open = function (method, url) {
            try {
                xhrMeta.set(this, { method: String(method || 'GET'), url: String(url || '') });
            } catch (_) {}
            return origOpen.apply(this, arguments);
        };

        XMLHttpRequest.prototype.send = function () {
            const meta = xhrMeta.get(this) || { method: 'GET', url: '' };
            const start = origPerfNow();
            let finished = false;
            const record = (errMsg) => {
                if (finished) return;
                finished = true;
                let status = 0;
                let finalURL = meta.url;
                try { status = Number(this.status) || 0; } catch (_) {}
                try { if (this.responseURL) finalURL = String(this.responseURL); } catch (_) {}
                emitNetwork({
                    method: meta.method,
                    url: finalURL,
                    status,
                    durationMs: origPerfNow() - start,
                    resourceType: 'xhr',
                    error: errMsg || null,
                });
            };
            this.addEventListener('loadend', () => {
                const status = (() => { try { return Number(this.status) || 0; } catch (_) { return 0; } })();
                record(status === 0 ? 'network error' : null);
            });
            this.addEventListener('abort', () => record('aborted'));
            this.addEventListener('timeout', () => record('timeout'));
            return origSend.apply(this, arguments);
        };
    }
})();
"""#

    /// Evaluated ONLY in isolated `WKContentWorld.world(name: "thurm-inspector")`.
    /// Uses saved prototype methods so page DOM clobbering cannot hijack selector/attribute reading.
    static let pickerRuntimeJS = #"""
(() => {
    if (typeof globalThis.__thurmCleanupPicker === 'function') {
        try { globalThis.__thurmCleanupPicker(); } catch (_) {}
    }

    const pickerHandler = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.thurmPicker;
    const postPicker = pickerHandler && typeof pickerHandler.postMessage === 'function'
        ? pickerHandler.postMessage.bind(pickerHandler)
        : null;

    const elGetAttr = Element.prototype.getAttribute;
    const elGetBoundingClientRect = Element.prototype.getBoundingClientRect;
    const elMatches = Element.prototype.matches;
    const docQSA = Document.prototype.querySelectorAll;
    const docElementFromPoint = Document.prototype.elementFromPoint;
    const docCreateElement = Document.prototype.createElement;
    const nodeAppendChild = Node.prototype.appendChild;
    const nodeRemove = Element.prototype.remove;
    const nodeTextGetter = Object.getOwnPropertyDescriptor(Node.prototype, 'textContent').get;
    const nodeParentGetter = Object.getOwnPropertyDescriptor(Node.prototype, 'parentElement').get;
    const elTagGetter = Object.getOwnPropertyDescriptor(Element.prototype, 'tagName').get;
    const elIdGetter = Object.getOwnPropertyDescriptor(Element.prototype, 'id').get;
    const elClassListGetter = Object.getOwnPropertyDescriptor(Element.prototype, 'classList').get;
    const elAttrsGetter = Object.getOwnPropertyDescriptor(Element.prototype, 'attributes').get;
    const winGetComputedStyle = window.getComputedStyle.bind(window);
    const cssEscape = (typeof CSS !== 'undefined' && typeof CSS.escape === 'function')
        ? CSS.escape.bind(CSS)
        : (s) => String(s).replace(/[^a-zA-Z0-9_-]/g, (c) => '\\' + c);

    const overlay = docCreateElement.call(document, 'div');
    elGetAttr; // keep reference live
    overlay.setAttribute('data-thurm-picker-overlay', '1');
    overlay.style.cssText = [
        'position:fixed',
        'pointer-events:none',
        'z-index:2147483647',
        'border:2px solid #3b82f6',
        'background:rgba(59,130,246,0.14)',
        'border-radius:3px',
        'box-sizing:border-box',
        'display:none',
        'transition:all 40ms ease-out',
    ].join(';');

    const badge = docCreateElement.call(document, 'div');
    badge.style.cssText = [
        'position:fixed',
        'pointer-events:none',
        'z-index:2147483647',
        'background:#111827',
        'color:#f9fafb',
        'font:600 11px/1.3 -apple-system,BlinkMacSystemFont,monospace',
        'padding:2px 6px',
        'border-radius:4px',
        'max-width:340px',
        'white-space:nowrap',
        'overflow:hidden',
        'text-overflow:ellipsis',
        'display:none',
    ].join(';');

    const mountRoot = document.documentElement || document.body;
    if (mountRoot) {
        nodeAppendChild.call(mountRoot, overlay);
        nodeAppendChild.call(mountRoot, badge);
    }

    const isOverlayNode = (el) => {
        if (!el || el === overlay || el === badge) return true;
        try { return elGetAttr.call(el, 'data-thurm-picker-overlay') === '1'; } catch (_) { return false; }
    };

    const buildSelector = (el) => {
        if (!el || el.nodeType !== 1) return '';
        const parts = [];
        let cur = el;
        while (cur && cur.nodeType === 1 && parts.length < 8) {
            const tag = String(elTagGetter.call(cur) || 'div').toLowerCase();
            const idVal = String(elIdGetter.call(cur) || '');
            if (idVal) {
                const candidate = '#' + cssEscape(idVal);
                try {
                    if (docQSA.call(document, candidate).length === 1) {
                        parts.unshift(candidate);
                        break;
                    }
                } catch (_) {}
            }
            let seg = tag;
            const clsList = elClassListGetter.call(cur);
            if (clsList && clsList.length > 0) {
                let added = 0;
                for (let i = 0; i < clsList.length && added < 2; i++) {
                    const cls = String(clsList[i] || '');
                    if (cls && !cls.startsWith('__thurm')) {
                        seg += '.' + cssEscape(cls);
                        added++;
                    }
                }
            }
            const parent = nodeParentGetter.call(cur);
            if (parent) {
                let sameTagCount = 0;
                let nth = 0;
                const children = parent.children || [];
                for (let i = 0; i < children.length; i++) {
                    const sib = children[i];
                    if (String(elTagGetter.call(sib) || '').toLowerCase() === tag) {
                        sameTagCount++;
                        if (sib === cur) nth = sameTagCount;
                    }
                }
                if (sameTagCount > 1 && nth > 0) {
                    seg += ':nth-of-type(' + nth + ')';
                }
            }
            parts.unshift(seg);
            if (tag === 'body' || tag === 'html') break;
            cur = parent;
        }
        const selector = parts.join(' > ');
        try {
            if (docQSA.call(document, selector).length >= 1) return selector;
        } catch (_) {}
        return String(elTagGetter.call(el) || 'div').toLowerCase();
    };

    const extractAttributes = (el) => {
        const out = {};
        try {
            const attrs = elAttrsGetter.call(el);
            if (!attrs) return out;
            const limit = Math.min(attrs.length, 24);
            for (let i = 0; i < limit; i++) {
                const a = attrs[i];
                if (!a || !a.name) continue;
                const name = String(a.name).slice(0, 64);
                const val = String(a.value || '').slice(0, 256);
                out[name] = val;
            }
        } catch (_) {}
        return out;
    };

    const extractStyles = (el) => {
        const props = [
            'display', 'position', 'width', 'height', 'margin', 'padding',
            'color', 'backgroundColor', 'fontFamily', 'fontSize', 'fontWeight',
            'border', 'borderRadius', 'zIndex', 'opacity', 'gap'
        ];
        const out = {};
        try {
            const cs = winGetComputedStyle(el);
            for (const p of props) {
                const val = cs[p];
                if (val !== undefined && val !== null && String(val) !== '') {
                    out[p] = String(val).slice(0, 256);
                }
            }
        } catch (_) {}
        return out;
    };

    let lastTarget = null;

    const highlightTarget = (el) => {
        if (!el || isOverlayNode(el)) {
            overlay.style.display = 'none';
            badge.style.display = 'none';
            lastTarget = null;
            return;
        }
        lastTarget = el;
        const r = elGetBoundingClientRect.call(el);
        overlay.style.display = 'block';
        overlay.style.left = r.left + 'px';
        overlay.style.top = r.top + 'px';
        overlay.style.width = Math.max(0, r.width) + 'px';
        overlay.style.height = Math.max(0, r.height) + 'px';

        const tag = String(elTagGetter.call(el) || '').toLowerCase();
        const idVal = String(elIdGetter.call(el) || '');
        const label = tag + (idVal ? '#' + idVal : '') + ' · ' + Math.round(r.width) + '×' + Math.round(r.height);
        badge.textContent = label;
        badge.style.display = 'block';
        const badgeTop = r.top >= 26 ? r.top - 24 : Math.min(window.innerHeight - 24, r.bottom + 4);
        const badgeLeft = Math.max(4, Math.min(window.innerWidth - 200, r.left));
        badge.style.top = badgeTop + 'px';
        badge.style.left = badgeLeft + 'px';
    };

    const cleanup = () => {
        document.removeEventListener('mousemove', onMouseMove, true);
        document.removeEventListener('click', onClick, true);
        document.removeEventListener('keydown', onKeyDown, true);
        try { nodeRemove.call(overlay); } catch (_) {}
        try { nodeRemove.call(badge); } catch (_) {}
        if (globalThis.__thurmCleanupPicker === cleanup) {
            delete globalThis.__thurmCleanupPicker;
        }
    };

    const onMouseMove = (ev) => {
        const el = docElementFromPoint.call(document, ev.clientX, ev.clientY);
        highlightTarget(el);
    };

    const onKeyDown = (ev) => {
        if (ev.key === 'Escape') {
            ev.preventDefault();
            ev.stopImmediatePropagation();
            cleanup();
            if (postPicker) {
                try { postPicker({ cancelled: true }); } catch (_) {}
            }
        }
    };

    const onClick = (ev) => {
        ev.preventDefault();
        ev.stopImmediatePropagation();
        const picked = docElementFromPoint.call(document, ev.clientX, ev.clientY) || lastTarget;
        cleanup();
        if (!picked || isOverlayNode(picked)) {
            if (postPicker) {
                try { postPicker({ cancelled: true }); } catch (_) {}
            }
            return;
        }
        const rect = elGetBoundingClientRect.call(picked);
        const selector = buildSelector(picked);
        const tagName = String(elTagGetter.call(picked) || '').toLowerCase();
        const attributes = extractAttributes(picked);
        const textPreview = String(nodeTextGetter.call(picked) || '').replace(/\s+/g, ' ').trim().slice(0, 240);
        const computedStyles = extractStyles(picked);
        if (postPicker) {
            try {
                postPicker({
                    cancelled: false,
                    selector,
                    tagName,
                    attributes,
                    textPreview,
                    boundingRect: {
                        x: Number(rect.left) || 0,
                        y: Number(rect.top) || 0,
                        width: Number(rect.width) || 0,
                        height: Number(rect.height) || 0,
                    },
                    computedStyles,
                    pageURL: String(window.location.href || ''),
                    pageTitle: String(document.title || ''),
                });
            } catch (_) {}
        }
    };

    globalThis.__thurmCleanupPicker = cleanup;
    document.addEventListener('mousemove', onMouseMove, { capture: true, passive: true });
    document.addEventListener('click', onClick, true);
    document.addEventListener('keydown', onKeyDown, true);
    return true;
})();
"""#

    static let cleanupPickerJS = #"""
if (typeof globalThis.__thurmCleanupPicker === 'function') {
    globalThis.__thurmCleanupPicker();
}
"""#

    /// Evaluated in `WKContentWorld.world(name: "thurm-inspector")` with `arguments: ["selector": selector]`.
    static let clickElementJS = #"""
const docQS = Document.prototype.querySelector;
const elScroll = Element.prototype.scrollIntoView;
const elClick = HTMLElement.prototype.click;
const elTagGetter = Object.getOwnPropertyDescriptor(Element.prototype, 'tagName').get;

const el = docQS.call(document, selector);
if (!el) {
    return { found: false };
}
try { elScroll.call(el, { block: 'center', inline: 'center' }); } catch (_) {}
if (typeof el.click === 'function') {
    try { elClick.call(el); } catch (_) { el.click(); }
} else {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, view: window }));
}
return {
    found: true,
    tag: String(elTagGetter.call(el) || '').toLowerCase(),
    selector: String(selector),
};
"""#

    /// Evaluated in `WKContentWorld.world(name: "thurm-inspector")` with parameterized arguments.
    static let waitConditionJS = #"""
const docQS = Document.prototype.querySelector;
const elGetBoundingClientRect = Element.prototype.getBoundingClientRect;
const winGetComputedStyle = window.getComputedStyle.bind(window);

let ok = true;
if (selector && selector.length > 0) {
    const el = docQS.call(document, selector);
    if (!el) {
        ok = false;
    } else if (visible) {
        const rect = elGetBoundingClientRect.call(el);
        const cs = winGetComputedStyle(el);
        if (!(rect.width > 0 && rect.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none')) {
            ok = false;
        }
    }
}
if (ok && text && text.length > 0) {
    const bodyText = document.body ? (document.body.innerText || document.body.textContent || '') : '';
    if (!bodyText.includes(text)) {
        ok = false;
    }
}
if (ok && requireLoad) {
    if (document.readyState !== 'complete') {
        ok = false;
    }
}
if (ok && urlSubstr && urlSubstr.length > 0) {
    if (!String(window.location.href || '').includes(urlSubstr)) {
        ok = false;
    }
}
return {
    satisfied: ok,
    url: String(window.location.href || ''),
    title: String(document.title || ''),
};
"""#

    /// Evaluated in `WKContentWorld.world(name: "thurm-inspector")` with `arguments: ["selector": selector]`.
    static let elementBoundingRectJS = #"""
const docQS = Document.prototype.querySelector;
const elScroll = Element.prototype.scrollIntoView;
const elGetBoundingClientRect = Element.prototype.getBoundingClientRect;

const el = docQS.call(document, selector);
if (!el) {
    return { found: false };
}
try { elScroll.call(el, { block: 'center', inline: 'center' }); } catch (_) {}
const r = elGetBoundingClientRect.call(el);
return {
    found: true,
    x: Number(r.left) || 0,
    y: Number(r.top) || 0,
    width: Number(r.width) || 0,
    height: Number(r.height) || 0,
};
"""#

    static let documentScrollSizeJS = #"""
const de = document.documentElement;
const body = document.body;
const w = Math.max(
    window.innerWidth || 0,
    de ? de.scrollWidth || 0 : 0,
    body ? body.scrollWidth || 0 : 0
);
const h = Math.max(
    window.innerHeight || 0,
    de ? de.scrollHeight || 0 : 0,
    body ? body.scrollHeight || 0 : 0
);
return { width: w, height: h };
"""#

    /// Evaluated in `WKContentWorld.page` via `callAsyncJavaScript` with `arguments: ["source": script]`.
    static let evalWrapperJS = #"""
const MAX_BYTES = 1048576;
const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
let val;
try {
    val = (0, eval)(source);
} catch (err) {
    if (err instanceof SyntaxError) {
        val = await AsyncFunction(source)();
    } else {
        throw err;
    }
}
if (val && typeof val.then === 'function') {
    val = await val;
}
if (val === undefined) {
    return { type: 'undefined', value: null };
}
if (val === null) {
    return { type: 'null', value: null };
}
const kind = typeof val;
if (kind === 'boolean' || kind === 'number') {
    if (kind === 'number' && !Number.isFinite(val)) {
        return { type: 'number', value: String(val) };
    }
    return { type: kind, value: val };
}
if (kind === 'string') {
    return {
        type: 'string',
        value: val.length > MAX_BYTES ? val.slice(0, MAX_BYTES) + '…' : val,
    };
}
if (kind === 'bigint') {
    return { type: 'bigint', value: String(val) };
}
try {
    const encoded = JSON.stringify(val);
    if (encoded === undefined) {
        return { type: kind, value: String(val).slice(0, MAX_BYTES) };
    }
    if (encoded.length > MAX_BYTES) {
        return { type: 'json', value: encoded.slice(0, MAX_BYTES) + '…', truncated: true };
    }
    return { type: 'json', value: JSON.parse(encoded) };
} catch (_) {
    return { type: kind, value: String(val).slice(0, MAX_BYTES) };
}
"""#
}

// MARK: - Pick Element -> Send to Agent Payload & Formatter

struct BrowserPickPayload: Sendable {
    var selector: String
    var tagName: String
    var attributes: [String: String]
    var textPreview: String
    var boundingRect: CGRect
    var computedStyles: [String: String]
    var consoleErrors: [BrowserConsoleEntry]
    var pageURL: String
    var logicalURL: String
    var host: HostId
    var pageTitle: String
    var note: String
    var pngData: Data?

    init(
        selector: String,
        tagName: String,
        attributes: [String: String] = [:],
        textPreview: String = "",
        boundingRect: CGRect = .zero,
        computedStyles: [String: String] = [:],
        consoleErrors: [BrowserConsoleEntry] = [],
        pageURL: String,
        logicalURL: String,
        host: HostId,
        pageTitle: String = "",
        note: String = "",
        pngData: Data? = nil
    ) {
        self.selector = selector
        self.tagName = tagName
        self.attributes = attributes
        self.textPreview = textPreview
        self.boundingRect = boundingRect
        self.computedStyles = computedStyles
        self.consoleErrors = consoleErrors
        self.pageURL = pageURL
        self.logicalURL = logicalURL
        self.host = host
        self.pageTitle = pageTitle
        self.note = note
        self.pngData = pngData
    }
}

enum BrowserAgentFormatter {
    static func formatPrompt(payload: BrowserPickPayload) -> String {
        let safeSelector = BrowserURLPolicy.sanitizedText(payload.selector, maxScalars: 512)
        let safeTag = BrowserURLPolicy.sanitizedText(payload.tagName, maxScalars: 64)
        let safeURL = BrowserURLPolicy.sanitizedText(
            payload.logicalURL.isEmpty ? payload.pageURL : payload.logicalURL,
            maxScalars: 1024
        )
        let safeTitle = BrowserURLPolicy.sanitizedText(payload.pageTitle, maxScalars: 256)
        let safeText = BrowserURLPolicy.sanitizedText(payload.textPreview, maxScalars: 512)
        let safeNote = BrowserURLPolicy.sanitizedText(payload.note, maxScalars: 4096)
            .trimmingCharacters(in: .whitespacesAndNewlines)

        var lines: [String] = []
        lines.append("## Browser Element Context")
        if !safeTitle.isEmpty {
            lines.append("- **Page**: \(safeTitle) (`\(safeURL)`)")
        } else {
            lines.append("- **URL**: `\(safeURL)`")
        }
        if payload.host != localHost {
            lines.append("- **Remote Host**: `\(BrowserURLPolicy.sanitizedText(payload.host, maxScalars: 128))`")
        }
        lines.append("- **Element**: `<\(safeTag)>` (`\(safeSelector)`)")
        lines.append(
            String(
                format: "- **Bounding Box**: `%.0f×%.0f` at `(%.0f, %.0f)`",
                payload.boundingRect.width,
                payload.boundingRect.height,
                payload.boundingRect.origin.x,
                payload.boundingRect.origin.y
            )
        )

        if !payload.attributes.isEmpty {
            let attrs = payload.attributes.keys.sorted().prefix(12).compactMap { key -> String? in
                let k = BrowserURLPolicy.sanitizedText(key, maxScalars: 64)
                let v = BrowserURLPolicy.sanitizedText(payload.attributes[key] ?? "", maxScalars: 160)
                return k.isEmpty ? nil : "\(k)=\"\(v)\""
            }
            if !attrs.isEmpty {
                lines.append("- **Attributes**: `\(attrs.joined(separator: " "))`")
            }
        }

        if !safeText.isEmpty {
            lines.append("- **Text**: \"\(safeText)\"")
        }

        if !payload.computedStyles.isEmpty {
            let styles = payload.computedStyles.keys.sorted().prefix(16).compactMap { key -> String? in
                let k = BrowserURLPolicy.sanitizedText(key, maxScalars: 48)
                let v = BrowserURLPolicy.sanitizedText(payload.computedStyles[key] ?? "", maxScalars: 120)
                return k.isEmpty || v.isEmpty ? nil : "\(k): \(v)"
            }
            if !styles.isEmpty {
                lines.append("- **Computed Styles**: `\(styles.joined(separator: "; "))`")
            }
        }

        if !payload.consoleErrors.isEmpty {
            lines.append("")
            lines.append("### Recent Console Errors")
            for entry in payload.consoleErrors.suffix(10) {
                let msg = BrowserURLPolicy.sanitizedText(entry.message, maxScalars: 512)
                let src = BrowserURLPolicy.sanitizedText(entry.source, maxScalars: 256)
                if !src.isEmpty {
                    lines.append("- `\(msg)` (\(src):\(entry.line))")
                } else {
                    lines.append("- `\(msg)`")
                }
            }
        }

        if !safeNote.isEmpty {
            lines.append("")
            lines.append("### Note")
            lines.append(safeNote)
        }

        return lines.joined(separator: "\n")
    }
}
