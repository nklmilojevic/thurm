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
        /// Whether this Mac has a local-peer administrative SSH route to authorize/revoke Iroh
        /// peers on this remote's daemon (`r.ssh_target().is_some()`).
        var canManageIroh: Bool = false
        /// Canonical SSH destination identity (`journal_host_key`) used to pin queued remote
        /// revocations so retries never fire against a repointed alias.
        var managementKey: String? = nil
        /// Daemon identity (`daemon_id`) from `pairing_hosts` or administrative SSH query when known.
        var daemonId: String? = nil
        /// Verified remote Unix socket path captured from administrative SSH status/identity lookup.
        /// Never inferred blindly from current config so queued revocation retries fail closed when
        /// the remote's `socket` changes.
        var verifiedRemoteSocket: String? = nil
        /// Host-book P-256 signing public key (`sync_key`) from `pairing_hosts` when known.
        var syncKey: String? = nil
        /// Checked in the sheet.
        var included: Bool
        var id: String { name }

        init(name: String, address: String, port: Int = 22, user: String, hostKeys: [String],
             socket: String? = nil, proxy: String? = nil, error: String? = nil, tailnet: String? = nil,
             irohEndpointId: String? = nil, irohRelayUrl: String? = nil,
             canManageIroh: Bool? = nil, managementKey: String? = nil,
             daemonId: String? = nil, verifiedRemoteSocket: String? = nil,
             syncKey: String? = nil) {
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
            let sshKnown = error == nil && !hostKeys.isEmpty
            let manageable = canManageIroh ?? sshKnown
            self.canManageIroh = manageable
            self.managementKey = managementKey
            self.daemonId = daemonId
            self.verifiedRemoteSocket = verifiedRemoteSocket
            self.syncKey = syncKey
            included = sshKnown || !(tailnet ?? "").isEmpty || validIroh != nil
        }

        /// The phone can trust it over ssh: the Mac knows its host keys.
        var hasSSH: Bool { error == nil && !hostKeys.isEmpty }

        /// The remote advertises or configures an Iroh peer-to-peer QUIC endpoint.
        var hasIroh: Bool { irohEndpointId.flatMap(PhonePairing.validIrohEndpointId) != nil }

        /// The Mac can both advertise an Iroh endpoint for this remote AND authorize the phone on
        /// that remote daemon through an administrative SSH route.
        var canPairIroh: Bool { hasIroh && canManageIroh }

        /// Over ssh, Tailscale, or Iroh (including manually authorized Iroh-only hosts).
        var usable: Bool { hasSSH || !(tailnet ?? "").isEmpty || !plain.isEmpty || hasIroh }

        /// Its daemon's Tailscale addresses arrived: a host the phone could not trust over ssh
        /// becomes one it can reach, so it goes in the code.
        mutating func setTailnet(_ url: String?, plain routes: [String] = []) {
            let was = usable
            tailnet = url
            plain = routes
            if !was && usable { included = true }
        }

        /// Its daemon's Iroh endpoint arrived: a manageable host without SSH host keys becomes
        /// pairable over Iroh.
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
            let canManageIroh = jsonBool(d["can_manage_iroh"])
            let managementKey = jsonString(d["management_key"]).flatMap { $0.isEmpty ? nil : $0 }
            let irohDict = d["iroh"] as? [String: Any]
            let irohId = jsonString(irohDict?["endpoint_id"]).flatMap(PhonePairing.validIrohEndpointId)
            let irohRelay = jsonString(irohDict?["relay_url"]).flatMap(PhonePairing.validIrohRelayURL)
            self.init(name: name, address: jsonString(d["host"]) ?? "", port: jsonInt(d["port"]) ?? 22,
                      user: jsonString(d["user"]) ?? "", hostKeys: d["host_keys"] as? [String] ?? [],
                      socket: jsonString(d["socket"]), proxy: jsonString(d["proxy"]),
                      error: jsonString(d["error"]),
                      irohEndpointId: irohId, irohRelayUrl: irohRelay,
                      canManageIroh: canManageIroh, managementKey: managementKey,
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
            if hasIroh, let irohId = irohEndpointId.flatMap(PhonePairing.validIrohEndpointId) {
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

    /// The remote hosts in the code that advertise a manageable Iroh endpoint and need automatic
    /// `IrohAuthorizePeer` over an SSH administrative route.
    static func irohHosts(_ remotes: [RemoteHost]) -> [RemoteHost] {
        inCode(remotes).filter(\.canPairIroh)
    }

    /// The remote hosts in the code that advertise an Iroh endpoint without an SSH management
    /// route and therefore require running `thurm iroh authorize` directly on that host.
    static func manualIrohHosts(_ remotes: [RemoteHost]) -> [RemoteHost] {
        inCode(remotes).filter { $0.hasIroh && !$0.canManageIroh }
    }

    /// All remote hosts in the code that advertise an Iroh route (manageable or manual).
    static func advertisedIrohHosts(_ remotes: [RemoteHost]) -> [RemoteHost] {
        inCode(remotes).filter(\.hasIroh)
    }

    /// Whether the current QR routes include any Iroh destination (local or selected remote,
    /// including manually authorized Iroh-only remotes).
    static func needsIrohRegistration(localHasIroh: Bool, remotes: [RemoteHost]) -> Bool {
        localHasIroh || !advertisedIrohHosts(remotes).isEmpty
    }

    /// Whether the current QR routes require Step 2 (pasting an SSH key and/or Iroh registration).
    static func needsDeviceRegistration(
        localHasSSH: Bool,
        localHasIroh: Bool,
        remotes: [RemoteHost]
    ) -> Bool {
        localHasSSH || !keyHosts(remotes).isEmpty || needsIrohRegistration(localHasIroh: localHasIroh, remotes: remotes)
    }

    /// Rejects blank Unix socket paths without stripping significant leading/trailing whitespace
    /// from nonblank paths so revocation pins compare exact socket strings.
    static func nonBlankSocket(_ raw: String?) -> String? {
        guard let raw, !raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        return raw
    }

    /// Wraps `value` as a single POSIX-shell-quoted literal argument (`'...'`, escaping `'` as
    /// `'\''`) by scanning `unicodeScalars` directly.
    static func posixShellSingleQuote(_ value: String) -> String {
        var out = "'"
        for scalar in value.unicodeScalars {
            if scalar == "'" {
                out += "'\\''"
            } else {
                out.unicodeScalars.append(scalar)
            }
        }
        out.append("'")
        return out
    }

    /// Copyable CLI command for manually authorizing an Iroh peer on a host without an SSH
    /// management route. Uses `--` and POSIX single-quoting so metacharacters or leading dashes in
    /// `device` are treated strictly as a literal device name.
    static func manualIrohAuthorizeCommand(device: String, endpointId: String) -> String {
        "thurm iroh authorize -- \(posixShellSingleQuote(device)) \(endpointId)"
    }

    /// Copyable CLI command for manually revoking an Iroh peer on a host without an SSH
    /// management route. Uses `--` and POSIX single-quoting so metacharacters, single quotes, or
    /// leading dashes in `device` are treated strictly as a literal device name.
    static func manualIrohRevokeCommand(device: String) -> String {
        "thurm iroh revoke -- \(posixShellSingleQuote(device))"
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

    /// Validates an optional custom `https://` Iroh relay URL strictly on `unicodeScalars`,
    /// mirroring `thurm_config::validate_iroh_relay_url` (`1...2048` UTF-8 bytes, authority-only
    /// `@` userinfo rejection so `@` in URL paths is preserved, IPv4/IPv6/hostname authority
    /// validation, and normalized `https://` scheme).
    static func validIrohRelayURL(_ raw: String) -> String? {
        guard !raw.unicodeScalars.contains(where: isUnsafeControlOrFormatScalar) else {
            return nil
        }
        let trimmed = raw.trimmingCharacters(in: CharacterSet(charactersIn: " "))
        guard !trimmed.isEmpty, trimmed.utf8.count <= 2048 else { return nil }
        for s in trimmed.unicodeScalars {
            if CharacterSet.whitespacesAndNewlines.contains(s)
                || s == "\\" || s == "?" || s == "#" {
                return nil
            }
        }
        guard let schemeSep = trimmed.range(of: "://") else { return nil }
        let scheme = String(trimmed[..<schemeSep.lowerBound])
        guard scheme.lowercased() == "https" else { return nil }
        let after = String(trimmed[schemeSep.upperBound...])
        let authority: String
        if let slashIdx = after.firstIndex(of: "/") {
            authority = String(after[..<slashIdx])
        } else {
            authority = after
        }
        guard isValidIrohRelayAuthority(authority) else { return nil }
        return "https://\(after)"
    }

    private static func isValidIrohRelayAuthority(_ authority: String) -> Bool {
        guard !authority.isEmpty, !authority.contains("@"), !authority.contains("%") else {
            return false
        }
        let host: String
        let portStr: String?
        if authority.hasPrefix("[") {
            let rest = authority.dropFirst()
            guard let closeIdx = rest.firstIndex(of: "]") else { return false }
            let addr = String(rest[..<closeIdx])
            guard isValidIPv6Literal(addr) else { return false }
            let afterClose = rest[rest.index(after: closeIdx)...]
            if afterClose.isEmpty {
                portStr = nil
            } else if afterClose.hasPrefix(":") {
                portStr = String(afterClose.dropFirst())
            } else {
                return false
            }
            host = addr
        } else {
            guard !authority.contains("["), !authority.contains("]") else { return false }
            if let colonIdx = authority.firstIndex(of: ":") {
                let p = String(authority[authority.index(after: colonIdx)...])
                guard !p.contains(":") else { return false }
                host = String(authority[..<colonIdx])
                portStr = p
            } else {
                host = authority
                portStr = nil
            }
        }
        if let portStr {
            guard !portStr.isEmpty,
                  portStr.utf8.allSatisfy({ (0x30...0x39).contains($0) }),
                  let port = UInt16(portStr),
                  port >= 1
            else { return false }
        }
        guard !host.isEmpty else { return false }
        if !authority.hasPrefix("[") && !isCanonicalIPv4Literal(host) {
            let trimmedHost = host.hasSuffix(".") ? String(host.dropLast()) : host
            guard !trimmedHost.isEmpty, trimmedHost.utf8.count <= 253 else { return false }
            let labels = trimmedHost.split(separator: ".", omittingEmptySubsequences: false)
            var lastLabel = ""
            for rawLabel in labels {
                let label = String(rawLabel)
                guard !label.isEmpty,
                      label.utf8.count <= 63,
                      !label.hasPrefix("-"),
                      !label.hasSuffix("-"),
                      label.utf8.allSatisfy({
                          (0x30...0x39).contains($0)
                              || (0x41...0x5A).contains($0)
                              || (0x61...0x7A).contains($0)
                              || $0 == 0x2D
                      })
                else { return false }
                if label.lowercased().hasPrefix("xn--") { return false }
                lastLabel = label
            }
            if isWhatwgIPv4NumberLabel(lastLabel) { return false }
        }
        return true
    }

    private static func isValidIPv6Literal(_ s: String) -> Bool {
        var addr = in6_addr()
        return s.withCString { inet_pton(AF_INET6, $0, &addr) == 1 }
    }

    private static func isCanonicalIPv4Literal(_ s: String) -> Bool {
        let parts = s.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 4 else { return false }
        for part in parts {
            guard !part.isEmpty,
                  part.utf8.count <= 3,
                  part.utf8.allSatisfy({ (0x30...0x39).contains($0) }),
                  !(part.count > 1 && part.hasPrefix("0")),
                  let val = UInt16(part), val <= 255
            else { return false }
        }
        return true
    }

    private static func isWhatwgIPv4NumberLabel(_ label: String) -> Bool {
        guard !label.isEmpty else { return false }
        if label.utf8.allSatisfy({ (0x30...0x39).contains($0) }) { return true }
        if label.hasPrefix("0x") || label.hasPrefix("0X") {
            let hex = label.dropFirst(2)
            return hex.utf8.allSatisfy {
                (0x30...0x39).contains($0)
                    || (0x41...0x46).contains($0)
                    || (0x61...0x66).contains($0)
            }
        }
        return false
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

        private func updateCachedCount(_ state: StoreState) {
            let directTotal = state.byHost.values.reduce(0) { $0 + $1.count }
            let total = directTotal + state.managementTargets.count
            cacheLock.lock()
            cachedCount = total
            hydrationAttempted = true
            cacheLock.unlock()
        }

        /// Pinned management-route destination metadata for a queued remote `RevokePhone` retry so
        /// retries go through the verified SSH administrative tunnel (never an Iroh/Tailnet tunnel)
        /// and fail closed if the remote alias or configured socket is later pointed at a different
        /// daemon.
        struct PendingRevokeTarget: Codable, Equatable, Hashable, Comparable, Sendable {
            var host: HostId
            var device: String
            var viaManagementRoute: Bool
            var expectedDaemonId: String?
            var expectedDaemonEndpointId: String?
            var expectedJournalHostKey: String?
            var expectedRemoteSocket: String?

            init(
                host: HostId,
                device: String,
                viaManagementRoute: Bool,
                expectedDaemonId: String? = nil,
                expectedDaemonEndpointId: String? = nil,
                expectedJournalHostKey: String? = nil,
                expectedRemoteSocket: String? = nil
            ) {
                self.host = host
                self.device = device
                self.viaManagementRoute = viaManagementRoute
                self.expectedDaemonId = expectedDaemonId
                self.expectedDaemonEndpointId = expectedDaemonEndpointId
                self.expectedJournalHostKey = expectedJournalHostKey
                self.expectedRemoteSocket = expectedRemoteSocket
            }

            static func < (lhs: PendingRevokeTarget, rhs: PendingRevokeTarget) -> Bool {
                let leftHead = (lhs.host, lhs.device, lhs.expectedDaemonId ?? "", lhs.expectedDaemonEndpointId ?? "")
                let rightHead = (rhs.host, rhs.device, rhs.expectedDaemonId ?? "", rhs.expectedDaemonEndpointId ?? "")
                if leftHead != rightHead { return leftHead < rightHead }
                let leftTail = (lhs.expectedJournalHostKey ?? "", lhs.expectedRemoteSocket ?? "", lhs.viaManagementRoute ? 1 : 0)
                let rightTail = (rhs.expectedJournalHostKey ?? "", rhs.expectedRemoteSocket ?? "", rhs.viaManagementRoute ? 1 : 0)
                return leftTail < rightTail
            }
        }

        private struct StoreState: Codable {
            var byHost: [HostId: Set<String>]
            var managementTargets: [PendingRevokeTarget]

            private enum CodingKeys: String, CodingKey {
                case v
                case byHost = "by_host"
                case managementTargets = "management_targets"
            }

            init(
                byHost: [HostId: Set<String>] = [:],
                managementTargets: [PendingRevokeTarget] = []
            ) {
                self.byHost = byHost
                self.managementTargets = managementTargets
            }

            init(from decoder: Decoder) throws {
                let c = try decoder.container(keyedBy: CodingKeys.self)
                let rawByHost = try c.decode([String: [String]].self, forKey: .byHost)
                var mapped: [HostId: Set<String>] = [:]
                for (h, names) in rawByHost where !names.isEmpty {
                    mapped[h] = Set(names)
                }
                if let list = try? c.decodeIfPresent([PendingRevokeTarget].self, forKey: .managementTargets) {
                    var deduped: [PendingRevokeTarget] = []
                    for target in list where !deduped.contains(target) {
                        deduped.append(target)
                    }
                    self.managementTargets = deduped
                    self.byHost = mapped
                } else {
                    // Backward compatibility with v2 map keyed by [host: [device: target]], which
                    // mirrored management targets into `by_host`.
                    let rawTargets = try c.decodeIfPresent([String: [String: PendingRevokeTarget]].self, forKey: .managementTargets) ?? [:]
                    var migrated: [PendingRevokeTarget] = []
                    for (_, perDevice) in rawTargets {
                        for (_, target) in perDevice {
                            if !migrated.contains(target) {
                                migrated.append(target)
                            }
                            if var names = mapped[target.host] {
                                names.remove(target.device)
                                mapped[target.host] = names.isEmpty ? nil : names
                            }
                        }
                    }
                    self.managementTargets = migrated.sorted()
                    self.byHost = mapped
                }
            }

            func encode(to encoder: Encoder) throws {
                var c = encoder.container(keyedBy: CodingKeys.self)
                try c.encode(3, forKey: .v)
                let encodedHosts = byHost.filter { !$0.value.isEmpty }.mapValues { $0.sorted() }
                try c.encode(encodedHosts, forKey: .byHost)
                if !managementTargets.isEmpty {
                    let sortedTargets = managementTargets.sorted()
                    try c.encode(sortedTargets, forKey: .managementTargets)
                }
            }
        }

        /// Only a missing record is empty. One that can't be read or decoded (or is a symlink) is
        /// an error: it may hold other phones' cleanups, so it is neither guessed at nor written over.
        private func loadState() throws -> StoreState {
            guard let data = try PhonePairing.readRegularFileData(file) else {
                let empty = StoreState()
                updateCachedCount(empty)
                return empty
            }
            if let vState = try? JSONDecoder().decode(StoreState.self, from: data) {
                updateCachedCount(vState)
                return vState
            }
            if let byHost = try? JSONDecoder().decode([String: [String]].self, from: data) {
                var out: [HostId: Set<String>] = [:]
                for (host, names) in byHost where !names.isEmpty {
                    out[host] = Set(names)
                }
                let state = StoreState(byHost: out)
                updateCachedCount(state)
                return state
            }
            let legacy = try JSONDecoder().decode([String].self, from: data)
            let out = legacy.isEmpty ? [:] : [localHost: Set(legacy)]
            let state = StoreState(byHost: out)
            updateCachedCount(state)
            return state
        }

        private func load() throws -> [HostId: Set<String>] {
            try loadState().byHost
        }

        private func saveState(_ state: StoreState) throws {
            try FileManager.default.createDirectory(
                at: file.deletingLastPathComponent(), withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700])
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.sortedKeys]
            let data: Data
            if state.managementTargets.isEmpty {
                let encoded = state.byHost.filter { !$0.value.isEmpty }.mapValues { $0.sorted() }
                data = try encoder.encode(encoded)
            } else {
                data = try encoder.encode(state)
            }
            try PhonePairing.writeAtomicSecure(data, to: file)
            updateCachedCount(state)
        }

        func containsDirect(_ device: String, host: HostId = localHost) throws -> Bool {
            lock.lock()
            defer { lock.unlock() }
            return try loadState().byHost[host]?.contains(device) == true
        }

        func contains(_ device: String, host: HostId = localHost) throws -> Bool {
            lock.lock()
            defer { lock.unlock() }
            let state = try loadState()
            if state.byHost[host]?.contains(device) == true {
                return true
            }
            return state.managementTargets.contains { $0.host == host && $0.device == device }
        }

        func contains(_ target: PendingRevokeTarget) throws -> Bool {
            lock.lock()
            defer { lock.unlock() }
            return try loadState().managementTargets.contains(target)
        }

        func insert(_ device: String, host: HostId = localHost) throws {
            lock.lock()
            defer { lock.unlock() }
            var state = try loadState()
            var names = state.byHost[host] ?? []
            if names.insert(device).inserted {
                state.byHost[host] = names
                try saveState(state)
            }
        }

        /// Records a pinned management target keyed by its full target identity (alias, device,
        /// route flag, `expectedDaemonId`, `expectedDaemonEndpointId`, `expectedJournalHostKey`).
        /// Never overwrites an existing queued revoke for a different destination.
        func insert(_ target: PendingRevokeTarget) throws {
            lock.lock()
            defer { lock.unlock() }
            var state = try loadState()
            if !state.managementTargets.contains(target) {
                state.managementTargets.append(target)
                try saveState(state)
            }
        }

        func managementTargets(for host: HostId) -> [PendingRevokeTarget] {
            lock.lock()
            defer { lock.unlock() }
            guard let state = try? loadState() else { return [] }
            return state.managementTargets
                .filter { $0.host == host }
                .sorted()
        }

        func managementTarget(for device: String, host: HostId) -> PendingRevokeTarget? {
            lock.lock()
            defer { lock.unlock() }
            return (try? loadState())?.managementTargets.first { $0.host == host && $0.device == device }
        }

        func directPending(for host: HostId) -> [String] {
            lock.lock()
            defer { lock.unlock() }
            return (try? loadState().byHost[host]).map { $0.sorted() } ?? []
        }

        /// Removes only the unpinned direct revoke entry for `(host, device)`, preserving any
        /// pinned management targets for other destinations.
        func remove(_ device: String, host: HostId = localHost) {
            lock.lock()
            defer { lock.unlock() }
            guard var state = try? loadState() else { return }
            if var names = state.byHost[host], names.remove(device) != nil {
                state.byHost[host] = names.isEmpty ? nil : names
                try? saveState(state)
            }
        }

        /// Removes only the exact completed management target entry, preserving other pinned
        /// destinations queued under the same alias or device name.
        func remove(_ target: PendingRevokeTarget) {
            lock.lock()
            defer { lock.unlock() }
            guard var state = try? loadState() else { return }
            let before = state.managementTargets.count
            state.managementTargets.removeAll { $0 == target }
            if state.managementTargets.count != before {
                try? saveState(state)
            }
        }

        func pending(for host: HostId) -> [String] {
            lock.lock()
            defer { lock.unlock() }
            guard let state = try? loadState() else { return [] }
            var names = state.byHost[host] ?? []
            for target in state.managementTargets where target.host == host {
                names.insert(target.device)
            }
            return names.sorted()
        }

        func allPending() -> [(host: HostId, device: String)] {
            lock.lock()
            defer { lock.unlock() }
            guard let state = try? loadState() else { return [] }
            var merged: [HostId: Set<String>] = state.byHost
            for target in state.managementTargets {
                merged[target.host, default: []].insert(target.device)
            }
            return merged.keys.sorted().flatMap { host in
                (merged[host] ?? []).sorted().map { (host: host, device: $0) }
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

    private enum PendingFlushItem: Hashable, Sendable {
        case direct(host: HostId, device: String)
        case management(PendingPushRevokesStore.PendingRevokeTarget)
    }

    private final class PendingFlushTracker: @unchecked Sendable {
        // Synchronizes the active revoke flush set across callers keyed by full target identity.
        private let lock = NSLock()
        private var active: Set<PendingFlushItem> = []

        func claim(_ candidates: [PendingFlushItem]) -> [PendingFlushItem] {
            lock.lock()
            defer { lock.unlock() }
            var claimed: [PendingFlushItem] = []
            for item in candidates {
                if active.insert(item).inserted {
                    claimed.append(item)
                }
            }
            return claimed
        }

        func finish(_ item: PendingFlushItem) {
            lock.lock()
            active.remove(item)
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
    /// notifies `host`'s daemon (`RevokePhone`). When `managementTarget` is supplied (e.g. a
    /// remote reached over Iroh or Tailnet that has an SSH management route), persists the pinned
    /// management destination identity so queued retries also use the administrative SSH tunnel.
    @MainActor
    static func revokeRemoteWithPushCleanup(
        host: HostId,
        device: String,
        managementTarget: PendingPushRevokesStore.PendingRevokeTarget? = nil,
        pendingStore: PendingPushRevokesStore = .shared,
        revokeRemoteKey: @escaping (_ host: HostId, _ device: String, _ done: @escaping @MainActor @Sendable (Result<Void, Error>) -> Void) -> Void,
        revokePhone: @escaping (_ host: HostId, _ name: String, _ done: @escaping @MainActor @Sendable (CleanupResult) -> Void) -> Void,
        completion: @escaping @MainActor @Sendable (RevokeResult) -> Void
    ) {
        let wasPending: Bool
        do {
            if let managementTarget {
                wasPending = try pendingStore.contains(managementTarget)
                try pendingStore.insert(managementTarget)
            } else {
                wasPending = try pendingStore.containsDirect(device, host: host)
                try pendingStore.insert(device, host: host)
            }
        } catch {
            completion(.failed("Could not revoke \(device) on \(host): could not record cleanup at \(pendingStore.path) (\(error.localizedDescription))."))
            return
        }
        revokeRemoteKey(host, device) { keyResult in
            switch keyResult {
            case .failure(let error):
                if !wasPending {
                    if let managementTarget {
                        pendingStore.remove(managementTarget)
                    } else {
                        pendingStore.remove(device, host: host)
                    }
                }
                completion(.failed("Could not revoke \(device) on \(host): its key still works. \(error.localizedDescription)"))
            case .success:
                revokePhone(host, device) { cleanupResult in
                    switch cleanupResult {
                    case .success:
                        if let managementTarget {
                            pendingStore.remove(managementTarget)
                        } else {
                            pendingStore.remove(device, host: host)
                        }
                        completion(.revoked)
                    case .failure(let why):
                        completion(.revokedKeyPushPending("Revoked \(device) on \(host)'s key, but it may still get notifications: \(why)"))
                    }
                }
            }
        }
    }

    /// Sends `RevokePhone` to a remote daemon over its verified local-peer SSH management tunnel
    /// (`op: "revoke_remote_phone"`), never over an Iroh or Tailnet tunnel. Fails closed if
    /// `expectedDaemonId` or `expectedRemoteSocket` is missing or empty.
    @MainActor
    static func requestRevokeRemotePhoneViaManagement(
        target: PendingPushRevokesStore.PendingRevokeTarget,
        remoteCallRaw: @escaping @Sendable (String) -> String? = { Core.shared.remoteCallRaw($0) },
        done: @escaping @MainActor @Sendable (CleanupResult) -> Void
    ) {
        guard let expectedDaemonId = target.expectedDaemonId?
            .trimmingCharacters(in: .whitespacesAndNewlines),
              !expectedDaemonId.isEmpty
        else {
            done(.failure("daemon identity mismatch: expected_daemon_id is required to revoke on \(target.host)"))
            return
        }
        guard let expectedRemoteSocket = nonBlankSocket(target.expectedRemoteSocket) else {
            done(.failure("remote socket mismatch: expected_remote_socket is required to revoke on \(target.host)"))
            return
        }
        var req: [String: Any] = [
            "op": "revoke_remote_phone",
            "name": target.host,
            "device": target.device,
            "expected_daemon_id": expectedDaemonId,
            "expected_remote_socket": expectedRemoteSocket,
        ]
        if let expectedId = target.expectedDaemonEndpointId, !expectedId.isEmpty {
            req["expected_daemon_endpoint_id"] = expectedId
        }
        if let expectedKey = target.expectedJournalHostKey, !expectedKey.isEmpty {
            req["expected_journal_host_key"] = expectedKey
        }
        let requestJSON = JSON.encode(req)
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode) as? [String: Any]
                    if let r, r["error"] == nil, jsonBool(r["ok"]) == true {
                        done(.success)
                    } else {
                        let why = jsonString(r?["error"]) ?? "could not revoke on \(target.host)"
                        done(.failure(why))
                    }
                }
            }
        }
    }

    /// Result of `op: "remote_daemon_identity"` over an administrative SSH tunnel.
    enum RemoteDaemonIdentityOutcome: Equatable, Sendable {
        case verified(daemonId: String, remoteSocket: String)
        case failed(String)
    }

    /// Queries ONLY `Request::DaemonId` + resolved remote Unix socket over the SSH management
    /// route (`op: "remote_daemon_identity"`), without calling `IrohStatus` or starting a stopped
    /// daemon, so older Tailnet daemons without `IrohStatus` can supply a verified revocation pin.
    @MainActor
    static func requestRemoteDaemonIdentity(
        host: HostId,
        remoteCallRaw: @escaping @Sendable (String) -> String? = { Core.shared.remoteCallRaw($0) },
        done: @escaping @MainActor @Sendable (RemoteDaemonIdentityOutcome) -> Void
    ) {
        let requestJSON = JSON.encode(["op": "remote_daemon_identity", "name": host])
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode) as? [String: Any]
                    if let err = jsonString(r?["error"]) {
                        done(.failed(err))
                        return
                    }
                    guard let did = jsonString(r?["daemon_id"])?.trimmingCharacters(in: .whitespacesAndNewlines),
                          !did.isEmpty,
                          let sock = nonBlankSocket(jsonString(r?["remote_socket"]))
                    else {
                        done(.failed("could not verify daemon identity on \(host)"))
                        return
                    }
                    done(.verified(daemonId: did, remoteSocket: sock))
                }
            }
        }
    }

    /// Retries any unconfirmed `RevokePhone` calls recorded for `host` once `host` is connected
    /// (or over the pinned SSH management route for entries bound to `viaManagementRoute`).
    /// Each pinned management destination is tracked and completed independently.
    @MainActor
    static func flushPendingPushRevokes(
        for host: HostId,
        pendingStore: PendingPushRevokesStore = .shared,
        isConnected: (HostId) -> Bool = { Core.shared.isConnected($0) },
        revokePhone: @escaping (_ host: HostId, _ name: String, _ done: @escaping (CleanupResult) -> Void) -> Void = { host, name, done in
            requestRevokePhone(name, on: host, timeout: 15, done: done)
        },
        revokeViaManagement: @escaping (_ target: PendingPushRevokesStore.PendingRevokeTarget, _ done: @escaping @MainActor @Sendable (CleanupResult) -> Void) -> Void = { target, done in
            requestRevokeRemotePhoneViaManagement(target: target, done: done)
        },
        completion: (() -> Void)? = nil
    ) {
        let connected = isConnected(host)
        var eligible: [PendingFlushItem] = []
        if connected {
            for name in pendingStore.directPending(for: host) {
                eligible.append(.direct(host: host, device: name))
            }
        }
        for target in pendingStore.managementTargets(for: host) {
            if target.viaManagementRoute {
                eligible.append(.management(target))
            } else if connected {
                eligible.append(.management(target))
            }
        }
        let toFlush = flushTracker.claim(eligible)

        guard !toFlush.isEmpty else {
            completion?()
            return
        }

        let countdown = FlushCountdown(toFlush.count)
        for item in toFlush {
            switch item {
            case .management(let target):
                if target.viaManagementRoute {
                    revokeViaManagement(target) { result in
                        if case .success = result {
                            pendingStore.remove(target)
                        }
                        flushTracker.finish(item)
                        if countdown.decrementAndIsZero() { completion?() }
                    }
                } else {
                    revokePhone(target.host, target.device) { result in
                        if case .success = result {
                            pendingStore.remove(target)
                        }
                        flushTracker.finish(item)
                        if countdown.decrementAndIsZero() { completion?() }
                    }
                }
            case .direct(let targetHost, let name):
                revokePhone(targetHost, name) { result in
                    if case .success = result {
                        pendingStore.remove(name, host: targetHost)
                    }
                    flushTracker.finish(item)
                    if countdown.decrementAndIsZero() { completion?() }
                }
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
    /// paired phone (which has no SSH key in `authorized_keys`). When `managementTarget` is set,
    /// binds the pending entry to that verified SSH management destination for both the initial
    /// call and all queued retries.
    @MainActor
    static func revokeIrohOnlyWithPushCleanup(
        name: String,
        on host: HostId = localHost,
        managementTarget: PendingPushRevokesStore.PendingRevokeTarget? = nil,
        pendingStore: PendingPushRevokesStore = .shared,
        revokePhone: @escaping (_ host: HostId, _ name: String, _ done: @escaping @MainActor @Sendable (CleanupResult) -> Void) -> Void = { host, name, done in
            requestRevokePhone(name, on: host, timeout: 15) { result in
                MainActor.assumeIsolated { done(result) }
            }
        },
        completion: @escaping @MainActor @Sendable (RevokeResult) -> Void
    ) {
        do {
            if let managementTarget {
                try pendingStore.insert(managementTarget)
            } else {
                try pendingStore.insert(name, host: host)
            }
        } catch {
            completion(.failed("Could not revoke \(name): could not record cleanup at \(pendingStore.path) (\(error.localizedDescription))."))
            return
        }
        revokePhone(host, name) { result in
            switch result {
            case .success:
                if let managementTarget {
                    pendingStore.remove(managementTarget)
                } else {
                    pendingStore.remove(name, host: host)
                }
                completion(.revoked)
            case .failure(let why):
                completion(.revokedKeyPushPending("Could not revoke \(name) now; queued cleanup to retry when connected (\(why))."))
            }
        }
    }

    /// Revokes an Iroh-only phone on a remote host over its verified SSH management route.
    /// When `remoteHost.verifiedRemoteSocket` has not been captured yet (for example, because the
    /// peer list came from a live SSH or WireGuard workspace tunnel with no explicit socket
    /// override), fetches `(daemon_id, remote_socket)` via `fetchIdentity`, requires `daemon_id`
    /// to match `remoteHost.daemonId`, persists the verified socket through `onVerifiedSocket`,
    /// and proceeds with `revokeIrohOnlyWithPushCleanup`.
    @MainActor
    static func revokeRemoteIrohOnly(
        device: String,
        host remoteHost: RemoteHost,
        pendingStore: PendingPushRevokesStore = .shared,
        fetchIdentity: @escaping (_ host: HostId, _ done: @escaping @MainActor @Sendable (RemoteDaemonIdentityOutcome) -> Void) -> Void = { host, done in
            requestRemoteDaemonIdentity(host: host, done: done)
        },
        onVerifiedSocket: @escaping @MainActor (_ remoteSocket: String) -> Void = { _ in },
        revokePhone: @escaping (_ target: PendingPushRevokesStore.PendingRevokeTarget, _ done: @escaping @MainActor @Sendable (CleanupResult) -> Void) -> Void = { target, done in
            requestRevokeRemotePhoneViaManagement(target: target, done: done)
        },
        completion: @escaping @MainActor @Sendable (RevokeResult) -> Void
    ) {
        guard remoteHost.canManageIroh else {
            completion(.failed("Cannot revoke \(device) on \(remoteHost.name) without an SSH management route; run `\(manualIrohRevokeCommand(device: device))` on \(remoteHost.name)."))
            return
        }
        guard let expectedDaemonId = remoteHost.daemonId?
            .trimmingCharacters(in: .whitespacesAndNewlines),
              !expectedDaemonId.isEmpty
        else {
            completion(.failed("Cannot revoke \(device) on \(remoteHost.name): remote daemon identity has not been verified yet."))
            return
        }

        let executeRevoke: @MainActor (_ expectedRemoteSocket: String) -> Void = { expectedRemoteSocket in
            let target = PendingPushRevokesStore.PendingRevokeTarget(
                host: remoteHost.name,
                device: device,
                viaManagementRoute: true,
                expectedDaemonId: expectedDaemonId,
                expectedDaemonEndpointId: remoteHost.irohEndpointId,
                expectedJournalHostKey: remoteHost.managementKey,
                expectedRemoteSocket: expectedRemoteSocket
            )
            revokeIrohOnlyWithPushCleanup(
                name: device,
                on: remoteHost.name,
                managementTarget: target,
                pendingStore: pendingStore,
                revokePhone: { _, _, done in
                    revokePhone(target, done)
                },
                completion: completion
            )
        }

        if let expectedRemoteSocket = nonBlankSocket(remoteHost.verifiedRemoteSocket) {
            executeRevoke(expectedRemoteSocket)
            return
        }

        fetchIdentity(remoteHost.name) { outcome in
            switch outcome {
            case .verified(let verifiedDaemonId, let verifiedRemoteSocket):
                guard verifiedDaemonId == expectedDaemonId else {
                    completion(.failed("Cannot revoke \(device) on \(remoteHost.name): SSH management route reached daemon \(verifiedDaemonId), expected \(expectedDaemonId)."))
                    return
                }
                guard let preservedSocket = nonBlankSocket(verifiedRemoteSocket) else {
                    completion(.failed("Cannot revoke \(device) on \(remoteHost.name): SSH management route returned an empty remote socket."))
                    return
                }
                onVerifiedSocket(preservedSocket)
                executeRevoke(preservedSocket)
            case .failed(let why):
                completion(.failed("Cannot revoke \(device) on \(remoteHost.name): could not verify remote daemon socket over SSH (\(why))."))
            }
        }
    }

    /// Readiness of a pasted phone registration against the hosts currently advertised in the QR code.
    struct RegistrationReadiness: Equatable, Sendable {
        var isReady: Bool
        var missingMessage: String?
    }

    /// Validates pasted credentials against the current QR code's local and remote routes.
    /// Rejects pastes missing the only advertised credential for this Mac or any selected remote.
    static func registrationReadiness(
        text: String,
        localHasSSH: Bool,
        localHasTailnet: Bool,
        localHasIroh: Bool,
        remotes: [RemoteHost]
    ) -> RegistrationReadiness {
        guard let parsed = parseDeviceRegistration(text) else {
            return RegistrationReadiness(isReady: false, missingMessage: nil)
        }
        let hasSSH = parsed.sshKey != nil
        let hasIroh = parsed.irohEndpointId != nil
        let advertisedRemotes = inCode(remotes)
        let anySSH = localHasSSH || !keyHosts(remotes).isEmpty
        let anyIroh = localHasIroh || !advertisedIrohHosts(remotes).isEmpty

        if !hasIroh && !anySSH && anyIroh {
            return RegistrationReadiness(
                isReady: false,
                missingMessage: "This pairing code only uses Iroh. Paste the `thurm-iroh:` registration line from the app."
            )
        }
        if !hasSSH && !anyIroh && anySSH {
            return RegistrationReadiness(
                isReady: false,
                missingMessage: "This pairing code requires an SSH device key (`ecdsa-sha2-nistp256 … thurm-ios:<device>`)."
            )
        }

        if localHasSSH && !localHasTailnet && !localHasIroh && !hasSSH {
            return RegistrationReadiness(
                isReady: false,
                missingMessage: "Missing SSH device key line (`ecdsa-sha2-nistp256 …`) required for this Mac."
            )
        }
        if localHasIroh && !localHasTailnet && !localHasSSH && !hasIroh {
            return RegistrationReadiness(
                isReady: false,
                missingMessage: "Missing Iroh registration line (`thurm-iroh:<id> <device>`) required for this Mac."
            )
        }

        for h in advertisedRemotes {
            let hasTailnet = !(h.tailnet ?? "").isEmpty || !h.plain.isEmpty
            if hasTailnet { continue }
            if h.phoneSSH && !h.hasIroh && !hasSSH {
                return RegistrationReadiness(
                    isReady: false,
                    missingMessage: "Missing SSH device key line (`ecdsa-sha2-nistp256 …`) required for \(h.name)."
                )
            }
            if h.hasIroh && !h.phoneSSH && !hasIroh {
                return RegistrationReadiness(
                    isReady: false,
                    missingMessage: "Missing Iroh registration line (`thurm-iroh:<id> <device>`) required for \(h.name)."
                )
            }
        }
        return RegistrationReadiness(isReady: true, missingMessage: nil)
    }

    /// Outcome of authorizing one transport (`ssh` or `iroh`) on a remote host.
    enum TransportAuthResult: Equatable, Sendable {
        case adding
        case waitingForSSHCleanup
        case added
        case addedWithWarning(String)
        case failed(String)
        /// The host's authorized_keys is managed elsewhere: what to add there by hand.
        case manual(String, text: String)
    }

    /// Distinct SSH and Iroh authorization outcomes tracked per remote host.
    struct RemoteAuthResult: Equatable, Sendable {
        var ssh: TransportAuthResult?
        var iroh: TransportAuthResult?
    }

    /// Result returned by a single remote SSH `authorize_device` call.
    enum RemoteSSHAuthOutcome: Equatable, Sendable {
        case added
        case cleanupPending(String)
        case manual(String, text: String)
        case failed(String)
    }

    /// Orchestrates local and per-remote authorization from the QR route snapshot:
    /// - Validates pasted credentials against advertised routes (`registrationReadiness`).
    /// - Writes local `authorized_keys` ONLY when `localHasSSH` is advertised in the QR code.
    /// - Authorizes local Iroh peer ONLY when `localHasIroh` is advertised in the QR code (and
    ///   after local SSH replacement cleanup completes).
    /// - Trusts P-256 sync writer independently whenever `shouldTrustSync` and `sec1Base64` exist.
    /// - Sequences dual-transport remotes per host so SSH replacement cleanup (`RevokePhone`)
    ///   finishes before `authorize_iroh_peer`, keeping separate SSH and Iroh results per host.
    @MainActor
    static func submitDeviceRegistration(
        text: String,
        localHasSSH: Bool,
        localHasTailnet: Bool,
        localHasIroh: Bool,
        remotes: [RemoteHost],
        shouldTrustSync: Bool,
        addLocalSSH: @escaping (_ key: String, _ device: String, _ done: @escaping @MainActor @Sendable (LocalKeyAddResult) -> Void) -> Void,
        trustLocalSync: @escaping (_ device: String, _ sec1Base64: String, _ done: @escaping @MainActor @Sendable (CleanupResult) -> Void) -> Void,
        authorizeLocalIroh: @escaping (_ device: String, _ endpointId: String, _ done: @escaping @MainActor @Sendable (String?) -> Void) -> Void,
        authorizeRemoteSSH: @escaping (_ host: RemoteHost, _ sshLine: String, _ done: @escaping @MainActor @Sendable (RemoteSSHAuthOutcome) -> Void) -> Void,
        authorizeRemoteIroh: @escaping (_ host: RemoteHost, _ device: String, _ endpointId: String, _ done: @escaping @MainActor @Sendable (String?) -> Void) -> Void,
        onMessage: @escaping @MainActor (String) -> Void,
        onClearInput: @escaping @MainActor () -> Void,
        onRemoteResult: @escaping @MainActor (_ hostName: String, _ update: (inout RemoteAuthResult) -> Void) -> Void,
        onBusyChanged: @escaping @MainActor (Bool) -> Void
    ) {
        let readiness = registrationReadiness(
            text: text,
            localHasSSH: localHasSSH,
            localHasTailnet: localHasTailnet,
            localHasIroh: localHasIroh,
            remotes: remotes
        )
        guard readiness.isReady, let parsed = parseDeviceRegistration(text) else {
            if let missing = readiness.missingMessage {
                onMessage(missing)
            }
            return
        }

        let device = parsed.device
        let sshKey = parsed.sshKey
        let sec1Base64 = parsed.sec1Base64
        let irohEndpointId = parsed.irohEndpointId
        let sshLine = sshKey.map { "\($0) \(commentPrefix)\(device)" }
        let sshRemotes = sshLine != nil ? keyHosts(remotes) : []
        let irohRemotes = irohEndpointId != nil ? irohHosts(remotes) : []
        let manualIrohRemotes = irohEndpointId != nil ? manualIrohHosts(remotes) : []

        let dispatchRemotes: @MainActor () -> Void = {
            var orderedRemotes: [RemoteHost] = []
            var seenNames = Set<String>()
            for h in sshRemotes + irohRemotes + manualIrohRemotes where seenNames.insert(h.name).inserted {
                orderedRemotes.append(h)
            }
            let sshNames = Set(sshRemotes.map(\.name))
            let irohNames = Set(irohRemotes.map(\.name))
            let manualIrohNames = Set(manualIrohRemotes.map(\.name))

            for h in orderedRemotes {
                let runSSH = sshNames.contains(h.name) && sshLine != nil
                let runIroh = irohNames.contains(h.name) && irohEndpointId != nil
                let showManualIroh = manualIrohNames.contains(h.name) && irohEndpointId != nil
                if runSSH && runIroh, let line = sshLine, let endpointId = irohEndpointId {
                    // Sequence per host: wait for SSH key edit & confirmed RevokePhone cleanup
                    // before authorizing Iroh so RevokePhone cannot wipe the new Iroh entry.
                    onRemoteResult(h.name) { res in
                        res.ssh = .adding
                        res.iroh = .waitingForSSHCleanup
                    }
                    authorizeRemoteSSH(h, line) { sshOutcome in
                        switch sshOutcome {
                        case .added:
                            onRemoteResult(h.name) { res in
                                res.ssh = .added
                                res.iroh = .adding
                            }
                            authorizeRemoteIroh(h, device, endpointId) { err in
                                onRemoteResult(h.name) { res in
                                    res.iroh = err.map { .failed($0) } ?? .added
                                }
                            }
                        case .cleanupPending(let warning):
                            onMessage(warning)
                            onRemoteResult(h.name) { res in
                                res.ssh = .addedWithWarning(warning)
                                res.iroh = .failed("Waiting for SSH cleanup to finish before authorizing Iroh. Add the registration again to retry.")
                            }
                        case .manual(let why, let snippet):
                            // authorized_keys was not edited so no SSH RevokePhone ran; keep the
                            // manual SSH snippet visible and still authorize Iroh independently.
                            onRemoteResult(h.name) { res in
                                res.ssh = .manual(why, text: snippet)
                                res.iroh = .adding
                            }
                            authorizeRemoteIroh(h, device, endpointId) { err in
                                onRemoteResult(h.name) { res in
                                    res.iroh = err.map { .failed($0) } ?? .added
                                }
                            }
                        case .failed(let why):
                            onRemoteResult(h.name) { res in
                                res.ssh = .failed(why)
                                res.iroh = .failed("Skipped Iroh authorization because SSH key setup failed.")
                            }
                        }
                    }
                } else if runSSH, let line = sshLine {
                    onRemoteResult(h.name) { res in
                        res.ssh = .adding
                        res.iroh = nil
                    }
                    authorizeRemoteSSH(h, line) { sshOutcome in
                        onRemoteResult(h.name) { res in
                            switch sshOutcome {
                            case .added:
                                res.ssh = .added
                            case .cleanupPending(let warning):
                                onMessage(warning)
                                res.ssh = .addedWithWarning(warning)
                            case .manual(let why, let snippet):
                                res.ssh = .manual(why, text: snippet)
                            case .failed(let why):
                                res.ssh = .failed(why)
                            }
                        }
                    }
                } else if runIroh, let endpointId = irohEndpointId {
                    onRemoteResult(h.name) { res in
                        res.ssh = nil
                        res.iroh = .adding
                    }
                    authorizeRemoteIroh(h, device, endpointId) { err in
                        onRemoteResult(h.name) { res in
                            res.iroh = err.map { .failed($0) } ?? .added
                        }
                    }
                } else if showManualIroh, let endpointId = irohEndpointId {
                    let cmd = manualIrohAuthorizeCommand(device: device, endpointId: endpointId)
                    onRemoteResult(h.name) { res in
                        res.ssh = nil
                        res.iroh = .manual(
                            "\(h.name) has no SSH management route; run on \(h.name):",
                            text: cmd
                        )
                    }
                }
            }
        }

        let runLocalSyncIfRequested: @MainActor (_ baseMessage: String) -> Void = { baseMessage in
            guard shouldTrustSync, let sec1Base64 else { return }
            trustLocalSync(device, sec1Base64) { trustResult in
                switch trustResult {
                case .success:
                    onMessage("\(baseMessage) (host-book sync trusted).")
                case .failure(let why):
                    onMessage("\(baseMessage), but could not trust for host-book sync: \(why)")
                }
            }
        }

        if localHasSSH, let key = sshKey {
            onBusyChanged(true)
            addLocalSSH(key, device) { result in
                onBusyChanged(false)
                switch result {
                case .added(let replaced):
                    let base = replaced
                        ? "Replaced \(device) on this Mac"
                        : "Added \(device) on this Mac"
                    onMessage("\(base). The app can connect now.")
                    onClearInput()
                    runLocalSyncIfRequested(base)
                    if localHasIroh, let endpointId = irohEndpointId {
                        authorizeLocalIroh(device, endpointId) { err in
                            if let err {
                                onMessage("Added \(device)'s SSH key on this Mac, but could not authorize Iroh: \(err)")
                            }
                        }
                    }
                    dispatchRemotes()
                case .failed(let why):
                    onMessage(why)
                }
            }
            return
        }

        // Local SSH is NOT advertised in the QR code: never edit local ~/.ssh/authorized_keys.
        if localHasIroh, let endpointId = irohEndpointId {
            onBusyChanged(true)
            authorizeLocalIroh(device, endpointId) { err in
                onBusyChanged(false)
                if let err {
                    onMessage("Could not authorize \(device) for Iroh on this Mac: \(err)")
                } else {
                    let base = "Authorized \(device) over Iroh on this Mac"
                    onMessage("\(base). The app can connect now.")
                    onClearInput()
                    runLocalSyncIfRequested(base)
                    dispatchRemotes()
                }
            }
            return
        }

        // Neither local SSH nor local Iroh was advertised (e.g. Tailscale-only Mac with selected
        // remotes): authorize selected remotes directly without persisting a local Iroh peer.
        onClearInput()
        onMessage("Authorizing \(device) on selected remote hosts…")
        if shouldTrustSync, sec1Base64 != nil {
            runLocalSyncIfRequested("Authorized \(device) for selected remote hosts")
        }
        dispatchRemotes()
    }

    /// Dedicated SSH-only handler for the optional "Add SSH device key (optional — not needed over
    /// Tailscale)" disclosure row: parses a single SSH key via `parseDeviceKey` and installs it
    /// locally via `addLocalSSH` (`addWithPushCleanup`) regardless of whether SSH is advertised in
    /// the current QR routes.
    @MainActor
    static func submitOptionalLocalSSHKey(
        text: String,
        addLocalSSH: @escaping (_ key: String, _ device: String, _ done: @escaping @MainActor @Sendable (LocalKeyAddResult) -> Void) -> Void,
        onMessage: @escaping @MainActor (String) -> Void,
        onClearInput: @escaping @MainActor () -> Void,
        onDevicesRefreshed: @escaping @MainActor () -> Void = {},
        onBusyChanged: @escaping @MainActor (Bool) -> Void
    ) {
        guard let parsed = parseDeviceKey(text) else {
            onMessage("Paste a valid SSH device key (`ecdsa-sha2-nistp256 … thurm-ios:<device>`).")
            return
        }
        onBusyChanged(true)
        addLocalSSH(parsed.key, parsed.device) { result in
            onBusyChanged(false)
            switch result {
            case .added(let replaced):
                let base = replaced
                    ? "Replaced \(parsed.device) on this Mac"
                    : "Added \(parsed.device) on this Mac"
                onMessage("\(base). The app can connect over SSH if needed.")
                onClearInput()
                onDevicesRefreshed()
            case .failed(let why):
                onMessage(why)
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
    /// Devices paired over Iroh on each remote host whose daemon could be queried administratively.
    @State private var remoteIrohDevices: [String: [String]] = [:]
    /// Explicit reason when a remote host's Iroh paired-peer list could not be read.
    @State private var remoteIrohUnavailable: [String: String] = [:]
    /// Separate SSH and Iroh outcomes of adding the device registration on each remote host.
    @State private var keyResults: [String: PhonePairing.RemoteAuthResult] = [:]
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
        PhonePairing.needsIrohRegistration(localHasIroh: localHasIroh, remotes: remoteHosts)
    }

    private var needsDeviceRegistration: Bool {
        PhonePairing.needsDeviceRegistration(
            localHasSSH: localHasSSH,
            localHasIroh: localHasIroh,
            remotes: remoteHosts
        )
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
                        optionalSSHKeyInputRow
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
            iroh.refreshClientEndpointId()
            PhonePairing.flushPendingPushRevokes(for: localHost, completion: {
                loadTrustedSyncWriters()
                iroh.refreshStatus()
            })
            var hostsToFlush = Set(Core.shared.connectedRemotes)
            for item in PhonePairing.PendingPushRevokesStore.shared.allPending() where item.host != localHost {
                hostsToFlush.insert(item.host)
            }
            for remoteHost in hostsToFlush {
                PhonePairing.flushPendingPushRevokes(for: remoteHost)
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: Core.localDaemonConnectionDidChangeNotification)) { _ in
            guard runAppearanceTasks else { return }
            loadLocalSyncIdentity()
            if !Core.shared.isConnected(localHost) {
                iroh.handleLocalDisconnect()
            } else {
                PhonePairing.flushPendingPushRevokes(for: localHost, completion: {
                    loadTrustedSyncWriters()
                    iroh.refreshStatus()
                })
            }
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

    private var localHasSSH: Bool {
        !host.trimmingCharacters(in: .whitespaces).isEmpty && validPort && !hostKeys.isEmpty
    }

    private var localHasTailnet: Bool {
        tailscale.status?.hasTailnetRoute == true
    }

    private var localHasIroh: Bool {
        iroh.status?.pairingRoute != nil
    }

    private var currentRegistrationReadiness: PhonePairing.RegistrationReadiness {
        PhonePairing.registrationReadiness(
            text: deviceKey,
            localHasSSH: localHasSSH,
            localHasTailnet: localHasTailnet,
            localHasIroh: localHasIroh,
            remotes: remoteHosts
        )
    }

    private var deviceKeyInputRow: some View {
        let readiness = currentRegistrationReadiness
        return VStack(alignment: .leading, spacing: 4) {
            HStack {
                TextField("ecdsa-sha2-nistp256 AAAA… thurm-ios:iPhone (or thurm-iroh:<id> iPhone)", text: $deviceKey, axis: .vertical)
                    .lineLimit(1...2)
                    .font(.system(.caption, design: .monospaced))
                Button("Add Device Key") { addKey() }
                    .disabled(addingLocalKey || !readiness.isReady)
            }
            if let missing = readiness.missingMessage {
                Text(missing)
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private var optionalSSHKeyInputRow: some View {
        HStack {
            TextField("ecdsa-sha2-nistp256 AAAA… thurm-ios:iPhone", text: $deviceKey)
                .font(.system(.caption, design: .monospaced))
            Button("Add SSH Key") { addOptionalLocalSSHKey() }
                .disabled(addingLocalKey || PhonePairing.parseDeviceKey(deviceKey) == nil)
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
            if h.canPairIroh {
                return h.phoneSSH ? "Over Tailscale, Iroh, or ssh" : "Over Tailscale or Iroh"
            }
            if h.hasIroh {
                return h.phoneSSH ? "Over Tailscale, Iroh (manual auth), or ssh" : "Over Tailscale or Iroh (manual auth)"
            }
            return h.phoneSSH ? "Over Tailscale, ssh as the fallback" : "Over Tailscale"
        }
        if !h.plain.isEmpty {
            if h.canPairIroh {
                return h.phoneSSH ? "Over tailnet, Iroh, or ssh" : "Over tailnet or Iroh"
            }
            if h.hasIroh {
                return h.phoneSSH ? "Over tailnet, Iroh (manual auth), or ssh" : "Over tailnet or Iroh (manual auth)"
            }
            return h.phoneSSH ? "Over tailnet, ssh as the fallback" : "Over tailnet"
        }
        if h.canPairIroh {
            return h.phoneSSH ? "Over Iroh, ssh as the fallback" : "Over Iroh"
        }
        if h.hasIroh && !h.canManageIroh {
            return "Over Iroh (authorize on \(h.name) with `thurm iroh authorize`)"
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
                    for h in list {
                        if Remotes.shared.statuses[h.name]?.phase == "connected" {
                            loadTailnet(on: h.name)
                        }
                        if h.canManageIroh || h.hasIroh {
                            loadIroh(on: h)
                        }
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

    /// Queries the remote daemon's Iroh status and paired peers strictly over a local-peer
    /// administrative route (never through an Iroh or Tailnet tunnel, which daemon dispatch rejects).
    private func loadIroh(on host: PhonePairing.RemoteHost) {
        let name = host.name
        guard host.canManageIroh else {
            remoteIrohDevices.removeValue(forKey: name)
            if host.hasIroh {
                remoteIrohUnavailable[name] = "Iroh peers on \(name) cannot be listed without an SSH management target; run `thurm iroh status` on \(name)."
            }
            return
        }
        let statusInfo = Remotes.shared.statuses[name]
        let isLocalPeerTunnel = statusInfo?.phase == "connected"
            && (statusInfo?.transport == "ssh" || statusInfo?.transport == "wireguard")
        if isLocalPeerTunnel {
            Core.shared.requestAsync(object: "DaemonId", host: name, timeout: 10) { idResp in
                if let v = JSON.variant(idResp), v.name == "Text",
                   let did = jsonString(v.payload)?.trimmingCharacters(in: .whitespacesAndNewlines),
                   !did.isEmpty,
                   let i = remoteHosts.firstIndex(where: { $0.name == name }) {
                    remoteHosts[i].daemonId = did
                }
                Core.shared.requestAsync(object: "IrohStatus", host: name, timeout: 10) { resp in
                    if let error = (resp as? [String: Any])?["error"] as? String {
                        if !error.contains("does not know the request") {
                            remoteIrohUnavailable[name] = "Could not load Iroh peers on \(name): \(error)"
                        }
                        return
                    }
                    if let route = PhonePairing.irohRoute(statusResponse: resp),
                       let i = remoteHosts.firstIndex(where: { $0.name == name }) {
                        remoteHosts[i].setIroh(endpointId: route.endpointId, relayUrl: route.relayUrl)
                    }
                    if let v = JSON.variant(resp), v.name == "IrohStatus",
                       let status = IrohStatusModel(json: v.payload) {
                        remoteIrohUnavailable.removeValue(forKey: name)
                        let paired = status.pairedPeers.compactMap { $0.isPaired ? $0.name : nil }
                        remoteIrohDevices[name] = paired
                    }
                }
            }
            return
        }

        // Active tunnel is Iroh, Tailnet, or offline: query via verified non-starting SSH
        // administrative tunnel (never starts a stopped remote daemon).
        var req: [String: Any] = ["op": "remote_iroh_status", "name": name]
        if let expectedDid = host.daemonId?.trimmingCharacters(in: .whitespacesAndNewlines),
           !expectedDid.isEmpty {
            req["expected_daemon_id"] = expectedDid
        }
        if let expectedId = host.irohEndpointId {
            req["expected_daemon_endpoint_id"] = expectedId
        }
        let requestJSON = JSON.encode(req)
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode) as? [String: Any]
                    if let err = jsonString(r?["error"]) {
                        if err.contains("does not know the request") {
                            // Older daemon without IrohStatus: still fetch stable DaemonId +
                            // verified remote socket so phone revocation over SSH works.
                            loadRemoteDaemonIdentity(on: host)
                        } else {
                            remoteIrohUnavailable[name] = "Could not load Iroh peers on \(name): \(err)"
                        }
                        return
                    }
                    if let i = remoteHosts.firstIndex(where: { $0.name == name }) {
                        if let did = jsonString(r?["daemon_id"])?.trimmingCharacters(in: .whitespacesAndNewlines),
                           !did.isEmpty {
                            remoteHosts[i].daemonId = did
                        }
                        if let sock = PhonePairing.nonBlankSocket(jsonString(r?["remote_socket"])) {
                            remoteHosts[i].verifiedRemoteSocket = sock
                        }
                    }
                    guard let statusPayload = r?["status"],
                          let status = IrohStatusModel(json: statusPayload)
                    else {
                        if host.hasIroh {
                            remoteIrohUnavailable[name] = "Could not load Iroh peers on \(name)."
                        }
                        return
                    }
                    remoteIrohUnavailable.removeValue(forKey: name)
                    if let route = status.pairingRoute,
                       let i = remoteHosts.firstIndex(where: { $0.name == name }) {
                        remoteHosts[i].setIroh(endpointId: route.endpointId, relayUrl: route.relayUrl)
                    }
                    let paired = status.pairedPeers.compactMap { $0.isPaired ? $0.name : nil }
                    remoteIrohDevices[name] = paired
                }
            }
        }
    }

    /// Queries ONLY `DaemonId` + resolved remote Unix socket over the SSH management route,
    /// supporting older Tailnet daemons that do not implement `IrohStatus`.
    private func loadRemoteDaemonIdentity(
        on host: PhonePairing.RemoteHost,
        completion: (@MainActor @Sendable (Bool) -> Void)? = nil
    ) {
        let name = host.name
        guard host.canManageIroh else {
            completion?(false)
            return
        }
        PhonePairing.requestRemoteDaemonIdentity(host: name) { result in
            switch result {
            case .verified(let daemonId, let remoteSocket):
                if let i = remoteHosts.firstIndex(where: { $0.name == name }) {
                    if let existing = remoteHosts[i].daemonId?
                        .trimmingCharacters(in: .whitespacesAndNewlines),
                       !existing.isEmpty,
                       existing != daemonId {
                        completion?(false)
                        return
                    }
                    remoteHosts[i].daemonId = daemonId
                    remoteHosts[i].verifiedRemoteSocket = remoteSocket
                }
                completion?(true)
            case .failed:
                completion?(false)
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
            if let res = keyResults[h.name] {
                let both = res.ssh != nil && res.iroh != nil
                if let ssh = res.ssh {
                    transportResultRow(prefix: both ? "\(h.name) (SSH)" : h.name, result: ssh)
                }
                if let irohRes = res.iroh {
                    transportResultRow(prefix: both ? "\(h.name) (Iroh)" : h.name, result: irohRes)
                }
            }
        }
    }

    @ViewBuilder
    private func transportResultRow(prefix: String, result: PhonePairing.TransportAuthResult) -> some View {
        switch result {
        case .adding:
            Label("\(prefix): adding…", systemImage: "hourglass").font(.caption)
        case .waitingForSSHCleanup:
            Label("\(prefix): waiting for SSH cleanup…", systemImage: "hourglass").font(.caption)
                .foregroundStyle(.secondary)
        case .added:
            Label("\(prefix): added", systemImage: "checkmark.circle").font(.caption)
                .foregroundStyle(.green)
        case .addedWithWarning(let warning):
            Label("\(prefix): \(warning)", systemImage: "exclamationmark.triangle").font(.caption)
                .foregroundStyle(.orange)
        case .failed(let why):
            Label("\(prefix): \(why)", systemImage: "xmark.octagon").font(.caption)
                .foregroundStyle(.red)
        case .manual(let why, let text):
            VStack(alignment: .leading, spacing: 4) {
                Label("\(prefix): \(why)", systemImage: "exclamationmark.triangle").font(.caption)
                    .foregroundStyle(.orange)
                HStack(alignment: .top) {
                    Text(text).font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                    Spacer()
                    Button("Copy") {
                        PasteboardCache.shared.writeString(text)
                    }
                }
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
        let unavailableNotes = remoteHosts.compactMap { h -> (String, String)? in
            remoteIrohUnavailable[h.name].map { (h.name, $0) }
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
        if !local.sshDevices.isEmpty || !onRemotes.isEmpty || !local.syncOnlyWriters.isEmpty || !localIrohOnly.isEmpty || !unavailableNotes.isEmpty {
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
            ForEach(unavailableNotes, id: \.0) { _, note in
                Label(note, systemImage: "info.circle")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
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
        guard !addingLocalKey else { return }
        let shouldTrustSync = trustForHostBookSync && Core.shared.hasCapability(localHost, "host-book-sync")
        PhonePairing.submitDeviceRegistration(
            text: deviceKey,
            localHasSSH: localHasSSH,
            localHasTailnet: localHasTailnet,
            localHasIroh: localHasIroh,
            remotes: remoteHosts,
            shouldTrustSync: shouldTrustSync,
            addLocalSSH: { key, device, done in
                PhonePairing.addWithPushCleanup(
                    key: key,
                    device: device,
                    daemonReady: {
                        Core.shared.isConnected(localHost) ? nil : "this Mac's Thurm daemon is not connected"
                    },
                    revokePhone: { name, revokeDone in
                        PhonePairing.requestRevokePhone(name, on: localHost, timeout: 20, done: revokeDone)
                    },
                    completion: { result in
                        devices = PhonePairing.devices()
                        done(result)
                    }
                )
            },
            trustLocalSync: { device, sec1Base64, done in
                PhonePairing.requestTrustHostBookWriter(
                    label: device,
                    sec1Base64: sec1Base64,
                    on: localHost,
                    timeout: 15
                ) { trustResult in
                    if case .success = trustResult {
                        if !trustedSyncWriters.contains(where: { $0.pubkey == sec1Base64 }) {
                            trustedSyncWriters.append(PhonePairing.TrustedSyncWriter(name: device, pubkey: sec1Base64))
                        }
                        loadTrustedSyncWriters()
                    }
                    done(trustResult)
                }
            },
            authorizeLocalIroh: { device, endpointId, done in
                iroh.authorizePeer(name: device, endpointId: endpointId, completion: done)
            },
            authorizeRemoteSSH: { remoteHost, sshLine, done in
                authorizeSSH(sshLine, on: remoteHost, completion: done)
            },
            authorizeRemoteIroh: { remoteHost, device, endpointId, done in
                authorizeIrohPeer(device: device, endpointId: endpointId, on: remoteHost, completion: done)
            },
            onMessage: { message = $0 },
            onClearInput: { deviceKey = "" },
            onRemoteResult: { hostName, update in
                var current = keyResults[hostName] ?? PhonePairing.RemoteAuthResult()
                update(&current)
                keyResults[hostName] = current
            },
            onBusyChanged: { addingLocalKey = $0 }
        )
    }

    private func addOptionalLocalSSHKey() {
        guard !addingLocalKey else { return }
        PhonePairing.submitOptionalLocalSSHKey(
            text: deviceKey,
            addLocalSSH: { key, device, done in
                PhonePairing.addWithPushCleanup(
                    key: key,
                    device: device,
                    daemonReady: {
                        Core.shared.isConnected(localHost) ? nil : "this Mac's Thurm daemon is not connected"
                    },
                    revokePhone: { name, revokeDone in
                        PhonePairing.requestRevokePhone(name, on: localHost, timeout: 20, done: revokeDone)
                    },
                    completion: { result in
                        devices = PhonePairing.devices()
                        done(result)
                    }
                )
            },
            onMessage: { message = $0 },
            onClearInput: { deviceKey = "" },
            onDevicesRefreshed: { devices = PhonePairing.devices() },
            onBusyChanged: { addingLocalKey = $0 }
        )
    }

    private func authorizeIrohPeer(
        device: String,
        endpointId: String,
        on host: PhonePairing.RemoteHost,
        completion: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        var req: [String: Any] = [
            "op": "authorize_iroh_peer",
            "name": host.name,
            "device": device,
            "endpoint_id": endpointId,
        ]
        if let expectedDaemonId = host.irohEndpointId {
            req["expected_daemon_endpoint_id"] = expectedDaemonId
        }
        let requestJSON = JSON.encode(req)
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode) as? [String: Any]
                    if let r, r["error"] == nil {
                        loadIroh(on: host)
                        completion(nil)
                    } else {
                        completion(jsonString(r?["error"]) ?? "could not authorize Iroh peer")
                    }
                }
            }
        }
    }

    private func authorizeSSH(
        _ line: String,
        on host: PhonePairing.RemoteHost,
        completion: @escaping @MainActor @Sendable (PhonePairing.RemoteSSHAuthOutcome) -> Void
    ) {
        let requestJSON = JSON.encode(["op": "authorize_device", "name": host.name, "key": line])
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode) as? [String: Any]
                    if let r, r["error"] == nil {
                        loadDevices(on: host.name)
                        if let warning = jsonString(r["warning"]) {
                            completion(.cleanupPending(warning))
                        } else {
                            completion(.added)
                        }
                    } else if let r, jsonBool(r["not_writable"]) == true {
                        if let nix = jsonString(r["nixos"]) {
                            completion(.manual("its keys are managed by NixOS; add the key to its configuration:", text: nix))
                        } else {
                            completion(.manual("authorized_keys there is not writable; add this line by hand:", text: jsonString(r["line"]) ?? line))
                        }
                    } else {
                        completion(.failed(jsonString(r?["error"]) ?? "no answer"))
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
                    iroh.refreshStatus()
                    message = "Revoked \(device.name)."
                case .revokedKeyPushPending(let msg), .failed(let msg):
                    message = msg
                }
            }
        )
    }

    /// Revokes a phone on a remote host. When the remote is connected over Iroh or Tailnet (or
    /// the device is Iroh-only), routes both the initial revocation and all queued retries through
    /// the verified SSH management tunnel instead of the active non-local-peer transport tunnel.
    private func revoke(_ device: RemoteDevice) {
        message = "Revoking \(device.name) on \(device.host)…"
        let remoteHost = remoteHosts.first(where: { $0.name == device.host })
        let activeTransport = Remotes.shared.statuses[device.host]?.transport
        let needsManagementRoute = device.irohOnly
            || activeTransport == "iroh"
            || activeTransport == "tailnet"

        if device.irohOnly {
            guard let remoteHost else {
                message = "Cannot revoke \(device.name) on \(device.host) without an SSH management route; run `\(PhonePairing.manualIrohRevokeCommand(device: device.name))` on \(device.host)."
                return
            }
            if remoteHost.canManageIroh && PhonePairing.nonBlankSocket(remoteHost.verifiedRemoteSocket) == nil {
                message = "Verifying \(device.host) daemon socket over SSH…"
            }
            PhonePairing.revokeRemoteIrohOnly(
                device: device.name,
                host: remoteHost,
                onVerifiedSocket: { verifiedSocket in
                    if let i = remoteHosts.firstIndex(where: { $0.name == device.host }) {
                        remoteHosts[i].verifiedRemoteSocket = verifiedSocket
                    }
                },
                completion: { result in
                    switch result {
                    case .revoked:
                        message = "Revoked \(device.name) on \(device.host)."
                        loadIroh(on: remoteHosts.first(where: { $0.name == device.host }) ?? remoteHost)
                    case .revokedKeyPushPending(let msg):
                        message = msg
                        loadIroh(on: remoteHosts.first(where: { $0.name == device.host }) ?? remoteHost)
                    case .failed(let msg):
                        message = msg
                    }
                }
            )
            return
        }

        if needsManagementRoute, let remoteHost, remoteHost.canManageIroh {
            let trimmedDid = remoteHost.daemonId?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let validSock = PhonePairing.nonBlankSocket(remoteHost.verifiedRemoteSocket)
            if trimmedDid.isEmpty || validSock == nil {
                message = "Verifying \(device.host) daemon identity…"
                // Use identity-only SSH query so older Tailnet daemons without IrohStatus still
                // supply a verified DaemonId + remote socket for phone revocation.
                loadRemoteDaemonIdentity(on: remoteHost) { ok in
                    if ok {
                        message = "Verified \(device.host) daemon identity; click Revoke again to finish removing \(device.name)."
                    } else {
                        message = "Cannot revoke \(device.name) on \(device.host): could not verify remote daemon identity over SSH."
                    }
                }
                return
            }
        }

        let managementTarget: PhonePairing.PendingPushRevokesStore.PendingRevokeTarget? =
            (needsManagementRoute && remoteHost?.canManageIroh == true)
            ? PhonePairing.PendingPushRevokesStore.PendingRevokeTarget(
                host: device.host,
                device: device.name,
                viaManagementRoute: true,
                expectedDaemonId: remoteHost?.daemonId?.trimmingCharacters(in: .whitespacesAndNewlines),
                expectedDaemonEndpointId: remoteHost?.irohEndpointId,
                expectedJournalHostKey: remoteHost?.managementKey,
                expectedRemoteSocket: PhonePairing.nonBlankSocket(remoteHost?.verifiedRemoteSocket)
            )
            : nil

        PhonePairing.revokeRemoteWithPushCleanup(
            host: device.host,
            device: device.name,
            managementTarget: managementTarget,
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
                if let managementTarget {
                    PhonePairing.requestRevokeRemotePhoneViaManagement(target: managementTarget, done: done)
                } else {
                    PhonePairing.requestRevokePhone(name, on: host, timeout: 15, done: done)
                }
            },
            completion: { result in
                switch result {
                case .revoked:
                    message = "Revoked \(device.name) on \(device.host)."
                case .revokedKeyPushPending(let msg), .failed(let msg):
                    message = msg
                }
                loadDevices(on: device.host)
                if let remoteHost {
                    loadIroh(on: remoteHost)
                }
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
