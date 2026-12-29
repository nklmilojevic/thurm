import AppKit
import SwiftUI

/// What the daemon reports of serving over Tailscale (`TailscaleStatus` in thurm-proto).
struct TailscaleStatus: Equatable, Sendable {
    /// off, starting, needs_login, needs_machine_auth, running, stopped or error.
    var state: String
    var error: String?
    var hostname: String
    var dnsName: String?
    var authURL: URL?
    var account: String?
    var tailnet: String?
    /// `wss://<dns name>/v1/connect`, once the node serves HTTPS.
    var url: String?
    var allowTailnetMembers: Bool
    var tags: [String]
    /// unavailable, magic_dns_off, certs_off, provisioning or ready.
    var https: String
    var httpsError: String?
    var hostURLs: [String]
    /// Plain endpoints of the node, while its HTTPS is off (`ws://…/v1/connect`).
    var nodeURLs: [String]
    /// The coordination server the node signs in to; empty is Tailscale's.
    var controlURL: String
    var serveSocket: String?

    static func isAllowedWebURL(_ url: URL) -> Bool {
        guard let scheme = url.scheme?.lowercased(),
              scheme == "https" || scheme == "http",
              let host = url.host, !host.isEmpty
        else { return false }
        return true
    }

    static func validWebURL(_ string: String) -> URL? {
        guard let url = URL(string: string), isAllowedWebURL(url) else { return nil }
        return url
    }

    init?(json: Any?) {
        guard let d = json as? [String: Any], let state = jsonString(d["state"]) else { return nil }
        self.state = state
        error = jsonString(d["error"])
        hostname = jsonString(d["hostname"]) ?? ""
        dnsName = jsonString(d["dns_name"])
        authURL = jsonString(d["auth_url"]).flatMap(TailscaleStatus.validWebURL)
        let account = d["account"] as? [String: Any]
        self.account = jsonString(account?["login_name"])
        tailnet = jsonString(d["tailnet_name"])
        url = jsonString(d["url"])
        allowTailnetMembers = jsonBool(d["allow_tailnet_members"]) ?? false
        tags = d["tags"] as? [String] ?? []
        let https = d["https"] as? [String: Any]
        self.https = jsonString(https?["state"]) ?? "unavailable"
        httpsError = jsonString(https?["error"])
        hostURLs = d["host_urls"] as? [String] ?? []
        nodeURLs = d["node_urls"] as? [String] ?? []
        controlURL = jsonString(d["control_url"]) ?? ""
        serveSocket = jsonString(d["serve_socket"])
    }

    var label: String {
        switch state {
        case "off": return "Off"
        case "starting": return "Starting\u{2026}"
        case "needs_login": return "Needs you to sign in"
        case "needs_machine_auth": return "Waiting for a tailnet admin to approve it"
        case "running":
            switch https {
            case "ready": return "Serving"
            case "provisioning": return "Getting a certificate\u{2026}"
            case "magic_dns_off": return "Needs MagicDNS"
            case "certs_off": return "Needs HTTPS certificates"
            default: return "Waiting for HTTPS\u{2026}"
            }
        case "stopped": return "Stopped"
        default: return "Error"
        }
    }

    var color: Color {
        switch state {
        case "running": return https == "ready" ? .green : .yellow
        case "starting": return .yellow
        case "needs_login", "needs_machine_auth", "error": return .orange
        default: return .gray
        }
    }

    /// The phone connects here: the node's own address, once it serves HTTPS.
    var pairingURL: String? { state == "running" && https == "ready" ? url : nil }

    /// The phone can reach this Mac over Tailscale, by HTTPS or a plain endpoint.
    var hasTailnetRoute: Bool { pairingURL != nil || !pairingPlain.isEmpty }

    /// The plain endpoints the phone can connect to, while running.
    var pairingPlain: [String] { state == "running" ? PhonePairing.plainRoutes(nodeURLs + hostURLs) : [] }

