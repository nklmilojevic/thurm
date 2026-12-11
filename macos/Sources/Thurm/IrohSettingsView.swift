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
        if let name = name?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
            return name
        }
        return Self.abbreviatedEndpointId(endpointId)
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
}

/// Manages the local daemon's Iroh peer-to-peer QUIC status (`Request::IrohStatus`), peer
/// authorization (`Request::IrohAuthorizePeer`), revocation (`Request::RevokePhone`), and the
/// local desktop client's EndpointId (`thurm_iroh_client_endpoint_id`).
@MainActor
final class IrohService: ObservableObject {
    static let shared = IrohService()

    @Published private(set) var status: IrohStatusModel?
    @Published private(set) var clientEndpointId: String?
    @Published private(set) var unavailable: String?
    @Published var failure: String?

    func refresh() {
        refreshClientEndpointId()
        guard Core.shared.isConnected(localHost) else {
            unavailable = "Thurm's daemon is not connected."
            return
        }
        Core.shared.requestAsync(object: "IrohStatus", host: localHost, timeout: 10) { [weak self] resp in
            self?.answered(resp)
        }
    }

    func refreshClientEndpointId() {
        DispatchQueue.global(qos: .userInitiated).async {
            var errPtr: UnsafeMutablePointer<CChar>?
            let raw = thurm_iroh_client_endpoint_id(&errPtr)
            let id = raw.map { String(cString: $0) }
            if let raw { thurm_string_free(raw) }
            if let errPtr { thurm_string_free(errPtr) }
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    if let id, let valid = PhonePairing.validIrohEndpointId(id) {
                        self.clientEndpointId = valid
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
        guard Core.shared.isConnected(localHost) else {
            completion("This Mac's Thurm daemon is not connected.")
            return
        }
        let req: [String: Any] = [
            "IrohAuthorizePeer": [
                "name": trimmed,
                "endpoint_id": validId,
            ],
        ]
        Core.shared.requestAsync(object: req, host: localHost, timeout: 15) { [weak self] resp in
            guard let self else { return }
            if let error = (resp as? [String: Any])?["error"] as? String {
                self.failure = error
                completion(error)
                return
            }
            if let v = JSON.variant(resp), v.name == "IrohStatus",
               let parsed = IrohStatusModel(json: v.payload) {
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

    func revokePeer(
        name: String,
        completion: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        let pendingStore = PhonePairing.PendingPushRevokesStore.shared
        do {
            try pendingStore.insert(name, host: localHost)
        } catch {
            let err = "Could not record revocation for \(name) (\(error.localizedDescription))."
            failure = err
            completion(err)
            return
        }
        PhonePairing.requestRevokePhone(name, on: localHost, timeout: 15) { [weak self] result in
            MainActor.assumeIsolated {
                switch result {
                case .success:
                    pendingStore.remove(name, host: localHost)
                    self?.failure = nil
                    self?.refresh()
                    completion(nil)
                case .failure(let why):
                    let err = "Could not revoke \(name) now; queued cleanup to retry when connected (\(why))."
                    self?.failure = err
                    completion(err)
                }
            }
        }
    }

    private func answered(_ resp: Any?) {
        guard let resp else {
            unavailable = "Thurm's daemon is not connected."
            return
        }
        if let error = (resp as? [String: Any])?["error"] as? String {
            if error.contains("does not know the request") {
                unavailable = "This Mac's session daemon is older than the app and does not support Iroh yet."
            } else {
                failure = error
            }
            return
        }
        guard let v = JSON.variant(resp), v.name == "IrohStatus",
              let parsed = IrohStatusModel(json: v.payload)
        else { return }
        unavailable = nil
        failure = nil
        status = parsed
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
    @State private var pendingRevoke: IrohPeerEntry?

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
                    .onChange(of: jsonBool(enabledItem.value) ?? false) { _, _ in
                        DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) {
                            service.refresh()
                        }
                    }
            }

            if let reason = service.unavailable {
                insetDivider
                Text(reason)
                    .font(.system(size: 13))
                    .foregroundStyle(theme.secondaryText)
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
            }

            if let clientId = service.clientEndpointId {
                insetDivider
                endpointIdRow(
                    label: "Desktop Client EndpointId",
                    endpointId: clientId,
                    helpText: "Copy Desktop Client EndpointId (authorize on remote daemons for desktop-to-desktop Iroh)"
                )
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
                insetDivider
                VStack(alignment: .leading, spacing: 8) {
                    Text("Authorized Peers")
                        .font(.system(size: 12.5, weight: .semibold))
                        .foregroundStyle(theme.primaryText)
                    ForEach(peers) { peer in
                        HStack(spacing: 10) {
                            VStack(alignment: .leading, spacing: 2) {
                                HStack(spacing: 6) {
                                    Text(peer.displayName)
                                        .font(.system(size: 13, weight: .medium))
                                        .foregroundStyle(theme.primaryText)
                                    Text(peer.isPaired ? "Paired" : "config.toml")
                                        .font(.system(size: 10.5, weight: .medium))
                                        .foregroundStyle(theme.secondaryText)
                                        .padding(.horizontal, 6)
                                        .padding(.vertical, 1.5)
                                        .background(theme.controlFill, in: Capsule())
                                }
                                Text(IrohPeerEntry.abbreviatedEndpointId(peer.endpointId))
                                    .font(.system(size: 11, design: .monospaced))
                                    .foregroundStyle(theme.secondaryText)
                                    .textSelection(.enabled)
                            }
                            Spacer(minLength: 8)
                            Button {
                                PasteboardCache.shared.writeString(peer.endpointId)
                            } label: {
                                Image(systemName: "doc.on.doc")
                                    .foregroundStyle(theme.secondaryText)
                            }
                            .buttonStyle(.borderless)
                            .help("Copy Peer EndpointId")
                            if peer.isPaired, let name = peer.name, !name.isEmpty {
                                Button("Revoke", role: .destructive) {
                                    pendingRevoke = peer
                                }
                                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                            }
                        }
                    }
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
            }

            if let failure = service.failure {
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
            "Revoke \(pendingRevoke?.displayName ?? "peer")?",
            isPresented: Binding(
                get: { pendingRevoke != nil },
                set: { if !$0 { pendingRevoke = nil } }
            )
        ) {
            Button("Revoke", role: .destructive) {
                guard let peer = pendingRevoke, let name = peer.name else { return }
                pendingRevoke = nil
                service.revokePeer(name: name) { _ in }
            }
            Button("Cancel", role: .cancel) {
                pendingRevoke = nil
            }
        } message: {
            Text("This removes \(pendingRevoke?.displayName ?? "this peer") from the Iroh allowlist and closes its active sessions.")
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
