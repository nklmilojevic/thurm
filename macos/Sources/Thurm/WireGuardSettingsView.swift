import AppKit
import SwiftUI
import UniformTypeIdentifiers

private enum WireGuardSheet: Identifiable {
    case add
    case edit(WireGuardProfileEntry)
    case importConf(URL)

    var id: String {
        switch self {
        case .add: return "add"
        case .edit(let profile): return "edit:\(profile.name)"
        case .importConf(let url): return "import:\(url.path)"
        }
    }
}

/// Settings › Remotes › WireGuard: tunnel list card with inline Edit / Delete actions and
/// below-card "Import .conf…" and "Add Tunnel…" pills.
@MainActor
struct WireGuardSettingsView: View {
    let item: SettingItem
    @ObservedObject var store: SettingsStore
    @ObservedObject private var remotes = RemoteHosts.shared
    @Environment(\.settingsTheme) private var theme

    @State private var activeSheet: WireGuardSheet?
    @State private var pendingDelete: WireGuardProfileEntry?
    @State private var deleteError: String?
    @State private var deleteErrorWasReset = false

    private var readOnly: Bool { store.doc?.configReadOnly == true }
    private var profiles: [WireGuardProfileEntry] {
        WireGuardProfileEntry.entries(from: item, configReadOnly: readOnly)
    }
    private var hosts: [RemoteHostEntry] {
        RemoteHostEntry.entries(store.setting("remote")?.value)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            SettingsCard {
                if profiles.isEmpty {
                    HStack(spacing: 12) {
                        Text("No WireGuard tunnels configured yet. Import a .conf file or add a tunnel to reach private hosts directly.")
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
                    ForEach(Array(profiles.enumerated()), id: \.element.id) { index, profile in
                        if index > 0 {
                            ThemedHairline()
                                .padding(.leading, 14)
                        }
                        let refs = WireGuardProfileRules.referencingHosts(for: profile.name, in: hosts)
                        WireGuardRow(
                            profile: profile,
                            referencingHosts: refs,
                            onEdit: { activeSheet = .edit(profile) },
                            onDelete: { pendingDelete = profile }
                        )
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

            HStack(spacing: 8) {
                if readOnly {
                    Text("Added tunnels are saved to settings.toml (0600).")
                        .font(.system(size: 11.5))
                        .foregroundStyle(theme.secondaryText)
                }
                Spacer()
                Button("Import .conf\u{2026}") { chooseConfFile() }
                    .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
                Button("Add Tunnel\u{2026}") { activeSheet = .add }
                    .buttonStyle(ThemedPillButtonStyle(variant: .secondary))
            }
        }
        .sheet(item: $activeSheet) { sheet in
            let existingNames = Set(profiles.map(\.name))
            Group {
                switch sheet {
                case .add:
                    WireGuardEditorSheet(
                        existing: nil,
                        existingNames: existingNames,
                        remotes: remotes,
                        onDismiss: { activeSheet = nil }
                    )
                case .edit(let profile):
                    WireGuardEditorSheet(
                        existing: profile,
                        existingNames: existingNames,
                        remotes: remotes,
                        onDismiss: { activeSheet = nil }
                    )
                case .importConf(let url):
                    ImportWireGuardSheet(
                        initialURL: url,
                        existingNames: existingNames,
                        remotes: remotes,
                        filePanelService: store.filePanelService,
                        onDismiss: { activeSheet = nil }
                    )
                }
            }
            .environment(\.settingsTheme, theme)
            .preferredColorScheme(theme.colorScheme)
        }
        .alert(
            pendingDelete?.isReadOnlyOverride == true
                ? "Reset \(pendingDelete?.name ?? "") to config.toml?"
                : "Remove \(pendingDelete?.name ?? "")?",
            isPresented: Binding(
                get: { pendingDelete != nil },
                set: { if !$0 { pendingDelete = nil } }
            )
        ) {
            Button(
                pendingDelete?.isReadOnlyOverride == true ? "Reset override" : "Remove",
                role: .destructive
            ) {
                guard let profile = pendingDelete else { return }
                let wasReset = profile.isReadOnlyOverride
                pendingDelete = nil
                remotes.removeWireGuard(name: profile.name) { error in
                    if let error {
                        deleteErrorWasReset = wasReset
                        deleteError = error
                    }
                }
            }
            Button("Cancel", role: .cancel) {
                pendingDelete = nil
            }
        } message: {
            Text(
                pendingDelete?.isReadOnlyOverride == true
                    ? "This removes your settings.toml override and restores the WireGuard tunnel from config.toml."
                    : "This removes the WireGuard tunnel configuration from Thurm."
            )
        }
        .alert(
            deleteErrorWasReset
                ? "WireGuard override was not reset"
                : "WireGuard tunnel was not removed",
            isPresented: Binding(
                get: { deleteError != nil },
                set: { if !$0 { deleteError = nil } }
            )
        ) {
            Button("OK") {}
        } message: {
            Text(deleteError ?? "")
        }
    }

    static var confFileOpenOptions: FilePanelService.OpenOptions {
        let confType = UTType(filenameExtension: "conf")
        return FilePanelService.OpenOptions(
            message: "Choose a WireGuard .conf file to import.",
            allowedContentTypes: confType.map { [$0] },
            allowsMultipleSelection: false,
            canChooseFiles: true,
            canChooseDirectories: false
        )
    }

    static func presentConfFilePicker(
        using filePanelService: FilePanelService,
        window: NSWindow?,
        onSelect: @escaping @MainActor (URL) -> Void
    ) {
        filePanelService.open(options: confFileOpenOptions, window: window) { urls in
            guard let url = urls?.first else { return }
            onSelect(url)
        }
    }

    static func applySelectedConfURL(
        _ url: URL,
        fileURL: inout URL,
        failure: inout String?,
        name: inout String,
        existingNames: Set<String>
    ) {
        fileURL = url
        failure = nil
        if name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            name = WireGuardProfileRules.uniqueSuggestedName(
                fromConfFilename: url.path,
                existing: existingNames
            )
        }
    }

    private func chooseConfFile() {
        Self.presentConfFilePicker(using: store.filePanelService, window: store.window) { url in
            activeSheet = .importConf(url)
        }
    }
}

@MainActor
private struct WireGuardRow: View {
    let profile: WireGuardProfileEntry
    let referencingHosts: [String]
    let onEdit: () -> Void
    let onDelete: () -> Void
    @Environment(\.settingsTheme) private var theme

    private var editDisabledReason: String? {
        WireGuardProfileRules.editDisabledReason(profile: profile)
    }
    private var deleteDisabledReason: String? {
        WireGuardProfileRules.deleteDisabledReason(profile: profile, referencingHosts: referencingHosts)
    }
    private var subtitle: String {
        WireGuardProfileRules.subtitle(for: profile)
    }

    var body: some View {
        HStack(spacing: 12) {
            HStack(spacing: 10) {
                Image(systemName: "network.badge.shield.half.filled")
                    .font(.system(size: 13.5, weight: .medium))
                    .foregroundStyle(theme.secondaryText)
                    .frame(width: 28, height: 28)
                    .background(
                        RoundedRectangle(cornerRadius: 7, style: .continuous)
                            .fill(theme.controlFill)
                    )
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(profile.name)
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(theme.primaryText)
                            .lineLimit(1)
                        if profile.isLinkedConfigFile {
                            rowBadge("Linked .conf", fg: theme.secondaryText, bg: theme.controlFill)
                        }
                        if profile.isReadOnlyOverride {
                            rowBadge("Override", fg: theme.warningOnSoft, bg: theme.warningSoft)
                        } else if profile.fromReadOnlyBase {
                            rowBadge("config.toml", fg: theme.secondaryText, bg: theme.controlFill)
                        }
                        if !referencingHosts.isEmpty {
                            let count = referencingHosts.count
                            rowBadge(
                                "\(count) \(count == 1 ? "host" : "hosts")",
                                fg: theme.accentOnSoft,
                                bg: theme.accentSoft
                            )
                            .help("Used by: \(referencingHosts.joined(separator: ", "))")
                        }
                    }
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
            HStack(spacing: 6) {
                Button(action: onEdit) {
                    Image(systemName: "info.circle")
                        .font(.system(size: 15, weight: .regular))
                        .foregroundStyle(editDisabledReason == nil ? theme.secondaryText : theme.tertiaryText.opacity(0.45))
                        .frame(width: 24, height: 24)
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .disabled(editDisabledReason != nil)
                .help(editDisabledReason ?? "Edit tunnel\u{2026}")
                .accessibilityLabel("Edit \(profile.name)")

                Button(action: onDelete) {
                    Image(systemName: profile.isReadOnlyOverride ? "arrow.counterclockwise" : "trash")
                        .font(.system(size: 13.5, weight: .regular))
                        .foregroundStyle(deleteDisabledReason == nil ? theme.secondaryText : theme.tertiaryText.opacity(0.45))
                        .frame(width: 24, height: 24)
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .disabled(deleteDisabledReason != nil)
                .help(deleteDisabledReason ?? (profile.isReadOnlyOverride
                    ? "Reset override to config.toml\u{2026}"
                    : "Remove tunnel\u{2026}"))
                .accessibilityLabel(profile.isReadOnlyOverride
                    ? "Reset \(profile.name) override"
                    : "Remove \(profile.name)")
            }
        }
        .frame(minHeight: 36)
    }

    private func rowBadge(_ text: String, fg: Color, bg: Color) -> some View {
        Text(text)
            .font(.system(size: 10.5, weight: .medium))
            .foregroundStyle(fg)
            .padding(.horizontal, 6)
            .padding(.vertical, 1.5)
            .background(bg, in: Capsule())
    }
}

/// Password/key input styled identically to `ThemedInputField`.
private struct ThemedSecureField: View {
    let label: String
    let placeholder: String
    @Binding var text: String
    var onSubmitAction: (() -> Void)? = nil
    @Environment(\.settingsTheme) private var theme
    @Environment(\.isEnabled) private var isEnabled
    @FocusState private var isFocused: Bool

    var body: some View {
        SecureField(label, text: $text, prompt: Text(placeholder).foregroundStyle(theme.tertiaryText))
            .textFieldStyle(.plain)
            .foregroundStyle(theme.primaryText)
            .accessibilityLabel(label)
            .focused($isFocused)
            .onSubmit { onSubmitAction?() }
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .fill(theme.inputBackground)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .strokeBorder(isFocused ? theme.accent : theme.inputBorder, lineWidth: isFocused ? 1.5 : 1)
            )
            .opacity(isEnabled ? 1 : 0.55)
    }
}

/// Sheet for importing a standard `wg-quick` `.conf` file (copy into 0600 settings.toml or link path).
@MainActor
private struct ImportWireGuardSheet: View {
    let initialURL: URL
    let existingNames: Set<String>
    @ObservedObject var remotes: RemoteHosts
    let filePanelService: FilePanelService
    let onDismiss: () -> Void

    @Environment(\.settingsTheme) private var theme
    @State private var fileURL: URL
    @State private var name: String
    @State private var storageMode = "import"
    @State private var saving = false
    @State private var failure: String?

    private static let storageChoices = [
        SettingSegmentedChoice(value: "import", label: "Import into settings.toml", symbol: nil),
        SettingSegmentedChoice(value: "link", label: "Link file path", symbol: nil),
    ]

    init(
        initialURL: URL,
        existingNames: Set<String>,
        remotes: RemoteHosts,
        filePanelService: FilePanelService = .shared,
        onDismiss: @escaping () -> Void
    ) {
        self.initialURL = initialURL
        self.existingNames = existingNames
        self.remotes = remotes
        self.filePanelService = filePanelService
        self.onDismiss = onDismiss
        _fileURL = State(initialValue: initialURL)
        _name = State(initialValue: WireGuardProfileRules.uniqueSuggestedName(
            fromConfFilename: initialURL.path,
            existing: existingNames
        ))
    }

    private var trimmedName: String { name.trimmingCharacters(in: .whitespacesAndNewlines) }
    private var referenceFile: Bool { storageMode == "link" }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Import WireGuard Configuration")
                .font(.headline)
                .foregroundStyle(theme.primaryText)
            Text("Choose a tunnel name and whether to copy the settings into private 0600 settings.toml or link the file directly.")
                .font(.callout)
                .foregroundStyle(theme.secondaryText)
                .fixedSize(horizontal: false, vertical: true)

            SettingsCard(padding: 12) {
                VStack(alignment: .leading, spacing: 10) {
                    HStack(spacing: 12) {
                        Text("File")
                            .font(.callout.weight(.medium))
                            .foregroundStyle(theme.primaryText)
                            .frame(width: 72, alignment: .leading)
                        Text(fileURL.path)
                            .font(.system(size: 12, design: .monospaced))
                            .foregroundStyle(theme.secondaryText)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .frame(maxWidth: .infinity, alignment: .leading)
                        Button("Choose\u{2026}") { chooseDifferentFile() }
                            .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                    }
                    ThemedHairline()
                    HStack(spacing: 12) {
                        Text("Name")
                            .font(.callout.weight(.medium))
                            .foregroundStyle(theme.primaryText)
                            .frame(width: 72, alignment: .leading)
                        VStack(alignment: .leading, spacing: 4) {
                            ThemedInputField(placeholder: "home", text: $name, onSubmitAction: submit)
                            if existingNames.contains(trimmedName) {
                                Text("Replaces existing tunnel \"\(trimmedName)\".")
                                    .font(.caption)
                                    .foregroundStyle(theme.warningOnSoft)
                            }
                        }
                    }
                    ThemedHairline()
                    VStack(alignment: .leading, spacing: 6) {
                        HStack(spacing: 12) {
                            Text("Storage")
                                .font(.callout.weight(.medium))
                                .foregroundStyle(theme.primaryText)
                                .frame(width: 72, alignment: .leading)
                            ThemedSegmentedControl(
                                choices: Self.storageChoices,
                                selectedValue: storageMode,
                                onSelect: { storageMode = $0 }
                            )
                        }
                        Text(referenceFile
                            ? "Stores config_file without duplicating keys. The .conf file must have 0600 or 0400 permissions."
                            : "Parses the .conf file and saves its fields into private 0600 settings.toml.")
                            .font(.caption)
                            .foregroundStyle(theme.secondaryText)
                            .padding(.leading, 84)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            }
            .disabled(saving)

            if let failure {
                errorBanner(failure)
            }

            HStack(spacing: 8) {
                if saving {
                    ProgressView()
                        .controlSize(.small)
                    Text("Importing\u{2026}")
                        .foregroundStyle(theme.secondaryText)
                }
                Spacer()
                Button("Cancel", action: onDismiss)
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                    .keyboardShortcut(.cancelAction)
                Button("Import", action: submit)
                    .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                    .keyboardShortcut(.defaultAction)
                    .disabled(saving || trimmedName.isEmpty)
            }
        }
        .padding(20)
        .frame(width: 520)
        .background(theme.windowBackground)
        .onChange(of: name) { _, _ in failure = nil }
        .onChange(of: storageMode) { _, _ in failure = nil }
    }

    private func errorBanner(_ message: String) -> some View {
        Label {
            Text(message)
                .foregroundStyle(theme.primaryText)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
        } icon: {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(theme.warningOnSoft)
        }
        .font(.callout)
    }

    private func chooseDifferentFile() {
        WireGuardSettingsView.presentConfFilePicker(using: filePanelService, window: nil) { url in
            WireGuardSettingsView.applySelectedConfURL(
                url,
                fileURL: &fileURL,
                failure: &failure,
                name: &name,
                existingNames: existingNames
            )
        }
    }

    private func submit() {
        if let err = WireGuardProfileRules.validateName(trimmedName) {
            failure = err
            return
        }
        saving = true
        failure = nil
        remotes.importWireGuardConf(
            name: trimmedName,
            path: fileURL.path,
            referenceFile: referenceFile
        ) { error in
            saving = false
            if let error {
                failure = error
            } else {
                onDismiss()
            }
        }
    }
}

/// Sheet for creating or editing a `[wireguard.<name>]` tunnel profile.
/// Existing secrets are never loaded back into the UI; blank key fields preserve stored keys on edit.
@MainActor
private struct WireGuardEditorSheet: View {
    let existing: WireGuardProfileEntry?
    let existingNames: Set<String>
    @ObservedObject var remotes: RemoteHosts
    let onDismiss: () -> Void

    @Environment(\.settingsTheme) private var theme
    @State private var name = ""
    @State private var configFile = ""
    @State private var endpoint = ""
    @State private var serverPublicKey = ""
    @State private var address = ""
    @State private var privateKey = ""
    @State private var presharedKey = ""
    @State private var clearPresharedKey = false
    @State private var allowedIPs = ""
    @State private var mtu = ""
    @State private var persistentKeepalive = ""
    @State private var saving = false
    @State private var failure: String?

    private var isEditing: Bool { existing != nil }
    private var trimmedName: String { name.trimmingCharacters(in: .whitespacesAndNewlines) }

    private var privateKeyPlaceholder: String {
        if let existing {
            if existing.privateKeyFile != nil {
                return "Unchanged (from key file)"
            }
            if existing.hasPrivateKey {
                return "Unchanged (stored)"
            }
            if !configFile.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                return "Unchanged (from .conf file)"
            }
        }
        return "Base64 private key (required)"
    }

    private var presharedKeyPlaceholder: String {
        if clearPresharedKey {
            return "Will be removed on save"
        }
        if let existing, existing.hasPresharedKey {
            return existing.presharedKeyFile != nil ? "Unchanged (from key file)" : "Unchanged (stored)"
        }
        return "Optional"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(isEditing ? "Edit WireGuard Tunnel" : "Add WireGuard Tunnel")
                .font(.headline)
                .foregroundStyle(theme.primaryText)
            Text(isEditing
                ? "Changes are saved to private 0600 settings.toml. Leave key fields blank to keep the existing stored keys."
                : "Configure a userspace WireGuard tunnel saved privately to settings.toml (0600).")
                .font(.callout)
                .foregroundStyle(theme.secondaryText)
                .fixedSize(horizontal: false, vertical: true)

            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    SettingsCard(padding: 12) {
                        VStack(alignment: .leading, spacing: 10) {
                            formRow("Name") {
                                if isEditing {
                                    Text(name)
                                        .font(.system(size: 13, weight: .medium, design: .monospaced))
                                        .foregroundStyle(theme.primaryText)
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                } else {
                                    VStack(alignment: .leading, spacing: 4) {
                                        ThemedInputField(placeholder: "home", text: $name)
                                        if existingNames.contains(trimmedName) {
                                            Text("Replaces existing tunnel \"\(trimmedName)\".")
                                                .font(.caption)
                                                .foregroundStyle(theme.warningOnSoft)
                                        }
                                    }
                                }
                            }
                            if existing?.isLinkedConfigFile == true {
                                ThemedHairline()
                                formRow("Config file") {
                                    ThemedInputField(
                                        placeholder: "~/.config/thurm/wg.conf",
                                        text: $configFile
                                    )
                                }
                            }
                            ThemedHairline()
                            formRow("Endpoint") {
                                ThemedInputField(placeholder: "vpn.example.com:51820", text: $endpoint)
                            }
                            ThemedHairline()
                            formRow("Server key") {
                                ThemedInputField(
                                    placeholder: "Server public key (base64, 44 chars)",
                                    text: $serverPublicKey
                                )
                            }
                            ThemedHairline()
                            formRow("Address") {
                                ThemedInputField(placeholder: "10.0.10.2/24", text: $address)
                            }
                        }
                    }

                    SettingsCard(padding: 12) {
                        VStack(alignment: .leading, spacing: 10) {
                            formRow("Private key") {
                                VStack(alignment: .leading, spacing: 4) {
                                    ThemedSecureField(
                                        label: "Private key",
                                        placeholder: privateKeyPlaceholder,
                                        text: $privateKey
                                    )
                                    if let keyFile = existing?.privateKeyFile, !keyFile.isEmpty {
                                        Text("Currently loaded from \(keyFile). Enter a key to replace inline.")
                                            .font(.caption)
                                            .foregroundStyle(theme.secondaryText)
                                            .lineLimit(1)
                                            .truncationMode(.middle)
                                    }
                                }
                            }
                            ThemedHairline()
                            formRow("Preshared key") {
                                HStack(spacing: 8) {
                                    ThemedSecureField(
                                        label: "Preshared key",
                                        placeholder: presharedKeyPlaceholder,
                                        text: $presharedKey
                                    )
                                    .disabled(clearPresharedKey)
                                    if existing?.hasPresharedKey == true {
                                        Button(clearPresharedKey ? "Keep" : "Clear") {
                                            clearPresharedKey.toggle()
                                            if clearPresharedKey { presharedKey = "" }
                                        }
                                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                                        .help(clearPresharedKey
                                            ? "Keep the stored preshared key"
                                            : "Remove the stored preshared key on save")
                                    }
                                }
                            }
                        }
                    }

                    SettingsCard(padding: 12) {
                        VStack(alignment: .leading, spacing: 10) {
                            formRow("Allowed IPs") {
                                ThemedInputField(
                                    placeholder: "0.0.0.0/0, ::/0 (default)",
                                    text: $allowedIPs
                                )
                            }
                            ThemedHairline()
                            formRow("MTU") {
                                ThemedInputField(placeholder: "1280 (1280–1420)", text: $mtu)
                            }
                            ThemedHairline()
                            formRow("Keepalive (s)") {
                                ThemedInputField(
                                    placeholder: "25 (0 disables)",
                                    text: $persistentKeepalive
                                )
                            }
                        }
                    }
                }
            }
            .frame(maxHeight: 430)
            .disabled(saving)

            if let failure {
                Label {
                    Text(failure)
                        .foregroundStyle(theme.primaryText)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                } icon: {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(theme.warningOnSoft)
                }
                .font(.callout)
            }

            HStack(spacing: 8) {
                if saving {
                    ProgressView()
                        .controlSize(.small)
                    Text("Saving\u{2026}")
                        .foregroundStyle(theme.secondaryText)
                }
                Spacer()
                Button("Cancel", action: onDismiss)
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                    .keyboardShortcut(.cancelAction)
                Button(isEditing ? "Save" : "Add", action: submit)
                    .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                    .keyboardShortcut(.defaultAction)
                    .disabled(saving || trimmedName.isEmpty)
            }
        }
        .padding(20)
        .frame(width: 520)
        .background(theme.windowBackground)
        .onAppear(perform: populateFromExisting)
        .onChange(of: name) { _, _ in failure = nil }
        .onChange(of: configFile) { _, _ in failure = nil }
        .onChange(of: endpoint) { _, _ in failure = nil }
        .onChange(of: serverPublicKey) { _, _ in failure = nil }
        .onChange(of: address) { _, _ in failure = nil }
        .onChange(of: privateKey) { _, _ in failure = nil }
        .onChange(of: presharedKey) { _, _ in failure = nil }
        .onChange(of: clearPresharedKey) { _, _ in failure = nil }
        .onChange(of: allowedIPs) { _, _ in failure = nil }
        .onChange(of: mtu) { _, _ in failure = nil }
        .onChange(of: persistentKeepalive) { _, _ in failure = nil }
    }

    private func formRow<Content: View>(_ label: String, @ViewBuilder content: () -> Content) -> some View {
        HStack(alignment: .center, spacing: 12) {
            Text(label)
                .font(.callout.weight(.medium))
                .foregroundStyle(theme.primaryText)
                .frame(width: 96, alignment: .leading)
            content()
                .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func populateFromExisting() {
        guard let existing else { return }
        name = existing.name
        configFile = existing.configFile ?? ""
        endpoint = existing.endpoint ?? ""
        serverPublicKey = existing.serverPublicKey ?? ""
        address = existing.address ?? ""
        // Never populate secret fields from SettingsDocument (secrets remain redacted in Rust).
        privateKey = ""
        presharedKey = ""
        clearPresharedKey = false
        allowedIPs = existing.allowedIPs?.joined(separator: ", ") ?? ""
        mtu = existing.mtu.map(String.init) ?? ""
        persistentKeepalive = existing.persistentKeepalive.map(String.init) ?? ""
    }

    private func submit() {
        let effectivePsk = clearPresharedKey ? "" : presharedKey
        if let err = WireGuardProfileRules.validateDraft(
            name: trimmedName,
            isEditing: isEditing,
            hasExistingPrivateKey: existing?.hasPrivateKey == true,
            configFile: configFile,
            endpoint: endpoint,
            serverPublicKey: serverPublicKey,
            address: address,
            privateKey: privateKey,
            presharedKey: effectivePsk,
            allowedIPs: allowedIPs,
            mtu: mtu,
            persistentKeepalive: persistentKeepalive
        ) {
            failure = err
            return
        }

        let payload = WireGuardProfileRules.buildSavePayload(
            isEditing: isEditing,
            configFile: configFile,
            endpoint: endpoint,
            serverPublicKey: serverPublicKey,
            address: address,
            privateKey: privateKey,
            presharedKey: effectivePsk,
            clearPresharedKey: clearPresharedKey,
            allowedIPs: allowedIPs,
            mtu: mtu,
            persistentKeepalive: persistentKeepalive
        )
        saving = true
        failure = nil
        remotes.saveWireGuard(
            name: trimmedName,
            payload: payload,
            preserveExistingSecrets: isEditing
        ) { error in
            saving = false
            if let error {
                failure = error
            } else {
                onDismiss()
            }
        }
    }
}
