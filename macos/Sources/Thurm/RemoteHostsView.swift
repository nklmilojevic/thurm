import AppKit
import SwiftUI

/// Settings › Remotes: Remote Hosts card with integrated "Add Host…" action.
@MainActor
struct RemoteHostRows: View {
    let item: SettingItem
    @ObservedObject var store: SettingsStore
    @ObservedObject private var remotes = RemoteHosts.shared
    @Environment(\.settingsTheme) private var theme

    private var hosts: [RemoteHostEntry] { RemoteHostEntry.entries(item.value) }
    private var readOnly: Bool { store.doc?.configReadOnly == true }
    private var showReadOnlyNote: Bool { readOnly && !item.isOverridden }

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
                        Text("No remote hosts configured yet. Connect over SSH or Tailscale.")
                            .font(.system(size: 13))
                            .foregroundStyle(theme.secondaryText)
                            .fixedSize(horizontal: false, vertical: true)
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
                        if !showReadOnlyNote {
                            Button("Add Host\u{2026}") { remotes.sheet = .add }
                                .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
                        }
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 12)
                    .frame(minHeight: 44, alignment: .leading)
                    .contentShape(Rectangle())
                    .onTapGesture {
                        if !store.query.isEmpty {
                            store.selectSearchResult(item)
                        }
                    }

                    if showReadOnlyNote {
                        ThemedHairline()
                            .padding(.leading, 14)
                        cardFooterRow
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

                    ThemedHairline()
                        .padding(.leading, 14)
                    cardFooterRow
                }
            }
            .settingSpotlight(isSpotlit: store.spotlightKey == item.key, theme: theme)

            if !remotes.pendingHostBookAdoptions.isEmpty {
                SyncedHostAdoptionSection(
                    candidates: remotes.pendingHostBookAdoptions,
                    existingHosts: hosts,
                    remotes: remotes
                )
            }
        }
        .onAppear {
            if Core.shared.isConnected, Core.shared.hasCapability(localHost, "host-book-sync") {
                remotes.refreshHostBook(syncFromConfig: false)
            }
        }
    }

    private var cardFooterRow: some View {
        HStack(spacing: 12) {
            if showReadOnlyNote {
                Text("config.toml is managed by another tool; added hosts are saved to settings.toml.")
                    .font(.system(size: 11.5))
                    .foregroundStyle(theme.secondaryText)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 8)
            Button("Add Host\u{2026}") { remotes.sheet = .add }
                .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }
}

/// Displays non-local host-book records pushed by paired iOS devices for explicit adoption
/// onto this Mac without silently overwriting existing or colliding `[[remote]]` / `Direct` hosts.
@MainActor
private struct SyncedHostAdoptionSection: View {
    let candidates: [HostBookAdoptionCandidate]
    let existingHosts: [RemoteHostEntry]
    @ObservedObject var remotes: RemoteHosts
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Synced from Paired Devices")
                .font(.system(size: 12.5, weight: .semibold))
                .foregroundStyle(theme.primaryText)
                .padding(.leading, 4)

            SettingsCard {
                ForEach(Array(candidates.enumerated()), id: \.element.id) { index, candidate in
                    if index > 0 {
                        ThemedHairline()
                            .padding(.leading, 14)
                    }
                    SyncedHostAdoptionRow(
                        candidate: candidate,
                        existingHosts: existingHosts,
                        remotes: remotes
                    )
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                }
            }

            if let error = remotes.hostBookError, !error.isEmpty {
                Label {
                    Text(error)
                        .font(.caption)
                        .foregroundStyle(theme.primaryText)
                        .fixedSize(horizontal: false, vertical: true)
                } icon: {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(theme.warningOnSoft)
                }
            }
        }
        .padding(.top, 4)
    }
}

@MainActor
private struct SyncedHostAdoptionRow: View {
    let candidate: HostBookAdoptionCandidate
    let existingHosts: [RemoteHostEntry]
    @ObservedObject var remotes: RemoteHosts
    @Environment(\.settingsTheme) private var theme
    @State private var editedName: String = ""

    private var activeName: String {
        let trimmed = editedName.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? candidate.defaultAdoptedName : trimmed
    }

    private var nameError: String? {
        if let invalid = RemoteHostAdoption.validateMacRemoteName(activeName) {
            return invalid
        }
        if let existing = existingHosts.first(where: { $0.name.lowercased() == activeName.lowercased() }) {
            return existing.isDirect
                ? "Conflicts with Direct host \"\(existing.name)\"; choose a different name."
                : "A host named \"\(existing.name)\" already exists; choose a different name."
        }
        return nil
    }

