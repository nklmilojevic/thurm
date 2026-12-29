import AppKit
import CThurm
import SwiftUI

/// One allowlisted peer reported by `Response::IrohStatus` (`IrohPeerInfo` in `thurm-proto`).
struct IrohPeerEntry: Identifiable, Equatable, Hashable, Sendable {
    var name: String?
    var endpointId: String
    /// `"paired"` (managed via `iroh-peers.json` / `RevokePhone`) or `"config"` (`config.toml`).
    var source: String

    var id: String { "\(source):\(name ?? ""):\(endpointId)" }

    var displayName: String {
        if let raw = name {
            let trimmed = Self.trimmedPreservingScalars(raw)
            if !trimmed.isEmpty {
                return trimmed
            }
        }
        return Self.abbreviatedEndpointId(endpointId)
    }

    /// Trims leading and trailing Unicode whitespace scalars without applying Unicode canonical
    /// normalization or stripping format scalars (such as U+200D ZWJ).
    static func trimmedPreservingScalars(_ raw: String) -> String {
        let scalars = Array(raw.unicodeScalars)
        var start = 0
        var end = scalars.count
        while start < end && scalars[start].properties.isWhitespace { start += 1 }
        while end > start && scalars[end - 1].properties.isWhitespace { end -= 1 }
        return String(String.UnicodeScalarView(scalars[start..<end]))
    }

    /// Byte-exact normalized UTF-8 key matching the daemon's `normalize_device_name(name.trim())`:
    /// trims leading/trailing whitespace scalars and replaces ASCII space (`0x20`) with ASCII
    /// hyphen (`0x2D`) without Unicode canonical equivalence folding.
    static func normalizedNameUTF8Key(_ trimmed: String) -> [UInt8] {
        trimmed.utf8.map { $0 == 0x20 ? 0x2D : $0 }
    }

    var isPaired: Bool { source == "paired" }

    static func abbreviatedEndpointId(_ id: String) -> String {
        guard id.count > 16 else { return id }
        return "\(id.prefix(8))\u{2026}\(id.suffix(8))"
    }

    init(name: String?, endpointId: String, source: String) {
        self.name = name
        self.endpointId = endpointId
        self.source = source
    }

    init?(json: Any?) {
        guard let d = json as? [String: Any],
              let endpointId = jsonString(d["endpoint_id"]).flatMap(PhonePairing.validIrohEndpointId)
        else { return nil }
        let name = jsonString(d["name"]).flatMap { $0.isEmpty ? nil : $0 }
        let source = jsonString(d["source"]) ?? "paired"
        self.init(name: name, endpointId: endpointId, source: source)
    }

    /// Groups paired peers whose daemon-normalized UTF-8 name bytes match into one revocable group
    /// (matching the daemon's byte-exact `normalize_device_name(name.trim())` scope for
    /// `IrohRevokePeer`), while keeping canonically equivalent Unicode spellings with distinct
    /// UTF-8 bytes, config-managed peers, and unnamed peers as distinct rows.
    static func displayGroups(from peers: [IrohPeerEntry]) -> [IrohPeerDisplayGroup] {
        var groups: [IrohPeerDisplayGroup] = []
        var pairedIndexByKey: [[UInt8]: Int] = [:]
        for peer in peers {
            if peer.isPaired,
               let rawName = peer.name.map(Self.trimmedPreservingScalars),
               !rawName.isEmpty {
                let keyBytes = Self.normalizedNameUTF8Key(rawName)
                if let idx = pairedIndexByKey[keyBytes] {
                    if !groups[idx].endpointIds.contains(peer.endpointId) {
                        groups[idx].endpointIds.append(peer.endpointId)
                    }
                } else {
                    pairedIndexByKey[keyBytes] = groups.count
                    let hexId = keyBytes.map { String(format: "%02x", $0) }.joined()
                    groups.append(IrohPeerDisplayGroup(
                        id: "paired:\(hexId)",
                        name: rawName,
                        endpointIds: [peer.endpointId],
                        isPaired: true,
                        canRevoke: true
                    ))
                }
            } else {
                groups.append(IrohPeerDisplayGroup(
                    id: peer.id,
                    name: peer.displayName,
                    endpointIds: [peer.endpointId],
                    isPaired: peer.isPaired,
                    canRevoke: false
                ))
            }
        }
        return groups
    }
}

