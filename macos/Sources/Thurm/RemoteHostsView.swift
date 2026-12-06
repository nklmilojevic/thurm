import AppKit
import SwiftUI

/// Settings › Remotes: Remote Hosts card with below-card "Add Host…" pill.
@MainActor
struct RemoteHostRows: View {
    let item: SettingItem
    @ObservedObject var store: SettingsStore
    @ObservedObject private var remotes = RemoteHosts.shared
    @Environment(\.settingsTheme) private var theme

    private var hosts: [RemoteHostEntry] { RemoteHostEntry.entries(item.value) }
    private var readOnly: Bool { store.doc?.configReadOnly == true }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            SettingsCard {
                if item.isOverridden {
                    OverlayHostsNote(item: item, store: store)
                        .padding(.horizontal, 14)
                        .padding(.vertical, 10)
                    ThemedHairline()
                        .padding(.leading, 14)
                }
                if hosts.isEmpty {
                    HStack(spacing: 12) {
                        Text("No remote hosts configured yet. Add Host\u{2026} connects over SSH or Tailscale.")
                            .font(.system(size: 13))
                            .foregroundStyle(theme.secondaryText)
                        Spacer(minLength: 8)
                        if !store.query.isEmpty {
                            Button {
                                store.selectSearchResult(item)
                            } label: {
                                Image(systemName: "arrow.right.circle")
                                    .foregroundStyle(theme.accent)
                            }
                            .buttonStyle(.plain)
                            .help("Show in \(store.doc?.label(ofSection: item.section) ?? item.section)")
                        }
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 12)
                    .frame(minHeight: 40, alignment: .leading)
                    .contentShape(Rectangle())
                    .onTapGesture {
                        if !store.query.isEmpty {
                            store.selectSearchResult(item)
                        }
                    }
                } else {
                    ForEach(Array(hosts.enumerated()), id: \.element.id) { index, host in
                        if index > 0 {
                            ThemedHairline()
                                .padding(.leading, 14)
                        }
                        HostRow(host: host, remotes: remotes)
                            .padding(.horizontal, 14)
                            .padding(.vertical, 10)
                            .contentShape(Rectangle())
                            .onTapGesture {
                                if !store.query.isEmpty {
                                    store.selectSearchResult(item)
                                }
                            }
                    }
                }
            }
            .settingSpotlight(isSpotlit: store.spotlightKey == item.key, theme: theme)

            HStack(spacing: 12) {
                if readOnly && !item.isOverridden {
                    Text("config.toml is managed by another tool; added hosts are saved to settings.toml.")
                        .font(.system(size: 11.5))
                        .foregroundStyle(theme.secondaryText)
                }
                Spacer()
                Button("Add Host\u{2026}") { remotes.sheet = .add }
                    .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
            }
        }
    }
}

/// Two-column Remotes card for pairing iOS devices and quick Tailscale / config access.
@MainActor
struct ConnectOtherDevicesCard: View {
    @ObservedObject var store: SettingsStore
    @ObservedObject private var remotes = RemoteHosts.shared
    @ObservedObject private var tailscale = TailscaleService.shared
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Connect Other Devices")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(theme.primaryText)
                .padding(.leading, 4)

