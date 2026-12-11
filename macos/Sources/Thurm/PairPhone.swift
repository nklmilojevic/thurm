import AppKit
import CoreImage
import CryptoKit
import Network
import SwiftUI

/// Settings › Remotes › Pair iPhone: a QR code the iOS app scans (this Mac: host, user, host
/// keys, push relay), and the device keys it hands back, kept in `~/.ssh/authorized_keys`.
enum PhonePairing {
    /// Comment marking a device key in authorized_keys.
    static let commentPrefix = "thurm-ios:"
    /// Prefix marking an Iroh device registration line (`thurm-iroh:<64-hex> <device>`).
    static let irohRegistrationPrefix = "thurm-iroh:"
    /// A device may run remote commands (probe, start the daemon) and reach the daemon socket:
    /// no terminal, agent or X11 forwarding.
    static let keyOptions = "restrict,port-forwarding"

    /// `SHA256:<base64>` fingerprints of this Mac's ssh host keys (`ssh-keygen -lf`).
    static func hostKeyFingerprints(dir: URL = URL(fileURLWithPath: "/etc/ssh")) -> [String] {
        ["ssh_host_ed25519_key.pub", "ssh_host_ecdsa_key.pub", "ssh_host_rsa_key.pub"].compactMap { name in
            guard let line = try? String(contentsOf: dir.appendingPathComponent(name), encoding: .utf8) else {
                return nil
            }
            return fingerprint(publicKeyLine: line)
        }
    }

    static func fingerprint(publicKeyLine line: String) -> String? {
        let parts = line.split(separator: " ")
        guard parts.count >= 2, let blob = Data(base64Encoded: String(parts[1])) else { return nil }
        let digest = Data(SHA256.hash(data: blob)).base64EncodedString()
        return "SHA256:" + digest.replacingOccurrences(of: "=", with: "")
    }

    /// A `[[remote]]` host for the code, as `pairing_hosts` describes it: its address, user and
    /// port from `ssh -G`, its host keys from this Mac's known hosts, and its daemon's own
    /// Tailscale address when it serves over Tailscale.
    struct RemoteHost: Identifiable, Equatable, Sendable {
        var name: String
        /// Where the phone connects: `ssh -G`'s hostname until edited.
        var address: String
        var port: Int
        var user: String
        var hostKeys: [String]
        var socket: String?
        /// The ProxyJump or ProxyCommand the Mac uses for it (the phone can't).
        var proxy: String?
        /// Why the phone can't use ssh to it.
        var error: String?
        /// Its daemon over Tailscale (`wss://…/v1/connect`), from its `TailscaleStatus`.
        var tailnet: String?
        /// Its plain tailnet endpoints (`ws://…/v1/connect`), for a tailnet without HTTPS.
        var plain: [String] = []
        /// Its daemon's Iroh peer-to-peer QUIC EndpointId (64-char lowercase hex).
        var irohEndpointId: String? = nil
        /// Optional custom `https://` Iroh relay URL advertised by this host.
        var irohRelayUrl: String? = nil
        /// Daemon identity (`daemon_id`) from `pairing_hosts` when known.
        var daemonId: String? = nil
        /// Host-book P-256 signing public key (`sync_key`) from `pairing_hosts` when known.
        var syncKey: String? = nil
        /// Checked in the sheet.
        var included: Bool
        var id: String { name }

        init(name: String, address: String, port: Int = 22, user: String, hostKeys: [String],
             socket: String? = nil, proxy: String? = nil, error: String? = nil, tailnet: String? = nil,
             irohEndpointId: String? = nil, irohRelayUrl: String? = nil,
             daemonId: String? = nil, syncKey: String? = nil) {
            self.name = name
            self.address = address
            self.port = port
            self.user = user
            self.hostKeys = hostKeys
            self.socket = socket
            self.proxy = proxy
            self.error = error
            self.tailnet = tailnet
            let validIroh = irohEndpointId.flatMap(PhonePairing.validIrohEndpointId)
            self.irohEndpointId = validIroh
            self.irohRelayUrl = validIroh != nil ? irohRelayUrl.flatMap(PhonePairing.validIrohRelayURL) : nil
            self.daemonId = daemonId
            self.syncKey = syncKey
            included = (error == nil && !hostKeys.isEmpty) || !(tailnet ?? "").isEmpty || validIroh != nil
        }

        /// The phone can trust it over ssh: the Mac knows its host keys.
        var hasSSH: Bool { error == nil && !hostKeys.isEmpty }

        /// The phone can reach it over Iroh peer-to-peer QUIC.
        var hasIroh: Bool { irohEndpointId.flatMap(PhonePairing.validIrohEndpointId) != nil }

        /// Over ssh, Tailscale, or Iroh (which needs no SSH host keys).
        var usable: Bool { hasSSH || !(tailnet ?? "").isEmpty || !plain.isEmpty || hasIroh }

        /// Its daemon's Tailscale addresses arrived: a host the phone could not trust over ssh
        /// becomes one it can reach, so it goes in the code.
        mutating func setTailnet(_ url: String?, plain routes: [String] = []) {
            let was = usable
            tailnet = url
            plain = routes
            if !was && usable { included = true }
        }

        /// Its daemon's Iroh endpoint arrived: a host without SSH becomes pairable over Iroh.
        mutating func setIroh(endpointId: String?, relayUrl: String? = nil) {
            let was = usable
            let validId = endpointId.flatMap(PhonePairing.validIrohEndpointId)
            irohEndpointId = validId
            irohRelayUrl = validId != nil ? relayUrl.flatMap(PhonePairing.validIrohRelayURL) : nil
            if !was && usable { included = true }
        }

        init?(json: Any?) {
            guard let d = json as? [String: Any], let name = jsonString(d["name"]) else { return nil }
            let daemonId = jsonString(d["daemon_id"]).flatMap { $0.isEmpty ? nil : $0 }
            let syncKey = jsonString(d["sync_key"]).flatMap { $0.isEmpty ? nil : $0 }
            let irohDict = d["iroh"] as? [String: Any]
            let irohId = jsonString(irohDict?["endpoint_id"]).flatMap(PhonePairing.validIrohEndpointId)
            let irohRelay = jsonString(irohDict?["relay_url"]).flatMap(PhonePairing.validIrohRelayURL)
            self.init(name: name, address: jsonString(d["host"]) ?? "", port: jsonInt(d["port"]) ?? 22,
                      user: jsonString(d["user"]) ?? "", hostKeys: d["host_keys"] as? [String] ?? [],
                      socket: jsonString(d["socket"]), proxy: jsonString(d["proxy"]),
                      error: jsonString(d["error"]),
                      irohEndpointId: irohId, irohRelayUrl: irohRelay,
                      daemonId: daemonId, syncKey: syncKey)
        }

        /// The phone can use ssh to it: host keys, and an address to connect to.
        var phoneSSH: Bool { hasSSH && !address.trimmingCharacters(in: .whitespaces).isEmpty }

        /// Checked, and something the phone can connect to and trust: over Tailscale or Iroh, the
        /// ssh address may be empty.
        var inCode: Bool {
            included && (phoneSSH || !(tailnet ?? "").isEmpty || !plain.isEmpty || hasIroh)
        }

        /// Its entry in the code (`PairedHost` in the iOS app). An app that knows `tailnet` or
        /// `iroh` connects there first, and over ssh when it has host keys.
        var payload: [String: Any] {
            var d: [String: Any] = ["name": name, "host": address.trimmingCharacters(in: .whitespaces),
                                    "port": port, "user": user, "host_keys": phoneSSH ? hostKeys : []]
            if let socket { d["socket"] = socket }
            if let tailnet, !tailnet.isEmpty { d["tailnet"] = ["url": tailnet] }
            if !plain.isEmpty { d["tailnet_plain"] = plain }
            if let irohId = irohEndpointId.flatMap(PhonePairing.validIrohEndpointId) {
                var irohObj: [String: Any] = ["endpoint_id": irohId]
                if let relay = irohRelayUrl.flatMap(PhonePairing.validIrohRelayURL) {
                    irohObj["relay_url"] = relay
                }
                d["iroh"] = irohObj
            }
            if let daemonId, !daemonId.isEmpty { d["daemon_id"] = daemonId }
            return d
        }
    }

    /// The remote hosts the code carries.
    static func inCode(_ remotes: [RemoteHost]) -> [RemoteHost] {
        remotes.filter(\.inCode)
    }

    /// The ones Add Device Key authorizes the phone on: in the code, with ssh for the phone to use.
    /// A host left out of the code, or reached only over Tailscale/Iroh, never gets an SSH key.
    static func keyHosts(_ remotes: [RemoteHost]) -> [RemoteHost] {
        inCode(remotes).filter(\.phoneSSH)
    }

    /// The remote hosts in the code that advertise an Iroh endpoint and need `IrohAuthorizePeer`.
    static func irohHosts(_ remotes: [RemoteHost]) -> [RemoteHost] {
        inCode(remotes).filter(\.hasIroh)
    }

    /// The Tailscale addresses in a daemon's answer to `TailscaleStatus`: nil for an error (a
    /// daemon from before Tailscale) or no answer; otherwise the HTTPS address once served (nil
    /// before that) and the plain endpoints.
    static func tailnetRoutes(statusResponse resp: Any?) -> (url: String?, plain: [String])? {
        guard let v = JSON.variant(resp), v.name == "TailscaleStatus",
              let status = TailscaleStatus(json: v.payload)
        else { return nil }
        return (status.pairingURL, status.pairingPlain)
    }

    /// The Iroh endpoint in a daemon's answer to `IrohStatus`: nil for an error (an older daemon
    /// without Iroh), stopped listener, or invalid EndpointId; otherwise `(endpointId, relayUrl)`.
    static func irohRoute(statusResponse resp: Any?) -> (endpointId: String, relayUrl: String?)? {
        guard let v = JSON.variant(resp), v.name == "IrohStatus",
              let status = IrohStatusModel(json: v.payload)
        else { return nil }
        return status.pairingRoute
    }

    /// Strict `unicodeScalars` validation for control, format (bidi/zero-width), and Unicode
    /// line/paragraph separator scalars. Never iterates `Character` grapheme clusters.
    private static func isUnsafeControlOrFormatScalar(_ s: Unicode.Scalar) -> Bool {
        if CharacterSet.controlCharacters.contains(s) {
            return true
        }
        switch s.properties.generalCategory {
        case .control, .format, .lineSeparator, .paragraphSeparator:
            return true
        default:
            break
        }
        switch s.value {
        case 0x0600...0x0605, 0x061C, 0x200B...0x200F, 0x2028...0x202E, 0x2060...0x206F, 0xFEFF:
            return true
        default:
            return false
        }
    }

    /// Validates an Iroh EndpointId strictly on `unicodeScalars`: 64 lowercase ASCII hex chars,
    /// not all zeros, and zero control/format/line-separator scalars.
    static func validIrohEndpointId(_ raw: String) -> String? {
        guard !raw.unicodeScalars.contains(where: isUnsafeControlOrFormatScalar) else {
            return nil
        }
        let scalars = Array(raw.unicodeScalars)
        var start = 0
        var end = scalars.count
        while start < end && scalars[start] == " " { start += 1 }
        while end > start && scalars[end - 1] == " " { end -= 1 }
        let slice = scalars[start..<end]
        guard slice.count == 64 else { return nil }
        var allZero = true
        for s in slice {
            let v = s.value
            let isLowerHex = (0x30...0x39).contains(v) || (0x61...0x66).contains(v)
            guard isLowerHex else { return nil }
            if v != 0x30 { allZero = false }
        }
        guard !allZero else { return nil }
        return String(String.UnicodeScalarView(slice))
    }

    /// Validates an optional custom `https://` Iroh relay URL strictly on `unicodeScalars`.
    /// Rejects whitespace, control/format/line-separator scalars, backslashes, userinfo, query,
    /// fragment, and non-`https://` schemes.
    static func validIrohRelayURL(_ raw: String) -> String? {
        guard !raw.unicodeScalars.contains(where: isUnsafeControlOrFormatScalar) else {
            return nil
        }
        let trimmed = raw.trimmingCharacters(in: CharacterSet(charactersIn: " "))
        guard !trimmed.isEmpty, trimmed.utf8.count <= 512 else { return nil }
        for s in trimmed.unicodeScalars {
            if CharacterSet.whitespacesAndNewlines.contains(s)
                || s == "\\" || s == "?" || s == "#" || s == "@" {
                return nil
            }
        }
        let schemeScalars = trimmed.unicodeScalars.prefix(8)
        guard schemeScalars.count == 8,
              String(String.UnicodeScalarView(schemeScalars)).lowercased() == "https://",
              let url = URL(string: trimmed),
              url.scheme?.lowercased() == "https",
              url.user == nil, url.password == nil,
              url.query == nil, url.fragment == nil,
              let host = url.host, !host.isEmpty
        else { return nil }
        return trimmed
    }