/// Display row/group for Authorized Peers in Iroh Settings, reflecting the daemon's name-wide
/// revocation scope when multiple paired EndpointIds share a name.
struct IrohPeerDisplayGroup: Identifiable, Equatable, Sendable {
    var id: String
    var name: String
    var endpointIds: [String]
    var isPaired: Bool
    var canRevoke: Bool

    var revokeConfirmationTitle: String {
        if endpointIds.count > 1 {
            return "Revoke all \(endpointIds.count) keys for \(name)?"
        }
        return "Revoke \(name)?"
    }

    var revokeConfirmationMessage: String {
        if endpointIds.count > 1 {
            let ids = endpointIds.map(IrohPeerEntry.abbreviatedEndpointId).joined(separator: ", ")
            return "Iroh revocation applies to every paired key named \(name). This removes all \(endpointIds.count) EndpointIds (\(ids)) from the Iroh allowlist and closes their active Iroh sessions."
        }
        let idSuffix = endpointIds.first.map { " (\(IrohPeerEntry.abbreviatedEndpointId($0)))" } ?? ""
        return "This removes \(name)\(idSuffix) from the Iroh allowlist and closes its active Iroh sessions."
    }
}

/// What the daemon reports of serving over Iroh peer-to-peer QUIC (`IrohStatus` in `thurm-proto`).
struct IrohStatusModel: Equatable, Sendable {
    var enabled: Bool
    var running: Bool
    var endpointId: String?
    var relayUrl: String?
    var pairedPeers: [IrohPeerEntry]
    var error: String?

    init(
        enabled: Bool,
        running: Bool,
        endpointId: String? = nil,
        relayUrl: String? = nil,
        pairedPeers: [IrohPeerEntry] = [],
        error: String? = nil
    ) {
        self.enabled = enabled
        self.running = running
        self.endpointId = endpointId
        self.relayUrl = relayUrl
        self.pairedPeers = pairedPeers
        self.error = error
    }

    init?(json: Any?) {
        guard let d = json as? [String: Any] else { return nil }
        let enabled = jsonBool(d["enabled"]) ?? false
        let running = jsonBool(d["running"]) ?? false
        let endpointId = jsonString(d["endpoint_id"]).flatMap(PhonePairing.validIrohEndpointId)
        let relayUrl = jsonString(d["relay_url"]).flatMap(PhonePairing.validIrohRelayURL)
        let peers = (d["paired_peers"] as? [Any] ?? []).compactMap(IrohPeerEntry.init(json:))
        let error = jsonString(d["error"]).flatMap { $0.isEmpty ? nil : $0 }
        self.init(
            enabled: enabled,
            running: running,
            endpointId: endpointId,
            relayUrl: relayUrl,
            pairedPeers: peers,
            error: error
        )
    }

    var label: String {
        if running { return "Serving" }
        if error != nil { return "Error" }
        return enabled ? "Starting\u{2026}" : "Off"
    }

    var pairingRoute: (endpointId: String, relayUrl: String?)? {
        guard running, let endpointId else { return nil }
        return (endpointId, relayUrl)
    }

    /// The route to put in a pairing payload. Without discovery only a relay leads to the endpoint.
    func pairingRoute(discovery: Bool) -> (endpointId: String, relayUrl: String?)? {
        pairingRoute.flatMap { discovery || $0.relayUrl != nil ? $0 : nil }
    }
}

/// Manages the local daemon's Iroh peer-to-peer QUIC status (`Request::IrohStatus`), peer
/// authorization (`Request::IrohAuthorizePeer`), Iroh-scoped revocation (`Request::IrohRevokePeer`),
/// and the local desktop client's EndpointId (`thurm_iroh_client_endpoint_id`).
@MainActor
final class IrohService: ObservableObject {
    static let shared = IrohService()

    @Published private(set) var status: IrohStatusModel? {
        didSet { if status != nil { statusError = nil } }
    }
    /// Why the last status could not be read. `failure` is about what the user did.
    @Published private(set) var statusError: String?
    @Published private(set) var clientEndpointId: String?
    @Published private(set) var clientEndpointError: String?
    @Published private(set) var unavailable: String?
    @Published var failure: String?

    private let isConnected: @MainActor (HostId) -> Bool
    private let connectionEpoch: @MainActor (HostId) -> Int
    private let sendRequest: @MainActor (_ object: Any, _ host: HostId, _ timeout: TimeInterval, _ completion: @escaping @MainActor @Sendable (Any?) -> Void) -> Void
    private let loadClientEndpointId: @Sendable () -> Result<String, RemoteCallError>
    private var statusRequestGeneration: UInt64 = 0
    /// The status request still to be answered.
    private var pendingStatus: UInt64?
    private var clientIdGeneration: UInt64 = 0