            SettingsCard {
                HStack(alignment: .center, spacing: 0) {
                    VStack(spacing: 8) {
                        Image(systemName: "iphone.and.ipad")
                            .font(.system(size: 24, weight: .regular))
                            .foregroundStyle(theme.secondaryText)
                            .frame(height: 28)
                        Text("Use on iPhone & iPad")
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(theme.primaryText)
                        Text("Access panes and push alerts on iOS.")
                            .font(.system(size: 11.5))
                            .foregroundStyle(theme.secondaryText)
                            .multilineTextAlignment(.center)
                            .lineLimit(2)
                        Button("Pair iPhone\u{2026}") {
                            remotes.sheet = .pairPhone
                        }
                        .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
                        .padding(.top, 2)
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.horizontal, 16)
                    .padding(.vertical, 16)

                    Rectangle()
                        .fill(theme.rowDivider)
                        .frame(width: 1)

                    VStack(spacing: 8) {
                        Image(systemName: "network")
                            .font(.system(size: 24, weight: .regular))
                            .foregroundStyle(theme.secondaryText)
                            .frame(height: 28)
                        Text("Remote & Tailscale")
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(theme.primaryText)
                        tailscaleSummary
                        tailscaleActionButton
                            .padding(.top, 2)
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.horizontal, 16)
                    .padding(.vertical, 16)
                }
                .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    @ViewBuilder
    private var tailscaleSummary: some View {
        if let s = tailscale.status {
            HStack(spacing: 5) {
                Circle()
                    .fill(tailscaleDotColor(s))
                    .frame(width: 6.5, height: 6.5)
                Text(s.label)
                    .font(.system(size: 11.5))
                    .foregroundStyle(theme.secondaryText)
                    .lineLimit(1)
            }
        } else if let unavailable = tailscale.unavailable, !unavailable.isEmpty {
            Text(unavailable)
                .font(.system(size: 11.5))
                .foregroundStyle(theme.secondaryText)
                .multilineTextAlignment(.center)
                .lineLimit(2)
        } else {
            Text("Serve or reach daemons over SSH & Tailscale.")
                .font(.system(size: 11.5))
                .foregroundStyle(theme.secondaryText)
                .multilineTextAlignment(.center)
                .lineLimit(2)
        }
    }

    @ViewBuilder
    private var tailscaleActionButton: some View {
        if let s = tailscale.status, s.state == "needs_login" {
            Button(s.authURL == nil ? "Sign In\u{2026}" : "Open Sign-In\u{2026}") {
                tailscale.signIn()
            }
            .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
        } else {
            Button("Open settings.toml") {
                store.openOverlay()
            }
            .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
        }
    }

    private func tailscaleDotColor(_ s: TailscaleStatus) -> Color {
        switch s.state {
        case "running": return s.https == "ready" ? theme.success : theme.warning
        case "starting", "needs_login", "needs_machine_auth": return theme.warning
        case "error": return theme.danger
        default: return theme.tertiaryText
        }
    }
}

extension View {
    /// The Add Host and host details sheets of Settings › Remotes.
    func remoteHostSheets(store: SettingsStore) -> some View {
        modifier(RemoteHostSheets(store: store))
    }
}

private struct RemoteHostSheets: ViewModifier {
    @ObservedObject var store: SettingsStore
    @ObservedObject private var remotes = RemoteHosts.shared

    func body(content: Content) -> some View {
        content.sheet(item: $remotes.sheet) { sheet in
            Group {
                switch sheet {
                case .add: AddHostSheet(store: store, remotes: remotes)
                case .details(let host): HostDetails(name: host, store: store, remotes: remotes)
                case .pairPhone: PairPhoneSheet(remotes: remotes)
                }
            }
            .environment(\.settingsTheme, store.theme)
            .preferredColorScheme(store.theme.colorScheme)
        }
    }
}

/// settings.toml sets `remote`, which replaces config.toml's hosts; edits here go there too.
private struct OverlayHostsNote: View {
    let item: SettingItem
    let store: SettingsStore
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "info.circle")
                .foregroundStyle(theme.info)
            Text("These hosts are in settings.toml, in place of config.toml's: Reset to go back to those.")
                .font(.callout)
                .foregroundStyle(theme.primaryText)
            Spacer(minLength: 8)
            Button("Edit in settings.toml\u{2026}") { store.editTable(item) }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            ResetSlot(item: item, store: store)
        }
    }
}

@MainActor
private struct HostRow: View {
    let host: RemoteHostEntry
    @ObservedObject var remotes: RemoteHosts
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        HStack(spacing: 12) {
            HStack(spacing: 10) {
                Image(systemName: RemoteIcon.symbol(for: host.icon))
                    .font(.system(size: 13.5, weight: .medium))
                    .foregroundStyle(theme.secondaryText)
                    .frame(width: 28, height: 28)
                    .background(
                        RoundedRectangle(cornerRadius: 7, style: .continuous)
                            .fill(theme.controlFill)
                    )
                VStack(alignment: .leading, spacing: 2) {
                    Text(host.name)
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(theme.primaryText)
                    let subtitle = host.target.isEmpty ? (host.tailnet ?? "") : host.target
                    if !subtitle.isEmpty {
                        Text(subtitle)
                            .font(.system(size: 11.5))
                            .foregroundStyle(theme.secondaryText)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                }
            }
            Spacer(minLength: 12)
            HStack(spacing: 10) {
                HStack(spacing: 6) {
                    StatusDot(host: host.name)
                    Text(RemoteHostState.label(host.name, busy: remotes.busy[host.name]))
                        .font(.system(size: 12.5))
                        .foregroundStyle(theme.secondaryText)
                }
                Button {
                    remotes.showDetails(host.name)
                } label: {
                    Image(systemName: "info.circle")
                        .font(.system(size: 15, weight: .regular))
                        .foregroundStyle(theme.secondaryText)
                        .frame(width: 24, height: 24)
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .help("Host details\u{2026}")
                .accessibilityLabel("Details for \(host.name)")
            }
        }
        .frame(minHeight: 36)
    }
}

/// How a host's tunnel state reads, and its color.
@MainActor
private enum RemoteHostState {
    static func label(_ host: HostId, busy: String?) -> String {
        if let busy { return busy }
        let label = Remotes.shared.phaseLabel(host)
        return label.prefix(1).uppercased() + label.dropFirst()
    }