    /// A coordination server other than Tailscale's, such as a headscale: its admin pages are not
    /// Tailscale's.
    var hasCustomControl: Bool { !controlURL.isEmpty }

    /// What the admin pages are called in the copy.
    var serverName: String { hasCustomControl ? "your coordination server" : "Tailscale" }

    /// The line under the label: who may connect once serving, or what is in the way.
    var detail: String? {
        switch state {
        case "running" where https == "ready":
            return allowTailnetMembers ? "Every member of the tailnet may connect." :
                "Only \(account ?? "the account that signed it in") may connect."
        case "running":
            return httpsError ?? (https == "provisioning" || https == "unavailable"
                ? nil : "The phone connects only once this Mac serves HTTPS.")
        case "needs_login":
            return "Sign in once; it stays signed in when turned off."
        case "error", "stopped":
            return error
        default:
            return httpsError
        }
    }

    /// Whether Sign Out is offered: whenever the node may hold a sign-in. An off node reports no
    /// account, but the daemon signs it out all the same (and does nothing if it never signed in).
    /// A node waiting for sign-in may hold an expired one, and signing out also turns it off.
    var canSignOut: Bool {
        switch state {
        case "running", "needs_login", "needs_machine_auth", "off", "stopped", "error": return true
        default: return false
        }
    }

    /// What a notification for this status would be about, or nil when it needs nothing.
    var notificationKey: String? {
        switch state {
        case "needs_login" where authURL != nil: return "needs_login"
        case "needs_machine_auth": return "needs_machine_auth"
        case "error": return "error:\(error ?? "")"
        // Stopped on an error: the helper exited and is restarting, or the node stopped on one.
        case "stopped" where error != nil: return "stopped:\(error ?? "")"
        default: return nil
        }
    }
}

/// Which Tailscale statuses get a notification: each state that needs the user once, until it
/// changes. Only what was posted counts: a state that arrived while notifications were off
/// notifies once they are on.
struct TailscaleNotices {
    private(set) var notified: String?

    /// Whether to post for `status` now, recording it as posted if so.
    mutating func shouldPost(_ status: TailscaleStatus, enabled: Bool) -> Bool {
        guard let key = status.notificationKey else {
            notified = nil
            return false
        }
        guard key != notified, enabled else { return false }
        notified = key
        return true
    }
}

/// This Mac's daemon serving over Tailscale: its status (from `TailscaleStatusChanged`), the
/// sign-in and sign-out requests, and the notifications when it needs something.
@MainActor
final class TailscaleService: ObservableObject {
    static let shared = TailscaleService()

    @Published private(set) var status: TailscaleStatus?
    /// Why the daemon could not be asked: an older one, or none connected.
    @Published private(set) var unavailable: String?
    /// The request under way ("Signing out…").
    @Published private(set) var busy: String?
    @Published var failure: String?

    private var notices = TailscaleNotices()

    func refresh() {
        Core.shared.requestAsync(object: "TailscaleStatus", timeout: 10) { [weak self] resp in
            self?.answered(resp)
        }
    }

    /// `TailscaleStatusChanged` from this Mac's daemon.
    func update(_ payload: Any?) {
        guard let status = TailscaleStatus(json: payload) else { return }
        unavailable = nil
        set(status)
    }

    /// The app's config reloaded: notifications may have been turned on for a state still waiting.
    func configChanged() {
        if let status { notify(status) }
    }

    func signIn() {
        if let url = status?.authURL, TailscaleStatus.isAllowedWebURL(url) {
            NSWorkspace.shared.open(url)
            return
        }
        run("TailscaleLogin", busy: "Asking Tailscale for a sign-in link\u{2026}") { status in
            if let url = status.authURL, TailscaleStatus.isAllowedWebURL(url) {
                NSWorkspace.shared.open(url)
            }
        }
    }