    init(
        isConnected: @escaping @MainActor (HostId) -> Bool = { Core.shared.isConnected($0) },
        connectionEpoch: @escaping @MainActor (HostId) -> Int = { Core.shared.connectionEpoch(for: $0) },
        sendRequest: @escaping @MainActor (_ object: Any, _ host: HostId, _ timeout: TimeInterval, _ completion: @escaping @MainActor @Sendable (Any?) -> Void) -> Void = { obj, host, timeout, completion in
            Core.shared.requestAsync(object: obj, host: host, timeout: timeout, completion: completion)
        },
        loadClientEndpointId: @escaping @Sendable () -> Result<String, RemoteCallError> = {
            var errPtr: UnsafeMutablePointer<CChar>?
            let raw = thurm_iroh_client_endpoint_id(&errPtr)
            let id = raw.map { String(cString: $0) }
            let errText = errPtr.map { String(cString: $0) }
            if let raw { thurm_string_free(raw) }
            if let errPtr { thurm_string_free(errPtr) }
            if let id, let valid = PhonePairing.validIrohEndpointId(id) {
                return .success(valid)
            }
            return .failure(RemoteCallError(errText ?? "Could not load the desktop client EndpointId."))
        }
    ) {
        self.isConnected = isConnected
        self.connectionEpoch = connectionEpoch
        self.sendRequest = sendRequest
        self.loadClientEndpointId = loadClientEndpointId
    }

    func refresh() {
        refreshClientEndpointId()
        refreshStatus()
    }

    /// Refreshes daemon Iroh status without repeating desktop client key lookup.
    func refreshStatus(then done: @escaping @MainActor @Sendable () -> Void = {}) {
        requestStatus(keepsFailure: false, then: done)
    }

    /// Follows the listener, whose relay can appear or change at any time. Leaves alone an answer
    /// that is still due, and a failure on display.
    func pollStatus() {
        guard pendingStatus == nil, isConnected(localHost) else { return }
        requestStatus(keepsFailure: true)
    }

    private func requestStatus(keepsFailure: Bool, then done: @escaping @MainActor @Sendable () -> Void = {}) {
        statusRequestGeneration &+= 1
        let gen = statusRequestGeneration
        guard isConnected(localHost) else {
            handleLocalDisconnect()
            return done()
        }
        let epoch = connectionEpoch(localHost)
        pendingStatus = gen
        sendRequest("IrohStatus", localHost, 10) { [weak self] resp in
            defer { done() }
            guard let self else { return }
            if self.pendingStatus == gen { self.pendingStatus = nil }
            self.answered(resp, epoch: epoch, generation: gen, keepsFailure: keepsFailure)
        }
    }

    /// Invalidates cached listener status immediately when the local daemon disconnects so pairing
    /// never advertises a stale local Iroh route.
    func handleLocalDisconnect() {
        statusRequestGeneration &+= 1
        status = nil
        statusError = nil
        failure = nil
        unavailable = "Thurm's daemon is not connected."
    }

    /// Surfaces a `ReloadConfig` RPC error so the card never displays a stale status as if it
    /// reflected the newly edited listener settings.
    func noteReloadFailure(_ message: String) {
        statusRequestGeneration &+= 1
        status = nil
        statusError = nil
        unavailable = nil
        failure = "Could not apply Iroh settings: \(message)"
    }

    func refreshClientEndpointId() {
        clientIdGeneration &+= 1
        let gen = clientIdGeneration
        let loader = loadClientEndpointId
        DispatchQueue.global(qos: .userInitiated).async {
            let result = loader()
            DispatchQueue.main.async {
                MainActor.assumeIsolated { [weak self] in
                    guard let self, self.clientIdGeneration == gen else { return }
                    switch result {
                    case .success(let id):
                        if let valid = PhonePairing.validIrohEndpointId(id) {
                            self.clientEndpointId = valid
                            self.clientEndpointError = nil
                        } else {
                            self.clientEndpointId = nil
                            self.clientEndpointError = "Desktop client EndpointId has an invalid format."
                        }
                    case .failure(let err):
                        self.clientEndpointId = nil
                        self.clientEndpointError = err.message
                    }
                }
            }
        }
    }

