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
                        syncKey: String? = nil, daemonID: String? = nil,
                        pair: PairingTicket? = nil) -> String {
        link(payloadObject(name: name, host: host, port: port, user: user, hostKeys: hostKeys, relay: relay,
                           code: code, remotes: remotes, tailnet: tailnet, plain: plain,
                           irohEndpointId: irohEndpointId, irohRelayUrl: irohRelayUrl, syncKey: syncKey,
                           daemonID: daemonID, pair: pair))
    }

    /// `payload` before it becomes a link.
    static func payloadObject(name: String, host: String, port: Int, user: String, hostKeys: [String],
                              relay: String?, code: String?, remotes: [RemoteHost] = [], tailnet: String? = nil,
                              plain: [String] = [], irohEndpointId: String? = nil, irohRelayUrl: String? = nil,
                              syncKey: String? = nil, daemonID: String? = nil,
                              pair: PairingTicket? = nil) -> [String: Any] {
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
        var remotes = inCode(remotes)
        // The app refuses a main host it has no way to: a remote host takes this Mac's place.
        if !canPair(host: host, port: port, hostKeys: hostKeys, tailnet: tailnet, plain: plain,
                    irohEndpointId: irohEndpointId), !remotes.isEmpty {
            for key in ["sync_key", "daemon_id"] { d[key] = nil }
            d.merge(remotes.removeFirst().payload) { $1 }
        }
        if let pair { d["pair"] = pair.json }
        if !remotes.isEmpty { d["remotes"] = remotes.map(\.payload) }
        return d
    }

    /// The code to scan while the pairing endpoint is up. It says only how to reach that; the phone
    /// gets `payload` from there, so the code stays as small with ten remote hosts as with none.
    static func shortCode(name: String, pair: PairingTicket) -> String {
        link(["v": 2, "name": name, "pair": pair.json])
    }

    static func link(_ object: [String: Any]) -> String {
        let json = (try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys])) ?? Data()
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
        /// authorized_keys is managed elsewhere and was not changed: the line to add there.
        case manual(String, text: String)
        /// The key is there, but the phone it replaced still has the rest of its access.
        case cleanupPending(String)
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
    /// - Without `replace`, another key under the name stays and this one is not added.
    static func addWithPushCleanup(
        key: String,
        device: String,
        replace: Bool = true,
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
        if willReplace && !replace {
            completion(.failed(nameTaken(device, on: "this Mac")))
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
        } catch AuthorizedKeysError.readOnlySymlink {
            if willReplace && !wasPending { pendingStore.remove(device) }
            let line = "\(keyOptions) \(key) \(commentPrefix)\(device)"
            if devices(in: file).contains(where: { $0.line == line }) {
                completion(.added(replaced: false))
            } else {
                completion(.manual("This Mac's ~/.ssh/authorized_keys is read-only. "
                    + (willReplace ? "Replace \(device)'s line with this one where you manage it."
                                   : "Add this line where you manage it."), text: line))
            }
            return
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
                completion(.cleanupPending("Replaced \(device)'s key on this Mac, but could not revoke the previous phone's notifications (\(why)). Pair it again to finish."))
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

    @MainActor
    static func requestUntrustHostBookWriter(
        _ writer: TrustedSyncWriter,
        done: @escaping @MainActor @Sendable (CleanupResult) -> Void
    ) {
        guard Core.shared.isConnected(localHost) else {
            return done(.failure("this Mac's Thurm daemon is not connected"))
        }
        Core.shared.requestAsync(object: ["HostBookUntrustWriter": ["pubkey": writer.pubkey]], host: localHost, timeout: 15) { resp in
            if (resp as? String) == "Ok" {
                done(.success)
            } else {
                done(.failure(((resp as? [String: Any])?["error"] as? String) ?? "the daemon did not answer"))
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

    /// For a full payload. Each remote host adds about 150 bytes (60 more with a Tailscale address): "M" keeps the code readable up to about six,
    /// "L" beyond keeps it from getting too dense to scan.
    static func correctionLevel(remotes: Int) -> String {
        remotes > 6 ? "L" : "M"
    }

    static let qrDotSize: CGFloat = 8
    private static let qrCIContext = CIContext(options: nil)

    static func qrCGImage(_ text: String, remotes: Int = 0) -> CGImage? {
        guard let filter = CIFilter(name: "CIQRCodeGenerator") else { return nil }
        filter.setValue(Data(text.utf8), forKey: "inputMessage")
        filter.setValue(correctionLevel(remotes: remotes), forKey: "inputCorrectionLevel")
        if filter.outputImage == nil {
            // Too much for "M": "L" holds a quarter more.
            filter.setValue("L", forKey: "inputCorrectionLevel")
        }
        guard let image = filter.outputImage?.transformed(by: CGAffineTransform(scaleX: qrDotSize, y: qrDotSize)) else {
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

    /// Iroh peer list paired with the exact daemon identity and resolved Unix socket returned by
    /// the same SSH administrative status session that listed those peers.
    struct RemoteIrohPeerSnapshot: Equatable, Sendable {
        var peers: [IrohPeerEntry]
        var daemonId: String
        var remoteSocket: String
        var endpointId: String?
    }

    /// Revokes an Iroh-only phone on a remote host over its verified SSH management route.
    /// Requires the peer row's pinned `daemonId` and exact `remoteSocket` captured from the SAME
    /// administrative SSH session that listed the peer; never falls back to a separate
    /// `DaemonId`-only lookup (which could pin a different socket sharing `THURM_STATE_DIR`).
    /// When the row lacks a verified socket/daemon pin, triggers `onNeedsRefresh` and fails closed.
    @MainActor
    static func revokeRemoteIrohOnly(
        device: String,
        host remoteHost: RemoteHost,
        pinnedDaemonId: String? = nil,
        pinnedRemoteSocket: String? = nil,
        pinnedEndpointId: String? = nil,
        pendingStore: PendingPushRevokesStore = .shared,
        onNeedsRefresh: @escaping @MainActor () -> Void = {},
        revokePhone: @escaping (_ target: PendingPushRevokesStore.PendingRevokeTarget, _ done: @escaping @MainActor @Sendable (CleanupResult) -> Void) -> Void = { target, done in
            requestRevokeRemotePhoneViaManagement(target: target, done: done)
        },
        completion: @escaping @MainActor @Sendable (RevokeResult) -> Void
    ) {
        guard remoteHost.canManageIroh else {
            completion(.failed("Cannot revoke \(device) on \(remoteHost.name) without an SSH management route; run `\(manualIrohRevokeCommand(device: device))` on \(remoteHost.name)."))
            return
        }
        guard let expectedDaemonId = (pinnedDaemonId ?? remoteHost.daemonId)?
            .trimmingCharacters(in: .whitespacesAndNewlines),
              !expectedDaemonId.isEmpty,
              let expectedRemoteSocket = nonBlankSocket(pinnedRemoteSocket ?? remoteHost.verifiedRemoteSocket)
        else {
            onNeedsRefresh()
            completion(.failed("Cannot revoke \(device) on \(remoteHost.name) yet: refreshing paired Iroh peers from the host to verify the daemon socket. Select the device again once refreshed."))
            return
        }

        let target = PendingPushRevokesStore.PendingRevokeTarget(
            host: remoteHost.name,
            device: device,
            viaManagementRoute: true,
            expectedDaemonId: expectedDaemonId,
            expectedDaemonEndpointId: pinnedEndpointId ?? remoteHost.irohEndpointId,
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

    /// The hosts in the pairing code and how the phone reaches them.
    struct Routes: Equatable, Sendable {
        var macName: String
        var hasSSH: Bool
        var hasTailnet: Bool
        var hasIroh: Bool
        var remotes: [RemoteHost]
        var trustSync: Bool
        /// Remote Login is off on this Mac.
        var sshOff = false

        /// The remote hosts in the code.
        var remoteNames: [String] { inCode(remotes).map(\.name) }

        /// What adding a phone stores, and where.
        func writes(_ registration: String) -> [Place: Access] {
            guard let parsed = parseDeviceRegistration(registration) else { return [:] }
            func access(ssh: Bool, iroh: Bool, sync: Bool = false) -> Access {
                var access: Access = []
                if ssh && parsed.sshKey != nil { access.insert(.ssh) }
                if iroh && parsed.irohEndpointId != nil { access.insert(.iroh) }
                if sync && parsed.sec1Base64 != nil { access.insert(.sync) }
                return access
            }
            var writes: [Place: Access] = [:]
            if hasSSH || hasTailnet || hasIroh {
                writes[.mac] = access(ssh: hasSSH, iroh: hasIroh, sync: trustSync)
            }
            for h in inCode(remotes) { writes[.remote(h.name)] = access(ssh: h.phoneSSH, iroh: h.canPairIroh) }
            return writes.filter { !$0.value.isEmpty }
        }
    }

    /// The buttons that take a pasted device key.
    enum PasteAction {
        case addDevice
        /// Only host-book sync and only SSH, for a Mac the phone needs no key for.
        case syncHosts, addSSHKey

        func accepts(_ text: String, readiness: RegistrationReadiness) -> Bool {
            self == .addDevice ? readiness.isReady : parseDeviceKey(text) != nil
        }

        func routes(_ routes: Routes) -> Routes {
            var routes = routes
            guard self != .addDevice else { return routes }
            routes.hasSSH = self == .addSSHKey
            // The local daemon keeps the list of hosts, whether or not the phone can reach this Mac.
            routes.hasTailnet = routes.hasTailnet || self == .syncHosts
            routes.hasIroh = false
            routes.trustSync = self == .syncHosts
            routes.remotes = []
            return routes
        }
    }

    /// This Mac or a remote host, which may have the same name.
    enum Place: Hashable, Sendable {
        case mac
        case remote(String)
    }

    /// The kinds of credential a device can have on a host.
    struct Access: OptionSet, Hashable, Sendable {
        let rawValue: Int
        static let ssh = Access(rawValue: 1)
        static let iroh = Access(rawValue: 2)
        /// Host-book sync.
        static let sync = Access(rawValue: 4)
    }

    /// One credential of a paired device.
    struct KnownDevice: Equatable, Sendable {
        enum Credential: Equatable, Sendable {
            /// `ecdsa-sha2-nistp256 <blob>`
            case ssh(String)
            /// The same key as host-book sync stores it.
            case sync(String)
            case iroh(String)

            var kind: Access {
                switch self {
                case .ssh: return .ssh
                case .sync: return .sync
                case .iroh: return .iroh
                }
            }
        }

        var place: Place = .mac
        var name: String
        var credential: Credential
    }

    struct KnownDevices: Equatable, Sendable {
        var devices: [KnownDevice] = []
        /// What could not be read, or not yet: there may be more devices.
        var unread: [Place: Access] = [:]
    }

    /// The devices this Mac syncs its list of hosts with, as last read.
    struct SyncWriters: Equatable, Sendable {
        var list: [TrustedSyncWriter] = []
        /// Whether the last read worked. An older list is only for display.
        private(set) var isRead = false

        mutating func take(_ answer: Result<[TrustedSyncWriter], RemoteCallError>) {
            if case .success(let writers) = answer { list = writers }
            isRead = (try? answer.get()) != nil
        }

        func add(to known: inout KnownDevices) {
            known.devices += list.map { .init(name: $0.name, credential: .sync($0.pubkey)) }
            if !isRead { known.unread[.mac, default: []].insert(.sync) }
        }
    }

    /// A device with an SSH key on a remote host (`paired_devices`).
    struct RemoteKey: Equatable, Sendable {
        var device: String
        var key: String

        init?(json: Any?) {
            guard let d = json as? [String: Any], let device = jsonString(d["device"]),
                  let key = jsonString(d["key"])
            else { return nil }
            self.device = device
            self.key = key
        }
    }

    enum RequestReview: Equatable, Sendable {
        case ask(PairingApproval)
        case nameTaken(device: String, suggested: String)
        case refuse(String)
    }

    /// What to do with a phone's request, before the user is asked.
    static func review(_ request: PairingRequest, routes: Routes, known: KnownDevices) -> RequestReview {
        guard let parsed = parseDeviceRegistration(request.registration),
              parsed.irohEndpointId == nil || parsed.irohEndpointId == request.endpointId
        else { return .refuse("This Mac could not read the phone's request. Update Thurm on both, then try again.") }
        guard registrationReadiness(
            text: request.registration, localHasSSH: routes.hasSSH, localHasTailnet: routes.hasTailnet,
            localHasIroh: routes.hasIroh, remotes: routes.remotes
        ).isReady else {
            return .refuse("\(parsed.device) did not send a key these hosts accept. Update Thurm on it, then try again.")
        }

        let writes = routes.writes(request.registration)
        let standings = writes.keys.reduce(into: [:]) { $0[$1] = standing(of: request.registration, at: $1, in: known) }
        let conflicts = Set(standings.filter(\.value.conflict).keys)
        if !request.replace && !conflicts.isEmpty {
            return .nameTaken(device: parsed.device,
                              suggested: freeName(parsed.device, taken: Set(known.devices.map(\.name))))
        }
        return .ask(PairingApproval(
            request: request.id, device: parsed.device, registration: request.registration, routes: routes,
            replace: request.replace, replaces: conflicts, unread: unread(writes, in: known),
            held: standings.mapValues(\.held)))
    }

    /// The hosts to write to whose devices are not all known.
    static func unread(_ writes: [Place: Access], in known: KnownDevices) -> Set<Place> {
        Set(writes.filter { !$0.value.isDisjoint(with: known.unread[$0.key] ?? []) }.keys)
    }

    /// What the phone already has on a host, under any name, and whether another device has its name there.
    static func standing(of registration: String, at place: Place, in known: KnownDevices) -> (held: Access, conflict: Bool) {
        guard let parsed = parseDeviceRegistration(registration) else { return ([], false) }
        /// Whether it is this phone's; nil when the phone sent nothing to compare.
        func isSame(_ credential: KnownDevice.Credential) -> Bool? {
            switch credential {
            case .ssh(let key): return parsed.sshKey.map { $0 == key }
            case .sync(let key): return parsed.sec1Base64.map { $0 == key }
            case .iroh(let id): return parsed.irohEndpointId.map { $0 == id }
            }
        }
        let there = known.devices.filter { $0.place == place }
        var held: Access = []
        for device in there where isSame(device.credential) == true { held.insert(device.credential.kind) }
        let namesakes = there.filter { $0.name == parsed.device }
        let isNamesake = namesakes.contains { isSame($0.credential) == true }
        let conflict = namesakes.contains { !(isSame($0.credential) ?? isNamesake) }
        return (held, conflict)
    }

    /// The phone may have its name on a host.
    struct SettledName: Equatable, Sendable {
        /// What it already has there.
        var held: Access = []
        /// Writing its SSH key replaces another one, and only then revokes the other phone.
        var replacesKey = false
    }

    /// Settles who has the phone's name on a host before anything is written there. The devices may
    /// have changed since the user was asked, so they are read again.
    @MainActor
    static func settleName(
        for approval: PairingApproval, at place: Place, hostName: String,
        read: () async -> KnownDevices, letGo: () async -> String?
    ) async -> Result<SettledName, RemoteCallError> {
        let writes = approval.routes.writes(approval.registration)
        let known = await read()
        guard !unread(writes, in: known).contains(place) else {
            return .failure(RemoteCallError("The devices paired with \(hostName) could not be read."))
        }
        let (held, conflict) = standing(of: approval.registration, at: place, in: known)
        guard conflict else { return .success(SettledName(held: held)) }
        guard approval.mayReplace(place) else {
            return .failure(RemoteCallError(nameTaken(approval.device, on: hostName)))
        }
        let key = parseDeviceRegistration(approval.registration)?.sshKey
        let replacesKey = writes[place]?.contains(.ssh) == true && known.devices.contains {
            guard case .ssh(let other) = $0.credential else { return false }
            return $0.place == place && $0.name == approval.device && other != key
        }
        if !replacesKey, let failure = await letGo() { return .failure(RemoteCallError(failure)) }
        return .success(SettledName(held: held, replacesKey: replacesKey))
    }

    static func nameTaken(_ device: String, on host: String) -> String {
        "Another device named \(device) is already on \(host). Pair again to use a new name or to replace it."
    }

    /// `name` with the first free number, within the length `isValidDeviceName` allows.
    static func freeName(_ name: String, taken: Set<String>) -> String {
        for n in 2... {
            let suffix = "-\(n)"
            var base = name.unicodeScalars
            while String(base).utf8.count + suffix.utf8.count > 128 { base.removeLast() }
            let candidate = String(base) + suffix
            if !taken.contains(candidate) { return candidate }
        }
        return name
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

        var isAdded: Bool {
            switch self {
            case .added, .addedWithWarning: return true
            default: return false
            }
        }

        var manualText: String? {
            if case .manual(_, let text) = self { return text }
            return nil
        }
    }

    /// How adding a phone on one host is going.
    struct HostReport: Identifiable, Equatable, Sendable {
        enum State: String, Sendable { case adding, added, manual, failed }

        /// Its name in the pairing code.
        var name: String
        var isMac = false
        /// It serves over the tailnet, which asks nothing of the phone's keys.
        var tailnet = false
        var ssh: TransportAuthResult?
        var iroh: TransportAuthResult?
        /// Trusting the phone for host-book sync.
        var sync: TransportAuthResult?
        /// Remote Login is off there, so an SSH key alone does not let the phone in.
        var sshOff = false
        /// What the phone already had there. Removing it leaves that.
        var held: Access = []

        var place: Place { isMac ? .mac : .remote(name) }
        var id: Place { place }

        /// What this pairing gave the phone.
        var added: Access {
            var added: Access = []
            if ssh?.isAdded == true { added.insert(.ssh) }
            if iroh?.isAdded == true { added.insert(.iroh) }
            if sync?.isAdded == true { added.insert(.sync) }
            return added.subtracting(held)
        }

        private var transports: [(label: String, result: TransportAuthResult)] {
            [ssh.map { ("SSH", $0) }, iroh.map { ("Iroh", $0) }].compactMap(\.self)
        }

        /// One working way in is enough for `added`; `failed` means there is none.
        var state: State {
            if sync == .adding || transports.contains(where: { $0.result == .adding || $0.result == .waitingForSSHCleanup }) {
                return .adding
            }
            let results = transports.filter { !sshOff || $0.label != "SSH" }.map(\.result)
            if tailnet || results.contains(where: \.isAdded) { return .added }
            if results.contains(where: { $0.manualText != nil }) { return .manual }
            return .failed
        }

        /// What to know about `state`, if anything.
        var message: String? {
            guard state != .adding else { return nil }
            var lines = [transportMessage].compactMap(\.self)
            if case .failed(let why) = sync { lines.append("Host sync is off: \(why)") }
            if lines.isEmpty && state == .failed { return "The phone sent no key for it." }
            return lines.isEmpty ? nil : lines.joined(separator: "\n")
        }

        private var transportMessage: String? {
            // The step to do matters more than what else went wrong.
            if state == .manual {
                for case (_, .manual(let why, _)) in transports { return why }
            }
            if state == .failed && sshOff && ssh?.isAdded == true { return "Remote Login is off on this Mac." }
            for (label, result) in transports {
                let why: String
                switch result {
                case .adding, .waitingForSSHCleanup, .added: continue
                case .addedWithWarning(let text), .failed(let text): why = text
                case .manual(let text, _): why = text
                }
                return state == .added ? "\(label): \(why)" : why
            }
            return nil
        }

        /// Adding the same key again can finish what is left.
        var needsAnotherTry: Bool {
            if case .failed = sync { return true }
            if case .addedWithWarning = ssh { return true }
            return state == .failed
        }

        /// Nothing more happens here: what had not finished failed for `why`.
        mutating func stop(_ why: String) {
            func stopped(_ result: TransportAuthResult?) -> TransportAuthResult? {
                result == .adding || result == .waitingForSSHCleanup ? .failed(why) : result
            }
            ssh = stopped(ssh)
            iroh = stopped(iroh)
            sync = stopped(sync)
        }

        /// A line to copy for the step left to do by hand.
        var manualText: String? { transports.lazy.compactMap(\.result.manualText).first }
    }

    /// Result returned by a single remote SSH `authorize_device` call.
    enum RemoteSSHAuthOutcome: Equatable, Sendable {
        case added
        case cleanupPending(String)
        case manual(String, text: String)
        case failed(String)
    }

    /// `authorize_device`. Another key under the name goes only when the user agreed to that.
    static func remoteSSHRequest(line: String, on host: String, mayReplace: Bool) -> String {
        JSON.encode(["op": "authorize_device", "name": host, "key": line, "replace": mayReplace])
    }

    /// `replaces`: another key there has the name, and the user agreed to replace it.
    static func remoteSSHOutcome(_ answer: Any?, line: String, on host: String, replaces: Bool) -> RemoteSSHAuthOutcome {
        guard let r = answer as? [String: Any] else { return .failed("no answer") }
        guard let error = r["error"] else { return jsonString(r["warning"]).map { .cleanupPending($0) } ?? .added }
        if jsonBool(r["would_replace"]) == true, let device = parseDeviceKey(line)?.device {
            return .failed(nameTaken(device, on: host))
        }
        guard jsonBool(r["not_writable"]) == true else { return .failed(jsonString(error) ?? "no answer") }
        let step = replaces ? "Replace the key that has this name with it." : "Add the key there."
        if let nix = jsonString(r["nixos"]) {
            return .manual("Its keys are managed by its NixOS configuration. \(step)", text: nix)
        }
        return .manual("Its authorized_keys is read-only. \(step)", text: jsonString(r["line"]) ?? line)
    }

    /// Adds a phone on this Mac and on the remote hosts of its code:
    /// - Writes local `authorized_keys` only when `localHasSSH`, and authorizes the local Iroh peer
    ///   only when `localHasIroh`, after any cleanup of a replaced SSH key.
    /// - Trusts the phone for host-book sync whenever `shouldTrustSync` and it sent an SSH key.
    /// - On each remote, finishes the SSH key and its cleanup (`RevokePhone`) before Iroh, so the
    ///   cleanup cannot remove the new Iroh peer.
    /// - `prepare` runs first on each host (`nil`: this Mac) that gets something: it lets go of
    ///   another phone the user chose to replace, and says what this one already has there.
    ///
    /// `onHost` follows every host; `completion` gets them all once, settled. It is empty when
    /// `text` is not a registration these hosts can use.
    @MainActor
    static func submitDeviceRegistration(
        text: String,
        macName: String = "This Mac",
        localHasSSH: Bool,
        localHasTailnet: Bool,
        localHasIroh: Bool,
        localSSHOff: Bool = false,
        remotes: [RemoteHost],
        shouldTrustSync: Bool,
        prepare: @escaping (_ host: RemoteHost?, _ done: @escaping @MainActor @Sendable (Result<SettledName, RemoteCallError>) -> Void) -> Void = { _, done in done(.success(.init())) },
        addLocalSSH: @escaping (_ key: String, _ device: String, _ done: @escaping @MainActor @Sendable (LocalKeyAddResult) -> Void) -> Void,
        trustLocalSync: @escaping (_ device: String, _ sec1Base64: String, _ done: @escaping @MainActor @Sendable (CleanupResult) -> Void) -> Void,
        authorizeLocalIroh: @escaping (_ device: String, _ endpointId: String, _ done: @escaping @MainActor @Sendable (String?) -> Void) -> Void,
        authorizeRemoteSSH: @escaping (_ host: RemoteHost, _ sshLine: String, _ done: @escaping @MainActor @Sendable (RemoteSSHAuthOutcome) -> Void) -> Void,
        authorizeRemoteIroh: @escaping (_ host: RemoteHost, _ device: String, _ endpointId: String, _ done: @escaping @MainActor @Sendable (String?) -> Void) -> Void,
        onHost: @escaping @MainActor (HostReport) -> Void = { _ in },
        completion: @escaping @MainActor ([HostReport]) -> Void
    ) {
        let readiness = registrationReadiness(
            text: text,
            localHasSSH: localHasSSH,
            localHasTailnet: localHasTailnet,
            localHasIroh: localHasIroh,
            remotes: remotes
        )
        guard readiness.isReady, let parsed = parseDeviceRegistration(text) else {
            completion([])
            return
        }
        let device = parsed.device
        let macKey = localHasSSH ? parsed.sshKey : nil
        let macIrohId = localHasIroh ? parsed.irohEndpointId : nil
        let syncKey = shouldTrustSync ? parsed.sec1Base64 : nil
        let hosts = inCode(remotes)
        let hasMac = localHasSSH || localHasIroh || localHasTailnet

        /// Iroh on a host this Mac cannot manage: the user can still let the phone in there.
        func byHand(_ h: RemoteHost) -> TransportAuthResult? {
            guard let endpointId = parsed.irohEndpointId, h.hasIroh, !h.canManageIroh else { return nil }
            return .manual("Run this on \(h.name).",
                           text: manualIrohAuthorizeCommand(device: device, endpointId: endpointId))
        }

        // Every step to come is marked before any runs, so nothing looks settled too early.
        var planned: [HostReport] = []
        if hasMac {
            planned.append(HostReport(
                name: macName, isMac: true, tailnet: localHasTailnet,
                ssh: macKey.map { _ in .adding }, iroh: macIrohId.map { _ in .adding },
                sync: syncKey.map { _ in .adding }, sshOff: localSSHOff))
        }
        for h in hosts {
            let ssh = h.phoneSSH && parsed.sshKey != nil
            var iroh: TransportAuthResult?
            if parsed.irohEndpointId != nil && h.canPairIroh {
                iroh = ssh ? .waitingForSSHCleanup : .adding
            } else if !ssh {
                iroh = byHand(h)
            }
            planned.append(HostReport(name: h.name, tailnet: !(h.tailnet ?? "").isEmpty || !h.plain.isEmpty,
                                      ssh: ssh ? .adding : nil, iroh: iroh))
        }
        let board = HostBoard(planned, onHost: onHost, completion: completion)

        let addRemoteIroh: @MainActor (RemoteHost) -> Void = { h in
            guard let endpointId = parsed.irohEndpointId, h.canPairIroh else { return }
            board.update(h.name) { $0.iroh = .adding }
            authorizeRemoteIroh(h, device, endpointId) { err in
                board.update(h.name) { $0.iroh = err.map { .failed($0) } ?? .added }
            }
        }
        // The other phone keeps all it has until its key is replaced by hand.
        let keyComesFirst = "Pair again once the key is replaced."
        let addRemote: @MainActor (RemoteHost, _ replacesKey: Bool) -> Void = { h, replacesKey in
            guard h.phoneSSH, let key = parsed.sshKey else {
                addRemoteIroh(h)
                return
            }
            authorizeRemoteSSH(h, "\(key) \(commentPrefix)\(device)") { outcome in
                switch outcome {
                case .added:
                    board.update(h.name) { $0.ssh = .added }
                    addRemoteIroh(h)
                case .manual(let why, let snippet):
                    board.update(h.name) { $0.ssh = .manual(why, text: snippet) }
                    // Nothing was edited there, so no cleanup can undo Iroh.
                    if replacesKey { board.update(h.name) { $0.stop(keyComesFirst) } } else { addRemoteIroh(h) }
                case .cleanupPending(let warning):
                    board.update(h.name) {
                        $0.ssh = .addedWithWarning(warning)
                        if $0.iroh != nil { $0.iroh = .failed("Waiting for SSH cleanup to finish. Pair again to retry.") }
                    }
                case .failed(let why):
                    board.update(h.name) {
                        $0.ssh = .failed(why)
                        $0.iroh = $0.iroh == nil ? byHand(h) : .failed("Skipped because the SSH key was not added.")
                    }
                }
            }
        }
        let addRemotes: @MainActor () -> Void = {
            for h in hosts {
                guard (h.phoneSSH && parsed.sshKey != nil) || (h.canPairIroh && parsed.irohEndpointId != nil) else { continue }
                prepare(h) { result in
                    switch result {
                    case .success(let name):
                        board.update(h.name) { $0.held = name.held }
                        addRemote(h, name.replacesKey)
                    case .failure(let err): board.update(h.name) { $0.stop(err.message) }
                    }
                }
            }
            board.finishIfSettled()
        }
        let stopAtMac: @MainActor (String) -> Void = { why in
            board.update("", mac: true) { $0.stop(why) }
            for h in hosts {
                board.update(h.name) { $0.stop("Skipped because this Mac was not set up.") }
            }
        }

        guard hasMac else {
            addRemotes()
            return
        }
        let trustSync: @MainActor () -> Void = {
            guard let syncKey else { return }
            trustLocalSync(device, syncKey) { result in
                board.update("", mac: true) {
                    if case .failure(let why) = result { $0.sync = .failed(why) } else { $0.sync = .added }
                }
            }
        }
        let addMacIroh: @MainActor (_ after: @escaping @MainActor (String?) -> Void) -> Void = { after in
            guard let macIrohId else { return after(nil) }
            authorizeLocalIroh(device, macIrohId) { err in
                board.update("", mac: true) { $0.iroh = err.map { .failed($0) } ?? .added }
                after(err)
            }
        }
        let addMac: @MainActor (_ replacesKey: Bool) -> Void = { replacesKey in
            guard let macKey else {
                addMacIroh { err in
                    if let err, !localHasTailnet { return stopAtMac(err) }
                    trustSync()
                    addRemotes()
                }
                return
            }
            addLocalSSH(macKey, device) { result in
                switch result {
                case .failed(let why):
                    stopAtMac(why)
                    return
                case .cleanupPending(let why):
                    board.update("", mac: true) { $0.ssh = .addedWithWarning(why) }
                    stopAtMac("Waiting for SSH cleanup to finish. Pair again to retry.")
                    return
                case .added:
                    board.update("", mac: true) { $0.ssh = .added }
                case .manual(let why, let text):
                    board.update("", mac: true) { $0.ssh = .manual(why, text: text) }
                    if replacesKey {
                        board.update("", mac: true) { $0.stop(keyComesFirst) }
                        return addRemotes()
                    }
                }
                trustSync()
                addMacIroh { _ in }
                addRemotes()
            }
        }
        guard macKey != nil || macIrohId != nil || syncKey != nil else { return addMac(false) }
        prepare(nil) { result in
            switch result {
            case .success(let name):
                board.update("", mac: true) { $0.held = name.held }
                addMac(name.replacesKey)
            case .failure(let err): stopAtMac(err.message)
            }
        }
    }

    /// The hosts a registration is being added on, and when they are all settled.
    @MainActor
    private final class HostBoard {
        private var reports: [HostReport]
        private let onHost: @MainActor (HostReport) -> Void
        private var completion: (@MainActor ([HostReport]) -> Void)?

        init(_ reports: [HostReport], onHost: @escaping @MainActor (HostReport) -> Void,
             completion: @escaping @MainActor ([HostReport]) -> Void) {
            self.reports = reports
            self.onHost = onHost
            self.completion = completion
            for report in reports { onHost(report) }
        }

        func update(_ name: String, mac: Bool = false, _ change: (inout HostReport) -> Void) {
            guard let i = reports.firstIndex(where: { mac ? $0.isMac : !$0.isMac && $0.name == name }) else { return }
            change(&reports[i])
            onHost(reports[i])
            finishIfSettled()
        }

        func finishIfSettled() {
            guard let done = completion, !reports.contains(where: { $0.state == .adding }) else { return }
            completion = nil
            done(reports)
        }
    }
}

/// Cache key for the rendered pairing QR code; unrelated UI edits (such as typing in `deviceKey`)
/// leave this key equal so CoreImage never regenerates the QR code.
struct PairPhoneQRKey: Equatable, Sendable {
    let payload: String
    let remoteCount: Int
    /// The pairing endpoint a short code leads to.
    var endpoint: String?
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
    let loadRemoteHosts: @Sendable () -> [PhonePairing.RemoteHost]
    /// Reads from a remote host (`thurm_remote_call`). Blocks.
    let remoteCall: @Sendable (String) -> String?
    /// Whether something answers on this Mac's port.
    let answers: @Sendable (UInt16) async -> Bool
    let renderQR: @Sendable (PairPhoneQRKey) -> CGImage?

    init(
        loadLocalData: @escaping @Sendable () -> LocalData,
        loadDefaultHostName: @escaping @Sendable () -> String,
        loadRemoteHosts: @escaping @Sendable () -> [PhonePairing.RemoteHost] = { [] },
        remoteCall: @escaping @Sendable (String) -> String? = { _ in nil },
        answers: @escaping @Sendable (UInt16) async -> Bool = { _ in false },
        renderQR: @escaping @Sendable (PairPhoneQRKey) -> CGImage? = { key in
            PhonePairing.qrCGImage(key.payload, remotes: key.remoteCount)
        }
    ) {
        self.loadLocalData = loadLocalData
        self.loadDefaultHostName = loadDefaultHostName
        self.loadRemoteHosts = loadRemoteHosts
        self.remoteCall = remoteCall
        self.answers = answers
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
        },
        loadRemoteHosts: {
            (Core.shared.remoteCall(["op": "pairing_hosts"]) as? [Any] ?? [])
                .compactMap(PhonePairing.RemoteHost.init(json:))
        },
        remoteCall: { Core.shared.remoteCallRaw($0) },
        answers: { port in
            guard let port = NWEndpoint.Port(rawValue: port) else { return false }
            let conn = NWConnection(host: "127.0.0.1", port: port, using: .tcp)
            return await withCheckedContinuation { answer in
                conn.stateUpdateHandler = { state in
                    let ready: Bool
                    switch state {
                    case .ready: ready = true
                    case .failed, .waiting, .cancelled: ready = false
                    default: return
                    }
                    conn.stateUpdateHandler = nil
                    conn.cancel()
                    answer.resume(returning: ready)
                }
                conn.start(queue: DispatchQueue(label: "thurm.pairing.ssh-probe"))
            }
        }
    )
}

@MainActor
struct PairPhoneSheet: View {
    @ObservedObject var remotes: RemoteHosts
    var loader: PairPhoneLoader = .live
    var runAppearanceTasks: Bool = true
    /// How long to wait before asking a remote host again that did not answer.
    var remoteRetry: Duration = .seconds(20)
    /// How long to wait before looking again whether Remote Login was turned on.
    var remoteLoginRetry: Duration = .seconds(3)
    /// `iroh.listen.relay_url`, which pairing goes through too.
    var relayURL: String?
    /// `iroh.listen.discovery`: phones find this Mac's endpoint without knowing its relay.
    var irohDiscovery = true
    /// Turns `iroh.listen.enabled` on.
    var enableIroh: () -> Void = {}
    @StateObject var session = PairingSession()
    @ObservedObject var iroh = IrohService.shared
    @State var showOptions = false
    @State var showManual = false
    @State var showDevices = false
    @Environment(\.settingsTheme) private var theme
    @State private var host = ""
    @State private var defaultHost = ""
    @State private var loadingHost = true
    @State private var port = 22
    @State private var deviceKey = ""
    @State private var addingPasted = false
    @State private var pastedHosts: [PhonePairing.HostReport] = []
    @State private var turningOnIroh = false
    /// The relay a phone needs did not come in time.
    @State private var relayOverdue = false
    @State private var removing = false
    @State private var devices: [PhonePairing.Device] = []
    /// How the last revocation went.
    @State private var message: String?
    @State private var remoteLogin: Bool?
    @State private var remoteLoginGeneration = 0
    /// Whether this Mac's `thurm` is found, and speaks our protocol, where sshd logins look.
    @State private var cliReady: Bool?
    /// The `[[remote]]` hosts (`pairing_hosts`), with what the sheet changed.
    @State private var remoteHosts: [PhonePairing.RemoteHost] = []
    @State private var loadingHosts = true
    /// Devices with a key on each remote host.
    @State private var remoteDevices: [String: [PhonePairing.RemoteKey]] = [:]
    /// Devices paired over Iroh on each remote host, bound to the exact daemon ID and resolved
    /// remote Unix socket captured from the same SSH administrative session that listed them.
    @State private var remoteIrohSnapshots: [String: PhonePairing.RemoteIrohPeerSnapshot] = [:]
    /// Explicit reason when a remote host's Iroh paired-peer list could not be read.
    @State private var remoteIrohUnavailable: [String: String] = [:]
    /// The remote hosts whose last read failed.
    @State private var failedDeviceReads: Set<String> = []
    @State private var failedIrohReads: Set<String> = []
    /// Local daemon's host-book P-256 signing public key (`sync_key`) & `daemon_id` (`book_id`).
    @State private var localSyncKey: String?
    @State private var localDaemonID: String?
    @State private var trustForHostBookSync = true
    @State private var syncWriters = PhonePairing.SyncWriters()
    @State private var hostKeys: [String] = []
    @State private var loadingLocalData = true
    @State private var localDisplayName: String?
    @State private var qrCache = PairPhoneQRCache()
    @State private var fullQRCache = PairPhoneQRCache()
    private let user = NSUserName()
    private let push = SessionManager.shared.config.push
    @ObservedObject private var tailscale = TailscaleService.shared

    private struct RemoteDevice: Hashable, Sendable {
        var host: String
        var name: String
        var irohOnly: Bool = false
        var irohDaemonId: String? = nil
        var irohRemoteSocket: String? = nil
        var irohEndpointId: String? = nil
    }

    private var macName: String { localDisplayName ?? host }

    private var trustedSyncWriters: [PhonePairing.TrustedSyncWriter] {
        get { syncWriters.list }
        nonmutating set { syncWriters.list = newValue }
    }

    private func payload(pair: PairingTicket? = nil) -> [String: Any] {
        let irohRoute = irohRoute
        return PhonePairing.payloadObject(
            name: macName, host: host, port: port,
            user: user, hostKeys: hostKeys, relay: push.relay, code: push.code,
            remotes: remoteHosts, tailnet: tailscale.status?.pairingURL,
            plain: tailscale.status?.pairingPlain ?? [],
            irohEndpointId: irohRoute?.endpointId,
            irohRelayUrl: irohRoute?.relayUrl,
            syncKey: localSyncKey, daemonID: localDaemonID,
            pair: pair)
    }

    /// Whether the payload is complete and gives the phone a way in, here or to a remote host.
    private var hasPayload: Bool {
        reach.allowsCode(canPair: canPair, loading: loadingLocalData || (loadingHost && host.isEmpty),
                         remotes: !PhonePairing.inCode(remoteHosts).isEmpty)
    }

    /// An address the user entered, which may lead here through a forward this Mac cannot check.
    private var customAddress: Bool {
        !loadingHost && (host.trimmingCharacters(in: .whitespaces) != defaultHost || port != 22)
    }

    /// Everything about the hosts, for apps that cannot fetch it and for when no relay answers.
    private var fullCodeKey: PairPhoneQRKey? {
        guard hasPayload else { return nil }
        return PairPhoneQRKey(payload: PhonePairing.link(payload()),
                              remoteCount: PhonePairing.inCode(remoteHosts).count)
    }

    /// The code on top. It shows once the endpoint has the payload it leaves out.
    private var qrPayloadKey: PairPhoneQRKey? {
        if session.phase == .offline { return fullCodeKey }
        guard let ticket = session.phase.ticket, hasPayload, session.hasOffer else { return nil }
        return PairPhoneQRKey(payload: PhonePairing.shortCode(name: macName, pair: ticket), remoteCount: 0, endpoint: ticket.id)
    }

    private var manualCodeKey: PairPhoneQRKey? {
        showManual && session.phase.showsCode && session.phase != .offline ? fullCodeKey : nil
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
            irohEndpointId: irohRoute?.endpointId
        )
    }

    private var irohRoute: (endpointId: String, relayUrl: String?)? {
        iroh.status?.pairingRoute(discovery: irohDiscovery)
    }

    private var missingRelay: Bool {
        iroh.status?.pairingRoute != nil && irohRoute == nil
    }

    static let noRelay = "Iroh has no relay connection, and your phone needs one because discovery is off. Check the relay, or turn on discovery in Settings \u{203A} Remotes."

    private var irohError: String? {
        iroh.failure ?? iroh.statusError ?? iroh.status?.error ?? (missingRelay ? Self.noRelay : nil)
    }

    private var reach: PairingReach {
        PairingReach.evaluate(
            hasTailnet: localHasTailnet, hasIroh: localHasIroh, hasSSH: localHasSSH,
            remoteLogin: remoteLogin, cliReady: cliReady, customAddress: customAddress,
            awaitingRelay: missingRelay && !relayOverdue,
            loading: loadingLocalData || loadingHost || (iroh.status == nil && iroh.unavailable == nil && iroh.statusError == nil && iroh.failure == nil)
                || (tailscale.status == nil && tailscale.unavailable == nil && tailscale.failure == nil))
    }

    /// Remote Login would give the phone its way in to this Mac.
    private var waitsForRemoteLogin: Bool {
        guard session.phase.showsCode, localHasSSH, remoteLogin != true else { return false }
        return reach != .reachable && reach != .needsCLI
    }

    private var code: PairingCodeImage {
        if reach == .unreachable && PhonePairing.inCode(remoteHosts).isEmpty { return .unreachable }
        if session.offerRefused && session.phase.ticket != nil { return .failed }
        return Self.image(of: qrPayloadKey, in: qrCache, renewing: session.phase != .offline)
    }

    /// `renewing`: a renewed short code, whose predecessor still works while the next one is drawn,
    /// unless it leads to an endpoint that is gone. The last full code has the old options.
    static func image(of key: PairPhoneQRKey?, in cache: PairPhoneQRCache, renewing: Bool = false) -> PairingCodeImage {
        guard let key else { return .loading }
        switch cache.displayState(for: key) {
        case .ready(let image): return .image(image)
        case .pending: return renewing && key.endpoint != nil && key.endpoint == cache.key?.endpoint ? cache.image.map { .image($0) } ?? .loading : .loading
        case .failed: return .failed
        }
    }

    private var canTurnOnIroh: Bool {
        iroh.status.map { !$0.enabled } ?? false
    }

    private var canSync: Bool { Core.shared.hasCapability(localHost, "host-book-sync") }

    private var routes: PhonePairing.Routes {
        PhonePairing.Routes(macName: macName, hasSSH: localHasSSH, hasTailnet: localHasTailnet,
                            hasIroh: localHasIroh, remotes: remoteHosts,
                            trustSync: trustForHostBookSync && canSync, sshOff: remoteLogin == false && !customAddress)
    }

    private var needsDeviceRegistration: Bool {
        PhonePairing.needsDeviceRegistration(
            localHasSSH: localHasSSH,
            localHasIroh: localHasIroh,
            remotes: remoteHosts
        )
    }

    /// What the phone is sent, with the routes it was made from.
    private struct Offer: Equatable {
        var payload: String
        var routes: PhonePairing.Routes
    }

    var body: some View {
        let currentQRKey = qrPayloadKey
        let manualKey = manualCodeKey
        let offer = hasPayload ? Offer(payload: JSON.encode(payload(), sorted: true), routes: routes) : nil
        PairingPanel(
            phase: session.phase,
            code: code,
            reach: reach,
            relay: relayURL.flatMap { URL(string: $0)?.host() },
            canTurnOnIroh: canTurnOnIroh,
            turningOnIroh: turningOnIroh,
            irohError: irohError,
            relayRefused: session.relayRefused,
            phoneToList: session.phoneToList,
            secondDevice: session.secondDevice,
            removing: removing,
            actions: .init(
                allow: session.allow,
                decline: session.decline,
                restart: { session.restart() },
                remove: removeAdded,
                close: { remotes.sheet = nil },
                turnOnIroh: turnOnIroh,
                installCLI: { Integrations.shared.installCLI { checkCLI() } },
                copyLink: copyLink
            )
        ) { scroll in
            sections(scroll)
        }
        .onChange(of: session.phase.screen) { _, _ in
            if session.phase == .offline { showManual = true }
            if case .joined = session.phase { refreshDevices() }
            announce(session.phase.announcement(secondDevice: session.secondDevice, relayRefused: session.relayRefused,
                                                phoneToList: session.phoneToList != nil))
        }
        .onChange(of: offer, initial: true) { _, offer in
            if let offer { session.offer(offer.payload, routes: offer.routes) } else { session.withdrawOffer() }
        }
        .onChange(of: session.secondDevice) { _, second in
            if second, let warning = session.phase.secondDeviceWarning { announce(warning) }
        }
        .onChange(of: session.relayRefused) { _, refused in
            // A renewed code can move to other relays without a new screen.
            if refused, case .ready = session.phase { announce(PairingPhase.publicRelays) }
        }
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
            defaultHost = name
            if host.isEmpty { host = name }
            loadingHost = false
        }
        .task {
            let loader = self.loader
            remoteHosts = await Self.runOffMain { loader.loadRemoteHosts() }
            loadingHosts = false
            askRemoteHosts()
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
        .task(id: manualKey) {
            let outcome = await PairPhoneQRCache.refreshStep(
                current: fullQRCache, key: manualKey, render: loader.renderQR)
            guard !Task.isCancelled else { return }
            fullQRCache.apply(outcome)
        }
        .task {
            guard runAppearanceTasks else { return }
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(2))
                if !Task.isCancelled { iroh.pollStatus() }
            }
        }
        .task(id: session.phase.showsCode) {
            // A host can come back while the code shows. As many tries as a code lives for.
            guard session.phase.showsCode else { return }
            for _ in 0..<15 {
                try? await Task.sleep(for: remoteRetry)
                guard !Task.isCancelled else { return }
                for h in remoteHosts {
                    if failedDeviceReads.contains(h.name) { loadDevices(on: h.name) }
                    if failedIrohReads.contains(h.name) { loadIroh(on: h) }
                }
            }
        }
        .task(id: waitsForRemoteLogin) {
            while waitsForRemoteLogin && !Task.isCancelled {
                try? await Task.sleep(for: remoteLoginRetry)
                if !Task.isCancelled { checkRemoteLogin() }
            }
        }
        .task(id: missingRelay) {
            relayOverdue = false
            guard missingRelay else { return }
            try? await Task.sleep(for: .seconds(8))
            if !Task.isCancelled { relayOverdue = true }
        }
        .task(id: turningOnIroh) {
            guard turningOnIroh else { return }
            for _ in 0..<20 where !localHasIroh {
                try? await Task.sleep(for: .seconds(1))
                guard !Task.isCancelled else { return }
                iroh.refreshStatus()
            }
            turningOnIroh = false
        }
        .onAppear {
            guard runAppearanceTasks else { return }
            session.start(relayURL: relayURL, host: .init(
                known: knownDevices(for:routes:), register: register))
            checkRemoteLogin()
            checkCLI()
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
            session.close()
            remoteLoginGeneration &+= 1
        }
    }

    private func announce(_ text: String) {
        guard let app = NSApp else { return }
        NSAccessibility.post(element: app, notification: .announcementRequested, userInfo: [
            .announcement: text,
            .priority: NSAccessibilityPriorityLevel.high.rawValue,
        ])
    }

    private func turnOnIroh() {
        enableIroh()
        turningOnIroh = true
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
        irohRoute != nil
    }

    // MARK: Sections under the code

    private func sections(_ scroll: ScrollViewProxy) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            PairingSection(title: "Connection Options", isExpanded: $showOptions, scroll: scroll) { options }
            PairingSection(title: "Enter Device Key Manually", isExpanded: $showManual, scroll: scroll) { manual }
            let paired = pairedDevices
            if !paired.isEmpty || !remoteIrohUnavailable.isEmpty || message != nil {
                PairingSection(title: "Paired Devices", isExpanded: $showDevices, scroll: scroll) { pairedDeviceRows(paired) }
            }
        }
    }

    private var options: some View {
        VStack(alignment: .leading, spacing: 12) {
            Grid(alignment: .leading, horizontalSpacing: 10, verticalSpacing: 8) {
                GridRow {
                    optionLabel("Address")
                    ThemedInputField(placeholder: "Address", text: $host)
                }
                GridRow {
                    optionLabel("Port")
                    TextField("Port", value: $port, format: .number.grouping(.never))
                        .textFieldStyle(.roundedBorder)
                        .frame(width: 80)
                }
                GridRow {
                    optionLabel("User")
                    Text(user).foregroundStyle(theme.primaryText)
                }
            }
            if !validPort {
                hint("The port must be between 1 and 65535.", warning: true)
            } else if !loadingLocalData && hostKeys.isEmpty {
                hint("This Mac's SSH host keys could not be read (/etc/ssh), so the app cannot use SSH.")
            } else if remoteLogin == false && customAddress {
                hint("SSH does not answer on port \(String(port)) of this Mac. Check that the phone can reach this address.", warning: true)
            } else if remoteLogin == false {
                hint("Remote Login is off, so the app cannot use SSH.")
            } else {
                hint("For SSH. Use an address the phone can reach.")
            }
            remoteHostRows
            if canSync {
                Toggle("Sync the list of hosts with this device", isOn: $trustForHostBookSync)
                    .toggleStyle(.checkbox)
                    .foregroundStyle(theme.primaryText)
            }
            Button("Copy Pairing Link", action: copyLink)
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                .disabled(!hasPayload)
        }
    }

    /// The whole payload, which every version of the app reads.
    private func copyLink() {
        guard hasPayload else { return }
        PasteboardCache.shared.writeString(PhonePairing.link(payload(pair: session.linkTicket)))
    }

    private func optionLabel(_ text: String) -> some View {
        Text(text).foregroundStyle(theme.secondaryText).gridColumnAlignment(.trailing)
    }

    private func hint(_ text: String, warning: Bool = false) -> some View {
        Text(text)
            .font(.caption)
            .foregroundStyle(warning ? theme.warningOnSoft : theme.secondaryText)
            .fixedSize(horizontal: false, vertical: true)
    }

    private var manual: some View {
        let readiness = PhonePairing.registrationReadiness(
            text: deviceKey, localHasSSH: localHasSSH, localHasTailnet: localHasTailnet,
            localHasIroh: localHasIroh, remotes: remoteHosts)
        return VStack(alignment: .leading, spacing: 10) {
            if session.phase != .offline {
                hint("If the app cannot use the code above, scan this one.")
                PairingCode(code: Self.image(of: manualCodeKey, in: fullQRCache), side: 308, copyLink: copyLink)
                    .frame(maxWidth: .infinity)
            }
            hint(needsDeviceRegistration
                 ? "If the app shows a device key, copy it there and paste it here."
                 : "Over Tailscale the app needs no key. Paste one to sync hosts, or to allow SSH too.")
            TextField("Device key", text: $deviceKey,
                      prompt: Text("ecdsa-sha2-nistp256 \u{2026} or thurm-iroh:\u{2026}").foregroundStyle(theme.tertiaryText),
                      axis: .vertical)
                .lineLimit(2...4)
                .font(.system(.caption, design: .monospaced))
                .textFieldStyle(.roundedBorder)
            if let missing = readiness.missingMessage { hint(missing, warning: true) }
            HStack(spacing: 8) {
                if needsDeviceRegistration {
                    pasteButton("Add Device Key", .addDevice, readiness)
                } else {
                    if routes.trustSync {
                        pasteButton("Sync Hosts", .syncHosts, readiness)
                    }
                    pasteButton("Add SSH Key", .addSSHKey, readiness)
                }
            }
            .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            ForEach(pastedHosts) { HostReportRow(report: $0) }
        }
    }

    private func pasteButton(_ title: String, _ action: PhonePairing.PasteAction,
                             _ readiness: PhonePairing.RegistrationReadiness) -> some View {
        Button(title) { addPasted(action) }
            .disabled(addingPasted || !action.accepts(deviceKey, readiness: readiness))
    }

    // MARK: Remote hosts

    @ViewBuilder private var remoteHostRows: some View {
        if loadingHosts {
            HStack(spacing: 6) {
                ProgressView().controlSize(.small)
                hint("Looking up remote hosts\u{2026}")
            }
        } else if !remoteHosts.isEmpty {
            VStack(alignment: .leading, spacing: 10) {
                Text("Remote hosts to pair").foregroundStyle(theme.primaryText)
                ForEach($remoteHosts) { $h in
                    VStack(alignment: .leading, spacing: 4) {
                        HStack {
                            Toggle(h.name, isOn: $h.included)
                                .toggleStyle(.checkbox)
                                .foregroundStyle(theme.primaryText)
                                .lineLimit(1)
                                .disabled(!h.usable)
                            Spacer(minLength: 8)
                            hint(state(of: h), warning: !h.usable)
                        }
                        if h.included, h.hasSSH {
                            ThemedInputField(placeholder: "Address", text: $h.address,
                                             accessibilityLabel: "Address of \(h.name)")
                                .padding(.leading, 20)
                            if let proxy = h.proxy {
                                hint("This Mac reaches it through \(proxy), which the phone cannot use. Enter an address the phone reaches directly.")
                                    .padding(.leading, 20)
                            }
                        }
                        if h.included, h.usable, let text = daemonHint(h.name) {
                            hint(text).padding(.leading, 20)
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

    private func askRemoteHosts() {
        for h in remoteHosts {
            if h.error == nil { loadDevices(on: h.name) }
            if Remotes.shared.statuses[h.name]?.phase == "connected" { loadTailnet(on: h.name) }
            if h.canManageIroh || h.hasIroh { loadIroh(on: h) }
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

    /// Queries the remote daemon's Iroh status and paired peers strictly over a fresh non-starting
    /// SSH administrative session (`op: "remote_iroh_status"`), returning the peers together with
    /// the exact `daemon_id` and resolved `remote_socket` from that same session so every displayed
    /// Iroh peer row is bound to its source daemon socket.
    private func loadIroh(on host: PhonePairing.RemoteHost, then done: @escaping @MainActor @Sendable () -> Void = {}) {
        let name = host.name
        guard host.canManageIroh else {
            defer { done() }
            remoteIrohSnapshots.removeValue(forKey: name)
            if host.hasIroh {
                remoteIrohUnavailable[name] = "Iroh peers on \(name) cannot be listed without an SSH management target; run `thurm iroh status` on \(name)."
            }
            return
        }

        // Always query via a verified non-starting SSH administrative tunnel (never starts a
        // stopped remote daemon and never infers a revocation socket from the workspace tunnel or
        // current config).
        var req: [String: Any] = ["op": "remote_iroh_status", "name": name]
        if let expectedDid = host.daemonId?.trimmingCharacters(in: .whitespacesAndNewlines),
           !expectedDid.isEmpty {
            req["expected_daemon_id"] = expectedDid
        }
        if let expectedId = host.irohEndpointId {
            req["expected_daemon_endpoint_id"] = expectedId
        }
        let requestJSON = JSON.encode(req)
        let remoteCall = loader.remoteCall
        failedIrohReads.remove(name)
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = remoteCall(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    defer { done() }
                    let r = responseJSON.flatMap(JSON.decode) as? [String: Any]
                    if let err = jsonString(r?["error"]) {
                        remoteIrohSnapshots.removeValue(forKey: name)
                        if err.contains("does not know the request") {
                            // Older daemon without IrohStatus: still fetch stable DaemonId +
                            // verified remote socket so SSH-paired phone revocation works.
                            loadRemoteDaemonIdentity(on: host)
                        } else {
                            failedIrohReads.insert(name)
                            remoteIrohUnavailable[name] = "Could not load Iroh peers on \(name): \(err)"
                        }
                        return
                    }
                    let did = jsonString(r?["daemon_id"])?.trimmingCharacters(in: .whitespacesAndNewlines)
                    let sock = PhonePairing.nonBlankSocket(jsonString(r?["remote_socket"]))
                    if let i = remoteHosts.firstIndex(where: { $0.name == name }) {
                        if let did, !did.isEmpty {
                            remoteHosts[i].daemonId = did
                        }
                        if let sock {
                            remoteHosts[i].verifiedRemoteSocket = sock
                        }
                    }
                    guard let statusPayload = r?["status"],
                          let status = IrohStatusModel(json: statusPayload)
                    else {
                        failedIrohReads.insert(name)
                        remoteIrohSnapshots.removeValue(forKey: name)
                        if host.hasIroh {
                            remoteIrohUnavailable[name] = "Could not load Iroh peers on \(name)."
                        }
                        return
                    }
                    if let route = status.pairingRoute,
                       let i = remoteHosts.firstIndex(where: { $0.name == name }) {
                        remoteHosts[i].setIroh(endpointId: route.endpointId, relayUrl: route.relayUrl)
                    }
                    guard let verifiedDid = did, !verifiedDid.isEmpty, let verifiedSock = sock else {
                        remoteIrohSnapshots.removeValue(forKey: name)
                        remoteIrohUnavailable[name] = "Could not verify the remote daemon socket for Iroh peers on \(name)."
                        return
                    }
                    remoteIrohUnavailable.removeValue(forKey: name)
                    let paired = status.pairedPeers.filter { $0.isPaired && $0.name != nil }
                    remoteIrohSnapshots[name] = PhonePairing.RemoteIrohPeerSnapshot(
                        peers: paired,
                        daemonId: verifiedDid,
                        remoteSocket: verifiedSock,
                        endpointId: status.pairingRoute?.endpointId
                    )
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

    private func loadDevices(on name: String, then done: @escaping @MainActor @Sendable () -> Void = {}) {
        let requestJSON = JSON.encode(["op": "paired_devices", "name": name, "keys": true])
        let remoteCall = loader.remoteCall
        failedDeviceReads.remove(name)
        DispatchQueue.global(qos: .userInitiated).async {
            let list = (remoteCall(requestJSON).flatMap(JSON.decode) as? [Any])?
                .compactMap(PhonePairing.RemoteKey.init(json:))
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    if let list { remoteDevices[name] = list } else { failedDeviceReads.insert(name) }
                    done()
                }
            }
        }
    }

    /// One line of Paired Devices.
    private struct PairedDevice: Identifiable {
        var name: String
        var place: String
        var revoke: () -> Void
        var id: String { "\(place)\n\(name)" }
    }

    private var pairedDevices: [PairedDevice] {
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
        return local.sshDevices.map { d in PairedDevice(name: d.name, place: "this Mac") { revoke(d) } }
            + local.syncOnlyWriters.map { w in PairedDevice(name: w.name, place: "this Mac (sync)") { revokeSyncWriter(w) } }
            + localIrohOnly.compactMap(\.name).map { name in
                PairedDevice(name: name, place: "this Mac (Iroh)") { revokeLocalIrohOnly(name) }
            }
            + remoteHosts.flatMap { h in
                remoteDevices(on: h.name).map { d in
                    PairedDevice(name: d.name, place: d.irohOnly ? "\(d.host) (Iroh)" : d.host) { revoke(d) }
                }
            }
    }

    private func remoteDevices(on host: String) -> [RemoteDevice] {
        let sshNames = (remoteDevices[host] ?? []).map(\.device)
        guard let snap = remoteIrohSnapshots[host] else { return sshNames.map { RemoteDevice(host: host, name: $0) } }
        let irohOnly = Set(snap.peers.compactMap(\.name)).subtracting(sshNames).sorted()
        return sshNames.map { RemoteDevice(host: host, name: $0) } + irohOnly.map {
            RemoteDevice(host: host, name: $0, irohOnly: true, irohDaemonId: snap.daemonId,
                         irohRemoteSocket: snap.remoteSocket, irohEndpointId: snap.endpointId)
        }
    }

    private func pairedDeviceRows(_ paired: [PairedDevice]) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(paired) { d in
                HStack {
                    Image(systemName: "iphone").foregroundStyle(theme.secondaryText).accessibilityHidden(true)
                    Text(d.name).foregroundStyle(theme.primaryText)
                    Text(d.place).foregroundStyle(theme.secondaryText)
                    Spacer()
                    Button("Revoke", role: .destructive, action: d.revoke)
                        .buttonStyle(ThemedActionButtonStyle(variant: .destructive))
                        .accessibilityLabel("Revoke \(d.name) on \(d.place)")
                }
            }
            ForEach(remoteIrohUnavailable.sorted { $0.key < $1.key }, id: \.key) { hint($0.value) }
            if let message { hint(message) }
        }
    }

    // MARK: Keys

    private func refreshDevices() {
        devices = PhonePairing.devices()
        loadTrustedSyncWriters()
        iroh.refreshStatus()
    }

    /// The devices already paired with the hosts of `routes`. A list that is still loading gets a
    /// moment; one that does not arrive is reported as unread.
    private func knownDevices(for registration: String, routes: PhonePairing.Routes) async -> PhonePairing.KnownDevices {
        let writes = routes.writes(registration)
        for _ in 0..<20 where !PhonePairing.unread(writes, in: loadedDevices([])).isEmpty {
            try? await Task.sleep(for: .milliseconds(100))
        }
        let loader = self.loader
        return loadedDevices(await Self.runOffMain { loader.loadLocalData().devices })
    }

    private func loadedDevices(_ local: [PhonePairing.Device]) -> PhonePairing.KnownDevices {
        var known = PhonePairing.KnownDevices()
        known.devices = local.compactMap { d in
            PhonePairing.parseDeviceLine(d.line[...]).map { .init(name: $0.device, credential: .ssh($0.key)) }
        }
        func add(_ peers: [IrohPeerEntry]?, at place: PhonePairing.Place) {
            guard let peers else {
                known.unread[place, default: []].insert(.iroh)
                return
            }
            known.devices += peers.compactMap { peer in
                guard peer.isPaired, let name = peer.name else { return nil }
                return .init(place: place, name: name, credential: .iroh(peer.endpointId))
            }
        }
        syncWriters.add(to: &known)
        add(iroh.status?.pairedPeers, at: .mac)
        for h in remoteHosts {
            let place = PhonePairing.Place.remote(h.name)
            if let list = remoteDevices[h.name] {
                known.devices += list.map { .init(place: place, name: $0.device, credential: .ssh($0.key)) }
            }
            if remoteDevices[h.name] == nil || failedDeviceReads.contains(h.name) {
                known.unread[place, default: []].insert(.ssh)
            }
            add(remoteIrohSnapshots[h.name]?.peers, at: place)
        }
        return known
    }

    private func register(
        _ approval: PairingApproval,
        onHost: @escaping @MainActor (PhonePairing.HostReport) -> Void,
        completion: @escaping @MainActor ([PhonePairing.HostReport]) -> Void
    ) {
        submit(approval.registration, routes: approval.routes, mayReplace: approval.mayReplace, prepare: { remote, done in
            Task { done(await prepare(remote, for: approval)) }
        }, onHost: onHost, completion: completion)
    }

    private func prepare(
        _ remote: PhonePairing.RemoteHost?, for approval: PairingApproval
    ) async -> Result<PhonePairing.SettledName, RemoteCallError> {
        let place = remote.map { PhonePairing.Place.remote($0.name) } ?? .mac
        return await PhonePairing.settleName(for: approval, at: place, hostName: remote?.name ?? "this Mac", read: {
            await rereadDevices(on: remote)
            return await knownDevices(for: approval.registration, routes: approval.routes)
        }, letGo: {
            let replacesSSH = approval.routes.writes(approval.registration)[place]?.contains(.ssh) == true
            return await withCheckedContinuation { answer in
                revokeNamesake(approval.device, on: remote, replacesSSH: replacesSSH) { answer.resume(returning: $0) }
            }
        })
    }

    private func rereadDevices(on remote: PhonePairing.RemoteHost?) async {
        if let remote {
            let keys = Task { await withCheckedContinuation { read in loadDevices(on: remote.name) { read.resume() } } }
            await withCheckedContinuation { read in loadIroh(on: remote) { read.resume() } }
            await keys.value
        } else {
            let writers = Task { await withCheckedContinuation { read in loadTrustedSyncWriters { read.resume() } } }
            await withCheckedContinuation { read in iroh.refreshStatus { read.resume() } }
            await writers.value
        }
    }

    private func addPasted(_ action: PhonePairing.PasteAction) {
        guard !addingPasted else { return }
        addingPasted = true
        pastedHosts = []
        submit(deviceKey, routes: action.routes(routes), onHost: { report in
            if let i = pastedHosts.firstIndex(where: { $0.id == report.id }) {
                pastedHosts[i] = report
            } else {
                pastedHosts.append(report)
            }
        }, completion: { reports in
            addingPasted = false
            pastedHosts = reports
            if !reports.contains(where: \.needsAnotherTry) { deviceKey = "" }
        })
    }

    /// Lets go of another device with this name. With `replacesSSH` its SSH key is replaced and
    /// revoked where the new one is written; the rest goes here.
    private func revokeNamesake(
        _ device: String,
        on remote: PhonePairing.RemoteHost?,
        replacesSSH: Bool,
        done: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        let finish: @MainActor @Sendable (PhonePairing.RevokeResult) -> Void = { result in
            switch result {
            case .revoked: done(nil)
            case .revokedKeyPushPending(let why), .failed(let why): done(why)
            }
        }
        if let remote {
            if !replacesSSH, remoteDevices[remote.name]?.contains(where: { $0.device == device }) == true {
                return revoke(RemoteDevice(host: remote.name, name: device), done: done)
            }
            guard let snap = remoteIrohSnapshots[remote.name], snap.peers.contains(where: { $0.name == device }) else {
                return done(nil)
            }
            PhonePairing.revokeRemoteIrohOnly(
                device: device, host: remote, pinnedDaemonId: snap.daemonId, pinnedRemoteSocket: snap.remoteSocket,
                pinnedEndpointId: snap.endpointId, completion: finish)
        } else if !replacesSSH, let old = PhonePairing.devices().first(where: { $0.name == device }) {
            PhonePairing.revokeLocalWithPushCleanup(
                device: old,
                revokePhone: { name, done in PhonePairing.requestRevokePhone(name, on: localHost, done: done) },
                completion: { result in MainActor.assumeIsolated { finish(result) } })
        } else {
            PhonePairing.revokeIrohOnlyWithPushCleanup(name: device, completion: finish)
        }
    }

    /// Takes away what this pairing gave the phone, or what an earlier try left of it.
    private func removeAdded() {
        let reports = session.phase.removable
        guard var removal = session.phase.removal, !reports.isEmpty, !removing else { return }
        let device = removal.device
        removing = true
        Task {
            for report in reports {
                if let failure = await remove(device, from: report) { removal.failed(report, failure) }
            }
            removing = false
            session.removed(removal)
            refreshDevices()
        }
    }

    /// Nil once done. A step that ran before does no harm when it runs again.
    private func remove(_ device: String, from report: PhonePairing.HostReport) async -> String? {
        func answer(_ body: (@escaping @MainActor @Sendable (String?) -> Void) -> Void) async -> String? {
            await withCheckedContinuation { answer in body { answer.resume(returning: $0) } }
        }
        if report.isMac {
            // Everything under the name is from this pairing.
            if report.held.isEmpty {
                if let d = PhonePairing.devices().first(where: { $0.name == device }) {
                    return await answer { revoke(d, done: $0) }
                }
                return await answer { revokeLocalIrohOnly(device, done: $0) }
            }
            if report.added.contains(.ssh), let d = PhonePairing.devices().first(where: { $0.name == device }) {
                do { try PhonePairing.revoke(d) } catch {
                    return "Could not revoke \(device)'s SSH key: \(error.localizedDescription)"
                }
            }
            if report.added.contains(.sync), let failure = await answer({ untrustSync(device, done: $0) }) { return failure }
            if report.added.contains(.iroh), iroh.status?.pairedPeers.contains(where: { $0.name == device }) != false {
                return await answer { iroh.revokePeer(name: device, completion: $0) }
            }
            return nil
        }
        if report.added.contains(.ssh) {
            return await answer { revoke(RemoteDevice(host: report.name, name: device), keepsIroh: report.held.contains(.iroh), done: $0) }
        }
        guard let host = remoteHosts.first(where: { $0.name == report.name }) else { return "\(report.name) is no longer set up." }
        // The list that proves which daemon to ask may not be here yet.
        await withCheckedContinuation { read in loadIroh(on: host) { read.resume() } }
        guard let snap = remoteIrohSnapshots[report.name] else {
            return remoteIrohUnavailable[report.name] ?? "The devices paired with \(report.name) could not be read."
        }
        guard snap.peers.contains(where: { $0.name == device }) else { return nil }
        return await answer {
            revoke(RemoteDevice(host: report.name, name: device, irohOnly: true, irohDaemonId: snap.daemonId,
                                irohRemoteSocket: snap.remoteSocket, irohEndpointId: snap.endpointId), done: $0)
        }
    }

    private func untrustSync(_ device: String, done: @escaping @MainActor @Sendable (String?) -> Void) {
        guard let writer = trustedSyncWriters.first(where: { $0.name == device }) else { return done(nil) }
        PhonePairing.requestUntrustHostBookWriter(writer) { result in
            if case .failure(let why) = result { return done("Could not turn off host sync for \(device): \(why)") }
            trustedSyncWriters.removeAll { $0 == writer }
            done(nil)
        }
    }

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

    private func loadTrustedSyncWriters(then done: @escaping @MainActor @Sendable () -> Void = {}) {
        PhonePairing.requestTrustedSyncWriters(on: localHost) { result in
            syncWriters.take(result)
            done()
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

    private func revokeLocalIrohOnly(_ name: String, done: @escaping @MainActor (String?) -> Void = { _ in }) {
        PhonePairing.revokeIrohOnlyWithPushCleanup(name: name, on: localHost) { result in
            switch result {
            case .revoked:
                iroh.refresh()
                loadTrustedSyncWriters()
                message = "Revoked \(name)."
                done(nil)
            case .revokedKeyPushPending(let msg), .failed(let msg):
                message = msg
                done(msg)
            }
        }
    }

    private func submit(
        _ registration: String,
        routes: PhonePairing.Routes,
        mayReplace: @escaping (PhonePairing.Place) -> Bool = { _ in true },
        prepare: @escaping (PhonePairing.RemoteHost?, @escaping @MainActor @Sendable (Result<PhonePairing.SettledName, RemoteCallError>) -> Void) -> Void = { _, done in done(.success(.init())) },
        onHost: @escaping @MainActor (PhonePairing.HostReport) -> Void,
        completion: @escaping @MainActor ([PhonePairing.HostReport]) -> Void
    ) {
        PhonePairing.submitDeviceRegistration(
            text: registration,
            macName: routes.macName,
            localHasSSH: routes.hasSSH,
            localHasTailnet: routes.hasTailnet,
            localHasIroh: routes.hasIroh,
            localSSHOff: routes.sshOff,
            remotes: routes.remotes,
            shouldTrustSync: routes.trustSync,
            prepare: prepare,
            addLocalSSH: { key, device, done in
                PhonePairing.addWithPushCleanup(
                    key: key,
                    device: device,
                    replace: mayReplace(.mac),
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
                authorizeSSH(sshLine, on: remoteHost, mayReplace: mayReplace(.remote(remoteHost.name)), completion: done)
            },
            authorizeRemoteIroh: { remoteHost, device, endpointId, done in
                authorizeIrohPeer(device: device, endpointId: endpointId, on: remoteHost, completion: done)
            },
            onHost: onHost,
            completion: completion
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
        mayReplace: Bool,
        completion: @escaping @MainActor @Sendable (PhonePairing.RemoteSSHAuthOutcome) -> Void
    ) {
        let requestJSON = PhonePairing.remoteSSHRequest(line: line, on: host.name, mayReplace: mayReplace)
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let device = PhonePairing.parseDeviceKey(line)?.device
                    let outcome = PhonePairing.remoteSSHOutcome(
                        responseJSON.flatMap(JSON.decode), line: line, on: host.name,
                        replaces: mayReplace && remoteDevices[host.name]?.contains { $0.device == device } == true)
                    switch outcome {
                    case .added, .cleanupPending: loadDevices(on: host.name)
                    case .manual, .failed: break
                    }
                    completion(outcome)
                }
            }
        }
    }

    /// Removes the phone's key, then has the daemon forget its push registration (no more
    /// notices or Live Activity updates) and drop the phones' open connections (the others
    /// reconnect).
    private func revoke(_ device: PhonePairing.Device, done: @escaping @MainActor (String?) -> Void = { _ in }) {
        PhonePairing.revokeLocalWithPushCleanup(
            device: device,
            revokeKey: { target, file in
                try PhonePairing.revoke(target, in: file)
                devices = PhonePairing.devices()
            },
            revokePhone: { name, revokeDone in
                PhonePairing.requestRevokePhone(name, on: localHost, timeout: 15, done: revokeDone)
            },
            completion: { result in
                devices = PhonePairing.devices()
                switch result {
                case .revoked:
                    loadTrustedSyncWriters()
                    iroh.refreshStatus()
                    message = "Revoked \(device.name)."
                    done(nil)
                case .revokedKeyPushPending(let msg), .failed(let msg):
                    message = msg
                    done(msg)
                }
            }
        )
    }

    /// Revokes a phone on a remote host. When the remote is connected over Iroh or Tailnet (or
    /// the device is Iroh-only), routes both the initial revocation and all queued retries through
    /// the verified SSH management tunnel instead of the active non-local-peer transport tunnel.
    private func revoke(
        _ device: RemoteDevice,
        identityChecked: Bool = false,
        keepsIroh: Bool = false,
        done: @escaping @MainActor (String?) -> Void = { _ in }
    ) {
        let fail: @MainActor (String) -> Void = { why in
            message = why
            done(why)
        }
        message = "Revoking \(device.name) on \(device.host)…"
        if keepsIroh {
            // `RevokePhone` would take its Iroh access too.
            revokeKey(device.name, on: device.host) { result in
                loadDevices(on: device.host)
                if case .failure(let err) = result { return fail("Could not revoke \(device.name) on \(device.host): \(err.localizedDescription)") }
                message = "Revoked \(device.name)'s SSH key on \(device.host)."
                done(nil)
            }
            return
        }
        let remoteHost = remoteHosts.first(where: { $0.name == device.host })
        let activeTransport = Remotes.shared.statuses[device.host]?.transport
        let needsManagementRoute = device.irohOnly
            || activeTransport == "iroh"
            || activeTransport == "tailnet"

        if device.irohOnly {
            guard let remoteHost else {
                fail("Cannot revoke \(device.name) on \(device.host) without an SSH management route; run `\(PhonePairing.manualIrohRevokeCommand(device: device.name))` on \(device.host).")
                return
            }
            PhonePairing.revokeRemoteIrohOnly(
                device: device.name,
                host: remoteHost,
                pinnedDaemonId: device.irohDaemonId,
                pinnedRemoteSocket: device.irohRemoteSocket,
                pinnedEndpointId: device.irohEndpointId,
                onNeedsRefresh: {
                    loadIroh(on: remoteHost)
                },
                completion: { result in
                    switch result {
                    case .revoked:
                        message = "Revoked \(device.name) on \(device.host)."
                        done(nil)
                        loadIroh(on: remoteHosts.first(where: { $0.name == device.host }) ?? remoteHost)
                    case .revokedKeyPushPending(let msg):
                        fail(msg)
                        loadIroh(on: remoteHosts.first(where: { $0.name == device.host }) ?? remoteHost)
                    case .failed(let msg):
                        fail(msg)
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
                    if ok && !identityChecked {
                        revoke(device, identityChecked: true, done: done)
                    } else {
                        fail("Cannot revoke \(device.name) on \(device.host): could not verify remote daemon identity over SSH.")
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
            revokeRemoteKey: { host, name, done in revokeKey(name, on: host, done: done) },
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
                    done(nil)
                case .revokedKeyPushPending(let msg), .failed(let msg):
                    fail(msg)
                }
                loadDevices(on: device.host)
                if let remoteHost {
                    loadIroh(on: remoteHost)
                }
            }
        )
    }

    private func revokeKey(_ device: String, on host: String,
                           done: @escaping @MainActor @Sendable (Result<Void, Error>) -> Void) {
        let requestJSON = JSON.encode(["op": "revoke_device", "name": host, "device": device])
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode)
                    let err = (r as? [String: Any])?["error"] as? String ?? (r == nil ? "no answer" : nil)
                    done(err.map { .failure(RemoteCallError($0)) } ?? .success(()))
                }
            }
        }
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

    /// Whether sshd answers on this Mac (Remote Login). A superseded check cannot overwrite
    /// `remoteLogin`.
    private func checkRemoteLogin() {
        remoteLoginGeneration &+= 1
        let gen = remoteLoginGeneration
        guard validPort else {
            remoteLogin = nil
            return
        }
        let (answers, port) = (loader.answers, UInt16(port))
        Task {
            let ready = await answers(port)
            if remoteLoginGeneration == gen { remoteLogin = ready }
        }
    }
}