    /// The plain endpoints the phone can use: `ws://` addresses, each once, IPv4 literals first,
    /// then IPv6, then names (a name may not resolve on the phone's tailnet, an address always does).
    static func plainRoutes(_ urls: [String]) -> [String] {
        var seen = Set<String>()
        let unique = urls.filter { $0.hasPrefix("ws://") && seen.insert($0).inserted }
        func rank(_ url: String) -> Int {
            guard let host = URL(string: url)?.host else { return 2 }
            if host.contains(":") { return 1 }
            return host.allSatisfy { $0.isNumber || $0 == "." } ? 0 : 2
        }
        // A stable order: the sort alone does not keep equal ranks in place.
        return unique.enumerated()
            .sorted { (rank($0.element), $0.offset) < (rank($1.element), $1.offset) }
            .map(\.element)
    }

    /// Whether there is a code to show: the phone needs this Mac's ssh address (with a valid port)
    /// and host keys, its Tailscale address, or its Iroh EndpointId (as `PairingPayload` checks in
    /// the iOS app).
    static func canPair(host: String, port: Int = 22, hostKeys: [String], tailnet: String?,
                        plain: [String] = [], irohEndpointId: String? = nil) -> Bool {
        let sshReady = !host.trimmingCharacters(in: .whitespaces).isEmpty
            && (1...65535).contains(port)
            && !hostKeys.isEmpty
        let irohReady = irohEndpointId.flatMap(validIrohEndpointId) != nil
        return sshReady || !(tailnet ?? "").isEmpty || !plain.isEmpty || irohReady
    }

    /// What the QR code carries (see `PairingPayload` in the iOS app). Remote hosts not checked
    /// (or not usable) are left out. `tailnet` is this Mac's daemon over Tailscale
    /// (`wss://…/v1/connect`), `plain` its plain endpoints (`ws://`), and `irohEndpointId` its
    /// Iroh peer-to-peer QUIC EndpointId: older apps ignore unknown fields.
    static func payload(name: String, host: String, port: Int, user: String, hostKeys: [String],
                        relay: String?, code: String?, remotes: [RemoteHost] = [], tailnet: String? = nil,
                        plain: [String] = [], irohEndpointId: String? = nil, irohRelayUrl: String? = nil,
                        syncKey: String? = nil, daemonID: String? = nil) -> String {
        let trimmedHost = host.trimmingCharacters(in: .whitespaces)
        let validPort = (1...65535).contains(port)
        let validSSH = !trimmedHost.isEmpty && validPort
        var d: [String: Any] = ["v": 1, "name": name, "host": trimmedHost,
                                "port": validPort ? port : 22, "user": user,
                                "host_keys": validSSH ? hostKeys : []]
        if let tailnet, !tailnet.isEmpty { d["tailnet"] = ["url": tailnet] }
        if !plain.isEmpty { d["tailnet_plain"] = plain }
        if let validIroh = irohEndpointId.flatMap(validIrohEndpointId) {
            var irohObj: [String: Any] = ["endpoint_id": validIroh]
            if let validRelay = irohRelayUrl.flatMap(validIrohRelayURL) {
                irohObj["relay_url"] = validRelay
            }
            d["iroh"] = irohObj
        }
        if let relay, !relay.isEmpty { d["relay"] = relay }
        if let code, !code.isEmpty { d["code"] = code }
        if let syncKey = syncKey?.trimmingCharacters(in: .whitespacesAndNewlines), !syncKey.isEmpty {
            d["sync_key"] = syncKey
        }
        if let daemonID = daemonID?.trimmingCharacters(in: .whitespacesAndNewlines), !daemonID.isEmpty {
            d["daemon_id"] = daemonID
        }
        let remotes = inCode(remotes)
        if !remotes.isEmpty { d["remotes"] = remotes.map(\.payload) }
        let json = (try? JSONSerialization.data(withJSONObject: d, options: [.sortedKeys])) ?? Data()
        let b64 = json.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
        return "thurm://pair?d=" + b64
    }

    /// Valid device name characters matching `thurm-remote`'s `validate_device_name`:
    /// one word of 1–128 bytes, without whitespace, control/format/line-separator scalars, quotes,
    /// backslashes, `$` or backticks.
    static func isValidDeviceName(_ device: String) -> Bool {
        guard !device.isEmpty, device.utf8.count <= 128 else { return false }
        return device.unicodeScalars.allSatisfy { s in
            !CharacterSet.whitespacesAndNewlines.contains(s)
                && !isUnsafeControlOrFormatScalar(s)
                && !"'\"\\$`".unicodeScalars.contains(s)
        }
    }

    /// A device key line from the iOS app, checked: only its P-256 keys with Thurm's comment, on
    /// one line (a line break would add a second, unrestricted key to authorized_keys).
    static func validDeviceKey(_ text: String) -> (key: String, device: String)? {
        parseDeviceKey(text).map { ($0.key, $0.device) }
    }

    /// Parses an OpenSSH `ecdsa-sha2-nistp256 AAAA... thurm-ios:<device>` line and extracts its
    /// normalized 65-byte uncompressed SEC1 P-256 public key (`sec1Base64`) for host-book sync.
    static func parseDeviceKey(_ text: String) -> (key: String, device: String, sec1Base64: String)? {
        let line = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !line.unicodeScalars.contains(where: isUnsafeControlOrFormatScalar) else {
            return nil
        }
        let parts = line.split(separator: " ")
        guard parts.count == 3, parts[0] == "ecdsa-sha2-nistp256",
              let blob = Data(base64Encoded: String(parts[1])),
              let point = p256PointData(fromSSHBlob: blob),
              parts[2].hasPrefix(commentPrefix), parts[2].count > commentPrefix.count
        else { return nil }
        let device = String(parts[2].dropFirst(commentPrefix.count))
        guard isValidDeviceName(device) else { return nil }
        return ("\(parts[0]) \(parts[1])", device, point.base64EncodedString())
    }

    /// Parses a single `thurm-iroh:<64-hex> <device>` line strictly on `unicodeScalars`.
    private static func parseIrohRegistrationLine(_ line: String) -> (endpointId: String, device: String)? {
        guard !line.unicodeScalars.contains(where: isUnsafeControlOrFormatScalar) else {
            return nil
        }
        let trimmed = line.trimmingCharacters(in: CharacterSet(charactersIn: " "))
        let parts = trimmed.unicodeScalars.split(separator: " ", omittingEmptySubsequences: false)
            .map { String(String.UnicodeScalarView($0)) }
        let prefixScalars = irohRegistrationPrefix.unicodeScalars
        guard parts.count == 2,
              parts[0].unicodeScalars.starts(with: prefixScalars)
        else { return nil }
        let rawId = String(String.UnicodeScalarView(parts[0].unicodeScalars.dropFirst(prefixScalars.count)))
        let device = parts[1]
        guard let endpointId = validIrohEndpointId(rawId),
              isValidDeviceName(device)
        else { return nil }
        return (endpointId, device)
    }

    /// Parses a device registration pasted from the iOS app:
    /// - Single-line SSH key: `ecdsa-sha2-nistp256 AAAA... thurm-ios:<device>`
    /// - Single-line Iroh registration: `thurm-iroh:<64-hex> <device>`
    /// - Two-line combined registration containing both lines with matching `<device>` names.
    /// Rejects mismatched device names, control/format/line-separator scalars, extra lines,
    /// duplicate lines, or malformed keys.
    static func parseDeviceRegistration(
        _ text: String
    ) -> (sshKey: String?, irohEndpointId: String?, device: String, sec1Base64: String?)? {
        for s in text.unicodeScalars {
            if s.value == 0x0A || s.value == 0x0D { continue }
            if isUnsafeControlOrFormatScalar(s) { return nil }
        }
        var rawLines: [String] = []
        var current = String.UnicodeScalarView()
        for s in text.unicodeScalars {
            if s.value == 0x0A {
                rawLines.append(String(current))
                current = String.UnicodeScalarView()
            } else {
                current.append(s)
            }
        }
        rawLines.append(String(current))

        var cleaned: [String] = []
        for raw in rawLines {
            var scalars = Array(raw.unicodeScalars)
            if scalars.last?.value == 0x0D {
                scalars.removeLast()
            }
            if scalars.contains(where: { $0.value == 0x0D }) {
                return nil
            }
            cleaned.append(String(String.UnicodeScalarView(scalars)))
        }
        while let first = cleaned.first, first.unicodeScalars.allSatisfy({ $0 == " " }) {
            cleaned.removeFirst()
        }
        while let last = cleaned.last, last.unicodeScalars.allSatisfy({ $0 == " " }) {
            cleaned.removeLast()
        }
        guard (1...2).contains(cleaned.count) else { return nil }
        for line in cleaned {
            if line.unicodeScalars.allSatisfy({ $0 == " " }) { return nil }
        }

        var sshKey: String?
        var sshDevice: String?
        var sec1Base64: String?
        var irohEndpointId: String?
        var irohDevice: String?

        for line in cleaned {
            let trimmed = line.trimmingCharacters(in: CharacterSet(charactersIn: " "))
            if trimmed.unicodeScalars.starts(with: irohRegistrationPrefix.unicodeScalars) {
                guard irohEndpointId == nil, let parsed = parseIrohRegistrationLine(trimmed) else {
                    return nil
                }
                irohEndpointId = parsed.endpointId
                irohDevice = parsed.device
            } else {
                guard sshKey == nil, let parsed = parseDeviceKey(trimmed) else {
                    return nil
                }
                sshKey = parsed.key
                sshDevice = parsed.device
                sec1Base64 = parsed.sec1Base64
            }
        }

        if let sd = sshDevice, let id = irohDevice {
            guard sd == id else { return nil }
            return (sshKey, irohEndpointId, sd, sec1Base64)
        }
        if let sd = sshDevice {
            return (sshKey, nil, sd, sec1Base64)
        }
        if let id = irohDevice {
            return (nil, irohEndpointId, id, nil)
        }
        return nil
    }