    func authorizePeer(
        name: String,
        endpointId: String,
        completion: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard PhonePairing.isValidDeviceName(trimmed) else {
            completion("Invalid device name.")
            return
        }
        guard let validId = PhonePairing.validIrohEndpointId(endpointId) else {
            completion("Invalid Iroh EndpointId.")
            return
        }
        guard isConnected(localHost) else {
            completion("This Mac's Thurm daemon is not connected.")
            return
        }
        let epoch = connectionEpoch(localHost)
        let req: [String: Any] = [
            "IrohAuthorizePeer": [
                "name": trimmed,
                "endpoint_id": validId,
            ],
        ]
        sendRequest(req, localHost, 15) { [weak self] resp in
            guard let self else { return }
            guard self.isConnected(localHost) else {
                self.handleLocalDisconnect()
                completion("This Mac's Thurm daemon disconnected.")
                return
            }
            guard self.connectionEpoch(localHost) == epoch else {
                completion("This Mac's Thurm daemon reconnected before the operation completed.")
                return
            }
            if let error = (resp as? [String: Any])?["error"] as? String {
                self.failure = error
                completion(error)
                return
            }
            if let v = JSON.variant(resp), v.name == "IrohStatus",
               let parsed = IrohStatusModel(json: v.payload) {
                self.statusRequestGeneration &+= 1
                self.unavailable = nil
                self.failure = nil
                self.status = parsed
                completion(nil)
            } else {
                let err = "The daemon did not answer IrohAuthorizePeer."
                self.failure = err
                completion(err)
            }
        }
    }

    /// Revokes Iroh access for `name` via `Request::IrohRevokePeer` without phone-wide `RevokePhone`
    /// side effects (leaving SSH/Tailscale sessions, push registrations, and Host-Book Sync intact).
    func revokePeer(
        name: String,
        completion: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        let trimmed = IrohPeerEntry.trimmedPreservingScalars(name)
        guard !trimmed.isEmpty else {
            let err = "Invalid peer name."
            failure = err
            completion(err)
            return
        }
        guard isConnected(localHost) else {
            let err = "This Mac's Thurm daemon is not connected."
            status = nil
            unavailable = err
            failure = err
            completion(err)
            return
        }
        let epoch = connectionEpoch(localHost)
        let req: [String: Any] = [
            "IrohRevokePeer": [
                "name": trimmed,
            ],
        ]
        sendRequest(req, localHost, 15) { [weak self] resp in
            guard let self else { return }
            guard self.isConnected(localHost) else {
                self.handleLocalDisconnect()
                completion("This Mac's Thurm daemon disconnected.")
                return
            }
            guard self.connectionEpoch(localHost) == epoch else {
                completion("This Mac's Thurm daemon reconnected before the operation completed.")
                return
            }
            if let error = (resp as? [String: Any])?["error"] as? String {
                self.failure = error
                completion(error)
                return
            }
            if let v = JSON.variant(resp), v.name == "IrohRevokeOutcome",
               let payload = v.payload as? [String: Any],
               let parsed = IrohStatusModel(json: payload["status"]) {
                self.statusRequestGeneration &+= 1
                self.unavailable = nil
                self.status = parsed
                let stillStatic = (payload["still_statically_allowed"] as? [String]) ?? []
                if !stillStatic.isEmpty {
                    let msg = "Removed pairing for \(trimmed), but \(stillStatic.count == 1 ? "its endpoint remains" : "\(stillStatic.count) endpoints remain") allowed in config.toml ([[iroh.listen.peers]])."
                    self.failure = msg
                    completion(msg)
                } else {
                    self.failure = nil
                    completion(nil)
                }
            } else if let v = JSON.variant(resp), v.name == "IrohStatus",
                      let parsed = IrohStatusModel(json: v.payload) {
                self.statusRequestGeneration &+= 1
                self.unavailable = nil
                self.failure = nil
                self.status = parsed
                completion(nil)
            } else {
                let err = "The daemon did not answer IrohRevokePeer."
                self.failure = err
                completion(err)
            }
        }
    }