    private var isAdopting: Bool {
        remotes.adoptingHostIds.contains(candidate.record.id)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 12) {
                HStack(spacing: 10) {
                    Image(systemName: RemoteIcon.symbol(for: candidate.record.icon))
                        .font(.system(size: 13.5, weight: .medium))
                        .foregroundStyle(theme.secondaryText)
                        .frame(width: 28, height: 28)
                        .background(
                            RoundedRectangle(cornerRadius: 7, style: .continuous)
                                .fill(theme.controlFill)
                        )
                    VStack(alignment: .leading, spacing: 2) {
                        HStack(spacing: 6) {
                            Text(candidate.record.name)
                                .font(.system(size: 13, weight: .medium))
                                .foregroundStyle(theme.primaryText)
                            Text("Synced")
                                .font(.system(size: 10.5, weight: .medium))
                                .foregroundStyle(theme.infoOnSoft)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(Capsule(style: .continuous).fill(theme.infoSoft))
                            if candidate.needsRename {
                                Text(candidate.isDirectCollision ? "Direct Collision" : "Needs Rename")
                                    .font(.system(size: 10.5, weight: .medium))
                                    .foregroundStyle(theme.warningOnSoft)
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 2)
                                    .background(Capsule(style: .continuous).fill(theme.warningSoft))
                            }
                        }
                        if !candidate.destinationSummary.isEmpty {
                            Text(candidate.destinationSummary)
                                .font(.system(size: 11.5))
                                .foregroundStyle(theme.secondaryText)
                                .lineLimit(1)
                                .truncationMode(.middle)
                        }
                    }
                }
                Spacer(minLength: 12)
                HStack(spacing: 8) {
                    Button("Dismiss") {
                        remotes.dismissHostBookAdoption(candidate)
                    }
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                    .disabled(isAdopting)

                    Button(isAdopting ? "Adopting\u{2026}" : "Adopt") {
                        remotes.adoptHostBookRecord(candidate.record, asName: activeName) { _ in }
                    }
                    .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                    .disabled(isAdopting || nameError != nil)
                }
            }

            if candidate.needsRename {
                VStack(alignment: .leading, spacing: 6) {
                    Text(candidate.isDirectCollision
                        ? "A Direct SSH/Mosh host named \"\(candidate.record.name)\" already exists on this Mac. Enter a distinct name to adopt without overwriting it."
                        : (candidate.nameCollision
                            ? "A host named \"\(candidate.record.name)\" already exists. Enter a new name to adopt."
                            : "Mac remote names must be 1–32 ASCII letters, digits, '-' or '_'."))
                        .font(.caption)
                        .foregroundStyle(theme.secondaryText)
                        .fixedSize(horizontal: false, vertical: true)
                    HStack(spacing: 8) {
                        Text("Adopt as")
                            .font(.caption.weight(.medium))
                            .foregroundStyle(theme.secondaryText)
                        ThemedInputField(
                            placeholder: candidate.defaultAdoptedName,
                            text: $editedName,
                            width: 210
                        )
                        if let nameError {
                            Text(nameError)
                                .font(.caption)
                                .foregroundStyle(theme.warningOnSoft)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                }
                .padding(.leading, 38)
            }
        }
        .onAppear {
            if editedName.isEmpty {
                editedName = candidate.needsRename ? candidate.defaultAdoptedName : candidate.record.name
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
                        Image(systemName: "ipad.and.iphone")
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
                            .fixedSize(horizontal: false, vertical: true)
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
                .fixedSize(horizontal: false, vertical: true)
        } else {
            Text("Serve or reach daemons over SSH & Tailscale.")
                .font(.system(size: 11.5))
                .foregroundStyle(theme.secondaryText)
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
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
    @Environment(\.settingsTheme) private var theme

    func body(content: Content) -> some View {
        content.sheet(item: $remotes.sheet) { sheet in
            Group {
                switch sheet {
                case .add: AddHostSheet(store: store, remotes: remotes)
                case .details(let host): HostDetails(name: host, store: store, remotes: remotes)
                case .pairPhone:
                    PairPhoneSheet(
                        remotes: remotes,
                        relayURL: (store.setting("iroh.listen.relay_url")?.value as? String)
                            .flatMap(PhonePairing.validIrohRelayURL),
                        irohDiscovery: store.setting("iroh.listen.discovery")?.value as? Bool ?? true,
                        enableIroh: { store.commit("iroh.listen.enabled", true) }
                    )
                }
            }
            .environment(\.settingsTheme, theme)
            .preferredColorScheme(theme.colorScheme)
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
                    HStack(spacing: 6) {
                        Text(host.name)
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(theme.primaryText)
                        if host.isDirect {
                            Text(host.directBadgeLabel)
                                .font(.system(size: 10.5, weight: .medium))
                                .foregroundStyle(theme.infoOnSoft)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(
                                    Capsule(style: .continuous)
                                        .fill(theme.infoSoft)
                                )
                        } else if host.hasIroh {
                            Text("Iroh")
                                .font(.system(size: 10.5, weight: .medium))
                                .foregroundStyle(theme.accentOnSoft)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(
                                    Capsule(style: .continuous)
                                        .fill(theme.accentSoft)
                                )
                        }
                    }
                    let subtitle: String = {
                        if !host.target.isEmpty { return host.target }
                        if let irohId = host.irohEndpointId {
                            return IrohPeerEntry.abbreviatedEndpointId(irohId)
                        }
                        return host.tailnet ?? ""
                    }()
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
    @State private var irohEndpointId = ""
    @State private var irohRelayUrl = ""
    @State private var directUser = ""
    @State private var identityFile = ""
    @State private var moshServer = ""
    @State private var moshPorts = ""
    @State private var failure: String?
    @State private var confirmingRemove = false
    @State private var showPassphrasePrompt = false
    @State private var passphraseInput = ""
    @State private var probingHostKey = false
    @State private var reverifyProbe: DirectHostProbeInfo?
    @FocusState private var targetFocused: Bool
    @FocusState private var tailnetFocused: Bool
    @FocusState private var irohEndpointFocused: Bool
    @FocusState private var irohRelayFocused: Bool
    @FocusState private var userFocused: Bool
    @FocusState private var identityFocused: Bool
    @FocusState private var moshServerFocused: Bool
    @FocusState private var moshPortsFocused: Bool

    private var host: RemoteHostEntry? {
        RemoteHostEntry.entries(store.setting("remote")?.value).first { $0.name == name }
    }
    private var status: RemoteStatus? { Remotes.shared.statuses[name] }
    private var attentionError: DirectHostConnectError? { Remotes.shared.attentionError(for: name) }
    private var isDirect: Bool { host?.isDirect == true || status?.transport == "direct" }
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
                    HStack(spacing: 8) {
                        Text(name)
                            .font(.title2.weight(.semibold))
                            .foregroundStyle(theme.primaryText)
                        if let host, host.isDirect {
                            Text(host.directBadgeLabel)
                                .font(.system(size: 11, weight: .medium))
                                .foregroundStyle(theme.infoOnSoft)
                                .padding(.horizontal, 7)
                                .padding(.vertical, 2)
                                .background(
                                    Capsule(style: .continuous)
                                        .fill(theme.infoSoft)
                                )
                        }
                    }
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
                        attentionBanner(message: message)
                    }
                    if let reverifyProbe {
                        reverifyCard(reverifyProbe)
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
                                    Toggle("Connect", isOn: Binding(
                                        get: { host.enabled },
                                        set: { save("enabled", $0) }
                                    ))
                                    .labelsHidden()
                                    .toggleStyle(.switch)
                                    .accessibilityLabel("Connect")
                                    .help("Off: Thurm keeps the host but doesn't connect to it.")
                                }
                                ThemedHairline()
                                detailRow("SSH target") {
                                    detailInput(
                                        label: "SSH target",
                                        text: $target,
                                        prompt: (host.tailnet == nil && !host.hasIroh) ? "me@devbox" : "None (to install and check)",
                                        focused: $targetFocused,
                                        onCommit: saveTarget
                                    )
                                }
                                if host.isDirect {
                                    ThemedHairline()
                                    detailRow("Transport") {
                                        ThemedPopupPicker(title: host.effectiveTransport.pickerLabel, accessibilityLabel: "Transport") {
                                            Picker("Transport", selection: Binding(
                                                get: { host.effectiveTransport },
                                                set: { next in updateDirectTransport(next, host: host) }
                                            )) {
                                                ForEach(DirectHostTransport.allCases, id: \.self) { t in
                                                    Text(t.pickerLabel).tag(t)
                                                }
                                            }
                                            .pickerStyle(.inline)
                                            .labelsHidden()
                                            .accessibilityLabel("Transport")
                                        }
                                        .help("Mosh uses SSH to bootstrap and switches to UDP; SSH only skips Mosh.")
                                    }
                                    ThemedHairline()
                                    detailRow("User") {
                                        detailInput(
                                            label: "User",
                                            text: $directUser,
                                            prompt: "From SSH config",
                                            focused: $userFocused,
                                            onCommit: saveDirectUser
                                        )
                                    }
                                    ThemedHairline()
                                    detailRow("Identity file") {
                                        detailInput(
                                            label: "Identity file",
                                            text: $identityFile,
                                            prompt: "~/.ssh/id_ed25519 (optional)",
                                            focused: $identityFocused,
                                            onCommit: saveIdentityFile
                                        )
                                    }
                                    if host.effectiveTransport != .ssh {
                                        ThemedHairline()
                                        detailRow("Mosh server") {
                                            detailInput(
                                                label: "Mosh server",
                                                text: $moshServer,
                                                prompt: "mosh-server (optional)",
                                                focused: $moshServerFocused,
                                                onCommit: saveMoshServer
                                            )
                                        }
                                        ThemedHairline()
                                        detailRow("Mosh ports") {
                                            detailInput(
                                                label: "Mosh ports",
                                                text: $moshPorts,
                                                prompt: "60000:61000 (optional)",
                                                focused: $moshPortsFocused,
                                                onCommit: saveMoshPorts
                                            )
                                        }
                                    }
                                    ThemedHairline()
                                    detailRow("WireGuard tunnel") {
                                        wireGuardPicker(for: host)
                                    }
                                    ThemedHairline()
                                    detailRow("Host keys") {
                                        HStack(spacing: 8) {
                                            if host.hostKeys.isEmpty {
                                                Text("From known_hosts")
                                                    .font(.callout)
                                                    .foregroundStyle(theme.secondaryText)
                                            } else {
                                                Text("\(host.hostKeys.count) pinned")
                                                    .font(.callout)
                                                    .foregroundStyle(theme.primaryText)
                                                    .help(host.hostKeys.joined(separator: "\n"))
                                            }
                                            Button(probingHostKey ? "Probing\u{2026}" : "Re-verify\u{2026}") {
                                                reverifyHostKey(host: host)
                                            }
                                            .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                                            .disabled(probingHostKey)
                                            if !host.hostKeys.isEmpty {
                                                Button("Clear") {
                                                    save("host_keys", [String]())
                                                }
                                                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                                            }
                                        }
                                    }
                                } else if host.tailnet != nil {
                                    ThemedHairline()
                                    detailRow("Tailscale address") {
                                        detailInput(
                                            label: "Tailscale address",
                                            text: $tailnet,
                                            prompt: "wss://bastion.tail1234.ts.net",
                                            focused: $tailnetFocused,
                                            onCommit: saveTailnet
                                        )
                                    }
                                    ThemedHairline()
                                    detailRow("Over") {
                                        Text(status?.transportLabel ?? "Tailscale")
                                            .foregroundStyle(theme.secondaryText)
                                    }
                                } else if host.hasIroh {
                                    ThemedHairline()
                                    detailRow("Iroh EndpointId") {
                                        detailInput(
                                            label: "Iroh EndpointId",
                                            text: $irohEndpointId,
                                            prompt: "64-character hex EndpointId",
                                            focused: $irohEndpointFocused,
                                            onCommit: saveIroh
                                        )
                                    }
                                    ThemedHairline()
                                    detailRow("Iroh relay URL") {
                                        detailInput(
                                            label: "Iroh relay URL",
                                            text: $irohRelayUrl,
                                            prompt: "https://relay.example.com (optional)",
                                            focused: $irohRelayFocused,
                                            onCommit: saveIroh
                                        )
                                    }
                                    ThemedHairline()
                                    detailRow("Over") {
                                        Text(status?.transportLabel ?? "Iroh")
                                            .foregroundStyle(theme.secondaryText)
                                    }
                                } else {
                                    ThemedHairline()
                                    detailRow("WireGuard tunnel") {
                                        wireGuardPicker(for: host)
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
                                    ThemedPopupPicker(title: clipboardLabel(host.clipboardRead), accessibilityLabel: "Clipboard reads") {
                                        Picker("Clipboard reads", selection: Binding(
                                            get: { host.clipboardRead },
                                            set: { save("clipboard_read", $0) }
                                        )) {
                                            Text("Ask every time").tag("ask")
                                            Text("Always allow").tag("always")
                                            Text("Never").tag("never")
                                        }
                                        .pickerStyle(.inline)
                                        .labelsHidden()
                                        .accessibilityLabel("Clipboard reads")
                                    }
                                    .help("Whether programs on this host may read this Mac's clipboard (OSC 52).")
                                }
                                if !host.isDirect {
                                    ThemedHairline()
                                    detailRow("Open localhost links through a forward") {
                                        Toggle("Open localhost links through a forward", isOn: Binding(
                                            get: { host.forwardLinks },
                                            set: { save("forward_links", $0) }
                                        ))
                                        .labelsHidden()
                                        .toggleStyle(.switch)
                                        .accessibilityLabel("Open localhost links through a forward")
                                        .help("Cmd-click on a localhost link in this host's panes opens that port of the host "
                                            + "on this Mac. Off: it opens this Mac's own port.")
                                    }
                                }
                            }
                        }
                    }
                    if !isDirect {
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
                if !isDirect {
                    Button("Check Again") { remotes.recheck(name) }
                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                        .disabled(remotes.checking.contains(name) || remotes.fixing[name] != nil)
                }
                Button("Done") { remotes.sheet = nil }
                    .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                    .keyboardShortcut(.defaultAction)
            }
            .padding(16)
        }
        .background(theme.windowBackground)
        .frame(width: 620, height: isDirect ? 560 : 640)
        .onAppear { syncFields() }
        .onChange(of: host) { _, _ in syncFields() }
        .alert("Remove \(name)?", isPresented: $confirmingRemove) {
            Button("Remove", role: .destructive) {
                remotes.remove(name) { failure = $0 }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(isDirect
                ? "Thurm stops connecting to it. Any active direct shells on \(name) will close."
                : "Thurm stops connecting to it. Its daemon and panes keep running there.")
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

    @ViewBuilder
    private func attentionBanner(message: String) -> some View {
        SettingsCard(padding: 12) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(alignment: .top, spacing: 8) {
                    if status?.phase == "needs_attention" {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(theme.warningOnSoft)
                    }
                    Text(message)
                        .font(.callout)
                        .foregroundStyle(theme.primaryText)
                        .textSelection(.enabled)
                }
                if isDirect, status?.phase == "needs_attention" {
                    if attentionError?.kind.isPassphraseError == true {
                        if showPassphrasePrompt {
                            VStack(alignment: .leading, spacing: 8) {
                                HStack(spacing: 8) {
                                    SecureField("Private key passphrase", text: $passphraseInput)
                                        .textFieldStyle(.plain)
                                        .padding(.horizontal, 9)
                                        .padding(.vertical, 5)
                                        .background(
                                            RoundedRectangle(cornerRadius: 7, style: .continuous)
                                                .fill(theme.inputBackground)
                                        )
                                        .overlay(
                                            RoundedRectangle(cornerRadius: 7, style: .continuous)
                                                .strokeBorder(theme.inputBorder, lineWidth: 1)
                                        )
                                        .onSubmit(submitPassphrase)
                                    Button("Connect", action: submitPassphrase)
                                        .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                                        .disabled(passphraseInput.isEmpty)
                                    Button("Cancel") {
                                        passphraseInput = ""
                                        showPassphrasePrompt = false
                                    }
                                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                                }
                                Text("Held in memory only for this attempt. Run ssh-add to allow automatic reconnects.")
                                    .font(.caption)
                                    .foregroundStyle(theme.secondaryText)
                            }
                        } else {
                            Button("Enter Passphrase & Reconnect") {
                                showPassphrasePrompt = true
                            }
                            .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                        }
                    } else if attentionError?.kind.isHostKeyError == true, let host {
                        Button(probingHostKey ? "Probing Host Key\u{2026}" : "Re-verify Host Key") {
                            reverifyHostKey(host: host)
                        }
                        .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                        .disabled(probingHostKey)
                    }
                }
            }
        }
    }

    @ViewBuilder
    private func reverifyCard(_ info: DirectHostProbeInfo) -> some View {
        SettingsCard(padding: 12) {
            VStack(alignment: .leading, spacing: 8) {
                Text(info.status == .mismatch ? "Host Key Changed" : "Verify Host Key")
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(info.status == .mismatch ? theme.warningOnSoft : theme.primaryText)
                Text("\(info.host):\(info.port) presented \(info.algorithm):")
                    .font(.caption)
                    .foregroundStyle(theme.secondaryText)
                Text(info.fingerprint)
                    .font(.system(.caption, design: .monospaced))
                    .foregroundStyle(theme.primaryText)
                    .textSelection(.enabled)
                HStack(spacing: 8) {
                    Button("Trust Fingerprint & Reconnect") {
                        let fp = info.fingerprint
                        reverifyProbe = nil
                        remotes.set(name, "host_keys", [fp]) { err in
                            if let err {
                                failure = err
                            } else {
                                remotes.retry(name)
                            }
                        }
                    }
                    .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                    Button("Dismiss") {
                        reverifyProbe = nil
                    }
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                }
            }
        }
    }

    private func detailInput(
        label: String,
        text: Binding<String>,
        prompt: String,
        focused: FocusState<Bool>.Binding,
        onCommit: @escaping () -> Void
    ) -> some View {
        TextField(
            label,
            text: text,
            prompt: Text(prompt).foregroundStyle(theme.tertiaryText)
        )
        .textFieldStyle(.plain)
        .foregroundStyle(theme.primaryText)
        .accessibilityLabel(label)
        .padding(.horizontal, 9)
        .padding(.vertical, 5)
        .frame(width: 260)
        .background(
            RoundedRectangle(cornerRadius: 7, style: .continuous)
                .fill(theme.inputBackground)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 7, style: .continuous)
                .strokeBorder(focused.wrappedValue ? theme.accent : theme.inputBorder,
                              lineWidth: focused.wrappedValue ? 1.5 : 1)
        )
        .focused(focused)
        .onSubmit(onCommit)
        .onChange(of: focused.wrappedValue) { _, isFocused in
            if !isFocused { onCommit() }
        }
    }

    @ViewBuilder
    private func wireGuardPicker(for host: RemoteHostEntry) -> some View {
        let profiles = wireguardProfileNames
        ThemedPopupPicker(
            title: host.wireguard ?? "None",
            isMuted: host.wireguard == nil,
            accessibilityLabel: "WireGuard tunnel"
        ) {
            Picker("WireGuard tunnel", selection: Binding(
                get: { host.wireguard ?? "" },
                set: { selected in
                    guard selected != (host.wireguard ?? "") else { return }
                    if host.isDirect,
                       let err = DirectHostValidation.validateCombination(
                           transport: host.effectiveTransport,
                           wireguard: selected,
                           moshServer: host.moshServer,
                           moshPorts: host.moshPorts
                       ) {
                        failure = err
                        return
                    }
                    save("wireguard", selected)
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
            .accessibilityLabel("WireGuard tunnel")
        }
        .disabled(profiles.isEmpty && host.wireguard == nil)
        .help(profiles.isEmpty && host.wireguard == nil
            ? "Add a tunnel in Settings › Remotes › WireGuard to route SSH over WireGuard."
            : "Route SSH connections to this host through a configured WireGuard tunnel.")
    }

    private func syncFields() {
        target = host?.target ?? ""
        tailnet = host?.tailnet ?? ""
        irohEndpointId = host?.irohEndpointId ?? ""
        irohRelayUrl = host?.irohRelayUrl ?? ""
        directUser = host?.user ?? ""
        identityFile = host?.identityFile ?? ""
        moshServer = host?.moshServer ?? ""
        moshPorts = host?.moshPorts ?? ""
    }

    private func submitPassphrase() {
        let pw = passphraseInput
        guard !pw.isEmpty else { return }
        passphraseInput = ""
        showPassphrasePrompt = false
        Remotes.shared.connectDirectHost(name, passphrase: pw)
    }

    private func reverifyHostKey(host: RemoteHostEntry) {
        probingHostKey = true
        reverifyProbe = nil
        Task {
            let result = await Core.shared.probeDirectHost(
                address: host.target,
                user: host.user,
                wireguardProfile: host.wireguard
            )
            probingHostKey = false
            switch result {
            case .probed(let info):
                reverifyProbe = info
            case .revoked(let msg), .unsupportedAlgorithm(let msg):
                failure = msg
            case .failed(let err):
                failure = err.message
            }
        }
    }

    private func updateDirectTransport(_ next: DirectHostTransport, host: RemoteHostEntry) {
        guard next != host.effectiveTransport else { return }
        if let err = DirectHostValidation.validateCombination(
            transport: next,
            wireguard: host.wireguard,
            moshServer: host.moshServer,
            moshPorts: host.moshPorts
        ) {
            failure = err
            return
        }
        save("transport", next.rawValue)
    }

    private func saveDirectUser() {
        let trimmed = directUser.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let host, trimmed != (host.user ?? "") else { return }
        if let err = DirectHostValidation.validateUser(trimmed) {
            failure = err
            directUser = host.user ?? ""
            return
        }
        save("user", trimmed)
    }

    private func saveIdentityFile() {
        let trimmed = identityFile.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let host, trimmed != (host.identityFile ?? "") else { return }
        if let err = DirectHostValidation.validateIdentityFile(trimmed) {
            failure = err
            identityFile = host.identityFile ?? ""
            return
        }
        save("identity_file", trimmed)
    }

    private func saveMoshServer() {
        let trimmed = moshServer.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let host, trimmed != (host.moshServer ?? "") else { return }
        if let err = DirectHostValidation.validateCombination(
            transport: host.effectiveTransport,
            wireguard: host.wireguard,
            moshServer: trimmed,
            moshPorts: host.moshPorts
        ) {
            failure = err
            moshServer = host.moshServer ?? ""
            return
        }
        save("mosh_server", trimmed)
    }

    private func saveMoshPorts() {
        let trimmed = moshPorts.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let host, trimmed != (host.moshPorts ?? "") else { return }
        if let err = DirectHostValidation.validateCombination(
            transport: host.effectiveTransport,
            wireguard: host.wireguard,
            moshServer: host.moshServer,
            moshPorts: trimmed
        ) {
            failure = err
            moshPorts = host.moshPorts ?? ""
            return
        }
        save("mosh_ports", trimmed)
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
            let entries = StableCheckIdentity.entries(from: list)
            VStack(alignment: .leading, spacing: 8) {
                ForEach(entries) { entry in
                    if entry.id != entries.first?.id { ThemedHairline() }
                    CheckRow(host: name, check: entry.check, remotes: remotes)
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

    /// Empty only for a host reached over Tailscale or Iroh: it has no ssh target then.
    private func saveTarget() {
        let trimmed = target.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let host, trimmed != host.target else { return }
        guard !trimmed.isEmpty || host.tailnet != nil || host.hasIroh else {
            NSSound.beep()
            target = host.target
            return
        }
        save("host", trimmed)
    }

    private func saveIroh() {
        guard let host else { return }
        let trimmedId = irohEndpointId.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedRelay = irohRelayUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmedId != (host.irohEndpointId ?? "") || trimmedRelay != (host.irohRelayUrl ?? "") else {
            return
        }
        if trimmedId.isEmpty {
            if host.target.isEmpty && host.tailnet == nil {
                failure = "Cannot clear Iroh EndpointId while SSH target is empty."
                irohEndpointId = host.irohEndpointId ?? ""
                return
            }
            save("iroh", "")
            return
        }
        guard let validId = PhonePairing.validIrohEndpointId(trimmedId) else {
            failure = "Iroh EndpointId must be a 64-character lowercase hex Ed25519 key."
            irohEndpointId = host.irohEndpointId ?? ""
            return
        }
        var payload: [String: Any] = ["endpoint_id": validId]
        if !trimmedRelay.isEmpty {
            guard let validRelay = PhonePairing.validIrohRelayURL(trimmedRelay) else {
                failure = "Iroh relay URL must be a valid https:// URL without userinfo, query, or fragment."
                irohRelayUrl = host.irohRelayUrl ?? ""
                return
            }
            payload["relay_url"] = validRelay
        }
        save("iroh", payload)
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

/// Produces stable, collision-free SwiftUI `ForEach` identities for doctor checks.
enum StableCheckIdentity {
    struct Entry: Identifiable {
        struct ID: Hashable, Sendable {
            let rawID: String
            let occurrence: Int
        }

        let id: ID
        let check: [String: Any]
    }

    static func entries(from list: [[String: Any]]) -> [Entry] {
        var counts: [String: Int] = [:]
        return list.map { check in
            let rawID = (check["id"] as? String).flatMap { $0.isEmpty ? nil : $0 }
                ?? (check["title"] as? String).flatMap { $0.isEmpty ? nil : $0 }
                ?? "check"
            let seen = counts[rawID, default: 0]
            counts[rawID] = seen + 1
            return Entry(id: Entry.ID(rawID: rawID, occurrence: seen), check: check)
        }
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
    @State private var mode: RemoteHostMode = .thurmd
    @State private var name = ""
    @State private var address = ""
    @State private var irohEndpointId = ""
    @State private var irohRelayUrl = ""
    @State private var selectedWireGuard = ""
    @State private var directTransport: DirectHostTransport = .mosh
    @State private var directUser = ""
    @State private var identityFile = ""
    @State private var moshServer = ""
    @State private var moshPorts = ""
    @State private var pendingTofu: DirectHostProbeInfo?
    @State private var failure: String?
    @State private var failureDetail: String?
    @State private var connecting = false
    @State private var includeNonThurmPeers = false

    private var trimmedAddress: String { address.trimmingCharacters(in: .whitespacesAndNewlines) }
    private var trimmedIrohEndpointId: String { irohEndpointId.trimmingCharacters(in: .whitespacesAndNewlines) }
    private var trimmedIrohRelayUrl: String { irohRelayUrl.trimmingCharacters(in: .whitespacesAndNewlines) }
    private var isIrohMode: Bool { mode == .thurmd && !trimmedIrohEndpointId.isEmpty }
    private var irohValidationError: String? {
        guard mode == .thurmd else { return nil }
        if !trimmedIrohRelayUrl.isEmpty && trimmedIrohEndpointId.isEmpty {
            return "Enter an Iroh EndpointId to use a custom relay URL."
        }
        guard !trimmedIrohEndpointId.isEmpty else { return nil }
        if PhonePairing.validIrohEndpointId(trimmedIrohEndpointId) == nil {
            return "Iroh EndpointId must be a 64-character lowercase hex Ed25519 key."
        }
        if !trimmedIrohRelayUrl.isEmpty && PhonePairing.validIrohRelayURL(trimmedIrohRelayUrl) == nil {
            return "Iroh relay URL must be a valid https:// URL without userinfo, query, or fragment."
        }
        return nil
    }
    private var existingRemoteNames: Set<String> {
        Set(RemoteHostEntry.entries(store.setting("remote")?.value).map(\.name))
    }
    /// The name typed, else one made from the address (devbox for me@devbox.example.org).
    private var effectiveName: String {
        let typed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        return typed.isEmpty ? HostNameSuggestion.from(trimmedAddress) : typed
    }
    private var wireguardProfiles: [WireGuardProfileEntry] {
        store.doc?.wireguardProfiles ?? []
    }
    private var showWireGuardPicker: Bool {
        !wireguardProfiles.isEmpty && !isIrohMode && (mode == .direct || !WireGuardProfileRules.isTailnetAddress(trimmedAddress))
    }
    private var directValidationError: String? {
        guard mode == .direct else { return nil }
        return DirectHostValidation.validateCombination(
            transport: directTransport,
            wireguard: showWireGuardPicker ? selectedWireGuard : nil,
            user: directUser,
            identityFile: identityFile,
            moshServer: directTransport == .ssh ? nil : moshServer,
            moshPorts: directTransport == .ssh ? nil : moshPorts
        )
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Add a Host")
                .font(.headline)
                .foregroundStyle(theme.primaryText)
            ThemedSegmentedControl(
                choices: RemoteHostMode.allCases.map {
                    SettingSegmentedChoice(value: $0.rawValue, label: $0.title, symbol: nil)
                },
                selectedValue: mode.rawValue
            ) { raw in
                if let next = RemoteHostMode(rawValue: raw) {
                    mode = next
                }
            }
            .disabled(connecting)
            Text(mode == .direct
                ? "Connect directly over pure-Rust SSH or Mosh to any server, container, or router without installing thurmd."
                : "The address says how Thurm connects. user@host, an SSH Host alias or ssh://user@host:port "
                    + "connect with the system ssh: the host needs a key that works without a prompt (an agent is "
                    + "fine). A name ending in .ts.net, or a wss:// or ws://address:port address, reaches Thurm on the "
                    + "host over your tailnet (thurm tailscale on there), with no ssh.")
                .font(.callout)
                .foregroundStyle(theme.secondaryText)
                .fixedSize(horizontal: false, vertical: true)
            if mode == .thurmd {
                tailnetDiscoverySection
            }
            SettingsCard(padding: 12) {
                VStack(alignment: .leading, spacing: 10) {
                    formRow("Address") {
                        ThemedInputField(
                            placeholder: mode == .direct
                                ? "me@server.example.com:2222 or SSH alias"
                                : (isIrohMode ? "Optional SSH target (for install/checks/admin)" : "me@devbox, or bastion.tail1234.ts.net"),
                            text: $address
                        )
                    }
                    ThemedHairline()
                    formRow("Name") {
                        ThemedInputField(
                            placeholder: HostNameSuggestion.from(trimmedAddress).isEmpty
                                ? "devbox"
                                : HostNameSuggestion.from(trimmedAddress),
                            text: $name
                        )
                    }
                    if mode == .thurmd {
                        ThemedHairline()
                        formRow("Iroh ID") {
                            ThemedInputField(
                                placeholder: "Optional 64-char hex EndpointId (P2P QUIC)",
                                text: $irohEndpointId
                            )
                        }
                        if !trimmedIrohEndpointId.isEmpty || !trimmedIrohRelayUrl.isEmpty {
                            ThemedHairline()
                            formRow("Iroh Relay") {
                                ThemedInputField(
                                    placeholder: "https://relay.example.com (optional)",
                                    text: $irohRelayUrl
                                )
                            }
                            Text("Enter the destination daemon's EndpointId above. Before connecting, copy this Mac's Desktop Client EndpointId in Settings › Remotes › Iroh and authorize it on the destination daemon (`thurm iroh authorize`). An optional SSH address is used only for install, checks, and pairing administration — Thurm does not automatically fall back to SSH when Iroh fails.")
                                .font(.caption)
                                .foregroundStyle(theme.secondaryText)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                    if mode == .direct {
                        ThemedHairline()
                        formRow("Transport") {
                            Spacer(minLength: 0)
                            ThemedPopupPicker(title: directTransport.pickerLabel, accessibilityLabel: "Transport") {
                                Picker("Transport", selection: $directTransport) {
                                    ForEach(DirectHostTransport.allCases, id: \.self) { t in
                                        Text(t.pickerLabel).tag(t)
                                    }
                                }
                                .pickerStyle(.inline)
                                .labelsHidden()
                                .accessibilityLabel("Transport")
                            }
                        }
                        ThemedHairline()
                        formRow("User") {
                            ThemedInputField(placeholder: "Optional (from address / SSH config)", text: $directUser)
                        }
                        ThemedHairline()
                        formRow("Identity") {
                            ThemedInputField(placeholder: "~/.ssh/id_ed25519 (optional)", text: $identityFile)
                        }
                        if directTransport != .ssh {
                            ThemedHairline()
                            formRow("Mosh Server") {
                                ThemedInputField(placeholder: "mosh-server (optional)", text: $moshServer)
                            }
                            ThemedHairline()
                            formRow("Mosh Ports") {
                                ThemedInputField(placeholder: "60000:61000 (optional)", text: $moshPorts)
                            }
                        }
                    }
                    if showWireGuardPicker {
                        ThemedHairline()
                        formRow("WireGuard") {
                            Spacer(minLength: 0)
                            ThemedPopupPicker(
                                title: selectedWireGuard.isEmpty ? "None" : selectedWireGuard,
                                isMuted: selectedWireGuard.isEmpty,
                                accessibilityLabel: "WireGuard"
                            ) {
                                Picker("WireGuard", selection: $selectedWireGuard) {
                                    Text("None").tag("")
                                    Divider()
                                    ForEach(wireguardProfiles) { profile in
                                        Text(profile.name).tag(profile.name)
                                    }
                                }
                                .pickerStyle(.inline)
                                .labelsHidden()
                                .accessibilityLabel("WireGuard")
                            }
                            .help("Route SSH connections to this host through a configured WireGuard tunnel.")
                        }
                    }
                }
            }
            .disabled(connecting)
            if let validationError = directValidationError ?? irohValidationError {
                Label {
                    Text(validationError)
                        .foregroundStyle(theme.primaryText)
                        .fixedSize(horizontal: false, vertical: true)
                } icon: {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(theme.warningOnSoft)
                }
                .font(.callout)
            }
            if let tofu = pendingTofu {
                SettingsCard(padding: 12) {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Trust New SSH Host Key?")
                            .font(.callout.weight(.semibold))
                            .foregroundStyle(theme.primaryText)
                        Text("\(tofu.host):\(tofu.port) (\(tofu.algorithm)) is not in known_hosts yet:")
                            .font(.caption)
                            .foregroundStyle(theme.secondaryText)
                        Text(tofu.fingerprint)
                            .font(.system(.caption, design: .monospaced))
                            .foregroundStyle(theme.primaryText)
                            .textSelection(.enabled)
                        HStack(spacing: 8) {
                            Spacer()
                            Button("Trust Fingerprint & Add") {
                                saveDirect(pinnedKeys: [tofu.fingerprint])
                            }
                            .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                            .disabled(connecting || directValidationError != nil || effectiveName.isEmpty || trimmedAddress.isEmpty)
                        }
                    }
                }
            }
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
                    Text(mode == .direct ? "Probing \(trimmedAddress)\u{2026}" : "Connecting to \(trimmedAddress)\u{2026}")
                        .foregroundStyle(theme.secondaryText)
                }
                Spacer()
                Button("Cancel") { remotes.sheet = nil }
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                    .keyboardShortcut(.cancelAction)
                Button("Add", action: add)
                    .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                    .keyboardShortcut(.defaultAction)
                    .disabled(connecting || effectiveName.isEmpty || (trimmedAddress.isEmpty && !isIrohMode) || directValidationError != nil || irohValidationError != nil)
            }
        }
        .padding(20)
        .frame(width: 540)
        .background(theme.windowBackground)
        .onAppear {
            if mode == .thurmd {
                triggerDiscovery()
            }
        }
        .onChange(of: mode) { _, next in
            pendingTofu = nil
            failure = nil
            failureDetail = nil
            if next == .thurmd {
                triggerDiscovery()
            }
        }
        .onChange(of: trimmedAddress) { _, next in
            pendingTofu = nil
            if mode == .thurmd, WireGuardProfileRules.isTailnetAddress(next), !selectedWireGuard.isEmpty {
                selectedWireGuard = ""
            }
        }
        .onChange(of: directUser) { _, _ in pendingTofu = nil }
        .onChange(of: directTransport) { _, _ in pendingTofu = nil }
        .onChange(of: selectedWireGuard) { _, _ in pendingTofu = nil }
        .onChange(of: identityFile) { _, _ in pendingTofu = nil }
        .onChange(of: moshServer) { _, _ in pendingTofu = nil }
        .onChange(of: moshPorts) { _, _ in pendingTofu = nil }
    }

    private func triggerDiscovery() {
        remotes.discoverTailnet(
            includeNonThurm: includeNonThurmPeers,
            includeOffline: false,
            includePlain: true
        )
    }

    @ViewBuilder
    private var tailnetDiscoverySection: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Text("Tailnet Peers")
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(theme.primaryText)
                if remotes.discoveringTailnet {
                    ProgressView()
                        .controlSize(.small)
                }
                Spacer()
                Toggle("Show all peers", isOn: $includeNonThurmPeers)
                    .toggleStyle(.checkbox)
                    .font(.caption)
                    .foregroundStyle(theme.secondaryText)
                    .onChange(of: includeNonThurmPeers) { _, _ in
                        triggerDiscovery()
                    }
                Button(remotes.discoveringTailnet ? "Scanning\u{2026}" : "Refresh") {
                    triggerDiscovery()
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                .disabled(remotes.discoveringTailnet || connecting)
            }

            if let discoveryError = remotes.discoveryError, remotes.discoveredPeers.isEmpty {
                SettingsCard(padding: 10) {
                    Text(discoveryError)
                        .font(.caption)
                        .foregroundStyle(theme.secondaryText)
                        .fixedSize(horizontal: false, vertical: true)
                }
            } else if remotes.discoveredPeers.isEmpty {
                SettingsCard(padding: 10) {
                    Text(remotes.discoveringTailnet
                        ? "Scanning Tailscale peers for Thurm daemons\u{2026}"
                        : "No reachable Thurm daemons found on your tailnet yet. Enter an address below or click Refresh.")
                        .font(.caption)
                        .foregroundStyle(theme.secondaryText)
                        .fixedSize(horizontal: false, vertical: true)
                }
            } else {
                SettingsCard {
                    ScrollView {
                        VStack(alignment: .leading, spacing: 0) {
                            ForEach(Array(remotes.discoveredPeers.enumerated()), id: \.element.id) { idx, peer in
                                if idx > 0 {
                                    ThemedHairline()
                                        .padding(.leading, 12)
                                }
                                discoveredPeerRow(peer)
                                    .padding(.horizontal, 12)
                                    .padding(.vertical, 8)
                            }
                        }
                    }
                    .frame(maxHeight: 168)
                }
            }
        }
    }

    @ViewBuilder
    private func discoveredPeerRow(_ peer: DiscoveredTailnetPeer) -> some View {
        HStack(spacing: 10) {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(peer.name.isEmpty ? peer.dnsName : peer.name)
                        .font(.callout.weight(.medium))
                        .foregroundStyle(theme.primaryText)
                        .lineLimit(1)
                    peerBadge(peer)
                }
                let subtitle = [
                    peer.dnsName.isEmpty ? nil : peer.dnsName,
                    peer.via.map { "via \($0)" },
                    peer.build,
                    peer.status == .protocolMismatch ? peer.detail : nil,
                ].compactMap { $0 }.joined(separator: " · ")
                if !subtitle.isEmpty {
                    Text(subtitle)
                        .font(.caption)
                        .foregroundStyle(theme.secondaryText)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
            }
            Spacer(minLength: 8)
            if peer.alreadySaved {
                Text("Saved")
                    .font(.caption)
                    .foregroundStyle(theme.secondaryText)
            } else if peer.status == .ready && !peer.connectAddress.isEmpty {
                Button("Add") {
                    addDiscoveredPeer(peer)
                }
                .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                .disabled(connecting)
            } else if peer.status == .protocolMismatch {
                Text("Update Thurm")
                    .font(.caption)
                    .foregroundStyle(theme.warningOnSoft)
                    .help(peer.detail ?? "Protocol version mismatch")
            }
        }
    }

    @ViewBuilder
    private func peerBadge(_ peer: DiscoveredTailnetPeer) -> some View {
        if peer.alreadySaved {
            badgePill("Already Saved", fg: theme.secondaryText, bg: theme.controlFill)
        } else {
            switch peer.status {
            case .ready:
                badgePill("Ready", fg: theme.success, bg: theme.success.opacity(0.15))
            case .protocolMismatch:
                badgePill("Protocol Mismatch", fg: theme.warningOnSoft, bg: theme.warningSoft)
            case .notThurm:
                badgePill("Not Thurm", fg: theme.secondaryText, bg: theme.controlFill)
            case .offline:
                badgePill("Offline", fg: theme.tertiaryText, bg: theme.controlFill)
            }
        }
    }

    private func badgePill(_ text: String, fg: Color, bg: Color) -> some View {
        Text(text)
            .font(.system(size: 10.5, weight: .medium))
            .foregroundStyle(fg)
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(Capsule(style: .continuous).fill(bg))
    }

    private func addDiscoveredPeer(_ peer: DiscoveredTailnetPeer) {
        let targetAddr = peer.connectAddress
        guard !targetAddr.isEmpty else { return }
        let targetName = RemoteHostAdoption.uniqueSuggestedName(
            for: peer.suggestedHostName,
            existingNames: existingRemoteNames
        )
        connecting = true
        failure = nil
        failureDetail = nil
        remotes.add(name: targetName, address: targetAddr, wireguard: nil) { error, detail in
            connecting = false
            if let error {
                failure = error
                failureDetail = detail
            } else {
                remotes.showDetails(targetName)
            }
        }
    }

    private func formRow<Content: View>(_ label: String, @ViewBuilder content: () -> Content) -> some View {
        HStack(spacing: 12) {
            Text(label)
                .font(.callout.weight(.medium))
                .foregroundStyle(theme.primaryText)
                .frame(width: 82, alignment: .leading)
            content()
        }
    }

    private func add() {
        if mode == .direct {
            addDirect()
            return
        }
        let name = effectiveName
        if isIrohMode {
            if let err = irohValidationError {
                failure = err
                return
            }
            guard let validId = PhonePairing.validIrohEndpointId(trimmedIrohEndpointId) else {
                failure = "Iroh EndpointId must be a 64-character lowercase hex Ed25519 key."
                return
            }
            let relay: String? = trimmedIrohRelayUrl.isEmpty
                ? nil
                : PhonePairing.validIrohRelayURL(trimmedIrohRelayUrl)
            connecting = true
            failure = nil
            failureDetail = nil
            remotes.addIroh(
                name: name,
                endpointId: validId,
                relayUrl: relay,
                host: trimmedAddress.isEmpty ? nil : trimmedAddress
            ) { error in
                connecting = false
                if let error {
                    failure = error
                } else {
                    remotes.showDetails(name)
                }
            }
            return
        }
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

    private func addDirect() {
        if let err = directValidationError {
            failure = err
            return
        }
        let wg: String? = (showWireGuardPicker && !selectedWireGuard.isEmpty) ? selectedWireGuard : nil
        let userParam = directUser.trimmingCharacters(in: .whitespacesAndNewlines)
        connecting = true
        failure = nil
        failureDetail = nil
        pendingTofu = nil
        Task {
            let result = await Core.shared.probeDirectHost(
                address: trimmedAddress,
                user: userParam.isEmpty ? nil : userParam,
                wireguardProfile: wg
            )
            switch result {
            case .probed(let info):
                switch info.status {
                case .known, .pinned:
                    saveDirect(pinnedKeys: [])
                case .unknown:
                    connecting = false
                    pendingTofu = info
                case .mismatch:
                    connecting = false
                    failure = "Host key mismatch for \(info.host):\(info.port)."
                    failureDetail = "Server presented \(info.algorithm) \(info.fingerprint), which does not match known_hosts."
                }
            case .revoked(let msg):
                connecting = false
                failure = msg
            case .unsupportedAlgorithm(let msg):
                connecting = false
                failure = msg
            case .failed(let err):
                connecting = false
                failure = err.message
            }
        }
    }

    private func saveDirect(pinnedKeys: [String]) {
        let name = effectiveName
        let wg: String? = (showWireGuardPicker && !selectedWireGuard.isEmpty) ? selectedWireGuard : nil
        connecting = true
        failure = nil
        failureDetail = nil
        remotes.addDirect(
            name: name,
            address: trimmedAddress,
            transport: directTransport,
            user: directUser,
            identityFile: identityFile,
            moshServer: directTransport == .ssh ? nil : moshServer,
            moshPorts: directTransport == .ssh ? nil : moshPorts,
            wireguard: wg,
            hostKeys: pinnedKeys
        ) { error in
            connecting = false
            if let error {
                failure = error
            } else {
                remotes.showDetails(name)
            }
        }
    }
}