    static func color(_ host: HostId, theme: SettingsTheme) -> Color {
        if Core.shared.isConnected(host) { return theme.success }
        switch Remotes.shared.statuses[host]?.phase {
        case "needs_attention", "upgrade_needed", "not_installed": return theme.warning
        case "disabled", "stopped": return theme.tertiaryText
        default: return theme.info
        }
    }
}

@MainActor
private struct StatusDot: View {
    let host: HostId
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        Circle()
            .fill(RemoteHostState.color(host, theme: theme))
            .frame(width: 8, height: 8)
    }
}

/// One host: its state, settings, the checks of `thurm remote doctor` with their fixes, and
/// Remove Host….
@MainActor
private struct HostDetails: View {
    let name: HostId
    @ObservedObject var store: SettingsStore
    @ObservedObject var remotes: RemoteHosts
    @Environment(\.settingsTheme) private var theme
    @State private var target = ""
    @State private var tailnet = ""
    @State private var failure: String?
    @State private var confirmingRemove = false
    @FocusState private var targetFocused: Bool
    @FocusState private var tailnetFocused: Bool

    private var host: RemoteHostEntry? {
        RemoteHostEntry.entries(store.setting("remote")?.value).first { $0.name == name }
    }
    private var status: RemoteStatus? { Remotes.shared.statuses[name] }
    private var wireguardProfileNames: [String] {
        var names = (store.doc?.wireguardProfiles ?? []).map(\.name)
        if let active = host?.wireguard, !active.isEmpty, !names.contains(active) {
            names.append(active)
        }
        return names
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                StatusDot(host: name)
                Image(systemName: RemoteIcon.symbol(for: host?.icon))
                    .font(.system(size: 20, weight: .medium))
                    .foregroundStyle(theme.secondaryText)
                    .frame(width: 26)
                VStack(alignment: .leading, spacing: 2) {
                    Text(name)
                        .font(.title2.weight(.semibold))
                        .foregroundStyle(theme.primaryText)
                    Text(RemoteHostState.label(name, busy: remotes.busy[name]))
                        .foregroundStyle(theme.secondaryText)
                }
                Spacer()
            }
            .padding(.horizontal, 20)
            .padding(.top, 16)
            .padding(.bottom, 12)
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    if let message = status?.message, !message.isEmpty {
                        SettingsCard(padding: 12) {
                            Text(message)
                                .font(.callout)
                                .foregroundStyle(theme.primaryText)
                                .textSelection(.enabled)
                        }
                    }
                    if let host {
                        detailSection("Icon") {
                            SettingsCard(padding: 12) {
                                RemoteIconPicker(selected: host.icon) { save("icon", $0) }
                            }
                        }
                        detailSection("Connection") {
                            SettingsCard {
                                detailRow("Connect") {
                                    Toggle("", isOn: Binding(
                                        get: { host.enabled },
                                        set: { save("enabled", $0) }
                                    ))
                                    .labelsHidden()
                                    .toggleStyle(.switch)
                                    .help("Off: Thurm keeps the host but doesn't connect to it.")
                                }
                                ThemedHairline()
                                detailRow("SSH target") {
                                    TextField(
                                        "",
                                        text: $target,
                                        prompt: Text(host.tailnet == nil ? "me@devbox" : "None (to install and check)")
                                            .foregroundColor(theme.tertiaryText)
                                    )
                                    .textFieldStyle(.plain)
                                    .foregroundStyle(theme.primaryText)
                                    .padding(.horizontal, 9)
                                    .padding(.vertical, 5)
                                    .frame(width: 260)
                                    .background(
                                        RoundedRectangle(cornerRadius: 7, style: .continuous)
                                            .fill(theme.inputBackground)
                                    )
                                    .overlay(
                                        RoundedRectangle(cornerRadius: 7, style: .continuous)
                                            .strokeBorder(targetFocused ? theme.accent : theme.inputBorder, lineWidth: targetFocused ? 1.5 : 1)
                                    )
                                    .focused($targetFocused)
                                    .onSubmit(saveTarget)
                                    .onChange(of: targetFocused) { _, focused in
                                        if !focused { saveTarget() }
                                    }
                                }
                                if host.tailnet != nil {
                                    ThemedHairline()
                                    detailRow("Tailscale address") {
                                        TextField(
                                            "",
                                            text: $tailnet,
                                            prompt: Text("wss://bastion.tail1234.ts.net")
                                                .foregroundColor(theme.tertiaryText)
                                        )
                                        .textFieldStyle(.plain)
                                        .foregroundStyle(theme.primaryText)
                                        .padding(.horizontal, 9)
                                        .padding(.vertical, 5)
                                        .frame(width: 260)
                                        .background(
                                            RoundedRectangle(cornerRadius: 7, style: .continuous)
                                                .fill(theme.inputBackground)
                                        )
                                        .overlay(
                                            RoundedRectangle(cornerRadius: 7, style: .continuous)
                                                .strokeBorder(tailnetFocused ? theme.accent : theme.inputBorder, lineWidth: tailnetFocused ? 1.5 : 1)
                                        )
                                        .focused($tailnetFocused)
                                        .onSubmit(saveTailnet)
                                        .onChange(of: tailnetFocused) { _, focused in
                                            if !focused { saveTailnet() }
                                        }
                                    }
                                    ThemedHairline()
                                    detailRow("Over") {
                                        Text(status?.transportLabel ?? "Tailscale")
                                            .foregroundStyle(theme.secondaryText)
                                    }
                                } else {
                                    ThemedHairline()
                                    detailRow("WireGuard tunnel") {
                                        let profiles = wireguardProfileNames
                                        ThemedPopupPicker(
                                            title: host.wireguard ?? "None",
                                            isMuted: host.wireguard == nil
                                        ) {
                                            Picker("", selection: Binding(
                                                get: { host.wireguard ?? "" },
                                                set: { selected in
                                                    if selected != (host.wireguard ?? "") {
                                                        save("wireguard", selected)
                                                    }
                                                }
                                            )) {
                                                Text("None").tag("")
                                                if !profiles.isEmpty {
                                                    Divider()
                                                    ForEach(profiles, id: \.self) { wgName in
                                                        Text(wgName).tag(wgName)
                                                    }
                                                }
                                            }
                                            .pickerStyle(.inline)
                                            .labelsHidden()
                                        }
                                        .disabled(profiles.isEmpty && host.wireguard == nil)
                                        .help(profiles.isEmpty && host.wireguard == nil
                                            ? "Add a tunnel in Settings › Remotes › WireGuard to route SSH over WireGuard."
                                            : "Route SSH connections to this host through a configured WireGuard tunnel.")
                                    }
                                    if host.wireguard != nil || status?.transport == "wireguard" {
                                        ThemedHairline()
                                        detailRow("Over") {
                                            Text(host.wireguard != nil ? "WireGuard" : (status?.transportLabel ?? "WireGuard"))
                                                .foregroundStyle(theme.secondaryText)
                                        }
                                    }
                                }
                                ThemedHairline()
                                detailRow("Clipboard reads") {
                                    ThemedPopupPicker(title: clipboardLabel(host.clipboardRead)) {
                                        Picker("", selection: Binding(
                                            get: { host.clipboardRead },
                                            set: { save("clipboard_read", $0) }
                                        )) {
                                            Text("Ask every time").tag("ask")
                                            Text("Always allow").tag("always")
                                            Text("Never").tag("never")
                                        }
                                        .pickerStyle(.inline)
                                        .labelsHidden()
                                    }
                                    .help("Whether programs on this host may read this Mac's clipboard (OSC 52).")
                                }
                                ThemedHairline()
                                detailRow("Open localhost links through a forward") {
                                    Toggle("", isOn: Binding(
                                        get: { host.forwardLinks },
                                        set: { save("forward_links", $0) }
                                    ))
                                    .labelsHidden()
                                    .toggleStyle(.switch)
                                    .help("Cmd-click on a localhost link in this host's panes opens that port of the host "
                                        + "on this Mac. Off: it opens this Mac's own port.")
                                }
                            }
                        }
                    }
                    detailSection("Forwards") {
                        let open = Remotes.shared.forwards.filter { $0.host == name }
                        SettingsCard {
                            if open.isEmpty {
                                Text("None. Cmd-click a localhost link in a pane of \(name), or use Forward Port\u{2026}.")
                                    .foregroundStyle(theme.secondaryText)
                                    .padding(.horizontal, 14)
                                    .padding(.vertical, 11)
                            } else {
                                ForEach(Array(open.enumerated()), id: \.element.id) { idx, f in
                                    if idx > 0 { ThemedHairline() }
                                    HStack(spacing: 10) {
                                        VStack(alignment: .leading, spacing: 2) {
                                            Text(ForwardText.toast(host: name, remotePort: f.remotePort, localPort: f.localPort))
                                                .font(.system(.body, design: .monospaced))
                                                .foregroundStyle(theme.primaryText)
                                            if let carried = ForwardText.connections(f.connections) {
                                                Text(carried)
                                                    .font(.caption)
                                                    .foregroundStyle(theme.secondaryText)
                                            }
                                        }
                                        Spacer(minLength: 8)
                                        Button("Open") { SessionManager.openForwardLink(f) }
                                            .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                                            .help(f.url)
                                        Button("Copy Link") { SessionManager.copyForwardLink(f) }
                                            .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                                        Button("Close") {
                                            SessionManager.closeForward(f.id)
                                        }
                                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                                    }
                                    .padding(.horizontal, 14)
                                    .padding(.vertical, 10)
                                }
                            }
                        }
                    }
                    if let status, status.remoteBuild != nil || status.os != nil {
                        detailSection("Host") {
                            SettingsCard {
                                if let build = status.remoteBuild {
                                    detailRow("Build") {
                                        Text(build)
                                            .font(.system(.body, design: .monospaced))
                                            .foregroundStyle(theme.primaryText)
                                            .textSelection(.enabled)
                                    }
                                }
                                if let os = status.os {
                                    if status.remoteBuild != nil { ThemedHairline() }
                                    detailRow("Platform") {
                                        Text([os, status.arch].compactMap { $0 }.joined(separator: " "))
                                            .foregroundStyle(theme.secondaryText)
                                    }
                                }
                            }
                        }
                    }
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            Text("Checks")
                                .font(.system(size: 13, weight: .semibold))
                                .foregroundStyle(theme.primaryText)
                            Spacer()
                            if remotes.checking.contains(name) {
                                ProgressView()
                                    .controlSize(.small)
                            }
                        }
                        .padding(.leading, 4)
                        SettingsCard(padding: 12) {
                            checks
                        }
                    }
                }
                .padding(.horizontal, 20)
                .padding(.bottom, 16)
            }
            ThemedHairline()
            HStack {
                Button("Remove Host\u{2026}", role: .destructive) { confirmingRemove = true }
                    .buttonStyle(ThemedActionButtonStyle(variant: .destructive))
                    .disabled(host == nil)
                Spacer()
                Button("Reconnect") { remotes.retry(name) }
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                    .disabled(remotes.busy[name] != nil)
                Button("Check Again") { remotes.recheck(name) }
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                    .disabled(remotes.checking.contains(name) || remotes.fixing[name] != nil)
                Button("Done") { remotes.sheet = nil }
                    .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                    .keyboardShortcut(.defaultAction)
            }
            .padding(16)
        }
        .background(theme.windowBackground)
        .frame(width: 620, height: 640)
        .onAppear {
            target = host?.target ?? ""
            tailnet = host?.tailnet ?? ""
        }
        .onChange(of: host?.target) { _, new in target = new ?? "" }
        .onChange(of: host?.tailnet) { _, new in tailnet = new ?? "" }
        .alert("Remove \(name)?", isPresented: $confirmingRemove) {
            Button("Remove", role: .destructive) {
                remotes.remove(name) { failure = $0 }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("Thurm stops connecting to it. Its daemon and panes keep running there.")
        }
        .alert("The host was not changed", isPresented: Binding(
            get: { failure != nil },
            set: { if !$0 { failure = nil } }
        )) {
            Button("OK") {}
        } message: {
            Text(failure ?? "")
        }
    }

    private func detailSection<Content: View>(_ title: String, @ViewBuilder content: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title)
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(theme.primaryText)
                .padding(.leading, 4)
            content()
        }
    }

    private func clipboardLabel(_ value: String) -> String {
        switch value {
        case "ask": return "Ask every time"
        case "always": return "Always allow"
        case "never": return "Never"
        default: return SettingText.optionTitle(value)
        }
    }

    private func detailRow<Content: View>(_ label: String, @ViewBuilder control: () -> Content) -> some View {
        HStack(spacing: 12) {
            Text(label)
                .font(.callout)
                .foregroundStyle(theme.primaryText)
            Spacer(minLength: 12)
            control()
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }

    @ViewBuilder private var checks: some View {
        let report = remotes.reports[name]
        if let host, host.target.isEmpty {
            Text("Checks and installing need ssh: give \(name) an SSH target above.")
                .foregroundStyle(theme.secondaryText)
        } else if let error = report?["error"] as? String {
            CheckRow(host: name, check: ["id": "ssh", "title": "ssh", "state": "fail", "detail": error],
                     remotes: remotes)
        } else if let list = report?["checks"] as? [[String: Any]] {
            VStack(alignment: .leading, spacing: 8) {
                ForEach(Array(list.enumerated()), id: \.offset) { idx, check in
                    if idx > 0 { ThemedHairline() }
                    CheckRow(host: name, check: check, remotes: remotes)
                }
            }
        } else {
            Text(remotes.checking.contains(name) ? "Checking \(name)\u{2026}" : "Not checked yet.")
                .foregroundStyle(theme.secondaryText)
        }
    }

    private func save(_ key: String, _ value: Any) {
        remotes.set(name, key, value) { failure = $0 }
    }

    /// Empty only for a host reached over Tailscale: it has no ssh target then.
    private func saveTarget() {
        let trimmed = target.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let host, trimmed != host.target else { return }
        guard !trimmed.isEmpty || host.tailnet != nil else {
            NSSound.beep()
            target = host.target
            return
        }
        save("host", trimmed)
    }

    /// A tailnet host's address, changed (a new name, or where it serves). Removing it is
    /// removing the host and adding it again over ssh.
    private func saveTailnet() {
        let trimmed = tailnet.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let host, let current = host.tailnet, trimmed != current else { return }
        guard !trimmed.isEmpty else {
            NSSound.beep()
            tailnet = current
            return
        }
        save("tailnet", trimmed)
    }
}