    private func answered(_ resp: Any?, epoch: Int, generation: UInt64, keepsFailure: Bool) {
        guard connectionEpoch(localHost) == epoch, isConnected(localHost) else {
            if !isConnected(localHost) {
                status = nil
                unavailable = "Thurm's daemon is not connected."
            }
            return
        }
        guard generation == statusRequestGeneration else { return }
        if failure != nil && !keepsFailure { failure = nil }
        guard let resp else {
            status = nil
            statusError = nil
            unavailable = "Thurm's daemon is not connected."
            return
        }
        if let error = (resp as? [String: Any])?["error"] as? String {
            status = nil
            if error.contains("does not know the request") {
                statusError = nil
                unavailable = "This Mac's session daemon is older than the app and does not support Iroh yet."
            } else {
                unavailable = nil
                statusError = error
            }
            return
        }
        guard let v = JSON.variant(resp), v.name == "IrohStatus",
              let parsed = IrohStatusModel(json: v.payload)
        else {
            status = nil
            unavailable = nil
            statusError = "The daemon returned an unreadable Iroh status."
            return
        }
        if unavailable != nil { unavailable = nil }
        if status != parsed { status = parsed }
    }
}

/// Settings › Remotes › Iroh: `[iroh.listen]` toggle, daemon & desktop client EndpointIds,
/// discovery/relay controls, and authorized peers list with revoke actions.
@MainActor
struct IrohSettingsRows: View {
    let items: [SettingItem]
    @ObservedObject var store: SettingsStore
    @ObservedObject private var service = IrohService.shared
    @Environment(\.settingsTheme) private var theme
    @State private var pendingRevoke: IrohPeerDisplayGroup?