    /// Validates and normalizes a 65-byte uncompressed SEC1 P-256 public key (`0x04 || X || Y`) in standard base64.
    static func normalizeSec1PublicKeyBase64(_ raw: String) -> String? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              trimmed.utf8.count <= 128,
              !trimmed.unicodeScalars.contains(where: { CharacterSet.whitespacesAndNewlines.contains($0) || CharacterSet.controlCharacters.contains($0) }),
              let data = Data(base64Encoded: trimmed),
              data.count == 65,
              data.first == 0x04,
              let key = try? P256.Signing.PublicKey(x963Representation: data)
        else { return nil }
        return key.x963Representation.base64EncodedString()
    }

    /// An ssh `ecdsa-sha2-nistp256` public key blob: the algorithm, the curve and a point on it.
    static func isP256PublicKey(_ blob: Data) -> Bool {
        p256PointData(fromSSHBlob: blob) != nil
    }

    private static func p256PointData(fromSSHBlob blob: Data) -> Data? {
        var rest = blob[...]
        func string() -> Data? {
            guard rest.count >= 4 else { return nil }
            let length = rest.prefix(4).reduce(0) { $0 << 8 | Int($1) }
            rest = rest.dropFirst(4)
            guard rest.count >= length else { return nil }
            defer { rest = rest.dropFirst(length) }
            return Data(rest.prefix(length))
        }
        guard string() == Data("ecdsa-sha2-nistp256".utf8), string() == Data("nistp256".utf8),
              let point = string(), rest.isEmpty,
              let key = try? P256.Signing.PublicKey(x963Representation: point)
        else { return nil }
        return key.x963Representation
    }

    static var authorizedKeys: URL {
        FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".ssh/authorized_keys")
    }

    struct Device: Identifiable, Equatable, Sendable {
        var name: String
        var line: String
        var id: String { line }
    }

    /// The outcome of a daemon cleanup step: done, or the reason it failed (shown to the user).
    enum CleanupResult: Sendable {
        case success
        case failure(String)
    }

    enum RevokeResult: Equatable, Sendable {
        case revoked
        case revokedKeyPushPending(String)
        case failed(String)
    }

    /// Phone names whose key on a host was (or may have been) replaced or revoked, and whose
    /// push cleanup (`RevokePhone`) has not been confirmed. Written durably before the key file
    /// changes, removed once that host's daemon confirmed. Cleanup is name-wide and harmless to
    /// repeat, so a name left for an edit that never happened costs nothing but a reconnect.
    final class PendingPushRevokesStore: @unchecked Sendable {
        // Synchronizes serialized JSON file reads/writes via `lock = NSLock()`.
        static let shared = PendingPushRevokesStore(
            file: FileManager.default.homeDirectoryForCurrentUser
                .appendingPathComponent(".config/thurm/pending-phone-revokes.json"))

        private let file: URL
        private let lock = NSLock()
        private let cacheLock = NSLock()
        private var cachedCount: Int?
        private var hydrationAttempted = false
        private var asyncRefreshInFlight = false

        init(file: URL) { self.file = file }

        var path: String { file.path }

        /// Non-blocking cached count of pending push revokes (never performs disk I/O or waits on
        /// the file-I/O lock on the caller thread).
        var cachedPendingCount: Int {
            cacheLock.lock()
            let count = cachedCount
            let shouldRefresh = count == nil && !hydrationAttempted && !asyncRefreshInFlight
            if shouldRefresh {
                asyncRefreshInFlight = true
            }
            cacheLock.unlock()
            if shouldRefresh {
                DispatchQueue.global(qos: .utility).async { [weak self] in
                    self?.hydrateCacheIfNeeded()
                }
            }
            return count ?? 0
        }

        private func hydrateCacheIfNeeded() {
            lock.lock()
            let alreadyPopulated: Bool = {
                cacheLock.lock()
                defer { cacheLock.unlock() }
                return cachedCount != nil
            }()
            if !alreadyPopulated {
                _ = try? load()
            }
            lock.unlock()
            cacheLock.lock()
            hydrationAttempted = true
            asyncRefreshInFlight = false
            cacheLock.unlock()
        }

        private func updateCachedCount(_ byHost: [HostId: Set<String>]) {
            let total = byHost.values.reduce(0) { $0 + $1.count }
            cacheLock.lock()
            cachedCount = total
            hydrationAttempted = true
            cacheLock.unlock()
        }

        /// Only a missing record is empty. One that can't be read or decoded (or is a symlink) is
        /// an error: it may hold other phones' cleanups, so it is neither guessed at nor written over.
        private func load() throws -> [HostId: Set<String>] {
            guard let data = try PhonePairing.readRegularFileData(file) else {
                updateCachedCount([:])
                return [:]
            }
            if let byHost = try? JSONDecoder().decode([String: [String]].self, from: data) {
                var out: [HostId: Set<String>] = [:]
                for (host, names) in byHost where !names.isEmpty {
                    out[host] = Set(names)
                }
                updateCachedCount(out)
                return out
            }
            let legacy = try JSONDecoder().decode([String].self, from: data)
            let out = legacy.isEmpty ? [:] : [localHost: Set(legacy)]
            updateCachedCount(out)
            return out
        }

        private func save(_ byHost: [HostId: Set<String>]) throws {
            try FileManager.default.createDirectory(
                at: file.deletingLastPathComponent(), withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700])
            let encoded = byHost.filter { !$0.value.isEmpty }.mapValues { $0.sorted() }
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.sortedKeys]
            let data = try encoder.encode(encoded)
            try PhonePairing.writeAtomicSecure(data, to: file)
            updateCachedCount(byHost)
        }

        func contains(_ device: String, host: HostId = localHost) throws -> Bool {
            lock.lock()
            defer { lock.unlock() }
            return try load()[host]?.contains(device) ?? false
        }

        func insert(_ device: String, host: HostId = localHost) throws {
            lock.lock()
            defer { lock.unlock() }
            var byHost = try load()
            var names = byHost[host] ?? []
            if names.insert(device).inserted {
                byHost[host] = names
                try save(byHost)
            }
        }

        func remove(_ device: String, host: HostId = localHost) {
            lock.lock()
            defer { lock.unlock() }
            guard var byHost = try? load(), var names = byHost[host], names.remove(device) != nil else { return }
            byHost[host] = names.isEmpty ? nil : names
            try? save(byHost)
        }

        func pending(for host: HostId) -> [String] {
            lock.lock()
            defer { lock.unlock() }
            return (try? load()[host]).map { $0.sorted() } ?? []
        }

        func allPending() -> [(host: HostId, device: String)] {
            lock.lock()
            defer { lock.unlock() }
            guard let byHost = try? load() else { return [] }
            return byHost.keys.sorted().flatMap { host in
                (byHost[host] ?? []).sorted().map { (host: host, device: $0) }
            }
        }
    }

    enum LocalKeyAddResult: Equatable {
        case added(replaced: Bool)
        case failed(String)
    }

    enum AuthorizedKeysError: LocalizedError, Equatable {
        case readOnlySymlink(path: String, target: String)
        case invalidSymlinkTarget(path: String, reason: String)

        var errorDescription: String? {
            switch self {
            case .readOnlySymlink(let path, let target):
                return "\(path) is a read-only symlink to \(target) (for example, managed by Nix or Home Manager); edit the managed configuration instead."
            case .invalidSymlinkTarget(let path, let reason):
                return "\(path) is a symlink that \(reason)."
            }
        }
    }

    /// Resolves `file` for reading or writing `authorized_keys`. Regular and missing files resolve
    /// to `file` directly; symlinks resolve via `realpath` and must point to a regular file (and,
    /// when `forWriting` is true, be writable and owned by `expectedUID`).
    static func resolveAuthorizedKeysTarget(
        _ file: URL,
        forWriting: Bool,
        expectedUID: uid_t = getuid()
    ) throws -> URL {
        var st = stat()
        if lstat(file.path, &st) != 0 {
            if errno == ENOENT { return file }
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        if (st.st_mode & S_IFMT) != S_IFLNK {
            guard (st.st_mode & S_IFMT) == S_IFREG else {
                throw POSIXError(.EINVAL)
            }
            return file
        }
        guard let raw = realpath(file.path, nil) else {
            let reason = errno == ENOENT ? "points to a missing target" : "could not be resolved"
            throw AuthorizedKeysError.invalidSymlinkTarget(path: file.path, reason: reason)
        }
        defer { free(raw) }
        let resolved = URL(fileURLWithPath: String(cString: raw))
        var targetSt = stat()
        guard lstat(resolved.path, &targetSt) == 0 else {
            let reason = errno == ENOENT ? "points to a missing target" : "could not be resolved"
            throw AuthorizedKeysError.invalidSymlinkTarget(path: file.path, reason: reason)
        }
        guard (targetSt.st_mode & S_IFMT) == S_IFREG else {
            throw AuthorizedKeysError.invalidSymlinkTarget(
                path: file.path,
                reason: "does not point to a regular file"
            )
        }
        if forWriting {
            let notWritable = access(resolved.path, W_OK) != 0
                || access(resolved.deletingLastPathComponent().path, W_OK) != 0
            if notWritable {
                throw AuthorizedKeysError.readOnlySymlink(path: file.path, target: resolved.path)
            }
            if targetSt.st_uid != expectedUID {
                throw AuthorizedKeysError.invalidSymlinkTarget(
                    path: file.path,
                    reason: "points to a file not owned by the current user"
                )
            }
        }
        return resolved
    }

    /// Whether `file` currently holds a different Thurm device key under `device`.
    static func willReplaceDifferentKey(key: String, device: String, in file: URL = authorizedKeys) throws -> Bool {
        let target = try resolveAuthorizedKeysTarget(file, forWriting: false)
        let existingLines = try lines(of: target)
        return existingLines.contains { line in
            guard let existing = parseDeviceLine(line[...]) else { return false }
            return existing.device == device && existing.key != key
        }
    }

    /// Adds `key` for `device` to `file`. When that replaces another key under the name, this
    /// Mac's daemon then revokes the name (`RevokePhone`): the phone that held the old key loses
    /// its push registration and its open connections (the others reconnect and register again).
    /// - A new name (or the same key again) needs no daemon, unless an earlier attempt's cleanup
    ///   is still pending, which this finishes.
    /// - Replacing a key needs the daemon connected and changes nothing when it isn't.
    /// - The pending cleanup is written before the key file changes, so a quit or crash before
    ///   the daemon confirmed is cleaned up by the next attempt with the same key.
    static func addWithPushCleanup(
        key: String,
        device: String,
        to file: URL = authorizedKeys,
        pendingStore: PendingPushRevokesStore = .shared,
        daemonReady: () -> String?,
        revokePhone: @escaping (_ name: String, _ done: @escaping (CleanupResult) -> Void) -> Void,
        completion: @escaping (LocalKeyAddResult) -> Void
    ) {
        let wasPending: Bool
        do {
            wasPending = try pendingStore.contains(device)
        } catch {
            completion(.failed("\(device)'s key was not changed: the record of pending cleanups at \(pendingStore.path) can't be read (\(error.localizedDescription)). Check it, or delete it if no key replacement is unfinished."))
            return
        }
        let willReplace: Bool
        do {
            willReplace = try willReplaceDifferentKey(key: key, device: device, in: file)
        } catch {
            completion(.failed("Could not read ~/.ssh/authorized_keys: \(error.localizedDescription). The key was not added on any host."))
            return
        }
        if willReplace {
            if let why = daemonReady() {
                completion(.failed("\(device)'s key was not replaced: \(why), and it has to revoke the previous phone."))
                return
            }
            do {
                try pendingStore.insert(device)
            } catch {
                completion(.failed("\(device)'s key was not replaced: could not record the cleanup (\(error.localizedDescription))."))
                return
            }
        }
        do {
            _ = try add(key: key, device: device, to: file)
        } catch {
            completion(.failed("Could not write ~/.ssh/authorized_keys: \(error.localizedDescription). The key was not added on any host."))
            return
        }
        guard willReplace || wasPending else {
            completion(.added(replaced: false))
            return
        }
        revokePhone(device) { result in
            switch result {
            case .success:
                pendingStore.remove(device)
                completion(.added(replaced: true))
            case .failure(let why):
                completion(.failed("Replaced \(device)'s key on this Mac, but could not revoke the previous phone's notifications (\(why)). Click Add Device Key again to finish."))
            }
        }
    }

    private struct PendingRevokeKey: Hashable, Sendable {
        let host: HostId
        let device: String
    }

    private final class PendingFlushTracker: @unchecked Sendable {
        // Synchronizes the active `(host, device)` revoke flush set across callers.
        private let lock = NSLock()
        private var active: Set<PendingRevokeKey> = []

        func claim(_ candidates: [String], host: HostId) -> [String] {
            lock.lock()
            defer { lock.unlock() }
            var claimed: [String] = []
            for name in candidates {
                if active.insert(PendingRevokeKey(host: host, device: name)).inserted {
                    claimed.append(name)
                }
            }
            return claimed
        }

        func finish(_ name: String, host: HostId) {
            lock.lock()
            active.remove(PendingRevokeKey(host: host, device: name))
            lock.unlock()
        }
    }

    private final class FlushCountdown: @unchecked Sendable {
        // Synchronizes the decrementing completion counter across concurrent revoke callbacks.
        private let lock = NSLock()
        private var remaining: Int

        init(_ remaining: Int) { self.remaining = remaining }

        func decrementAndIsZero() -> Bool {
            lock.lock()
            defer { lock.unlock() }
            remaining -= 1
            return remaining == 0
        }
    }

    private static let flushTracker = PendingFlushTracker()

    /// Records `device` in `pendingStore` before removing its local SSH key, then notifies this
    /// Mac's daemon (`RevokePhone`). If the daemon is unreachable or fails, the entry stays in
    /// `pendingStore` for later retry on connect.
    static func revokeLocalWithPushCleanup(
        device: Device,
        in file: URL = authorizedKeys,
        pendingStore: PendingPushRevokesStore = .shared,
        revokeKey: (Device, URL) throws -> Void = { try revoke($0, in: $1) },
        revokePhone: @escaping (_ name: String, _ done: @escaping (CleanupResult) -> Void) -> Void,
        completion: @escaping (RevokeResult) -> Void
    ) {
        let wasPending: Bool
        do {
            wasPending = try pendingStore.contains(device.name, host: localHost)
            try pendingStore.insert(device.name, host: localHost)
        } catch {
            completion(.failed("Could not revoke \(device.name): could not record cleanup at \(pendingStore.path) (\(error.localizedDescription))."))
            return
        }
        do {
            try revokeKey(device, file)
        } catch {
            if !wasPending { pendingStore.remove(device.name, host: localHost) }
            completion(.failed("Could not revoke \(device.name): its key still works. ~/.ssh/authorized_keys: \(error.localizedDescription)"))
            return
        }
        revokePhone(device.name) { result in
            switch result {
            case .success:
                pendingStore.remove(device.name, host: localHost)
                completion(.revoked)
            case .failure(let why):
                completion(.revokedKeyPushPending("Revoked \(device.name)'s key, but it may still get notifications: \(why)"))
            }
        }
    }

    /// Records `(host, device)` in `pendingStore` before invoking `revoke_device` on `host`, then
    /// notifies `host`'s daemon (`RevokePhone`).
    @MainActor
    static func revokeRemoteWithPushCleanup(
        host: HostId,
        device: String,
        pendingStore: PendingPushRevokesStore = .shared,
        revokeRemoteKey: @escaping (_ host: HostId, _ device: String, _ done: @escaping @MainActor @Sendable (Result<Void, Error>) -> Void) -> Void,
        revokePhone: @escaping (_ host: HostId, _ name: String, _ done: @escaping @MainActor @Sendable (CleanupResult) -> Void) -> Void,
        completion: @escaping @MainActor @Sendable (RevokeResult) -> Void
    ) {
        let wasPending: Bool
        do {
            wasPending = try pendingStore.contains(device, host: host)
            try pendingStore.insert(device, host: host)
        } catch {
            completion(.failed("Could not revoke \(device) on \(host): could not record cleanup at \(pendingStore.path) (\(error.localizedDescription))."))
            return
        }
        revokeRemoteKey(host, device) { keyResult in
            switch keyResult {
            case .failure(let error):
                if !wasPending { pendingStore.remove(device, host: host) }
                completion(.failed("Could not revoke \(device) on \(host): its key still works. \(error.localizedDescription)"))
            case .success:
                revokePhone(host, device) { cleanupResult in
                    switch cleanupResult {
                    case .success:
                        pendingStore.remove(device, host: host)
                        completion(.revoked)
                    case .failure(let why):
                        completion(.revokedKeyPushPending("Revoked \(device) on \(host)'s key, but it may still get notifications: \(why)"))
                    }
                }
            }
        }
    }

    /// Retries any unconfirmed `RevokePhone` calls recorded for `host` once `host` is connected.
    @MainActor
    static func flushPendingPushRevokes(
        for host: HostId,
        pendingStore: PendingPushRevokesStore = .shared,
        isConnected: (HostId) -> Bool = { Core.shared.isConnected($0) },
        revokePhone: @escaping (_ host: HostId, _ name: String, _ done: @escaping (CleanupResult) -> Void) -> Void = { host, name, done in
            requestRevokePhone(name, on: host, timeout: 15, done: done)
        },
        completion: (() -> Void)? = nil
    ) {
        guard isConnected(host) else {
            completion?()
            return
        }
        let toFlush = flushTracker.claim(pendingStore.pending(for: host), host: host)

        guard !toFlush.isEmpty else {
            completion?()
            return
        }

        let countdown = FlushCountdown(toFlush.count)
        for name in toFlush {
            revokePhone(host, name) { result in
                if case .success = result {
                    pendingStore.remove(name, host: host)
                }
                flushTracker.finish(name, host: host)
                if countdown.decrementAndIsZero() { completion?() }
            }
        }
    }

    @MainActor
    static func requestRevokePhone(
        _ name: String,
        on host: HostId,
        timeout: TimeInterval = 15,
        done: @escaping (CleanupResult) -> Void
    ) {
        guard Core.shared.isConnected(host) else {
            let why = host == localHost
                ? "this Mac's Thurm daemon is not connected"
                : "\(host) is not connected"
            done(.failure(why))
            return
        }
        Core.shared.requestAsync(object: ["RevokePhone": ["name": name]], host: host, timeout: timeout) { resp in
            if (resp as? String) == "Ok" {
                done(.success)
            } else {
                let why = ((resp as? [String: Any])?["error"] as? String) ?? "the daemon did not answer"
                done(.failure(why))
            }
        }
    }

    struct TrustedSyncWriter: Identifiable, Equatable, Sendable {
        var name: String
        var pubkey: String
        var addedAtMs: UInt64 = 0
        var id: String { "\(name):\(pubkey)" }
    }

    static func parseHostBookWritersResponse(_ response: Any?) -> [TrustedSyncWriter]? {
        guard let v = JSON.variant(response), v.name == "HostBookWriters",
              let items = v.payload as? [[String: Any]]
        else { return nil }
        return items.compactMap { item in
            guard let name = jsonString(item["name"]), !name.isEmpty,
                  let pubkey = jsonString(item["pubkey"]), !pubkey.isEmpty
            else { return nil }
            let addedAtMs = jsonUInt64(item["added_at_ms"]) ?? 0
            return TrustedSyncWriter(name: name, pubkey: pubkey, addedAtMs: addedAtMs)
        }
    }

    /// Queries persisted trusted host-book writers from the local daemon via
    /// `Request::HostBookListWriters` (`"HostBookListWriters"`). Returns empty on daemons
    /// without `host-book-sync` and fails closed when disconnected.
    @MainActor
    static func requestTrustedSyncWriters(
        on host: HostId = localHost,
        timeout: TimeInterval = 10,
        isConnected: (HostId) -> Bool = { Core.shared.isConnected($0) },
        hasCapability: (HostId, String) -> Bool = { Core.shared.hasCapability($0, $1) },
        sendRequest: @escaping (_ object: Any, _ host: HostId, _ timeout: TimeInterval, _ done: @escaping @MainActor @Sendable (Any?) -> Void) -> Void = { obj, host, timeout, done in
            Core.shared.requestAsync(object: obj, host: host, timeout: timeout, completion: done)
        },
        done: @escaping @MainActor @Sendable (Result<[TrustedSyncWriter], RemoteCallError>) -> Void
    ) {
        guard isConnected(host) else {
            let why = host == localHost
                ? "this Mac's Thurm daemon is not connected"
                : "\(host) is not connected"
            done(.failure(RemoteCallError(why)))
            return
        }
        guard hasCapability(host, "host-book-sync") else {
            done(.success([]))
            return
        }
        sendRequest("HostBookListWriters", host, timeout) { resp in
            if let writers = parseHostBookWritersResponse(resp) {
                done(.success(writers))
            } else {
                let why = ((resp as? [String: Any])?["error"] as? String) ?? "the daemon did not answer"
                done(.failure(RemoteCallError(why)))
            }
        }
    }

    /// Records `(writer.name, localHost)` in `pendingStore` before invoking `RevokePhone`,
    /// keeping the entry persisted if the daemon is offline or fails so reconnect retries cleanup.
    @MainActor
    static func revokeSyncWriterWithPushCleanup(
        _ writer: TrustedSyncWriter,
        pendingStore: PendingPushRevokesStore = .shared,
        revokePhone: @escaping (_ name: String, _ done: @escaping @MainActor @Sendable (CleanupResult) -> Void) -> Void = { name, done in
            requestRevokePhone(name, on: localHost, timeout: 15) { result in
                MainActor.assumeIsolated { done(result) }
            }
        },
        completion: @escaping @MainActor @Sendable (RevokeResult) -> Void
    ) {
        do {
            try pendingStore.insert(writer.name, host: localHost)
        } catch {
            completion(.failed("Could not revoke \(writer.name): could not record cleanup at \(pendingStore.path) (\(error.localizedDescription))."))
            return
        }
        revokePhone(writer.name) { result in
            switch result {
            case .success:
                pendingStore.remove(writer.name, host: localHost)
                completion(.revoked)
            case .failure(let why):
                completion(.revokedKeyPushPending("Could not revoke \(writer.name) now; queued cleanup to retry when connected (\(why))."))
            }
        }
    }

    /// Registers a phone's P-256 public key as a `TrustedWriter` on the local daemon via
    /// `Request::HostBookTrustWriter` (`thurm_request_async`), failing closed when disconnected
    /// or when the daemon lacks the `host-book-sync` capability.
    @MainActor
    static func requestTrustHostBookWriter(
        label: String,
        sec1Base64: String,
        addedAtMs: UInt64? = nil,
        on host: HostId = localHost,
        timeout: TimeInterval = 15,
        isConnected: (HostId) -> Bool = { Core.shared.isConnected($0) },
        hasCapability: (HostId, String) -> Bool = { Core.shared.hasCapability($0, $1) },
        sendRequest: @escaping (_ object: Any, _ host: HostId, _ timeout: TimeInterval, _ done: @escaping @MainActor @Sendable (Any?) -> Void) -> Void = { obj, host, timeout, done in
            Core.shared.requestAsync(object: obj, host: host, timeout: timeout, completion: done)
        },
        done: @escaping @MainActor @Sendable (CleanupResult) -> Void
    ) {
        let trimmedLabel = label.trimmingCharacters(in: .whitespacesAndNewlines)
        guard isValidDeviceName(trimmedLabel) else {
            done(.failure("invalid device name"))
            return
        }
        guard let normalizedPubkey = normalizeSec1PublicKeyBase64(sec1Base64) else {
            done(.failure("invalid P-256 device public key"))
            return
        }
        guard isConnected(host) else {
            let why = host == localHost
                ? "this Mac's Thurm daemon is not connected"
                : "\(host) is not connected"
            done(.failure(why))
            return
        }
        guard hasCapability(host, "host-book-sync") else {
            done(.failure("this daemon does not support host-book sync"))
            return
        }
        let timestampMs = addedAtMs ?? UInt64(max(0, Date().timeIntervalSince1970 * 1000))
        let payload: [String: Any] = [
            "HostBookTrustWriter": [
                "writer": [
                    "label": trimmedLabel,
                    "pubkey": normalizedPubkey,
                    "added_at_ms": NSNumber(value: timestampMs),
                ],
            ],
        ]
        sendRequest(payload, host, timeout) { resp in
            if (resp as? String) == "Ok" {
                done(.success)
            } else {
                let why = ((resp as? [String: Any])?["error"] as? String) ?? "the daemon did not answer"
                done(.failure(why))
            }
        }
    }

    static func devices(in file: URL = authorizedKeys) -> [Device] {
        guard let target = try? resolveAuthorizedKeysTarget(file, forWriting: false),
              let data = try? readRegularFileData(target),
              let text = String(data: data, encoding: .utf8)
        else { return [] }
        return text.split(separator: "\n").compactMap { line in
            deviceName(ofLine: line).map { Device(name: $0, line: String(line)) }
        }
    }

    /// Parses a line Thurm wrote (exactly `restrict,port-forwarding ecdsa-sha2-nistp256
    /// <key> thurm-ios:<device>`); nil for any other line, even one ending the same way.
    static func parseDeviceLine(_ line: Substring) -> (key: String, device: String)? {
        let parts = line.split(separator: " ", omittingEmptySubsequences: false)
        guard parts.count == 4, parts[0] == keyOptions, parts[1] == "ecdsa-sha2-nistp256", !parts[2].isEmpty,
              parts[3].hasPrefix(commentPrefix), parts[3].count > commentPrefix.count
        else { return nil }
        return ("\(parts[1]) \(parts[2])", String(parts[3].dropFirst(commentPrefix.count)))
    }

    /// The device of a line Thurm wrote (exactly `restrict,port-forwarding ecdsa-sha2-nistp256
    /// <key> thurm-ios:<device>`); nil for any other line, even one ending the same way.
    static func deviceName(ofLine line: Substring) -> String? {
        parseDeviceLine(line)?.device
    }

    /// Resolves `file` for writing, optionally ensures its target directory exists, acquires the
    /// lock beside the resolved target, and re-verifies the target has not changed under the lock.
    private static func withLockedWriteTarget<T>(
        for file: URL,
        createDirectory: Bool,
        _ body: (URL) throws -> T
    ) throws -> T {
        let target = try resolveAuthorizedKeysTarget(file, forWriting: true)
        if createDirectory {
            try FileManager.default.createDirectory(
                at: target.deletingLastPathComponent(),
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
        }
        return try withFileLock(beside: target) {
            let confirmed = try resolveAuthorizedKeysTarget(file, forWriting: true)
            guard confirmed.path == target.path else {
                throw AuthorizedKeysError.invalidSymlinkTarget(path: file.path, reason: "changed concurrently")
            }
            try ensureNotSymlink(target)
            return try body(target)
        }
    }

    /// Adds a device key, deduplicating by public key blob (so renaming a phone never leaves an
    /// unrevoked duplicate line) and by device name (so key rotation replaces old keys and each
    /// device name maps 1:1 to `RevokePhone`). Returns `true` when an existing *different* public
    /// key under the same device name was replaced. Creates ~/.ssh (0700) and the file (0600).
    @discardableResult
    static func add(key: String, device: String, to file: URL = authorizedKeys) throws -> Bool {
        try withLockedWriteTarget(for: file, createDirectory: true) { target in
            var lines = try lines(of: target)
            var replacedDifferentKey = false
            lines.removeAll { line in
                guard let existing = parseDeviceLine(line[...]) else { return false }
                if existing.device == device && existing.key != key {
                    replacedDifferentKey = true
                    return true
                }
                return existing.key == key || existing.device == device
            }
            lines.append("\(keyOptions) \(key) \(commentPrefix)\(device)")
            try write(lines, to: target)
            return replacedDifferentKey
        }
    }

    static func revoke(_ device: Device, in file: URL = authorizedKeys) throws {
        var dirSt = stat()
        if lstat(file.deletingLastPathComponent().path, &dirSt) != 0 && errno == ENOENT {
            return
        }
        try withLockedWriteTarget(for: file, createDirectory: false) { target in
            let lines = try lines(of: target)
            guard lines.contains(device.line) else { return }
            try write(lines.filter { $0 != device.line }, to: target)
        }
    }

    /// Fails closed if `file` exists as a symbolic link (or cannot be lstat'd for a non-ENOENT error).
    static func ensureNotSymlink(_ file: URL) throws {
        var st = stat()
        if lstat(file.path, &st) == 0 {
            if (st.st_mode & S_IFMT) == S_IFLNK {
                throw POSIXError(.ELOOP)
            }
        } else if errno != ENOENT {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
    }

    /// Reads `file` using `O_NOFOLLOW` so symlinks are never traversed; nil if `file` does not exist.
    static func readRegularFileData(_ file: URL) throws -> Data? {
        let fd = open(file.path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC)
        if fd < 0 {
            if errno == ENOENT { return nil }
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        defer { _ = close(fd) }
        var st = stat()
        guard fstat(fd, &st) == 0 else {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        guard (st.st_mode & S_IFMT) == S_IFREG else {
            throw POSIXError(.EINVAL)
        }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 8192)
        while true {
            let n = buffer.withUnsafeMutableBytes { raw in
                Darwin.read(fd, raw.baseAddress, raw.count)
            }
            if n > 0 {
                data.append(buffer, count: n)
            } else if n == 0 {
                break
            } else if errno != EINTR {
                throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
            }
        }
        return data
    }

    /// Coordinates read-modify-write access on `file` across threads and processes (`thurm-remote`).
    private static func withFileLock<T>(beside file: URL, _ body: () throws -> T) throws -> T {
        let lockURL = file.deletingLastPathComponent()
            .appendingPathComponent(".\(file.lastPathComponent).thurm-lock")
        try ensureNotSymlink(lockURL)
        let lockFd = open(lockURL.path, O_CREAT | O_RDWR | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard lockFd >= 0 else {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        var st = stat()
        guard fstat(lockFd, &st) == 0 else {
            let err = errno
            _ = close(lockFd)
            throw POSIXError(POSIXErrorCode(rawValue: err) ?? .EIO)
        }
        guard (st.st_mode & S_IFMT) == S_IFREG else {
            _ = close(lockFd)
            throw POSIXError(.EINVAL)
        }
        while flock(lockFd, LOCK_EX) != 0 {
            if errno != EINTR {
                let err = errno
                _ = close(lockFd)
                throw POSIXError(POSIXErrorCode(rawValue: err) ?? .EIO)
            }
        }
        defer {
            _ = flock(lockFd, LOCK_UN)
            _ = close(lockFd)
        }
        return try body()
    }

    /// The file's lines, none when it does not exist. Any other read error is thrown: writing
    /// back what could not be read would drop every other key.
    private static func lines(of file: URL) throws -> [String] {
        guard let data = try readRegularFileData(file) else { return [] }
        guard let text = String(data: data, encoding: .utf8) else {
            throw CocoaError(.fileReadInapplicableStringEncoding)
        }
        var lines = text.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        if lines.last == "" { lines.removeLast() }
        return lines
    }

    /// Replaces the file atomically: creates a temporary file exclusively at mode `0o600`, writes
    /// all bytes, `fsync`s, closes, and atomically `rename(2)`s over `file`.
    static func writeAtomicSecure(_ data: Data, to file: URL) throws {
        try ensureNotSymlink(file)
        let tmp = file.deletingLastPathComponent()
            .appendingPathComponent(".\(file.lastPathComponent).thurm-\(UUID().uuidString)")
        let fd = open(tmp.path, O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard fd >= 0 else {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        var closed = false
        do {
            if fchmod(fd, 0o600) != 0 {
                throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
            }
            try data.withUnsafeBytes { raw in
                guard let base = raw.baseAddress else { return }
                var offset = 0
                while offset < raw.count {
                    let n = Darwin.write(fd, base.advanced(by: offset), raw.count - offset)
                    if n < 0 {
                        if errno == EINTR { continue }
                        throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
                    }
                    offset += n
                }
            }
            while fsync(fd) != 0 {
                if errno != EINTR {
                    throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
                }
            }
            closed = true
            guard close(fd) == 0 else {
                throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
            }
            try ensureNotSymlink(file)
            guard rename(tmp.path, file.path) == 0 else {
                throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
            }
        } catch {
            if !closed { _ = close(fd) }
            _ = unlink(tmp.path)
            throw error
        }
    }

    private static func write(_ lines: [String], to file: URL) throws {
        let text = lines.isEmpty ? "" : lines.joined(separator: "\n") + "\n"
        try writeAtomicSecure(Data(text.utf8), to: file)
    }

    static func runProcessOutput(
        executable: String,
        arguments: [String],
        environment: [String: String]? = nil,
        timeout: TimeInterval = 3
    ) -> Data? {
        switch BoundedProcess.run(executable: executable, arguments: arguments,
                                  environment: environment, timeout: timeout) {
        case .exited(let status, let data) where status == 0:
            return data
        default:
            return nil
        }
    }

    /// This Mac's name on the tailnet (MagicDNS), else its Bonjour name.
    static func defaultHostName() -> String {
        for cli in ["/Applications/Tailscale.app/Contents/MacOS/Tailscale", "/usr/local/bin/tailscale",
                    "/opt/homebrew/bin/tailscale"] where FileManager.default.isExecutableFile(atPath: cli) {
            // Without a terminal, the Tailscale app's binary starts its GUI instead of the CLI.
            var env = ProcessInfo.processInfo.environment
            env["TAILSCALE_BE_CLI"] = "1"
            guard let data = runProcessOutput(executable: cli, arguments: ["status", "--json"],
                                              environment: env, timeout: 3) else { continue }
            if let d = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let me = d["Self"] as? [String: Any], let dns = me["DNSName"] as? String, !dns.isEmpty {
                return dns.hasSuffix(".") ? String(dns.dropLast()) : dns
            }
        }
        let local = Host.current().name ?? ProcessInfo.processInfo.hostName
        return local.hasSuffix(".local") ? local : local + ".local"
    }

    /// Each remote host adds about 150 bytes (60 more with a Tailscale address): "M" keeps the code readable up to about six,
    /// "L" beyond keeps it from getting too dense to scan.
    static func correctionLevel(remotes: Int) -> String {
        remotes > 6 ? "L" : "M"
    }

    private static let qrCIContext = CIContext(options: nil)

    static func qrCGImage(_ text: String, remotes: Int = 0) -> CGImage? {
        guard let filter = CIFilter(name: "CIQRCodeGenerator") else { return nil }
        filter.setValue(Data(text.utf8), forKey: "inputMessage")
        filter.setValue(correctionLevel(remotes: remotes), forKey: "inputCorrectionLevel")
        guard let image = filter.outputImage?.transformed(by: CGAffineTransform(scaleX: 8, y: 8)) else {
            return nil
        }
        return qrCIContext.createCGImage(image, from: image.extent)
    }

    static func qrImage(_ text: String, remotes: Int = 0) -> NSImage? {
        guard let cgImage = qrCGImage(text, remotes: remotes) else { return nil }
        return NSImage(cgImage: cgImage, size: NSSize(width: cgImage.width, height: cgImage.height))
    }

    /// Sheet-level pairing readiness: waits for initial local host-key discovery and initial host
    /// lookup (while the host field is still blank) so cached Tailscale routes never export a
    /// partial pairing link with `host_keys: []`. Once host discovery finishes, intentionally
    /// addressless Tailscale pairing remains allowed.
    static func sheetCanPair(
        loadingLocalData: Bool,
        loadingHost: Bool = false,
        host: String,
        port: Int,
        hostKeys: [String],
        tailnet: String?,
        plain: [String],
        irohEndpointId: String? = nil
    ) -> Bool {
        guard !loadingLocalData else { return false }
        if loadingHost && host.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return false
        }
        return canPair(host: host, port: port, hostKeys: hostKeys, tailnet: tailnet, plain: plain,
                       irohEndpointId: irohEndpointId)
    }

    /// Classifies local SSH devices and sync-only writers only after local device discovery finishes,
    /// preventing a sync-only revoke action from appearing for a phone that also has an SSH key.
    static func visibleLocalPairedDevices(
        loadingLocalData: Bool,
        devices: [Device],
        trustedSyncWriters: [TrustedSyncWriter]
    ) -> (sshDevices: [Device], syncOnlyWriters: [TrustedSyncWriter]) {
        guard !loadingLocalData else { return ([], []) }
        let sshNames = Set(devices.map(\.name))
        let syncOnly = trustedSyncWriters.filter { !sshNames.contains($0.name) }
        return (devices, syncOnly)
    }

    /// Local Iroh-paired phones that are not already represented by an SSH key or sync-only entry.
    static func visibleLocalIrohOnlyPeers(
        loadingLocalData: Bool,
        devices: [Device],
        trustedSyncWriters: [TrustedSyncWriter],
        irohPeers: [IrohPeerEntry]
    ) -> [IrohPeerEntry] {
        guard !loadingLocalData else { return [] }
        let covered = Set(devices.map(\.name)).union(trustedSyncWriters.map(\.name))
        return irohPeers.filter { peer in
            peer.isPaired && peer.name.map { !covered.contains($0) } == true
        }
    }

    /// Records `name` in `pendingStore` before sending `RevokePhone` to `host` for an Iroh-only
    /// paired phone (which has no SSH key in `authorized_keys`).
    @MainActor
    static func revokeIrohOnlyWithPushCleanup(
        name: String,
        on host: HostId = localHost,
        pendingStore: PendingPushRevokesStore = .shared,
        revokePhone: @escaping (_ host: HostId, _ name: String, _ done: @escaping @MainActor @Sendable (CleanupResult) -> Void) -> Void = { host, name, done in
            requestRevokePhone(name, on: host, timeout: 15) { result in
                MainActor.assumeIsolated { done(result) }
            }
        },
        completion: @escaping @MainActor @Sendable (RevokeResult) -> Void
    ) {
        do {
            try pendingStore.insert(name, host: host)
        } catch {
            completion(.failed("Could not revoke \(name): could not record cleanup at \(pendingStore.path) (\(error.localizedDescription))."))
            return
        }
        revokePhone(host, name) { result in
            switch result {
            case .success:
                pendingStore.remove(name, host: host)
                completion(.revoked)
            case .failure(let why):
                completion(.revokedKeyPushPending("Could not revoke \(name) now; queued cleanup to retry when connected (\(why))."))
            }
        }
    }
}

/// Cache key for the rendered pairing QR code; unrelated UI edits (such as typing in `deviceKey`)
/// leave this key equal so CoreImage never regenerates the QR code.
struct PairPhoneQRKey: Equatable, Sendable {
    let payload: String
    let remoteCount: Int
}

/// Holds the most recently generated QR image keyed by `PairPhoneQRKey`.
struct PairPhoneQRCache {
    enum DisplayState {
        case pending
        case ready(NSImage)
        case failed
    }

    enum RefreshOutcome {
        case unchanged
        case cleared
        case generated(PairPhoneQRKey, NSImage?)
    }

    private(set) var key: PairPhoneQRKey?
    private(set) var image: NSImage?
    private(set) var generationCount = 0

    func needsRegeneration(for nextKey: PairPhoneQRKey) -> Bool {
        key != nextKey
    }

    func displayState(for currentKey: PairPhoneQRKey) -> DisplayState {
        guard key == currentKey else { return .pending }
        if let image { return .ready(image) }
        return .failed
    }

    mutating func store(_ nextImage: NSImage?, for nextKey: PairPhoneQRKey) {
        key = nextKey
        image = nextImage
        generationCount += 1
    }

    mutating func clear() {
        key = nil
        image = nil
    }

    @MainActor
    static func refreshStep(
        current: PairPhoneQRCache,
        key: PairPhoneQRKey?,
        render: @escaping @Sendable (PairPhoneQRKey) -> CGImage?
    ) async -> RefreshOutcome {
        guard !Task.isCancelled else { return .unchanged }
        guard let key else {
            return current.key == nil && current.image == nil ? .unchanged : .cleared
        }
        guard current.needsRegeneration(for: key) else { return .unchanged }
        let cgImage = await PairPhoneSheet.runOffMain {
            render(key)
        }
        guard !Task.isCancelled else { return .unchanged }
        let image = cgImage.map { NSImage(cgImage: $0, size: NSSize(width: $0.width, height: $0.height)) }
        return .generated(key, image)
    }

    mutating func apply(_ outcome: RefreshOutcome) {
        switch outcome {
        case .unchanged:
            break
        case .cleared:
            clear()
        case .generated(let key, let image):
            store(image, for: key)
        }
    }
}

/// Injectable off-main loader for `PairPhoneSheet` initial disk/host lookups and QR rasterization.
struct PairPhoneLoader: Sendable {
    struct LocalData: Sendable {
        let devices: [PhonePairing.Device]
        let hostKeys: [String]
        let localizedName: String?
    }

    let loadLocalData: @Sendable () -> LocalData
    let loadDefaultHostName: @Sendable () -> String
    let renderQR: @Sendable (PairPhoneQRKey) -> CGImage?

    init(
        loadLocalData: @escaping @Sendable () -> LocalData,
        loadDefaultHostName: @escaping @Sendable () -> String,
        renderQR: @escaping @Sendable (PairPhoneQRKey) -> CGImage? = { key in
            PhonePairing.qrCGImage(key.payload, remotes: key.remoteCount)
        }
    ) {
        self.loadLocalData = loadLocalData
        self.loadDefaultHostName = loadDefaultHostName
        self.renderQR = renderQR
    }

    static let live = PairPhoneLoader(
        loadLocalData: {
            LocalData(
                devices: PhonePairing.devices(),
                hostKeys: PhonePairing.hostKeyFingerprints(),
                localizedName: Host.current().localizedName
            )
        },
        loadDefaultHostName: {
            PhonePairing.defaultHostName()
        }
    )
}

@MainActor
struct PairPhoneSheet: View {
    @ObservedObject var remotes: RemoteHosts
    var loader: PairPhoneLoader = .live
    var runAppearanceTasks: Bool = true
    @State private var host = ""
    @State private var loadingHost = true
    @State private var port = 22
    @State private var deviceKey = ""
    @State private var addingLocalKey = false
    @State private var showSSHKeyStep = false
    @State private var devices: [PhonePairing.Device] = []
    @State private var message: String?
    @State private var remoteLogin: Bool?
    @State private var remoteLoginProbe: NWConnection?
    @State private var remoteLoginGeneration = 0
    /// Whether this Mac's `thurm` is found, and speaks our protocol, where sshd logins look.
    @State private var cliReady: Bool?
    /// The `[[remote]]` hosts (`pairing_hosts`), with what the sheet changed.
    @State private var remoteHosts: [PhonePairing.RemoteHost] = []
    @State private var loadingHosts = true
    /// Devices with a key on each remote host.
    @State private var remoteDevices: [String: [String]] = [:]
    /// Devices paired over Iroh on each connected remote host.
    @State private var remoteIrohDevices: [String: [String]] = [:]
    /// What adding the device key did on each remote host.
    @State private var keyResults: [String: KeyResult] = [:]
    /// Local daemon's host-book P-256 signing public key (`sync_key`) & `daemon_id` (`book_id`).
    @State private var localSyncKey: String?
    @State private var localDaemonID: String?
    @State private var trustForHostBookSync = true
    @State private var trustingWriter = false
    @State private var trustedSyncWriters: [PhonePairing.TrustedSyncWriter] = []
    @State private var hostKeys: [String] = []
    @State private var loadingLocalData = true
    @State private var localDisplayName: String?
    @State private var qrCache = PairPhoneQRCache()
    private let user = NSUserName()
    private let push = SessionManager.shared.config.push
    @ObservedObject private var tailscale = TailscaleService.shared
    @ObservedObject private var iroh = IrohService.shared

    private enum KeyResult: Equatable, Sendable {
        case adding
        case added
        case failed(String)
        /// The host's authorized_keys is managed elsewhere: what to add there by hand.
        case manual(String, text: String)
    }

    private struct RemoteDevice: Hashable, Sendable {
        var host: String
        var name: String
        var irohOnly: Bool = false
    }

    private var link: String {
        let irohRoute = iroh.status?.pairingRoute
        return PhonePairing.payload(name: localDisplayName ?? host, host: host, port: port,
                                    user: user, hostKeys: hostKeys, relay: push.relay, code: push.code,
                                    remotes: remoteHosts, tailnet: tailscale.status?.pairingURL,
                                    plain: tailscale.status?.pairingPlain ?? [],
                                    irohEndpointId: irohRoute?.endpointId,
                                    irohRelayUrl: irohRoute?.relayUrl,
                                    syncKey: localSyncKey, daemonID: localDaemonID)
    }

    private var qrPayloadKey: PairPhoneQRKey? {
        guard canPair else { return nil }
        return PairPhoneQRKey(payload: link, remoteCount: remoteHosts.filter(\.inCode).count)
    }

    private var validPort: Bool {
        (1...65535).contains(port)
    }

    private var canPair: Bool {
        PhonePairing.sheetCanPair(
            loadingLocalData: loadingLocalData,
            loadingHost: loadingHost,
            host: host,
            port: port,
            hostKeys: hostKeys,
            tailnet: tailscale.status?.pairingURL,
            plain: tailscale.status?.pairingPlain ?? [],
            irohEndpointId: iroh.status?.pairingRoute?.endpointId
        )
    }

    /// Whether the pairing code includes at least one SSH or Iroh target (this Mac or a checked
    /// remote) that requires Step 2 (pasting the phone's device registration).
    private var needsSSHKey: Bool {
        let localSSH = !host.trimmingCharacters(in: .whitespaces).isEmpty && validPort && !hostKeys.isEmpty
        return localSSH || !PhonePairing.keyHosts(remoteHosts).isEmpty
    }

    private var needsIrohRegistration: Bool {
        iroh.status?.pairingRoute != nil || !PhonePairing.irohHosts(remoteHosts).isEmpty
    }

    private var needsDeviceRegistration: Bool {
        needsSSHKey || needsIrohRegistration
    }

    var body: some View {
        let currentQRKey = qrPayloadKey
        VStack(alignment: .leading, spacing: 14) {
            Text("Pair iPhone or iPad").font(.title2.bold())
            if let url = tailscale.status?.pairingURL {
                Label("The app connects over Tailscale (\(URL(string: url)?.host ?? url)), with ssh as the fallback.",
                      systemImage: "network")
                    .foregroundStyle(.secondary)
            } else if let plain = tailscale.status?.pairingPlain.first {
                Label("The app connects over the tailnet (\(URL(string: plain)?.host ?? plain)), with ssh as the fallback.",
                      systemImage: "network")
                    .foregroundStyle(.secondary)
            } else if let irohRoute = iroh.status?.pairingRoute {
                Label("The app connects over Iroh peer-to-peer QUIC (\(IrohPeerEntry.abbreviatedEndpointId(irohRoute.endpointId))).",
                      systemImage: "network")
                    .foregroundStyle(.secondary)
            }
            if !validPort {
                Label("SSH port must be between 1 and 65535.", systemImage: "exclamationmark.triangle")
                    .foregroundStyle(.orange)
            }
            if remoteLogin == false && validPort {
                Label(tailscale.status?.hasTailnetRoute != true && iroh.status?.pairingRoute == nil
                      ? "Remote Login is off. Turn it on in System Settings › General › Sharing so the app can connect."
                      : "Remote Login is off: the app has no SSH fallback when Tailscale or Iroh is unavailable.",
                      systemImage: "exclamationmark.triangle")
                    .foregroundStyle(.orange)
            }
            if (loadingHost || loadingLocalData) && !canPair {
                HStack(spacing: 6) {
                    ProgressView().controlSize(.small)
                    Text("Finding this Mac's address…").font(.caption).foregroundStyle(.secondary)
                }
            } else if !canPair {
                Label("Enable Remote Login, Tailscale, or Iroh in Settings › Remotes to pair this Mac.", systemImage: "info.circle")
                    .foregroundStyle(.secondary)
            }
            if cliReady == false {
                HStack {
                    Label("The command-line tool is not on this Mac's login PATH, so a phone's ssh session "
                          + "cannot find thurm.", systemImage: "exclamationmark.triangle")
                        .foregroundStyle(.orange)
                    Button("Install Command-Line Tool") {
                        Integrations.shared.installCLI { checkCLI() }
                    }
                }
            }
            if !loadingLocalData && hostKeys.isEmpty {
                if tailscale.status?.hasTailnetRoute != true && iroh.status?.pairingRoute == nil {
                    Label("This Mac's ssh host keys could not be read (/etc/ssh).", systemImage: "xmark.octagon")
                        .foregroundStyle(.red)
                } else {
                    Label("This Mac's ssh host keys could not be read (/etc/ssh): the app connects without an ssh fallback.",
                          systemImage: "exclamationmark.triangle")
                        .foregroundStyle(.orange)
                }
            }
            HStack(alignment: .top, spacing: 20) {
                if let currentQRKey {
                    switch qrCache.displayState(for: currentQRKey) {
                    case .ready(let image):
                        Image(nsImage: image)
                            .interpolation(.none)
                            .resizable()
                            .frame(width: 220, height: 220)
                            .accessibilityLabel("Pairing code")
                    case .pending:
                        ProgressView()
                            .frame(width: 220, height: 220)
                            .accessibilityLabel("Generating pairing code")
                    case .failed:
                        VStack(spacing: 8) {
                            Image(systemName: "qrcode")
                                .font(.title2)
                                .foregroundStyle(.secondary)
                            Text("Pairing code could not be rendered as a QR image. Deselect some remote hosts or use Copy Pairing Link.")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .multilineTextAlignment(.center)
                        }
                        .padding(12)
                        .frame(width: 220, height: 220)
                        .accessibilityElement(children: .combine)
                    }
                }
                VStack(alignment: .leading, spacing: 8) {
                    Text("1. In the Thurm app on your iPhone, tap + and scan this code.")
                        .fixedSize(horizontal: false, vertical: true)
                    Form {
                        TextField("Address", text: $host)
                        TextField("Port", value: $port, format: .number.grouping(.never))
                        LabeledContent("User", value: user)
                    }
                    .formStyle(.columns)
                    Text("Use an address the phone can reach (a Tailscale name works anywhere).")
                        .font(.caption).foregroundStyle(.secondary)
                    Button("Copy Pairing Link") {
                        PasteboardCache.shared.writeString(currentQRKey?.payload ?? link)
                    }
                    // Without the host keys the phone can never trust this Mac over ssh.
                    .disabled(currentQRKey == nil)
                }
            }
            remoteHostRows
            Divider()
            if Core.shared.hasCapability(localHost, "host-book-sync") {
                Toggle("Trust paired device for Host-Book Sync", isOn: $trustForHostBookSync)
                    .toggleStyle(.checkbox)
            }
            if needsDeviceRegistration {
                Text(needsIrohRegistration
                     ? "2. Paste the device key or Iroh registration the app shows (Universal Clipboard or AirDrop)."
                     : "2. Paste the device key the app shows (Universal Clipboard or AirDrop).")
                deviceKeyInputRow
            } else {
                if trustForHostBookSync && Core.shared.hasCapability(localHost, "host-book-sync") {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("2. Paste the device key to trust this device for Host-Book Sync (no SSH key needed over Tailscale).")
                            .fixedSize(horizontal: false, vertical: true)
                        HStack {
                            TextField("ecdsa-sha2-nistp256 AAAA… thurm-ios:iPhone", text: $deviceKey)
                                .font(.system(.caption, design: .monospaced))
                            Button("Trust for Sync") { trustDeviceForSyncOnly() }
                                .disabled(trustingWriter || addingLocalKey || PhonePairing.parseDeviceKey(deviceKey) == nil)
                        }
                    }
                }
                DisclosureGroup("Add SSH device key (optional — not needed over Tailscale)",
                                isExpanded: $showSSHKeyStep) {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Only needed if you later add an SSH fallback address.")
                            .font(.caption).foregroundStyle(.secondary)
                        deviceKeyInputRow
                    }
                    .padding(.top, 4)
                }
            }
            if let message {
                Text(message).font(.caption).foregroundStyle(.secondary)
            }
            keyResultRows
            pairedDevices
            HStack {
                Spacer()
                Button("Done") { remotes.sheet = nil }
                    .keyboardShortcut(.defaultAction)
            }
        }
        .padding(20)
        .frame(width: 640)
        .onChange(of: port) { _, _ in
            checkRemoteLogin()
        }
        .task {
            let loader = self.loader
            let loaded = await Self.runOffMain {
                loader.loadLocalData()
            }
            guard !Task.isCancelled else { return }
            if devices.isEmpty {
                devices = loaded.devices
            }
            hostKeys = loaded.hostKeys
            localDisplayName = loaded.localizedName
            loadingLocalData = false
        }
        .task {
            let loader = self.loader
            let name = await Self.runOffMain {
                loader.loadDefaultHostName()
            }
            guard !Task.isCancelled else { return }
            if host.isEmpty { host = name }
            loadingHost = false
        }
        .task(id: currentQRKey) {
            let outcome = await PairPhoneQRCache.refreshStep(
                current: qrCache,
                key: currentQRKey,
                render: loader.renderQR
            )
            guard !Task.isCancelled else { return }
            qrCache.apply(outcome)
        }
        .onAppear {
            guard runAppearanceTasks else { return }
            checkRemoteLogin()
            checkCLI()
            loadRemoteHosts()
            loadLocalSyncIdentity()
            tailscale.refresh()
            iroh.refresh()
            PhonePairing.flushPendingPushRevokes(for: localHost, completion: {
                loadTrustedSyncWriters()
                iroh.refresh()
            })
            for remoteHost in Core.shared.connectedRemotes {
                PhonePairing.flushPendingPushRevokes(for: remoteHost)
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: Core.localDaemonConnectionDidChangeNotification)) { _ in
            guard runAppearanceTasks else { return }
            loadLocalSyncIdentity()
            iroh.refresh()
            PhonePairing.flushPendingPushRevokes(for: localHost, completion: {
                loadTrustedSyncWriters()
                iroh.refresh()
            })
        }
        .onDisappear {
            remoteLoginGeneration &+= 1
            remoteLoginProbe?.cancel()
            remoteLoginProbe = nil
        }
    }

    static func runOffMain<T: Sendable>(
        priority: TaskPriority = .userInitiated,
        operation: @escaping @Sendable () -> T
    ) async -> T {
        let worker = Task.detached(priority: priority, operation: operation)
        return await withTaskCancellationHandler {
            await worker.value
        } onCancel: {
            worker.cancel()
        }
    }

    private var deviceKeyInputRow: some View {
        HStack {
            TextField("ecdsa-sha2-nistp256 AAAA… thurm-ios:iPhone (or thurm-iroh:<id> iPhone)", text: $deviceKey, axis: .vertical)
                .lineLimit(1...2)
                .font(.system(.caption, design: .monospaced))
            Button("Add Device Key") { addKey() }
                .disabled(addingLocalKey || PhonePairing.parseDeviceRegistration(deviceKey) == nil)
        }
    }

    // MARK: Remote hosts

    @ViewBuilder private var remoteHostRows: some View {
        if loadingHosts {
            HStack(spacing: 6) {
                ProgressView().controlSize(.small)
                Text("Looking up remote hosts…").font(.caption).foregroundStyle(.secondary)
            }
        } else if !remoteHosts.isEmpty {
            VStack(alignment: .leading, spacing: 8) {
                Text("Remote hosts in the code").font(.headline)
                ForEach($remoteHosts) { $h in
                    VStack(alignment: .leading, spacing: 2) {
                        HStack {
                            Toggle(isOn: $h.included) {
                                Text(h.name).frame(width: 110, alignment: .leading).lineLimit(1)
                            }
                            .toggleStyle(.checkbox)
                            .disabled(!h.usable)
                            TextField("Address", text: $h.address)
                                .frame(width: 210)
                                .disabled(!h.included || !h.usable)
                            Text(h.port == 22 ? h.user : "\(h.user) · port \(h.port)")
                                .foregroundStyle(.secondary).lineLimit(1)
                            Spacer()
                            Text(state(of: h)).font(.caption)
                                .foregroundStyle(h.usable ? Color.secondary : Color.orange)
                                .lineLimit(2)
                        }
                        if h.included, h.hasSSH, let proxy = h.proxy {
                            Text("This Mac reaches it through \(proxy), which the phone can't use: enter an address the phone reaches directly.")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                        if h.included, h.usable, let hint = daemonHint(h.name) {
                            Text(hint).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
            }
        }
    }

    private func state(of h: PhonePairing.RemoteHost) -> String {
        if h.tailnet != nil {
            if h.hasIroh {
                return h.phoneSSH ? "Over Tailscale, Iroh, or ssh" : "Over Tailscale or Iroh"
            }
            return h.phoneSSH ? "Over Tailscale, ssh as the fallback" : "Over Tailscale"
        }
        if !h.plain.isEmpty {
            if h.hasIroh {
                return h.phoneSSH ? "Over tailnet, Iroh, or ssh" : "Over tailnet or Iroh"
            }
            return h.phoneSSH ? "Over tailnet, ssh as the fallback" : "Over tailnet"
        }
        if h.hasIroh {
            return h.phoneSSH ? "Over Iroh, ssh as the fallback" : "Over Iroh"
        }
        if let error = h.error {
            return error.hasPrefix("no known host key") ? "Connect to it from this Mac once" : error
        }
        if Remotes.shared.statuses[h.name]?.phase != "connected" { return "Not reachable now" }
        return h.hostKeys.count == 1 ? "Host key found" : "\(h.hostKeys.count) host keys found"
    }

    /// A host whose daemon is older than this app's: the terminal works from the phone, push
    /// and Live Activities may need the upgrade.
    private func daemonHint(_ name: String) -> String? {
        guard let s = Remotes.shared.statuses[name], s.phase == "upgrade_needed" || s.upgradeAvailable else {
            return nil
        }
        return "Thurm there is older than this Mac's: notifications and Live Activities need its upgrade (Settings › Remotes)."
    }

    private func loadRemoteHosts() {
        DispatchQueue.global(qos: .userInitiated).async {
            let list = (Core.shared.remoteCall(["op": "pairing_hosts"]) as? [Any] ?? [])
                .compactMap(PhonePairing.RemoteHost.init(json:))
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    remoteHosts = list
                    loadingHosts = false
                    for h in list where h.error == nil { loadDevices(on: h.name) }
                    for h in list where Remotes.shared.statuses[h.name]?.phase == "connected" {
                        loadTailnet(on: h.name)
                        loadIroh(on: h.name)
                    }
                }
            }
        }
    }

    /// Asks the host's daemon, through the Mac's tunnel to it, whether it serves over Tailscale.
    private func loadTailnet(on name: String) {
        Core.shared.requestAsync(object: "TailscaleStatus", host: name, timeout: 10) { resp in
            guard let routes = PhonePairing.tailnetRoutes(statusResponse: resp),
                  let i = remoteHosts.firstIndex(where: { $0.name == name })
            else { return }
            remoteHosts[i].setTailnet(routes.url, plain: routes.plain)
        }
    }

    /// Asks the host's daemon, through the Mac's tunnel to it, whether it serves over Iroh and
    /// which phones are currently paired over Iroh.
    private func loadIroh(on name: String) {
        Core.shared.requestAsync(object: "IrohStatus", host: name, timeout: 10) { resp in
            if let route = PhonePairing.irohRoute(statusResponse: resp),
               let i = remoteHosts.firstIndex(where: { $0.name == name }) {
                remoteHosts[i].setIroh(endpointId: route.endpointId, relayUrl: route.relayUrl)
            }
            if let v = JSON.variant(resp), v.name == "IrohStatus",
               let status = IrohStatusModel(json: v.payload) {
                let paired = status.pairedPeers.compactMap { $0.isPaired ? $0.name : nil }
                remoteIrohDevices[name] = paired
            }
        }
    }

    private func loadDevices(on name: String) {
        DispatchQueue.global(qos: .userInitiated).async {
            let list = Core.shared.remoteCall(["op": "paired_devices", "name": name]) as? [String]
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    if let list { remoteDevices[name] = list }
                }
            }
        }
    }

    @ViewBuilder private var keyResultRows: some View {
        ForEach(remoteHosts.filter { keyResults[$0.name] != nil }) { h in
            switch keyResults[h.name] {
            case .adding:
                Label("\(h.name): adding…", systemImage: "hourglass").font(.caption)
            case .added:
                Label("\(h.name): added", systemImage: "checkmark.circle").font(.caption)
                    .foregroundStyle(.green)
            case .failed(let why):
                Label("\(h.name): \(why)", systemImage: "xmark.octagon").font(.caption)
                    .foregroundStyle(.red)
            case .manual(let why, let text):
                VStack(alignment: .leading, spacing: 4) {
                    Label("\(h.name): \(why)", systemImage: "exclamationmark.triangle").font(.caption)
                        .foregroundStyle(.orange)
                    HStack(alignment: .top) {
                        Text(text).font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                        Spacer()
                        Button("Copy") {
                            PasteboardCache.shared.writeString(text)
                        }
                    }
                }
            case nil:
                EmptyView()
            }
        }
    }

    @ViewBuilder private var pairedDevices: some View {
        let onRemotes = remoteHosts.flatMap { h -> [RemoteDevice] in
            let sshNames = remoteDevices[h.name] ?? []
            let sshSet = Set(sshNames)
            let sshEntries = sshNames.map { RemoteDevice(host: h.name, name: $0, irohOnly: false) }
            let irohOnlyEntries = (remoteIrohDevices[h.name] ?? [])
                .filter { !sshSet.contains($0) }
                .map { RemoteDevice(host: h.name, name: $0, irohOnly: true) }
            return sshEntries + irohOnlyEntries
        }
        let local = PhonePairing.visibleLocalPairedDevices(
            loadingLocalData: loadingLocalData,
            devices: devices,
            trustedSyncWriters: trustedSyncWriters
        )
        let localIrohOnly = PhonePairing.visibleLocalIrohOnlyPeers(
            loadingLocalData: loadingLocalData,
            devices: devices,
            trustedSyncWriters: trustedSyncWriters,
            irohPeers: iroh.status?.pairedPeers ?? []
        )
        if !local.sshDevices.isEmpty || !onRemotes.isEmpty || !local.syncOnlyWriters.isEmpty || !localIrohOnly.isEmpty {
            Text("Paired devices").font(.headline)
            ForEach(local.sshDevices) { d in
                deviceRow(d.name, on: "this Mac") { revoke(d) }
            }
            ForEach(local.syncOnlyWriters) { w in
                deviceRow(w.name, on: "this Mac (sync)") { revokeSyncWriter(w) }
            }
            ForEach(localIrohOnly) { peer in
                if let peerName = peer.name {
                    deviceRow(peerName, on: "this Mac (Iroh)") { revokeLocalIrohOnly(peerName) }
                }
            }
            ForEach(onRemotes, id: \.self) { d in
                deviceRow(d.name, on: d.irohOnly ? "\(d.host) (Iroh)" : d.host) { revoke(d) }
            }
        }
    }

    private func deviceRow(_ name: String, on host: String, revoke: @escaping () -> Void) -> some View {
        HStack {
            Image(systemName: "iphone")
            Text(name)
            Text(host).foregroundStyle(.secondary)
            Spacer()
            Button("Revoke", role: .destructive, action: revoke)
        }
    }

    // MARK: Keys

    private func loadLocalSyncIdentity() {
        guard Core.shared.isConnected(localHost) else { return }
        if Core.shared.hasCapability(localHost, "host-book-sync") {
            Core.shared.requestAsync(object: "HostBookGet", host: localHost, timeout: 10) { resp in
                guard let v = JSON.variant(resp), v.name == "HostBook",
                      let book = v.payload as? [String: Any]
                else { return }
                if let key = jsonString(book["signing_pubkey"]), !key.isEmpty {
                    localSyncKey = key
                }
                if let bookId = jsonString(book["book_id"]), !bookId.isEmpty {
                    localDaemonID = bookId
                }
            }
        } else if Core.shared.hasCapability(localHost, "daemon-id") {
            Core.shared.requestAsync(object: "DaemonId", host: localHost, timeout: 10) { resp in
                if let v = JSON.variant(resp), v.name == "Text",
                   let id = jsonString(v.payload), !id.isEmpty {
                    localDaemonID = id
                }
            }
        }
    }

    private func loadTrustedSyncWriters() {
        PhonePairing.requestTrustedSyncWriters(on: localHost) { result in
            if case .success(let writers) = result {
                trustedSyncWriters = writers
            }
        }
    }

    private func trustDeviceForSyncOnly() {
        guard !trustingWriter, let parsed = PhonePairing.parseDeviceKey(deviceKey) else { return }
        trustingWriter = true
        PhonePairing.requestTrustHostBookWriter(
            label: parsed.device,
            sec1Base64: parsed.sec1Base64,
            on: localHost,
            timeout: 15
        ) { result in
            trustingWriter = false
            switch result {
            case .success:
                deviceKey = ""
                if !trustedSyncWriters.contains(where: { $0.pubkey == parsed.sec1Base64 }) {
                    trustedSyncWriters.append(PhonePairing.TrustedSyncWriter(name: parsed.device, pubkey: parsed.sec1Base64))
                }
                loadTrustedSyncWriters()
                message = "Trusted \(parsed.device) for Host-Book Sync on this Mac."
            case .failure(let why):
                message = "Could not trust \(parsed.device) for Host-Book Sync: \(why)"
            }
        }
    }

    private func revokeSyncWriter(_ writer: PhonePairing.TrustedSyncWriter) {
        PhonePairing.revokeSyncWriterWithPushCleanup(writer) { result in
            switch result {
            case .revoked:
                trustedSyncWriters.removeAll { $0.name == writer.name }
                loadTrustedSyncWriters()
                message = "Revoked \(writer.name)."
            case .revokedKeyPushPending(let msg), .failed(let msg):
                message = msg
            }
        }
    }

    private func revokeLocalIrohOnly(_ name: String) {
        PhonePairing.revokeIrohOnlyWithPushCleanup(name: name, on: localHost) { result in
            switch result {
            case .revoked:
                iroh.refresh()
                loadTrustedSyncWriters()
                message = "Revoked \(name)."
            case .revokedKeyPushPending(let msg), .failed(let msg):
                message = msg
            }
        }
    }

    private func addKey() {
        guard !addingLocalKey, let parsed = PhonePairing.parseDeviceRegistration(deviceKey) else { return }
        let device = parsed.device
        let irohEndpointId = parsed.irohEndpointId
        let irohRemotesToAuthorize = PhonePairing.irohHosts(remoteHosts)

        guard let key = parsed.sshKey, let sec1Base64 = parsed.sec1Base64 else {
            // Iroh-only device registration: authorize on local daemon and included Iroh remotes.
            guard let endpointId = irohEndpointId else { return }
            addingLocalKey = true
            iroh.authorizePeer(name: device, endpointId: endpointId) { err in
                addingLocalKey = false
                if let err {
                    message = "Could not authorize \(device) for Iroh on this Mac: \(err)"
                } else {
                    deviceKey = ""
                    message = "Authorized \(device) over Iroh on this Mac. The app can connect now."
                    for h in irohRemotesToAuthorize {
                        authorizeIrohPeer(device: device, endpointId: endpointId, on: h.name)
                    }
                }
            }
            return
        }

        let shouldTrustSync = trustForHostBookSync && Core.shared.hasCapability(localHost, "host-book-sync")
        let sshLine = "\(key) \(PhonePairing.commentPrefix)\(device)"
        let remotesToAuthorize = PhonePairing.keyHosts(remoteHosts)
        addingLocalKey = true
        PhonePairing.addWithPushCleanup(
            key: key,
            device: device,
            daemonReady: {
                Core.shared.isConnected(localHost) ? nil : "this Mac's Thurm daemon is not connected"
            },
            revokePhone: { name, done in
                PhonePairing.requestRevokePhone(name, on: localHost, timeout: 20, done: done)
            },
            completion: { result in
                addingLocalKey = false
                devices = PhonePairing.devices()
                switch result {
                case .added(let replaced):
                    message = replaced
                        ? "Replaced \(device) on this Mac. The app can connect now."
                        : "Added \(device) on this Mac. The app can connect now."
                    deviceKey = ""
                    if shouldTrustSync {
                        PhonePairing.requestTrustHostBookWriter(
                            label: device,
                            sec1Base64: sec1Base64,
                            on: localHost,
                            timeout: 15
                        ) { trustResult in
                            switch trustResult {
                            case .success:
                                if !trustedSyncWriters.contains(where: { $0.pubkey == sec1Base64 }) {
                                    trustedSyncWriters.append(PhonePairing.TrustedSyncWriter(name: device, pubkey: sec1Base64))
                                }
                                loadTrustedSyncWriters()
                                message = replaced
                                    ? "Replaced \(device) on this Mac (host-book sync trusted). The app can connect now."
                                    : "Added \(device) on this Mac (host-book sync trusted). The app can connect now."
                            case .failure(let why):
                                message = "Added \(device) on this Mac, but could not trust for host-book sync: \(why)"
                            }
                        }
                    }
                    if let endpointId = irohEndpointId {
                        iroh.authorizePeer(name: device, endpointId: endpointId) { err in
                            if let err {
                                message = "Added \(device)'s SSH key on this Mac, but could not authorize Iroh: \(err)"
                            }
                        }
                        for h in irohRemotesToAuthorize {
                            authorizeIrohPeer(device: device, endpointId: endpointId, on: h.name)
                        }
                    }
                    for h in remotesToAuthorize {
                        authorize(sshLine, on: h.name)
                    }
                case .failed(let why):
                    // A failed local pairing or incomplete push cleanup must not leave the key
                    // working on remote hosts; keep `deviceKey` populated so retrying works.
                    message = why
                }
            }
        )
    }

    private func authorizeIrohPeer(device: String, endpointId: String, on name: String) {
        keyResults[name] = .adding
        let requestJSON = JSON.encode([
            "op": "authorize_iroh_peer",
            "name": name,
            "device": device,
            "endpoint_id": endpointId,
        ])
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode) as? [String: Any]
                    if let r, r["error"] == nil {
                        keyResults[name] = .added
                        loadIroh(on: name)
                    } else {
                        keyResults[name] = .failed(jsonString(r?["error"]) ?? "could not authorize Iroh peer")
                    }
                }
            }
        }
    }

    private func authorize(_ line: String, on name: String) {
        keyResults[name] = .adding
        let requestJSON = JSON.encode(["op": "authorize_device", "name": name, "key": line])
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode) as? [String: Any]
                    if let r, r["error"] == nil {
                        keyResults[name] = .added
                        if let warning = jsonString(r["warning"]) { message = warning }
                        loadDevices(on: name)
                    } else if let r, jsonBool(r["not_writable"]) == true {
                        if let nix = jsonString(r["nixos"]) {
                            keyResults[name] = .manual("its keys are managed by NixOS; add the key to its configuration:",
                                                       text: nix)
                        } else {
                            keyResults[name] = .manual("authorized_keys there is not writable; add this line by hand:",
                                                       text: jsonString(r["line"]) ?? line)
                        }
                    } else {
                        keyResults[name] = .failed(jsonString(r?["error"]) ?? "no answer")
                    }
                }
            }
        }
    }

    /// Removes the phone's key, then has the daemon forget its push registration (no more
    /// notices or Live Activity updates) and drop the phones' open connections (the others
    /// reconnect).
    private func revoke(_ device: PhonePairing.Device) {
        PhonePairing.revokeLocalWithPushCleanup(
            device: device,
            revokeKey: { target, file in
                try PhonePairing.revoke(target, in: file)
                devices = PhonePairing.devices()
            },
            revokePhone: { name, done in
                PhonePairing.requestRevokePhone(name, on: localHost, timeout: 15, done: done)
            },
            completion: { result in
                devices = PhonePairing.devices()
                switch result {
                case .revoked:
                    loadTrustedSyncWriters()
                    iroh.refresh()
                    message = "Revoked \(device.name)."
                case .revokedKeyPushPending(let msg), .failed(let msg):
                    message = msg
                }
            }
        )
    }

    /// The same on a remote host, through ssh, then its daemon (or directly via `RevokePhone`
    /// for Iroh-only paired phones).
    private func revoke(_ device: RemoteDevice) {
        message = "Revoking \(device.name) on \(device.host)…"
        if device.irohOnly {
            PhonePairing.revokeIrohOnlyWithPushCleanup(name: device.name, on: device.host) { result in
                switch result {
                case .revoked:
                    message = "Revoked \(device.name) on \(device.host)."
                case .revokedKeyPushPending(let msg), .failed(let msg):
                    message = msg
                }
                loadIroh(on: device.host)
            }
            return
        }
        PhonePairing.revokeRemoteWithPushCleanup(
            host: device.host,
            device: device.name,
            revokeRemoteKey: { host, name, done in
                let requestJSON = JSON.encode(["op": "revoke_device", "name": host, "device": name])
                DispatchQueue.global(qos: .userInitiated).async {
                    let responseJSON = Core.shared.remoteCallRaw(requestJSON)
                    DispatchQueue.main.async {
                        MainActor.assumeIsolated {
                            let r = responseJSON.flatMap(JSON.decode)
                            let err = (r as? [String: Any])?["error"] as? String ?? (r == nil ? "no answer" : nil)
                            if let err {
                                done(.failure(NSError(domain: "PhonePairing", code: 1,
                                                      userInfo: [NSLocalizedDescriptionKey: err])))
                            } else {
                                done(.success(()))
                            }
                        }
                    }
                }
            },
            revokePhone: { host, name, done in
                PhonePairing.requestRevokePhone(name, on: host, timeout: 15, done: done)
            },
            completion: { result in
                switch result {
                case .revoked:
                    message = "Revoked \(device.name) on \(device.host)."
                case .revokedKeyPushPending(let msg), .failed(let msg):
                    message = msg
                }
                loadDevices(on: device.host)
                loadIroh(on: device.host)
            }
        )
    }

    /// Asks this Mac's `thurm` the way sshd's login environment would find it.
    private func checkCLI() {
        DispatchQueue.global(qos: .userInitiated).async {
            let probe = Core.shared.remoteCall(["op": "local_probe"]) as? [String: Any]
            let ready = probe?["found"] as? Bool == true && probe?["protocol_ok"] as? Bool == true
            DispatchQueue.main.async {
                MainActor.assumeIsolated { cliReady = ready }
            }
        }
    }

    /// Whether sshd answers on this Mac (Remote Login). Cancels any earlier probe so superseded
    /// port checks cannot overwrite `remoteLogin` out of order.
    private func checkRemoteLogin() {
        remoteLoginProbe?.cancel()
        remoteLoginProbe = nil
        remoteLoginGeneration &+= 1
        let gen = remoteLoginGeneration
        guard validPort, let nwPort = NWEndpoint.Port(rawValue: UInt16(port)) else {
            remoteLogin = nil
            return
        }
        let conn = NWConnection(host: "127.0.0.1", port: nwPort, using: .tcp)
        remoteLoginProbe = conn
        conn.stateUpdateHandler = { state in
            switch state {
            case .ready:
                conn.cancel()
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        guard remoteLoginGeneration == gen else { return }
                        remoteLogin = true
                        remoteLoginProbe = nil
                    }
                }
            case .failed, .waiting:
                conn.cancel()
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        guard remoteLoginGeneration == gen else { return }
                        remoteLogin = false
                        remoteLoginProbe = nil
                    }
                }
            default:
                break
            }
        }
        conn.start(queue: .global())
    }
}