/// Grid of selectable icons for a remote host.
private struct RemoteIconPicker: View {
    let selected: String?
    let onSelect: (String) -> Void
    @Environment(\.settingsTheme) private var theme

    private static let columns = Array(repeating: GridItem(.flexible(), spacing: 8), count: 6)

    private var activePreset: String? { RemoteIcon.presetId(for: selected) }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            LazyVGrid(columns: Self.columns, spacing: 8) {
                ForEach(RemoteIcon.presets) { preset in
                    let isSelected = activePreset == preset.id
                    Button {
                        if !isSelected { onSelect(preset.id) }
                    } label: {
                        VStack(spacing: 4) {
                            Image(systemName: preset.symbol)
                                .font(.system(size: 16, weight: .regular))
                                .frame(height: 20)
                            Text(preset.label)
                                .font(.caption2)
                                .lineLimit(1)
                                .truncationMode(.tail)
                        }
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 7)
                        .padding(.horizontal, 4)
                        .foregroundStyle(isSelected ? theme.accentOnSoft : theme.primaryText)
                        .background(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .fill(isSelected ? theme.accentSoft : theme.controlFill)
                        )
                        .overlay(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .strokeBorder(isSelected ? theme.accent : theme.cardBorder, lineWidth: isSelected ? 1.5 : 0.75)
                        )
                        .contentShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                    }
                    .buttonStyle(.plain)
                    .help(preset.label)
                    .accessibilityLabel(preset.label)
                    .accessibilityAddTraits(isSelected ? .isSelected : [])
                }
            }
            if activePreset == nil, let custom = selected {
                HStack(spacing: 6) {
                    Image(systemName: RemoteIcon.symbol(for: custom))
                        .foregroundStyle(theme.secondaryText)
                    Text("Custom icon from config: \(custom)")
                        .font(.caption)
                        .foregroundStyle(theme.secondaryText)
                }
            }
        }
        .padding(.vertical, 2)
    }
}