    private var enabledItem: SettingItem? {
        items.first { $0.key == "iroh.listen.enabled" }
    }
    private var discoveryItem: SettingItem? {
        items.first { $0.key == "iroh.listen.discovery" }
    }
    private var relayItem: SettingItem? {
        items.first { $0.key == "iroh.listen.relay_url" }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if let enabledItem {
                SettingRow(item: enabledItem, store: store)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                    .id(enabledItem.key)
                    .settingSpotlight(isSpotlit: store.spotlightKey == enabledItem.key, theme: theme)
            }

            if let reason = service.unavailable {
                insetDivider
                HStack(spacing: 12) {
                    Text(reason)
                        .font(.system(size: 13))
                        .foregroundStyle(theme.secondaryText)
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer(minLength: 12)
                    Button("Refresh") { service.refresh() }
                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
            } else if let s = service.status {
                insetDivider
                HStack(spacing: 12) {
                    HStack(spacing: 10) {
                        Circle()
                            .fill(statusDotColor(s))
                            .frame(width: 8, height: 8)
                        VStack(alignment: .leading, spacing: 2) {
                            Text(s.label)
                                .font(.system(size: 13))
                                .foregroundStyle(theme.primaryText)
                            if let err = s.error {
                                Text(err)
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(theme.secondaryText)
                                    .textSelection(.enabled)
                                    .fixedSize(horizontal: false, vertical: true)
                            } else if s.running {
                                Text("Accepting authenticated peer-to-peer QUIC connections.")
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(theme.secondaryText)
                            }
                        }
                    }
                    Spacer(minLength: 12)
                    Button("Refresh") { service.refresh() }
                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 10)

                if let daemonId = s.endpointId {
                    insetDivider
                    endpointIdRow(label: "Daemon EndpointId", endpointId: daemonId, helpText: "Copy Daemon EndpointId")
                }
            } else {
                insetDivider
                HStack(spacing: 12) {
                    Text(service.statusError == nil && service.failure == nil ? "Loading Iroh status\u{2026}" : "Iroh status unavailable.")
                        .font(.system(size: 13))
                        .foregroundStyle(theme.secondaryText)
                    Spacer(minLength: 12)
                    Button("Refresh") { service.refresh() }
                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
            }

            if let clientId = service.clientEndpointId {
                insetDivider
                endpointIdRow(
                    label: "Desktop Client EndpointId",
                    endpointId: clientId,
                    helpText: "Copy Desktop Client EndpointId (authorize on remote daemons for desktop-to-desktop Iroh)"
                )
            } else if let clientErr = service.clientEndpointError {
                insetDivider
                HStack(spacing: 12) {
                    Label {
                        Text("Desktop Client EndpointId unavailable: \(clientErr)")
                            .foregroundStyle(theme.primaryText)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                    } icon: {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(theme.warningOnSoft)
                    }
                    .font(.system(size: 12.5))
                    Spacer(minLength: 12)
                    Button("Retry") { service.refreshClientEndpointId() }
                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
            }

            if let discoveryItem {
                insetDivider
                SettingRow(item: discoveryItem, store: store)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                    .id(discoveryItem.key)
                    .settingSpotlight(isSpotlit: store.spotlightKey == discoveryItem.key, theme: theme)
            }

            if let relayItem {
                insetDivider
                SettingRow(item: relayItem, store: store)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                    .id(relayItem.key)
                    .settingSpotlight(isSpotlit: store.spotlightKey == relayItem.key, theme: theme)
            }

            if let peers = service.status?.pairedPeers, !peers.isEmpty {
                let groups = IrohPeerEntry.displayGroups(from: peers)
                insetDivider
                VStack(alignment: .leading, spacing: 8) {
                    Text("Authorized Peers")
                        .font(.system(size: 12.5, weight: .semibold))
                        .foregroundStyle(theme.primaryText)
                    ForEach(groups) { group in
                        HStack(alignment: .top, spacing: 10) {
                            VStack(alignment: .leading, spacing: 4) {
                                HStack(spacing: 6) {
                                    Text(group.name)
                                        .font(.system(size: 13, weight: .medium))
                                        .foregroundStyle(theme.primaryText)
                                    Text(group.isPaired
                                         ? (group.endpointIds.count > 1 ? "Paired · \(group.endpointIds.count) keys" : "Paired")
                                         : "config.toml")
                                        .font(.system(size: 10.5, weight: .medium))
                                        .foregroundStyle(theme.secondaryText)
                                        .padding(.horizontal, 6)
                                        .padding(.vertical, 1.5)
                                        .background(theme.controlFill, in: Capsule())
                                }
                                ForEach(group.endpointIds, id: \.self) { endpointId in
                                    HStack(spacing: 6) {
                                        Text(IrohPeerEntry.abbreviatedEndpointId(endpointId))
                                            .font(.system(size: 11, design: .monospaced))
                                            .foregroundStyle(theme.secondaryText)
                                            .textSelection(.enabled)
                                        Button {
                                            PasteboardCache.shared.writeString(endpointId)
                                        } label: {
                                            Image(systemName: "doc.on.doc")
                                                .foregroundStyle(theme.secondaryText)
                                        }
                                        .buttonStyle(.borderless)
                                        .help("Copy Peer EndpointId")
                                    }
                                }
                            }
                            Spacer(minLength: 8)
                            if group.canRevoke {
                                Button(group.endpointIds.count > 1 ? "Revoke All" : "Revoke", role: .destructive) {
                                    pendingRevoke = group
                                }
                                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                            }
                        }
                    }
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
            }

            if let failure = service.failure ?? service.statusError {
                insetDivider
                Label {
                    Text(failure)
                        .foregroundStyle(theme.primaryText)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                } icon: {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(theme.warningOnSoft)
                }
                .font(.system(size: 13))
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
            }
        }
        .onAppear {
            service.refresh()
        }
        .alert(
            pendingRevoke?.revokeConfirmationTitle ?? "Revoke peer?",
            isPresented: Binding(
                get: { pendingRevoke != nil },
                set: { if !$0 { pendingRevoke = nil } }
            )
        ) {
            Button(pendingRevoke?.endpointIds.count ?? 1 > 1 ? "Revoke All" : "Revoke", role: .destructive) {
                guard let group = pendingRevoke else { return }
                pendingRevoke = nil
                service.revokePeer(name: group.name) { _ in }
            }
            Button("Cancel", role: .cancel) {
                pendingRevoke = nil
            }
        } message: {
            Text(pendingRevoke?.revokeConfirmationMessage ?? "This removes this peer from the Iroh allowlist and closes its active Iroh sessions.")
        }
    }

    private var insetDivider: some View {
        ThemedHairline()
            .padding(.leading, 14)
    }

    private func endpointIdRow(label: String, endpointId: String, helpText: String) -> some View {
        HStack(spacing: 12) {
            Text(label)
                .font(.system(size: 13))
                .foregroundStyle(theme.secondaryText)
            Spacer(minLength: 12)
            HStack(spacing: 8) {
                Text(endpointId)
                    .font(.system(size: 11.5, design: .monospaced))
                    .foregroundStyle(theme.primaryText)
                    .textSelection(.enabled)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .frame(maxWidth: 260, alignment: .trailing)
                Button {
                    PasteboardCache.shared.writeString(endpointId)
                } label: {
                    Image(systemName: "doc.on.doc")
                        .foregroundStyle(theme.secondaryText)
                }
                .buttonStyle(.borderless)
                .help(helpText)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }

    private func statusDotColor(_ s: IrohStatusModel) -> Color {
        if s.running { return theme.success }
        if s.error != nil { return theme.danger }
        return s.enabled ? theme.warning : theme.tertiaryText
    }
}