    func signOut() {
        run("TailscaleLogout", busy: "Signing out\u{2026}")
    }

    private func run(_ request: Any, busy label: String, then: ((TailscaleStatus) -> Void)? = nil) {
        busy = label
        failure = nil
        // Reaching Tailscale's coordination server can take a while.
        Core.shared.requestAsync(object: request, timeout: 40) { [weak self] resp in
            guard let self else { return }
            busy = nil
            if let status = answered(resp) { then?(status) }
        }
    }

    @discardableResult
    private func answered(_ resp: Any?) -> TailscaleStatus? {
        guard let resp else {
            unavailable = "Thurm's daemon is not connected."
            return nil
        }
        if let error = (resp as? [String: Any])?["error"] as? String {
            // A daemon from before Tailscale doesn't know the request.
            if error.contains("does not know the request") {
                unavailable = "This Mac's session daemon is older than the app and can't serve over Tailscale "
                    + "until it is upgraded."
            } else {
                failure = error
            }
            return nil
        }
        guard let v = JSON.variant(resp), v.name == "TailscaleStatus",
              let status = TailscaleStatus(json: v.payload)
        else { return nil }
        unavailable = nil
        set(status)
        return status
    }

    private func set(_ new: TailscaleStatus) {
        guard new != status else { return }
        status = new
        notify(new)
    }

    /// Posts what needs the user: a sign-in, an admin's approval, or a stop on an error. Each
    /// once until the state changes.
    private func notify(_ s: TailscaleStatus) {
        guard notices.shouldPost(s, enabled: SessionManager.shared.config.notificationsEnabled) else { return }
        switch s.state {
        case "needs_login":
            let url = s.authURL.flatMap { TailscaleStatus.isAllowedWebURL($0) ? $0 : nil }
            Notifications.shared.post(id: "tailscale", title: "Sign in to Tailscale",
                                      body: "Thurm needs you to sign in before your devices can reach \(s.hostname) over the tailnet.",
                                      url: url)
        case "needs_machine_auth":
            Notifications.shared.post(id: "tailscale", title: "Approve \(s.hostname) in \(s.serverName)",
                                      body: "Your tailnet requires an admin to approve new devices.",
                                      url: s.hasCustomControl ? nil : URL(string: "https://login.tailscale.com/admin/machines"))
        default:
            Notifications.shared.post(id: "tailscale", title: "Tailscale stopped",
                                      body: s.error ?? "Thurm stopped serving over Tailscale.", url: nil)
        }
    }
}

/// Settings › Remotes › Tailscale: the Serve over Tailscale switch (`tailscale.enabled`), then
/// what the daemon reports: its state, address, account, and Sign In / Sign Out.
@MainActor
struct TailscaleRows: View {
    let item: SettingItem
    @ObservedObject var store: SettingsStore
    @ObservedObject private var service = TailscaleService.shared
    @Environment(\.settingsTheme) private var theme
    @State private var confirmingSignOut = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            SettingRow(item: item, store: store)
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
            if let reason = service.unavailable {
                insetDivider
                Text(reason)
                    .font(.system(size: 13))
                    .foregroundStyle(theme.secondaryText)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
            } else if let s = service.status {
                statusRows(s)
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
    }

    private var insetDivider: some View {
        ThemedHairline()
            .padding(.leading, 14)
    }