/// One check of `doctor`: its state, what it found, and its fix.
@MainActor
private struct CheckRow: View {
    let host: HostId
    let check: [String: Any]
    @ObservedObject var remotes: RemoteHosts
    @Environment(\.settingsTheme) private var theme

    private var id: String { jsonString(check["id"]) ?? "" }
    private var title: String { jsonString(check["title"]) ?? id }
    private var state: String { jsonString(check["state"]) ?? "skip" }
    private var fix: [String: Any]? { check["fix"] as? [String: Any] }
    private var terminal: String? { jsonString(check["terminal"]) }

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Image(systemName: symbol)
                .foregroundStyle(color)
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                    .foregroundStyle(state == "skip" ? theme.secondaryText : theme.primaryText)
                if let detail = jsonString(check["detail"]), !detail.isEmpty {
                    Text(detail)
                        .font(.caption)
                        .foregroundStyle(theme.secondaryText)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: 8)
            buttons
        }
    }

    @ViewBuilder private var buttons: some View {
        if remotes.fixing[host] == id {
            Button("Fixing\u{2026}") {}
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                .disabled(true)
        } else if state == "fail" || state == "warn" {
            if let fix, let label = jsonString(fix["label"]) {
                Button(label) {
                    remotes.runFix(host, id: id, title: title, confirm: jsonString(fix["confirm"]),
                                   terminal: terminal)
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                .disabled(remotes.fixing[host] != nil)
            }
            if let terminal {
                Button(fix == nil ? "Run in a Tab\u{2026}" : "In a Tab\u{2026}") {
                    remotes.runInTab(host, script: terminal, title: title)
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            }
        }
    }

    private var symbol: String {
        switch state {
        case "ok": return "checkmark.circle.fill"
        case "warn": return "exclamationmark.triangle.fill"
        case "fail": return "xmark.circle.fill"
        default: return "minus.circle"
        }
    }

    private var color: Color {
        switch state {
        case "ok": return theme.success
        case "warn": return theme.warning
        case "fail": return theme.danger
        default: return theme.secondaryText
        }
    }
}

/// The name Add Host… gives a host whose name is left empty: the first label of its address's
/// host (devbox for me@devbox.example.org), as a `[[remote]]` name allows.
enum HostNameSuggestion {
    static func from(_ address: String) -> String {
        var host = Substring(address.trimmingCharacters(in: .whitespacesAndNewlines))
        if let scheme = host.range(of: "://") { host = host[scheme.upperBound...] }
        if let at = host.lastIndex(of: "@") { host = host[host.index(after: at)...] }
        let authority = host.split(whereSeparator: { ":/[]".contains($0) }).first ?? ""
        // An IPv4 address whole (10-50-0-24), a name by its first label.
        let label = authority.allSatisfy({ $0.isNumber || $0 == "." })
            ? Substring(authority.replacingOccurrences(of: ".", with: "-"))
            : authority.split(separator: ".").first ?? ""
        let allowed = label.filter { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-" || $0 == "_") }
        let name = String(allowed.prefix(32))
        return name == "local" ? "" : name
    }
}

/// Add Host…: a name and one address, read as `thurm remote add` reads it. user@host, an ssh
/// Host alias or ssh://… connects with ssh; a *.ts.net name, or a wss:// or ws:// address,
/// reaches the host's daemon over the tailnet. The host is saved once it answers there.
@MainActor
private struct AddHostSheet: View {
    @ObservedObject var store: SettingsStore
    @ObservedObject var remotes: RemoteHosts
    @Environment(\.settingsTheme) private var theme
    @State private var name = ""
    @State private var address = ""
    @State private var selectedWireGuard = ""
    @State private var failure: String?
    @State private var failureDetail: String?
    @State private var connecting = false

    private var trimmedAddress: String { address.trimmingCharacters(in: .whitespacesAndNewlines) }
    /// The name typed, else one made from the address (devbox for me@devbox.example.org).
    private var effectiveName: String {
        let typed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        return typed.isEmpty ? HostNameSuggestion.from(trimmedAddress) : typed
    }
    private var wireguardProfiles: [WireGuardProfileEntry] {
        store.doc?.wireguardProfiles ?? []
    }
    private var showWireGuardPicker: Bool {
        !wireguardProfiles.isEmpty && !WireGuardProfileRules.isTailnetAddress(trimmedAddress)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Add a Host")
                .font(.headline)
                .foregroundStyle(theme.primaryText)
            Text("The address says how Thurm connects. user@host, an SSH Host alias or ssh://user@host:port "
                + "connect with the system ssh: the host needs a key that works without a prompt (an agent is "
                + "fine). A name ending in .ts.net, or a wss:// or ws://address:port address, reaches Thurm on the "
                + "host over your tailnet (thurm tailscale on there), with no ssh.")
                .font(.callout)
                .foregroundStyle(theme.secondaryText)
                .fixedSize(horizontal: false, vertical: true)
            SettingsCard(padding: 12) {
                VStack(alignment: .leading, spacing: 10) {
                    HStack(spacing: 12) {
                        Text("Address")
                            .font(.callout.weight(.medium))
                            .foregroundStyle(theme.primaryText)
                            .frame(width: 68, alignment: .leading)
                        ThemedInputField(
                            placeholder: "me@devbox, or bastion.tail1234.ts.net",
                            text: $address
                        )
                    }
                    ThemedHairline()
                    HStack(spacing: 12) {
                        Text("Name")
                            .font(.callout.weight(.medium))
                            .foregroundStyle(theme.primaryText)
                            .frame(width: 68, alignment: .leading)
                        ThemedInputField(
                            placeholder: HostNameSuggestion.from(trimmedAddress).isEmpty
                                ? "devbox"
                                : HostNameSuggestion.from(trimmedAddress),
                            text: $name
                        )
                    }
                    if showWireGuardPicker {
                        ThemedHairline()
                        HStack(spacing: 12) {
                            Text("WireGuard")
                                .font(.callout.weight(.medium))
                                .foregroundStyle(theme.primaryText)
                                .frame(width: 68, alignment: .leading)
                            Spacer(minLength: 0)
                            ThemedPopupPicker(
                                title: selectedWireGuard.isEmpty ? "None" : selectedWireGuard,
                                isMuted: selectedWireGuard.isEmpty
                            ) {
                                Picker("", selection: $selectedWireGuard) {
                                    Text("None").tag("")
                                    Divider()
                                    ForEach(wireguardProfiles) { profile in
                                        Text(profile.name).tag(profile.name)
                                    }
                                }
                                .pickerStyle(.inline)
                                .labelsHidden()
                            }
                            .help("Route SSH connections to this host through a configured WireGuard tunnel.")
                        }
                    }
                }
            }
            .disabled(connecting)
            if let failure {
                Label {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(failure)
                            .foregroundStyle(theme.primaryText)
                            .fixedSize(horizontal: false, vertical: true)
                        if let failureDetail {
                            Text(failureDetail)
                                .font(.caption)
                                .foregroundStyle(theme.secondaryText)
                                .lineLimit(4)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                    .textSelection(.enabled)
                } icon: {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(theme.warningOnSoft)
                }
                .font(.callout)
            }
            HStack(spacing: 8) {
                if connecting {
                    ProgressView()
                        .controlSize(.small)
                    Text("Connecting to \(trimmedAddress)\u{2026}")
                        .foregroundStyle(theme.secondaryText)
                }
                Spacer()
                Button("Cancel") { remotes.sheet = nil }
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                    .keyboardShortcut(.cancelAction)
                Button("Add", action: add)
                    .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                    .keyboardShortcut(.defaultAction)
                    .disabled(connecting || effectiveName.isEmpty || trimmedAddress.isEmpty)
            }
        }
        .padding(20)
        .frame(width: 480)
        .background(theme.windowBackground)
        .onChange(of: trimmedAddress) { _, next in
            if WireGuardProfileRules.isTailnetAddress(next), !selectedWireGuard.isEmpty {
                selectedWireGuard = ""
            }
        }
    }

    private func add() {
        let name = effectiveName
        let wg: String? = (showWireGuardPicker && !selectedWireGuard.isEmpty) ? selectedWireGuard : nil
        connecting = true
        failure = nil
        failureDetail = nil
        remotes.add(name: name, address: trimmedAddress, wireguard: wg) { error, detail in
            connecting = false
            if let error {
                failure = error
                failureDetail = detail
            } else {
                remotes.showDetails(name)
            }
        }
    }
}