    @ViewBuilder private func statusRows(_ s: TailscaleStatus) -> some View {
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
                    if let detail = s.detail {
                        Text(detail)
                            .font(.system(size: 11.5))
                            .foregroundStyle(theme.secondaryText)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            }
            Spacer(minLength: 12)
            HStack(spacing: 8) {
                if let busy = service.busy {
                    ProgressView()
                        .controlSize(.small)
                    Text(busy)
                        .foregroundStyle(theme.secondaryText)
                } else {
                    buttons(s)
                }
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .alert("Sign out of Tailscale?", isPresented: $confirmingSignOut) {
            Button("Sign Out", role: .destructive) { service.signOut() }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("\(s.hostname) leaves your tailnet and your devices can no longer reach Thurm through it. "
                + "Turning it back on asks you to sign in again.")
        }

        if let address = s.dnsName, s.state == "running" {
            insetDivider
            keyValueRow("Address") {
                HStack(spacing: 8) {
                    Text(address)
                        .foregroundStyle(theme.primaryText)
                        .textSelection(.enabled)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Button {
                        PasteboardCache.shared.writeString(address)
                    } label: {
                        Image(systemName: "doc.on.doc")
                            .foregroundStyle(theme.secondaryText)
                    }
                    .buttonStyle(.borderless)
                    .help("Copy Tailscale Address")
                }
            }
        }
        if let account = s.account, s.state == "running" {
            insetDivider
            keyValueRow("Account") {
                Text(account).foregroundStyle(theme.primaryText)
            }
        }
        if s.hasCustomControl {
            insetDivider
            keyValueRow("Coordination server") {
                Text(s.controlURL).foregroundStyle(theme.primaryText)
            }
        }
        if s.https == "magic_dns_off" || s.https == "certs_off" {
            insetDivider
            HStack(spacing: 12) {
                Text(s.https == "magic_dns_off"
                     ? "Turn on MagicDNS on \(s.serverName) so the phone can reach this Mac by name."
                     : "Turn on HTTPS certificates on \(s.serverName) so the phone can connect securely.")
                    .font(.system(size: 13))
                    .foregroundStyle(theme.primaryText)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 12)
                if !s.hasCustomControl {
                    Button("Open DNS Settings") {
                        NSWorkspace.shared.open(URL(string: "https://login.tailscale.com/admin/dns")!)
                    }
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
        }
        ForEach(s.nodeURLs, id: \.self) { url in
            insetDivider
            keyValueRow("Plain address") {
                Text(url).foregroundStyle(theme.primaryText).textSelection(.enabled)
            }
        }
        ForEach(s.hostURLs, id: \.self) { url in
            insetDivider
            keyValueRow("Through this Mac's Tailscale") {
                Text(url).foregroundStyle(theme.primaryText).textSelection(.enabled)
            }
        }
        if let sock = s.serveSocket {
            insetDivider
            keyValueRow("For tailscale serve") {
                Text("tailscale serve --bg unix:\(sock)")
                    .font(.system(.caption, design: .monospaced))
                    .foregroundStyle(theme.primaryText)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(theme.controlFill, in: RoundedRectangle(cornerRadius: 5, style: .continuous))
                    .textSelection(.enabled)
            }
        }
    }

    private func keyValueRow<Content: View>(_ label: String, @ViewBuilder value: () -> Content) -> some View {
        HStack(spacing: 12) {
            Text(label)
                .font(.system(size: 13))
                .foregroundStyle(theme.secondaryText)
            Spacer(minLength: 12)
            value()
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }

    private func statusDotColor(_ s: TailscaleStatus) -> Color {
        switch s.state {
        case "running": return s.https == "ready" ? theme.success : theme.warning
        case "starting", "needs_login", "needs_machine_auth": return theme.warning
        case "error": return theme.danger
        default: return theme.tertiaryText
        }
    }

    @ViewBuilder private func buttons(_ s: TailscaleStatus) -> some View {
        switch s.state {
        case "needs_login":
            Button(s.authURL == nil ? "Sign In\u{2026}" : "Open Sign-In Page") { service.signIn() }
                .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
        case "needs_machine_auth":
            if !s.hasCustomControl {
                Button("Open Machines") {
                    NSWorkspace.shared.open(URL(string: "https://login.tailscale.com/admin/machines")!)
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            }
        default:
            EmptyView()
        }
        if s.canSignOut {
            Button("Sign Out\u{2026}") { confirmingSignOut = true }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
        }
    }
}
