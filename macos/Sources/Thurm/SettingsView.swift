import AppKit
import SwiftUI

/// Speakable VoiceOver and Voice Control labels for Settings controls and icon-only actions.
enum SettingsAccessibility {
    static let searchSettingsLabel = "Search Settings"
    static let clearSearchLabel = "Clear search"
    static let searchFontsLabel = "Search fonts"

    static func resetLabel(for itemLabel: String) -> String {
        "Reset \(itemLabel)"
    }

    static func resetNotificationStateLabel(for state: String) -> String {
        "Reset \(state) notifications"
    }

    static func showInSectionLabel(itemLabel: String, sectionLabel: String) -> String {
        "Show \(itemLabel) in \(sectionLabel)"
    }

    static func removeSchemeLabel(for scheme: String) -> String {
        "Remove \(scheme) scheme"
    }

    static func notificationMatrixCellLabel(stateTitle: String, columnTitle: String) -> String {
        "\(stateTitle) \(columnTitle)"
    }

    static func numericValueLabel(for label: String) -> String {
        "\(label) value"
    }

    static func colorSourceLabel(for label: String) -> String {
        "\(label) source"
    }
}

/// The settings window's content: a seamless full-height themed sidebar on the left and a
/// 52pt unified header + calm grouped card canvas on the right (or search results across sections).
@MainActor
struct SettingsView: View {
    @ObservedObject var store: SettingsStore
    @FocusState private var searchFocused: Bool
    @Environment(\.colorSchemeContrast) private var colorSchemeContrast
    @Environment(\.legibilityWeight) private var legibilityWeight

    var body: some View {
        let theme = store.theme.adapted(
            increaseContrast: store.theme.increaseContrast || colorSchemeContrast == .increased,
            boldText: store.theme.boldText || legibilityWeight == .bold
        )
        HStack(spacing: 0) {
            SettingsSidebar(store: store, searchFocused: $searchFocused)
                .frame(width: 232)
            Rectangle()
                .fill(theme.rowDivider)
                .frame(width: 1)
            DetailPane(store: store)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .background(theme.windowBackground)
        .foregroundStyle(theme.primaryText)
        .environment(\.settingsTheme, theme)
        .preferredColorScheme(theme.colorScheme)
        .ignoresSafeArea(.container, edges: .top)
        .background {
            Group {
                Button("") { searchFocused = true }
                    .keyboardShortcut("f", modifiers: .command)
                Button("") { store.goBack() }
                    .keyboardShortcut("[", modifiers: .command)
                Button("") { store.goForward() }
                    .keyboardShortcut("]", modifiers: .command)
            }
            .hidden()
        }
        .onExitCommand {
            if !store.query.isEmpty {
                store.query = ""
            }
        }
    }
}

// MARK: - Sidebar

@MainActor
private struct SettingsSidebar: View {
    @ObservedObject var store: SettingsStore
    var searchFocused: FocusState<Bool>.Binding
    @Environment(\.settingsTheme) private var theme
    @State private var hoveredSection: String?
    @State private var isDaemonHovered = false
    @State private var isFooterHovered = false

    private var activeTheme: Theme { SessionManager.shared.config.theme }

    private var groupedSections: [[SettingSection]] {
        SettingsSidebarGroups.grouped(store.sections)
    }

    private var flatOrderedSections: [SettingSection] {
        groupedSections.flatMap { $0 }
    }

    var body: some View {
        VStack(spacing: 0) {
            Color.clear
                .frame(height: 44)
                .background(WindowDragArea())

            searchBar
                .padding(.horizontal, 12)
                .padding(.bottom, 10)

            daemonStatusItem
                .padding(.horizontal, 8)
                .padding(.bottom, 10)

            ScrollView {
                LazyVStack(alignment: .leading, spacing: 12) {
                    ForEach(groupedSections, id: \.first?.id) { group in
                        VStack(spacing: 2) {
                            ForEach(group) { section in
                                let isSelected = store.query.isEmpty && store.selectedSection == section.id
                                Button {
                                    store.selectedSection = section.id
                                } label: {
                                    SidebarSectionRow(
                                        section: section,
                                        isSelected: isSelected,
                                        isHovered: hoveredSection == section.id,
                                        hasOverrides: store.doc?.overriddenSections.contains(section.id) == true
                                    )
                                }
                                .buttonStyle(.plain)
                                .accessibilityLabel(section.label)
                                .accessibilityAddTraits(isSelected ? .isSelected : [])
                                .onHover { over in
                                    hoveredSection = over ? section.id : (hoveredSection == section.id ? nil : hoveredSection)
                                }
                            }
                        }
                    }
                }
                .padding(.horizontal, 8)
                .padding(.top, 2)
                .padding(.bottom, 10)
            }
            .onMoveCommand { direction in
                let sections = flatOrderedSections
                guard !sections.isEmpty else { return }
                let currentIndex = sections.firstIndex { $0.id == store.selectedSection } ?? 0
                switch direction {
                case .up:
                    store.selectedSection = sections[max(0, currentIndex - 1)].id
                case .down:
                    store.selectedSection = sections[min(sections.count - 1, currentIndex + 1)].id
                default:
                    break
                }
            }

            ThemedHairline()
            footerBar
        }
        .frame(maxHeight: .infinity)
        .background(theme.sidebarBackground)
    }

    private var searchBar: some View {
        HStack(spacing: 7) {
            Image(systemName: "magnifyingglass")
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(searchFocused.wrappedValue ? theme.accent : theme.secondaryText)
            TextField(
                SettingsAccessibility.searchSettingsLabel,
                text: $store.query,
                prompt: Text("Search Settings").foregroundStyle(theme.tertiaryText)
            )
            .textFieldStyle(.plain)
            .font(theme.font(size: 12.5))
            .foregroundStyle(theme.primaryText)
            .accessibilityLabel(SettingsAccessibility.searchSettingsLabel)
            .focused(searchFocused)
            .onExitCommand {
                if !store.query.isEmpty {
                    store.query = ""
                } else {
                    searchFocused.wrappedValue = false
                }
            }
            if !store.query.isEmpty {
                Button {
                    store.query = ""
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .font(.system(size: 12))
                        .foregroundStyle(theme.secondaryText)
                }
                .buttonStyle(.plain)
                .accessibilityLabel(SettingsAccessibility.clearSearchLabel)
                .help("Clear search (Esc)")
            }
        }
        .padding(.horizontal, 10)
        .frame(height: 30)
        .background(
            Capsule()
                .fill(theme.inputBackground)
        )
        .overlay(
            Capsule()
                .strokeBorder(
                    searchFocused.wrappedValue ? theme.accent : theme.inputBorder,
                    lineWidth: searchFocused.wrappedValue ? 1.5 : 0.75
                )
        )
    }

    private var daemonStatusItem: some View {
        HStack(spacing: 10) {
            Button {
                if store.sections.contains(where: { $0.id == "session" }) {
                    store.selectedSection = "session"
                } else {
                    DiagnosticsWindowController.shared.show()
                }
            } label: {
                HStack(spacing: 10) {
                    daemonAppBadge
                    VStack(alignment: .leading, spacing: 1) {
                        Text("Daemon")
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(theme.primaryText)
                            .lineLimit(1)
                        HStack(spacing: 5) {
                            Circle()
                                .fill(store.isDaemonConnected ? theme.success : theme.warning)
                                .frame(width: 6, height: 6)
                            Text(store.isDaemonConnected ? "Running" : "Disconnected")
                                .font(.system(size: 11))
                                .foregroundStyle(theme.secondaryText)
                                .lineLimit(1)
                        }
                    }
                    Spacer(minLength: 4)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help("Open Session settings")

            Button {
                DiagnosticsWindowController.shared.show()
            } label: {
                Image(systemName: "info.circle")
                    .font(.system(size: 13))
                    .foregroundStyle(theme.secondaryText)
                    .frame(width: 22, height: 22)
                    .contentShape(Circle())
            }
            .buttonStyle(.plain)
            .help("Open Diagnostics\u{2026}")
            .accessibilityLabel("Open Diagnostics")
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(isDaemonHovered ? theme.sidebarHoverFill : Color.clear)
        )
        .onHover { isDaemonHovered = $0 }
    }

    @ViewBuilder
    private var daemonAppBadge: some View {
        if let appIcon = NSApp?.applicationIconImage {
            Image(nsImage: appIcon)
                .resizable()
                .aspectRatio(contentMode: .fit)
                .frame(width: 28, height: 28)
                .clipShape(RoundedRectangle(cornerRadius: 6.5, style: .continuous))
        } else {
            ZStack {
                RoundedRectangle(cornerRadius: 6.5, style: .continuous)
                    .fill(theme.controlFill)
                Image(systemName: "terminal.fill")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(theme.primaryText)
            }
            .frame(width: 28, height: 28)
        }
    }

    private var footerBar: some View {
        Button {
            ThemeTweakerWindowController.shared.show()
        } label: {
            HStack(spacing: 8) {
                ThemeSwatchDots(
                    swatch: ThemeCatalog.Swatch.from(activeTheme),
                    fallbackDark: activeTheme.isDark
                )
                Text(activeTheme.name)
                    .font(.system(size: 12, weight: .medium))
                    .foregroundStyle(theme.primaryText)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Spacer(minLength: 4)
                Image(systemName: "slider.horizontal.3")
                    .font(.system(size: 11.5, weight: .medium))
                    .foregroundStyle(theme.secondaryText)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 6)
            .background(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .fill(isFooterHovered ? theme.sidebarHoverFill : Color.clear)
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { isFooterHovered = $0 }
        .padding(.horizontal, 8)
        .padding(.vertical, 7)
        .help("Customize active theme in Theme Tweaker")
    }
}

@MainActor
private struct SidebarSectionRow: View {
    let section: SettingSection
    let isSelected: Bool
    let isHovered: Bool
    let hasOverrides: Bool
    @Environment(\.settingsTheme) private var theme

    private var symbol: String {
        SettingsSectionIcons.resolvedSymbol(for: section.id)
    }

    var body: some View {
        HStack(spacing: 9) {
            SidebarSquircleIcon(sectionID: section.id, symbol: symbol)
            Text(section.label)
                .font(theme.font(size: 13, weight: .medium))
                .foregroundStyle(isSelected ? theme.primaryText : theme.primaryText.opacity(0.9))
                .lineLimit(1)
                .truncationMode(.tail)
            Spacer(minLength: 4)
            if hasOverrides {
                Circle()
                    .fill(theme.accent)
                    .frame(width: 5, height: 5)
                    .help("Contains overrides in settings.toml")
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 5)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(isSelected ? theme.sidebarSelectionFill : (isHovered ? theme.sidebarHoverFill : Color.clear))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(isSelected ? theme.sidebarSelectionStroke : Color.clear, lineWidth: 0.75)
        )
        .contentShape(Rectangle())
    }
}

// MARK: - Detail Canvas

/// One group of rows: a section's rows, or the search results of one of its subgroups.
private struct FormGroup: Identifiable {
    let id: String
    let title: String?
    let group: SettingGroup
}

@MainActor
private struct DetailPane: View {
    @ObservedObject var store: SettingsStore
    @Environment(\.settingsTheme) private var theme
    @State private var isMenuHovered = false

    var body: some View {
        let currentGroups = groups
        VStack(alignment: .leading, spacing: 0) {
            detailHeader(groups: currentGroups)
            ThemedHairline()
            if let notice = store.doc?.notice {
                NoticeBar(notice: notice, store: store)
                    .padding(.top, 12)
            }
            if store.doc == nil {
                emptyState(
                    title: "Settings could not be read",
                    subtitle: "Check that config.toml and settings.toml are readable.",
                    symbol: "exclamationmark.triangle"
                )
            } else if currentGroups.isEmpty {
                if store.query.isEmpty {
                    emptyState(
                        title: "No settings",
                        subtitle: "Select a section from the sidebar.",
                        symbol: "gearshape"
                    )
                } else {
                    emptyState(
                        title: "No Results for \"\(store.query)\"",
                        subtitle: "Try searching by setting name, key, or section.",
                        symbol: "magnifyingglass"
                    )
                }
            } else {
                ScrollViewReader { proxy in
                    ScrollView {
                        if store.query.isEmpty {
                            VStack(alignment: .leading, spacing: 20) {
                                ForEach(currentGroups) { formGroup in
                                    groupCard(formGroup)
                                }
                            }
                            .padding(.horizontal, 24)
                            .padding(.top, 18)
                            .padding(.bottom, 28)
                        } else {
                            LazyVStack(alignment: .leading, spacing: 20) {
                                ForEach(currentGroups) { formGroup in
                                    groupCard(formGroup)
                                }
                            }
                            .padding(.horizontal, 24)
                            .padding(.top, 18)
                            .padding(.bottom, 28)
                        }
                    }
                    .onAppear {
                        scrollToSpotlight(using: proxy)
                    }
                    .onChange(of: store.spotlightRequest) { _, _ in
                        scrollToSpotlight(using: proxy)
                    }
                    .onChange(of: store.selectedSection) { _, _ in
                        scrollToSpotlight(using: proxy)
                    }
                }
            }
        }
        .background(theme.windowBackground)
        .remoteHostSheets(store: store)
    }

    private func detailHeader(groups currentGroups: [FormGroup]) -> some View {
        HStack(spacing: 12) {
            historyPill

            HStack(spacing: 8) {
                Text(title)
                    .font(theme.font(size: 15, weight: .semibold))
                    .foregroundStyle(theme.primaryText)
                    .lineLimit(1)
                if !store.query.isEmpty {
                    let count = currentGroups.reduce(0) { $0 + $1.group.items.count }
                    Text("\(count) \(count == 1 ? "match" : "matches")")
                        .font(.system(size: 11.5, weight: .medium))
                        .foregroundStyle(theme.secondaryText)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 2.5)
                        .background(theme.controlFill, in: Capsule())
                        .overlay(Capsule().strokeBorder(theme.cardBorder, lineWidth: 0.5))
                }
            }

            Spacer(minLength: 12)

            Menu {
                Button("Open settings.toml") {
                    store.openOverlay()
                }
                Button("Show Files in Finder") {
                    store.revealFiles()
                }
                Divider()
                Button("Customize Theme\u{2026}") {
                    ThemeTweakerWindowController.shared.show()
                }
                Button("Diagnostics\u{2026}") {
                    DiagnosticsWindowController.shared.show()
                }
            } label: {
                Image(systemName: "ellipsis.circle")
                    .font(.system(size: 15, weight: .medium))
                    .foregroundStyle(theme.secondaryText)
                    .frame(width: 28, height: 28)
                    .background(
                        Circle()
                            .fill(isMenuHovered ? theme.controlFill : Color.clear)
                    )
                    .contentShape(Circle())
            }
            .menuStyle(.button)
            .buttonStyle(.plain)
            .menuIndicator(.hidden)
            .fixedSize()
            .onHover { isMenuHovered = $0 }
            .accessibilityLabel("Configuration files and tools")
            .help("Configuration files and tools")
        }
        .padding(.horizontal, 18)
        .frame(height: 52)
        .background(WindowDragArea())
    }

    private var historyPill: some View {
        HStack(spacing: 0) {
            Button {
                store.goBack()
            } label: {
                Image(systemName: "chevron.left")
                    .font(.system(size: 11.5, weight: .semibold))
                    .foregroundStyle(store.canGoBack ? theme.primaryText : theme.tertiaryText.opacity(0.45))
                    .frame(width: 28, height: 28)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(!store.canGoBack)
            .help("Back (\u{2318}[)")
            .accessibilityLabel("Back")

            Rectangle()
                .fill(theme.rowDivider)
                .frame(width: 1, height: 14)

            Button {
                store.goForward()
            } label: {
                Image(systemName: "chevron.right")
                    .font(.system(size: 11.5, weight: .semibold))
                    .foregroundStyle(store.canGoForward ? theme.primaryText : theme.tertiaryText.opacity(0.45))
                    .frame(width: 28, height: 28)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(!store.canGoForward)
            .help("Forward (\u{2318}])")
            .accessibilityLabel("Forward")
        }
        .frame(height: 28)
        .background(
            Capsule()
                .fill(theme.controlFill)
        )
        .overlay(
            Capsule()
                .strokeBorder(theme.cardBorder, lineWidth: 0.75)
        )
    }

    private func emptyState(title: String, subtitle: String, symbol: String) -> some View {
        VStack(spacing: 10) {
            Image(systemName: symbol)
                .font(.system(size: 28, weight: .light))
                .foregroundStyle(theme.tertiaryText)
            Text(title)
                .font(.headline)
                .foregroundStyle(theme.primaryText)
            Text(subtitle)
                .font(.callout)
                .foregroundStyle(theme.secondaryText)
                .multilineTextAlignment(.center)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .padding(32)
    }

    @ViewBuilder
    private func groupCard(_ formGroup: FormGroup) -> some View {
        let items = visibleItems(in: formGroup.group.items)
        if !items.isEmpty {
            if items.contains(where: { $0.key == "ssh_agent" || $0.key == "ssh_agent_socket" }) {
                SshAgentGroupView(
                    title: formGroup.title,
                    group: formGroup.group,
                    items: items,
                    store: store
                )
            } else if let remoteItem = items.first(where: { $0.key == "remote" }) {
                VStack(alignment: .leading, spacing: 20) {
                    VStack(alignment: .leading, spacing: 6) {
                        if formGroup.title != nil || !store.query.isEmpty {
                            SearchableSectionHeader(
                                title: formGroup.title ?? "Remote Hosts",
                                group: formGroup.group,
                                store: store
                            )
                            .padding(.leading, 4)
                        }
                        RemoteHostRows(item: remoteItem, store: store)
                            .id(remoteItem.key)
                    }

                    if store.query.isEmpty {
                        ConnectOtherDevicesCard(store: store)
                    }
                }
            } else if let wireguardItem = items.first(where: { $0.key == "wireguard" }) {
                VStack(alignment: .leading, spacing: 6) {
                    if formGroup.title != nil || !store.query.isEmpty {
                        SearchableSectionHeader(
                            title: formGroup.title ?? "WireGuard",
                            group: formGroup.group,
                            store: store
                        )
                        .padding(.leading, 4)
                    }
                    WireGuardSettingsView(item: wireguardItem, store: store)
                        .id(wireguardItem.key)
                }
            } else if items.contains(where: { $0.key.hasPrefix("agents.policy.") }) {
                PolicySettingsSection(items: items, store: store)
            } else {
                VStack(alignment: .leading, spacing: 6) {
                    if formGroup.title != nil || !store.query.isEmpty {
                        SearchableSectionHeader(title: formGroup.title, group: formGroup.group, store: store)
                            .padding(.leading, 4)
                    }
                    SettingsCard {
                        if formGroup.group.isMatrix {
                            NotificationMatrix(items: items, store: store)
                                .padding(.horizontal, 14)
                                .padding(.vertical, 10)
                                .id("notifications.matrix")
                                .settingSpotlight(
                                    isSpotlit: items.contains { $0.key == store.spotlightKey },
                                    theme: theme
                                )
                        } else {
                            ForEach(Array(items.enumerated()), id: \.element.key) { index, item in
                                if index > 0 {
                                    ThemedHairline()
                                        .padding(.leading, 14)
                                }
                                rowContent(for: item)
                            }
                        }
                    }
                }
            }
        }
    }

    @ViewBuilder
    private func rowContent(for item: SettingItem) -> some View {
        if item.kind == .theme {
            VStack(alignment: .leading, spacing: 0) {
                AppearanceThemeBanner(
                    activeTheme: SessionManager.shared.config.theme,
                    onCustomize: { ThemeTweakerWindowController.shared.show() }
                )
                .padding(.horizontal, 14)
                .padding(.top, 12)
                .padding(.bottom, 10)
                ThemedHairline()
                    .padding(.leading, 14)
                ThemeRow(item: item, store: store, slot: .light)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                    .id(item.key)
                    .settingSpotlight(isSpotlit: store.spotlightKey == item.key, theme: theme)
                ThemedHairline()
                    .padding(.leading, 14)
                ThemeRow(item: item, store: store, slot: .dark)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
            }
        } else if item.key == "tailscale.enabled" {
            TailscaleRows(item: item, store: store)
                .id(item.key)
                .settingSpotlight(isSpotlit: store.spotlightKey == item.key, theme: theme)
        } else if item.key == "keybindings" {
            KeybindingsRows(item: item, store: store)
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .id(item.key)
                .settingSpotlight(isSpotlit: store.spotlightKey == item.key, theme: theme)
        } else if item.key == "terminal.trusted_url_schemes" {
            TrustedURLSchemesRow(item: item, store: store)
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .id(item.key)
                .settingSpotlight(isSpotlit: store.spotlightKey == item.key, theme: theme)
        } else if item.key == "ai.api_key" {
            AiApiKeyRow(item: item, store: store)
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .id(item.key)
                .settingSpotlight(isSpotlit: store.spotlightKey == item.key, theme: theme)
        } else {
            SettingRow(item: item, store: store)
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .id(item.key)
                .settingSpotlight(isSpotlit: store.spotlightKey == item.key, theme: theme)
        }
    }

    private func visibleItems(in items: [SettingItem]) -> [SettingItem] {
        items.filter { item in
            if item.key == "ssh_agent_socket" {
                return store.setting("ssh_agent")?.text == SshAgentKind.custom.rawValue
                    || !item.text.isEmpty
                    || !store.query.isEmpty
                    || store.spotlightKey == item.key
                    || store.revealedKeysInSection.contains(item.key)
            }
            return true
        }
    }

    private var title: String {
        if !store.query.isEmpty { return "Search" }
        guard let id = store.selectedSection else { return "" }
        return store.doc?.label(ofSection: id) ?? id
    }

    private var groups: [FormGroup] {
        guard let doc = store.doc else { return [] }
        if store.query.isEmpty {
            guard let id = store.selectedSection else { return [] }
            return doc.groups(forSection: id).map { group in
                FormGroup(id: "\(id)/\(group.heading ?? "")", title: group.heading, group: group)
            }
        }
        return doc.groups(matching: store.query).flatMap { entry in
            SettingGroups.split(entry.items).map { group in
                let headingTitle = [doc.label(ofSection: entry.section.id), group.heading]
                    .compactMap { $0 }
                    .joined(separator: " \u{00B7} ")
                return FormGroup(id: "\(entry.section.id)/\(group.heading ?? "")", title: headingTitle, group: group)
            }
        }
    }

    private func scrollToSpotlight(using proxy: ScrollViewProxy) {
        guard let key = store.spotlightKey, store.query.isEmpty else { return }
        DispatchQueue.main.async {
            if Motion.reduced {
                proxy.scrollTo(key, anchor: .center)
            } else {
                withAnimation(.easeInOut(duration: 0.25)) {
                    proxy.scrollTo(key, anchor: .center)
                }
            }
        }
    }
}

private struct SearchableSectionHeader: View {
    let title: String?
    let group: SettingGroup
    @ObservedObject var store: SettingsStore
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        HStack {
            if let title {
                Text(title)
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(theme.primaryText)
            }
            if !store.query.isEmpty, let target = group.items.first {
                Spacer()
                Button {
                    store.selectSearchResult(target)
                } label: {
                    Label("Show in \(store.doc?.label(ofSection: target.section) ?? target.section)",
                          systemImage: "arrow.right.circle")
                        .font(.system(size: 12, weight: .medium))
                        .foregroundStyle(theme.accent)
                }
                .buttonStyle(.plain)
            }
        }
    }
}

extension View {
    @ViewBuilder
    func settingSpotlight(isSpotlit: Bool, theme: SettingsTheme) -> some View {
        self
            .background(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(isSpotlit ? theme.spotlightFill : Color.clear)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .stroke(isSpotlit ? theme.spotlightStroke : Color.clear, lineWidth: 1.5)
            )
            .animation(Motion.reduced ? nil : .easeInOut(duration: 0.2), value: isSpotlit)
    }
}

/// The one-line note on config.toml and settings.toml, above the cards.
private struct NoticeBar: View {
    let notice: SettingsNotice
    let store: SettingsStore
    @Environment(\.settingsTheme) private var theme

    private var iconColor: Color { notice.isError ? theme.dangerOnSoft : theme.warningOnSoft }
    private var backgroundFill: Color { notice.isError ? theme.dangerSoft : theme.warningSoft }
    private var borderStroke: Color { (notice.isError ? theme.danger : theme.warning).opacity(0.32) }

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: notice.isError ? "exclamationmark.triangle.fill" : "info.circle.fill")
                .foregroundStyle(iconColor)
            Text(notice.text)
                .font(.callout)
                .foregroundStyle(theme.primaryText)
                .lineLimit(2)
                .truncationMode(.tail)
                .help(notice.text)
            Spacer(minLength: 12)
            Button("Show in Finder") { store.revealFiles() }
                .font(.callout.weight(.medium))
                .foregroundStyle(theme.accentOnSoft)
                .buttonStyle(.plain)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
        .background(
            backgroundFill,
            in: RoundedRectangle(cornerRadius: 9, style: .continuous)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 9, style: .continuous)
                .strokeBorder(borderStroke, lineWidth: 1)
        )
        .padding(.horizontal, 24)
        .padding(.bottom, 10)
    }
}

// MARK: - Rows

/// A row: the label with its description on the left, the control in a column of its own on the
/// right, and Reset (when settings.toml sets the value) after it. For supported options, also
/// shows a live vector pictogram picker beneath the row, and in Search mode clicking the label
/// jumps straight to that row in its section with Search Spotlight.
struct SettingRow: View {
    let item: SettingItem
    let store: SettingsStore
    @Environment(\.settingsTheme) private var theme

    private var downloadAutomaticallyEnabled: Bool {
        (store.setting("updates.download_automatically")?.value as? NSNumber)?.boolValue == true
    }

    private var pictograms: [SettingPictogramOption]? {
        item.row == nil ? SettingsPictogramCatalog.options(for: item.key) : nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .center, spacing: 16) {
                VStack(alignment: .leading, spacing: 3) {
                    RowLabel(item: item)
                    if item.key == "updates.quiet_update_relaunch" && !downloadAutomaticallyEnabled {
                        Text("Requires Download automatically")
                            .font(.system(size: 11.5))
                            .foregroundStyle(theme.tertiaryText)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
                .onTapGesture {
                    if !store.query.isEmpty {
                        store.selectSearchResult(item)
                    }
                }

                HStack(spacing: 8) {
                    if !store.query.isEmpty {
                        let sectionLabel = store.doc?.label(ofSection: item.section) ?? item.section
                        Button {
                            store.selectSearchResult(item)
                        } label: {
                            Image(systemName: "arrow.right.circle")
                                .foregroundStyle(theme.accent)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel(
                            SettingsAccessibility.showInSectionLabel(
                                itemLabel: item.label,
                                sectionLabel: sectionLabel
                            )
                        )
                        .help("Show in \(sectionLabel)")
                    }
                    SettingControl(item: item, store: store)
                        .disabled(item.key == "updates.quiet_update_relaunch" && !downloadAutomaticallyEnabled)
                    ResetSlot(item: item, store: store)
                }
            }
            .frame(minHeight: 20)

            if let pictograms {
                SettingPictogramPicker(
                    options: pictograms,
                    selectedValue: item.text,
                    onSelect: { store.commit(item.key, $0) }
                )
            }
        }
    }
}

/// Settings › Remotes › SSH Agent: provider card (borderless inline popup + conditional custom socket)
/// and live socket availability footnote directly below the card.
@MainActor
private struct SshAgentGroupView: View {
    let title: String?
    let group: SettingGroup
    let items: [SettingItem]
    @ObservedObject var store: SettingsStore
    @StateObject private var probe = SshAgentStatusModel()
    @Environment(\.settingsTheme) private var theme

    private var agentItem: SettingItem? { items.first { $0.key == "ssh_agent" } ?? store.setting("ssh_agent") }
    private var agentValue: String { agentItem?.text ?? "system" }
    private var customSocket: String { store.setting("ssh_agent_socket")?.text ?? "" }

    private var agentTitle: String {
        if let kind = SshAgentKind(rawValue: agentValue) {
            return kind.label
        }
        return agentValue.isEmpty ? "System" : SettingText.optionTitle(agentValue)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if title != nil || !store.query.isEmpty {
                SearchableSectionHeader(title: title, group: group, store: store)
                    .padding(.leading, 4)
            }

            SettingsCard {
                ForEach(Array(items.enumerated()), id: \.element.key) { index, item in
                    if index > 0 {
                        ThemedHairline()
                            .padding(.leading, 14)
                    }
                    if item.key == "ssh_agent" {
                        HStack(alignment: .center, spacing: 16) {
                            RowLabel(item: item)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .contentShape(Rectangle())
                                .onTapGesture {
                                    if !store.query.isEmpty {
                                        store.selectSearchResult(item)
                                    }
                                }
                            HStack(spacing: 8) {
                                if !store.query.isEmpty {
                                    let sectionLabel = store.doc?.label(ofSection: item.section) ?? item.section
                                    Button {
                                        store.selectSearchResult(item)
                                    } label: {
                                        Image(systemName: "arrow.right.circle")
                                            .foregroundStyle(theme.accent)
                                    }
                                    .buttonStyle(.plain)
                                    .accessibilityLabel(
                                        SettingsAccessibility.showInSectionLabel(
                                            itemLabel: item.label,
                                            sectionLabel: sectionLabel
                                        )
                                    )
                                    .help("Show in \(sectionLabel)")
                                }
                                ThemedPopupPicker(title: agentTitle, accessibilityLabel: item.label) {
                                    Picker(item.label, selection: Binding(
                                        get: { item.text },
                                        set: { store.commit(item.key, $0) }
                                    )) {
                                        ForEach(SshAgentKind.allCases, id: \.rawValue) { agent in
                                            Text(agent.label).tag(agent.rawValue)
                                        }
                                        if SshAgentKind(rawValue: item.text) == nil && !item.text.isEmpty {
                                            Text(SettingText.optionTitle(item.text)).tag(item.text)
                                        }
                                    }
                                    .pickerStyle(.inline)
                                    .labelsHidden()
                                    .accessibilityLabel(item.label)
                                }
                                ResetSlot(item: item, store: store)
                            }
                        }
                        .frame(minHeight: 20)
                        .padding(.horizontal, 14)
                        .padding(.vertical, 10)
                        .id(item.key)
                        .settingSpotlight(isSpotlit: store.spotlightKey == item.key, theme: theme)
                    } else {
                        SettingRow(item: item, store: store)
                            .padding(.horizontal, 14)
                            .padding(.vertical, 10)
                            .id(item.key)
                            .settingSpotlight(isSpotlit: store.spotlightKey == item.key, theme: theme)
                    }
                }
            }

            if agentItem != nil {
                HStack(spacing: 6) {
                    Image(systemName: "info.circle")
                        .font(.system(size: 11.5))
                        .foregroundStyle(statusColor)
                    Text(footnoteText)
                        .font(.system(size: 11.5))
                        .foregroundStyle(theme.secondaryText)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .textSelection(.enabled)
                    if probe.isChecking {
                        ProgressView()
                            .controlSize(.mini)
                    }
                    Spacer(minLength: 8)
                    Button {
                        probe.refresh(agentRaw: agentValue, customSocket: customSocket)
                    } label: {
                        Image(systemName: "arrow.clockwise")
                            .font(.system(size: 11, weight: .medium))
                            .foregroundStyle(theme.secondaryText)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Re-check SSH agent socket")
                    .help("Re-check SSH agent socket")
                }
                .padding(.horizontal, 4)
                .padding(.top, 2)
            }
        }
        .onAppear { probe.refresh(agentRaw: agentValue, customSocket: customSocket) }
        .onDisappear { probe.cancel() }
        .onChange(of: agentValue) { _, newAgent in
            probe.refresh(agentRaw: newAgent, customSocket: customSocket)
        }
        .onChange(of: customSocket) { _, newSocket in
            probe.refresh(agentRaw: agentValue, customSocket: newSocket)
        }
    }

    private var footnoteText: String {
        guard let availability = probe.availability else {
            return "Checking SSH agent socket\u{2026}"
        }
        if let detail = availability.detailText, !detail.isEmpty {
            return "\(availability.statusText) \u{2014} \(detail)"
        }
        return availability.statusText
    }

    private var statusColor: Color {
        switch probe.availability {
        case .available: return theme.success
        case .notFound: return theme.warning
        case .unsafePermissions, .invalid: return theme.danger
        case .notConfigured, nil: return theme.tertiaryText
        }
    }
}

/// The Reset button of a row, or the same space left empty.
struct ResetSlot: View {
    let item: SettingItem
    let store: SettingsStore
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        Group {
            if item.isOverridden {
                Button {
                    store.commit(item.key, NSNull())
                } label: {
                    Image(systemName: "arrow.uturn.backward")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(theme.secondaryText)
                        .frame(width: 20, height: 20)
                        .background(theme.controlFill, in: Circle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(SettingsAccessibility.resetLabel(for: item.label))
                .help("Reset to the config.toml or default value")
            } else {
                Color.clear
            }
        }
        .frame(width: 20)
    }
}

private struct RowLabel: View {
    let item: SettingItem
    var title: String?
    @Environment(\.settingsTheme) private var theme

    private var tooltipText: String {
        switch item.source {
        case .overlay:
            return item.doc.isEmpty ? "Set in settings.toml" : "\(item.doc)\n\nSet in settings.toml."
        case .file:
            return item.doc.isEmpty ? "Set in config.toml" : "\(item.doc)\n\nSet in config.toml."
        case .default:
            return item.doc
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 2.5) {
            HStack(spacing: 6) {
                Text(title ?? item.label)
                    .font(theme.font(size: 13, weight: .regular))
                    .foregroundStyle(theme.primaryText)
                if item.isOverridden {
                    Circle()
                        .fill(theme.accent)
                        .frame(width: 5, height: 5)
                        .help("Set in settings.toml")
                }
                if let warning = item.warning {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.caption)
                        .foregroundStyle(theme.warning)
                        .help("settings.toml value ignored: \(warning)")
                }
            }
            let summary = SettingText.summary(item.doc)
            if !summary.isEmpty {
                Text(summary)
                    .font(theme.font(size: 11.5))
                    .foregroundStyle(theme.secondaryText)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .help(tooltipText)
    }
}

// MARK: - Controls

/// The control of one setting, by its kind.
private struct SettingControl: View {
    let item: SettingItem
    let store: SettingsStore
    var accessibilityLabelOverride: String? = nil
    @Environment(\.settingsTheme) private var theme

    private var controlLabel: String {
        accessibilityLabelOverride ?? item.label
    }

    var body: some View {
        switch item.kind {
        case .bool:
            Toggle(controlLabel, isOn: Binding(
                get: { (item.value as? NSNumber)?.boolValue == true },
                set: { store.commit(item.key, $0) }
            ))
            .labelsHidden()
            .toggleStyle(.switch)
            .controlSize(.small)
            .tint(theme.accent)
            .accessibilityLabel(controlLabel)
        case .int, .float:
            if let lo = item.min, let hi = item.max {
                RangedNumber(item: item, store: store, range: lo...hi, accessibilityLabel: controlLabel)
            } else {
                TextValue(item: item, store: store, isNumber: true, accessibilityLabel: controlLabel)
            }
        case .enum:
            if let segmented = SettingSegmentedCatalog.choices(for: item) {
                ThemedSegmentedControl(
                    choices: segmented,
                    selectedValue: item.text,
                    onSelect: { store.commit(item.key, $0) }
                )
                .accessibilityElement(children: .contain)
                .accessibilityLabel(controlLabel)
            } else {
                let labelForOption: (String) -> String = item.key == "ai.provider"
                    ? AiSettingsRules.providerLabel
                    : SettingText.optionTitle
                let pickerTitle = item.text.isEmpty ? "Default" : labelForOption(item.text)
                ThemedPopupPicker(title: pickerTitle, accessibilityLabel: controlLabel) {
                    Picker(controlLabel, selection: Binding(
                        get: { item.text },
                        set: { store.commit(item.key, $0) }
                    )) {
                        ForEach(item.options, id: \.self) { option in
                            Text(labelForOption(option)).tag(option)
                        }
                    }
                    .pickerStyle(.inline)
                    .labelsHidden()
                    .accessibilityLabel(controlLabel)
                }
            }
        case .theme:
            EmptyView()
        case .font:
            FontPicker(item: item, store: store, accessibilityLabel: controlLabel)
        case .fontStyle:
            FontStylePicker(item: item, store: store, accessibilityLabel: controlLabel)
        case .color:
            ColorControl(item: item, store: store, accessibilityLabel: controlLabel)
        case .text, .list:
            TextValue(item: item, store: store, isNumber: false, accessibilityLabel: controlLabel)
        case .table:
            TableControl(item: item, store: store)
        }
    }
}

/// A number with a range: a slider that saves on release (or on each key press), and a field
/// that saves when it is left or submitted.
private struct RangedNumber: View {
    let item: SettingItem
    let store: SettingsStore
    let range: ClosedRange<Double>
    let accessibilityLabel: String
    @State private var value = 0.0
    @State private var text = ""
    @State private var dragging = false
    @FocusState private var focused: Bool
    @Environment(\.settingsTheme) private var theme

    /// A whole-number range too wide to drag through usefully (columns, scrollback) gets a
    /// stepper instead of a slider.
    private var usesSlider: Bool { item.kind != .int || range.upperBound - range.lowerBound <= 200 }

    var body: some View {
        let valueFieldLabel = SettingsAccessibility.numericValueLabel(for: accessibilityLabel)
        HStack(spacing: 10) {
            if usesSlider {
                slider
                    .frame(width: 136)
                    .tint(theme.accent)
                    .accessibilityLabel(accessibilityLabel)
            }
            TextField(valueFieldLabel, text: $text)
                .textFieldStyle(.plain)
                .font(theme.font(size: 12, design: .monospaced))
                .multilineTextAlignment(.trailing)
                .foregroundStyle(theme.primaryText)
                .accessibilityLabel(valueFieldLabel)
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .frame(width: 60)
                .background(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .fill(theme.inputBackground)
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .strokeBorder(focused ? theme.accent : theme.inputBorder, lineWidth: focused ? 1.5 : 1)
                )
                .focused($focused)
                .onSubmit { applyText() }
                .onChange(of: focused) { _, isFocused in
                    if !isFocused { applyText() }
                }
            if !usesSlider {
                Stepper(accessibilityLabel, value: $value, in: range, step: 1)
                    .labelsHidden()
                    .accessibilityLabel(accessibilityLabel)
            }
        }
        .onAppear(perform: sync)
        .onChange(of: item.text) { _, _ in sync() }
        .onChange(of: value) { _, new in
            text = displayText(new)
            if !dragging { save() }
        }
    }

    @ViewBuilder private var slider: some View {
        // No `step:` even for whole numbers: SwiftUI then lays out a tick mark per step on every
        // update, which made wide ranges take most of a second to show. The value is rounded
        // instead.
        if item.kind == .int {
            Slider(value: Binding(get: { value }, set: { value = $0.rounded() }), in: range,
                   label: { Text(accessibilityLabel) },
                   onEditingChanged: editingChanged)
        } else {
            Slider(value: $value, in: range, label: { Text(accessibilityLabel) }, onEditingChanged: editingChanged)
        }
    }

    private func editingChanged(_ editing: Bool) {
        dragging = editing
        if !editing { save() }
    }

    private func sync() {
        value = numericValue(item.value) ?? range.lowerBound
        text = displayText(value)
    }

    /// Saves the slider's value unless it is the saved one, so a click that changes nothing
    /// does not turn the value into an override.
    private func save() {
        guard let chosen = SettingNumber.value(value, kind: item.kind) else {
            sync()
            return
        }
        if let current = numericValue(item.value), current == numericValue(chosen) { return }
        store.commit(item.key, chosen)
    }

    private func applyText() {
        guard text != item.text else { return }
        guard let number = SettingNumber.parse(text), range.contains(number),
              let chosen = SettingNumber.value(number, kind: item.kind)
        else {
            NSSound.beep()
            sync()
            return
        }
        if let current = numericValue(item.value), current == numericValue(chosen) {
            sync()
            return
        }
        store.commit(item.key, chosen)
    }
}

/// A text or number field that saves when it is submitted or left.
private struct TextValue: View {
    let item: SettingItem
    let store: SettingsStore
    let isNumber: Bool
    let accessibilityLabel: String
    @State private var text = ""
    @FocusState private var focused: Bool
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        if item.kind == .list && !SettingList.isEditableAsText(item.value) {
            HStack(spacing: 8) {
                Text("\(SettingList.elements(item.value).count) items")
                    .foregroundStyle(theme.secondaryText)
                Button("Edit in File\u{2026}") { store.editTable(item) }
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                    .help("An item contains a comma, so the list is edited in the file.")
            }
        } else {
            field
        }
    }

    private var field: some View {
        TextField(
            accessibilityLabel,
            text: $text,
            prompt: Text(item.kind == .list ? "Comma-separated" : "").foregroundStyle(theme.tertiaryText)
        )
        .textFieldStyle(.plain)
        .multilineTextAlignment(isNumber ? .trailing : .leading)
        .foregroundStyle(theme.primaryText)
        .accessibilityLabel(accessibilityLabel)
        .padding(.horizontal, 9)
        .padding(.vertical, 5)
        .frame(width: isNumber ? 86 : 220)
        .background(
            RoundedRectangle(cornerRadius: 7, style: .continuous)
                .fill(theme.inputBackground)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 7, style: .continuous)
                .strokeBorder(focused ? theme.accent : theme.inputBorder, lineWidth: focused ? 1.5 : 1)
        )
        .focused($focused)
        .onSubmit { apply() }
        .onChange(of: focused) { _, isFocused in
            if !isFocused { apply() }
        }
        .onAppear { text = item.text }
        .onChange(of: item.text) { _, new in text = new }
    }

    private func apply() {
        guard text != item.text else { return }
        guard isNumber else {
            store.commit(item.key, item.kind == .list ? SettingList.parse(text) as Any : text)
            return
        }
        guard let number = SettingNumber.parse(text), let value = SettingNumber.value(number, kind: item.kind)
        else {
            NSSound.beep()
            text = item.text
            return
        }
        store.commit(item.key, value)
    }
}

// MARK: - Searchable Font Picker (LazyVStack Popover)

/// A font face or family: sleek themed button opening a fast searchable `LazyVStack` popover
/// backed by `FontCatalog` (zero upfront menu construction, zero synchronous NSFont stalls).
@MainActor
private struct FontPicker: View {
    let item: SettingItem
    let store: SettingsStore
    let accessibilityLabel: String
    private static let sameAsFamily = "Same as family"

    @ObservedObject private var catalog = FontCatalog.shared
    @Environment(\.settingsTheme) private var theme
    @State private var isPresented = false
    @State private var isHovered = false
    @State private var searchText = ""

    private var currentFamily: String {
        store.setting("font.family")?.text ?? ""
    }

    private var faces: [FontCatalog.FaceEntry] {
        guard item.key != "font.family" else { return [] }
        return catalog.faces(of: currentFamily)
    }

    private var selectedLabel: String {
        var current = item.text
        if !item.isNullable && current.isEmpty {
            current = catalog.snapshot.monospaced.first ?? ""
        }
        return current.isEmpty ? Self.sameAsFamily : current
    }

    var body: some View {
        Button {
            catalog.loadIfNeeded()
            searchText = ""
            isPresented = true
        } label: {
            HStack(spacing: 6) {
                Text(selectedLabel)
                    .font(.system(size: 13))
                    .foregroundStyle(item.isNullable && item.text.isEmpty ? theme.secondaryText : theme.primaryText)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Image(systemName: "chevron.up.chevron.down")
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(theme.secondaryText)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .fill(isHovered ? theme.controlFill : Color.clear)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .strokeBorder(isHovered ? theme.cardBorder : Color.clear, lineWidth: 0.75)
            )
            .contentShape(RoundedRectangle(cornerRadius: 6, style: .continuous))
            .onHover { isHovered = $0 }
        }
        .buttonStyle(.plain)
        .accessibilityLabel(accessibilityLabel)
        .accessibilityValue(selectedLabel)
        .frame(maxWidth: 220, alignment: .trailing)
        .popover(isPresented: $isPresented, arrowEdge: .bottom) {
            FontPickerPopover(
                currentValue: item.text,
                isNullable: item.isNullable,
                sameAsFamilyLabel: Self.sameAsFamily,
                currentFamily: currentFamily,
                faces: faces,
                snapshot: catalog.snapshot,
                searchText: $searchText,
                onSelect: { title in
                    isPresented = false
                    commitSelection(title)
                }
            )
            .environment(\.settingsTheme, theme)
            .preferredColorScheme(theme.colorScheme)
        }
    }

    private func commitSelection(_ title: String) {
        store.commit(item.key, title == Self.sameAsFamily ? NSNull() : title)
        // A style the new family lacks would be ignored: drop it, from either file.
        if item.key == "font.family", let style = store.setting("font.style"),
           !style.text.isEmpty,
           !FontStyleRule.offers(catalog.styles(of: title), style.text) {
            store.commit(style.key, FontStyleRule.defaultValue(fileValue: style.fileValue))
        }
    }
}

/// Cached filtered lists for `FontPickerPopover` so pointer hover never re-runs CoreText filtering.
struct FontPickerFilterCache: Equatable {
    struct Key: Equatable {
        let currentValue: String
        let isNullable: Bool
        let sameAsFamilyLabel: String
        let faces: [FontCatalog.FaceEntry]
        let snapshot: FontCatalog.Snapshot
        let query: String
    }

    private(set) var key: Key
    private(set) var selectedKey: String
    private(set) var filteredFaces: [FontCatalog.FaceEntry]
    private(set) var filteredMono: [String]
    private(set) var filteredOther: [String]
    private(set) var showSameAsFamily: Bool
    private(set) var showUnknownSelected: Bool
    private(set) var evaluationCount: Int

    var hasAnyMatch: Bool {
        showSameAsFamily
            || showUnknownSelected
            || !filteredFaces.isEmpty
            || !filteredMono.isEmpty
            || !filteredOther.isEmpty
    }

    init(
        currentValue: String,
        isNullable: Bool,
        sameAsFamilyLabel: String,
        faces: [FontCatalog.FaceEntry],
        snapshot: FontCatalog.Snapshot,
        query: String
    ) {
        let initialKey = Key(
            currentValue: currentValue,
            isNullable: isNullable,
            sameAsFamilyLabel: sameAsFamilyLabel,
            faces: faces,
            snapshot: snapshot,
            query: query
        )
        self.key = initialKey
        let computed = Self.compute(for: initialKey)
        self.selectedKey = computed.selectedKey
        self.filteredFaces = computed.filteredFaces
        self.filteredMono = computed.filteredMono
        self.filteredOther = computed.filteredOther
        self.showSameAsFamily = computed.showSameAsFamily
        self.showUnknownSelected = computed.showUnknownSelected
        self.evaluationCount = 1
    }

    mutating func updateIfNeeded(_ nextKey: Key) {
        guard nextKey != key else { return }
        key = nextKey
        let computed = Self.compute(for: nextKey)
        selectedKey = computed.selectedKey
        filteredFaces = computed.filteredFaces
        filteredMono = computed.filteredMono
        filteredOther = computed.filteredOther
        showSameAsFamily = computed.showSameAsFamily
        showUnknownSelected = computed.showUnknownSelected
        evaluationCount += 1
    }

    private struct Computed {
        let selectedKey: String
        let filteredFaces: [FontCatalog.FaceEntry]
        let filteredMono: [String]
        let filteredOther: [String]
        let showSameAsFamily: Bool
        let showUnknownSelected: Bool
    }

    private static func compute(for key: Key) -> Computed {
        let selectedKey: String
        if !key.isNullable && key.currentValue.isEmpty {
            selectedKey = key.snapshot.monospaced.first ?? ""
        } else {
            selectedKey = key.currentValue.isEmpty ? key.sameAsFamilyLabel : key.currentValue
        }
        let trimmedQuery = key.query.trimmingCharacters(in: .whitespacesAndNewlines)
        let filteredFaces = FontCatalog.filterFaces(key.faces, query: trimmedQuery)
        let filteredMono = FontCatalog.filterFamilies(key.snapshot.monospaced, query: trimmedQuery)
        let filteredOther = FontCatalog.filterFamilies(key.snapshot.other, query: trimmedQuery)
        let hasKnownSelection = selectedKey == key.sameAsFamilyLabel
            || key.faces.contains { $0.name == selectedKey }
            || key.snapshot.monospaced.contains(selectedKey)
            || key.snapshot.other.contains(selectedKey)
        let showSameAsFamily = key.isNullable
            && (trimmedQuery.isEmpty || key.sameAsFamilyLabel.localizedCaseInsensitiveContains(trimmedQuery))
        let showUnknownSelected = !selectedKey.isEmpty
            && !hasKnownSelection
            && (trimmedQuery.isEmpty || selectedKey.localizedCaseInsensitiveContains(trimmedQuery))
        return Computed(
            selectedKey: selectedKey,
            filteredFaces: filteredFaces,
            filteredMono: filteredMono,
            filteredOther: filteredOther,
            showSameAsFamily: showSameAsFamily,
            showUnknownSelected: showUnknownSelected
        )
    }
}

@MainActor
private struct FontOptionRow: View {
    let title: String
    let isSelected: Bool
    let onSelect: () -> Void

    @Environment(\.settingsTheme) private var theme
    @State private var isHovered = false

    var body: some View {
        Button {
            onSelect()
        } label: {
            HStack(spacing: 8) {
                Text(title)
                    .font(.callout.weight(theme.fontWeight(isSelected ? .semibold : .regular)))
                    .foregroundStyle(theme.primaryText)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Spacer(minLength: 6)
                Image(systemName: "checkmark")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(theme.accent)
                    .opacity(isSelected ? 1 : 0)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 5)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .fill(isSelected ? theme.accentSoft : (isHovered ? theme.sidebarHoverFill : Color.clear))
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(title)
        .accessibilityAddTraits(isSelected ? .isSelected : [])
        .onHover { isHovered = $0 }
    }
}

@MainActor
private struct FontPickerPopover: View {
    let currentValue: String
    let isNullable: Bool
    let sameAsFamilyLabel: String
    let currentFamily: String
    let faces: [FontCatalog.FaceEntry]
    let snapshot: FontCatalog.Snapshot
    @Binding var searchText: String
    let onSelect: (String) -> Void

    @Environment(\.settingsTheme) private var theme
    @FocusState private var searchFocused: Bool
    @State private var filterCache: FontPickerFilterCache

    init(
        currentValue: String,
        isNullable: Bool,
        sameAsFamilyLabel: String,
        currentFamily: String,
        faces: [FontCatalog.FaceEntry],
        snapshot: FontCatalog.Snapshot,
        searchText: Binding<String>,
        onSelect: @escaping (String) -> Void
    ) {
        self.currentValue = currentValue
        self.isNullable = isNullable
        self.sameAsFamilyLabel = sameAsFamilyLabel
        self.currentFamily = currentFamily
        self.faces = faces
        self.snapshot = snapshot
        self._searchText = searchText
        self.onSelect = onSelect
        self._filterCache = State(initialValue: FontPickerFilterCache(
            currentValue: currentValue,
            isNullable: isNullable,
            sameAsFamilyLabel: sameAsFamilyLabel,
            faces: faces,
            snapshot: snapshot,
            query: searchText.wrappedValue
        ))
    }

    private var filterKey: FontPickerFilterCache.Key {
        FontPickerFilterCache.Key(
            currentValue: currentValue,
            isNullable: isNullable,
            sameAsFamilyLabel: sameAsFamilyLabel,
            faces: faces,
            snapshot: snapshot,
            query: searchText
        )
    }

    var body: some View {
        let cache = filterCache
        VStack(spacing: 0) {
            HStack(spacing: 7) {
                Image(systemName: "magnifyingglass")
                    .font(.caption)
                    .foregroundStyle(theme.secondaryText)
                TextField(
                    SettingsAccessibility.searchFontsLabel,
                    text: $searchText,
                    prompt: Text("Search fonts\u{2026}").foregroundStyle(theme.tertiaryText)
                )
                .textFieldStyle(.plain)
                .font(.callout)
                .foregroundStyle(theme.primaryText)
                .accessibilityLabel(SettingsAccessibility.searchFontsLabel)
                .focused($searchFocused)
                if !searchText.isEmpty {
                    Button {
                        searchText = ""
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .font(.caption)
                            .foregroundStyle(theme.secondaryText)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(SettingsAccessibility.clearSearchLabel)
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 7)
            .background(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .fill(theme.inputBackground)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .strokeBorder(theme.inputBorder, lineWidth: 1)
            )
            .padding(10)

            ThemedHairline()

            if !snapshot.isLoaded {
                VStack(spacing: 8) {
                    ProgressView()
                        .controlSize(.small)
                    Text("Loading font families\u{2026}")
                        .font(.caption)
                        .foregroundStyle(theme.secondaryText)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if !cache.hasAnyMatch {
                VStack(spacing: 6) {
                    Text("No matching fonts")
                        .font(.callout.weight(.medium))
                        .foregroundStyle(theme.primaryText)
                    Text("Try another font or face name.")
                        .font(.caption)
                        .foregroundStyle(theme.secondaryText)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .padding(20)
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 2) {
                        if cache.showSameAsFamily {
                            FontOptionRow(
                                title: sameAsFamilyLabel,
                                isSelected: sameAsFamilyLabel == cache.selectedKey,
                                onSelect: { onSelect(sameAsFamilyLabel) }
                            )
                        }
                        if cache.showUnknownSelected {
                            FontOptionRow(
                                title: cache.selectedKey,
                                isSelected: true,
                                onSelect: { onSelect(cache.selectedKey) }
                            )
                        }
                        if !cache.filteredFaces.isEmpty {
                            sectionTitle("Faces of \(currentFamily)")
                            ForEach(cache.filteredFaces, id: \.name) { face in
                                FontOptionRow(
                                    title: face.title,
                                    isSelected: face.name == cache.selectedKey,
                                    onSelect: { onSelect(face.name) }
                                )
                            }
                        }
                        if !cache.filteredMono.isEmpty {
                            sectionTitle("Monospaced")
                            ForEach(cache.filteredMono, id: \.self) { family in
                                FontOptionRow(
                                    title: family,
                                    isSelected: family == cache.selectedKey,
                                    onSelect: { onSelect(family) }
                                )
                            }
                        }
                        if !cache.filteredOther.isEmpty {
                            sectionTitle("All Families")
                            ForEach(cache.filteredOther, id: \.self) { family in
                                FontOptionRow(
                                    title: family,
                                    isSelected: family == cache.selectedKey,
                                    onSelect: { onSelect(family) }
                                )
                            }
                        }
                    }
                    .padding(6)
                }
            }
        }
        .frame(width: 290, height: 350)
        .background(theme.cardBackground)
        .onAppear {
            filterCache.updateIfNeeded(filterKey)
            searchFocused = true
        }
        .onChange(of: filterKey) { _, nextKey in
            filterCache.updateIfNeeded(nextKey)
        }
    }

    private func sectionTitle(_ label: String) -> some View {
        Text(label.uppercased())
            .font(.caption2.weight(.semibold))
            .tracking(0.4)
            .foregroundStyle(theme.tertiaryText)
            .padding(.horizontal, 8)
            .padding(.top, 8)
            .padding(.bottom, 2)
    }
}

/// The face of the family regular text uses, by style name: the family's upright faces.
@MainActor
private struct FontStylePicker: View {
    let item: SettingItem
    let store: SettingsStore
    let accessibilityLabel: String
    @ObservedObject private var catalog = FontCatalog.shared

    var body: some View {
        let styles = catalog.styles(of: store.setting("font.family")?.text ?? "")
        let current = item.text
        return ThemedPopupPicker(
            title: current.isEmpty ? "Default" : current,
            isMuted: current.isEmpty,
            accessibilityLabel: accessibilityLabel
        ) {
            Picker(accessibilityLabel, selection: Binding(
                get: { current },
                set: { store.commit(item.key, $0.isEmpty ? FontStyleRule.defaultValue(fileValue: item.fileValue) : $0) }
            )) {
                Text("Default").tag("")
                if !current.isEmpty && !styles.contains(current) {
                    Text(current).tag(current)
                }
                if !styles.isEmpty {
                    Divider()
                    ForEach(styles, id: \.self) { style in
                        Text(style).tag(style)
                    }
                }
            }
            .pickerStyle(.inline)
            .labelsHidden()
            .accessibilityLabel(accessibilityLabel)
        }
        .disabled(styles.isEmpty && current.isEmpty)
        .onAppear {
            catalog.loadIfNeeded()
        }
    }
}

/// A color: the theme's own (shown faded), config.toml's, or a custom one picked with a color
/// well. Continuous color-picker drags are coalesced inside `SettingsStore` (~150ms) so
/// `thurm_settings_set` + reloads do not storm `@MainActor` at 60Hz and any `ResetSlot`
/// commit synchronously cancels pending drags.
private struct ColorControl: View {
    let item: SettingItem
    let store: SettingsStore
    let accessibilityLabel: String
    @State private var color = Color.gray
    @Environment(\.settingsTheme) private var theme

    private enum Mode: Hashable { case theme, file, custom }

    private var fileColor: String? { item.fileValue as? String }

    private var mode: Mode {
        if item.source == .overlay, item.value is String { return .custom }
        return fileColor == nil ? .theme : .file
    }

    private var modeTitle: String {
        switch mode {
        case .theme: return "Theme default"
        case .file: return "config.toml"
        case .custom: return "Custom"
        }
    }

    var body: some View {
        let sourceLabel = SettingsAccessibility.colorSourceLabel(for: accessibilityLabel)
        HStack(spacing: 8) {
            ThemedPopupPicker(title: modeTitle, isMuted: mode == .theme, accessibilityLabel: sourceLabel) {
                Picker(sourceLabel, selection: Binding(
                    get: { mode },
                    set: { choose($0) }
                )) {
                    if fileColor == nil {
                        Text("Theme default").tag(Mode.theme)
                    } else {
                        Text("config.toml").tag(Mode.file)
                    }
                    Text("Custom").tag(Mode.custom)
                }
                .pickerStyle(.inline)
                .labelsHidden()
                .accessibilityLabel(sourceLabel)
            }
            switch mode {
            case .custom:
                ColorPicker(accessibilityLabel, selection: $color, supportsOpacity: false)
                    .labelsHidden()
                    .accessibilityLabel(accessibilityLabel)
            case .file:
                swatch(fileColor.flatMap(HexColor.parse).map(nsColor) ?? .gray, opacity: 1)
            case .theme:
                swatch(store.themeColor(for: item.key) ?? .gray, opacity: 0.5)
            }
        }
        .onAppear {
            sync()
        }
        .onDisappear {
            store.flushPendingColorCommit(for: item.key)
        }
        .onChange(of: item.text) { _, _ in
            if !store.hasPendingColorCommit(for: item.key) {
                sync()
            }
        }
        .onChange(of: color) { _, new in saveColor(new) }
    }

    private func swatch(_ fill: NSColor, opacity: Double) -> some View {
        RoundedRectangle(cornerRadius: 5, style: .continuous)
            .fill(Color(nsColor: fill).opacity(opacity))
            .frame(width: 28, height: 18)
            .overlay(
                RoundedRectangle(cornerRadius: 5, style: .continuous)
                    .stroke(theme.cardBorder, lineWidth: 1)
            )
    }

    private func nsColor(_ rgb: (red: Int, green: Int, blue: Int)) -> NSColor {
        NSColor(srgbRed: CGFloat(rgb.red) / 255, green: CGFloat(rgb.green) / 255, blue: CGFloat(rgb.blue) / 255,
                alpha: 1)
    }

    private func sync() {
        guard let rgb = (item.value as? String).flatMap(HexColor.parse) else { return }
        color = Color(red: Double(rgb.red) / 255, green: Double(rgb.green) / 255, blue: Double(rgb.blue) / 255)
    }

    private func choose(_ new: Mode) {
        guard new != mode else { return }
        switch new {
        case .custom:
            let start = (item.value as? String).flatMap(HexColor.parse).map(nsColor)
                ?? store.themeColor(for: item.key) ?? .gray
            store.commit(item.key, hexString(start))
        case .theme, .file:
            store.commit(item.key, NSNull())
        }
    }

    private func saveColor(_ new: Color) {
        guard mode == .custom else { return }
        let hex = hexString(NSColor(new))
        let savedHex = (item.value as? String).flatMap(HexColor.parse).map(hexString)
        store.scheduleColorCommit(key: item.key, hex: hex, savedHex: savedHex)
    }
}

/// A table or list of tables: its entry count, and a button to edit it in the file that sets it.
private struct TableControl: View {
    let item: SettingItem
    let store: SettingsStore
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        let inConfig = item.source == .file
        HStack(spacing: 8) {
            Text(summary)
                .font(.callout)
                .foregroundStyle(theme.secondaryText)
            Button(inConfig ? "Open config.toml\u{2026}" : "Edit in settings.toml\u{2026}") {
                store.editTable(item)
            }
            .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            .help(tooltip(inConfig: inConfig))
        }
    }

    private var summary: String {
        if let list = item.value as? [Any] { return list.isEmpty ? "None" : "\(list.count) items" }
        if let map = item.value as? [String: Any] { return map.isEmpty ? "None" : "\(map.count) entries" }
        return "None"
    }

    private func tooltip(inConfig: Bool) -> String {
        if inConfig {
            return store.doc?.configReadOnly == true
                ? "config.toml is managed by another tool: change these entries there. "
                    + "Entries in settings.toml would replace them all."
                : ""
        }
        return "Entries in settings.toml replace any in config.toml."
    }
}

/// Chip-based allowlist editor for `terminal.trusted_url_schemes`.
private struct TrustedURLSchemesRow: View {
    let item: SettingItem
    let store: SettingsStore
    @State private var draft = ""
    @State private var validationMessage: String?
    @Environment(\.settingsTheme) private var theme

    private var schemes: [String] { SettingList.elements(item.value) }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 16) {
                RowLabel(item: item)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                    .onTapGesture {
                        if !store.query.isEmpty {
                            store.selectSearchResult(item)
                        }
                    }
                HStack(spacing: 8) {
                    if !store.query.isEmpty {
                        let sectionLabel = store.doc?.label(ofSection: item.section) ?? item.section
                        Button {
                            store.selectSearchResult(item)
                        } label: {
                            Image(systemName: "arrow.right.circle")
                                .foregroundStyle(theme.accent)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel(
                            SettingsAccessibility.showInSectionLabel(
                                itemLabel: item.label,
                                sectionLabel: sectionLabel
                            )
                        )
                        .help("Show in \(sectionLabel)")
                    }
                    ThemedInputField(
                        placeholder: "e.g. vscode",
                        text: $draft,
                        width: 170,
                        accessibilityLabel: item.label,
                        onSubmitAction: { addDraft() }
                    )
                    .onChange(of: draft) { _, _ in validationMessage = nil }
                    Button("Add") { addDraft() }
                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                        .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    ResetSlot(item: item, store: store)
                }
            }

            if !schemes.isEmpty {
                ScrollView(.horizontal) {
                    HStack(spacing: 6) {
                        ForEach(schemes, id: \.self) { scheme in
                            HStack(spacing: 5) {
                                Text("\(scheme):")
                                    .font(.caption.monospaced())
                                    .foregroundStyle(theme.primaryText)
                                Button {
                                    store.commit(item.key, TrustedURLSchemeList.removing(scheme, from: schemes))
                                } label: {
                                    Image(systemName: "xmark.circle.fill")
                                        .font(.caption)
                                        .foregroundStyle(theme.secondaryText)
                                }
                                .buttonStyle(.plain)
                                .accessibilityLabel(SettingsAccessibility.removeSchemeLabel(for: scheme))
                                .help("Remove \(scheme):// from trusted schemes")
                            }
                            .padding(.horizontal, 9)
                            .padding(.vertical, 4)
                            .background(theme.controlFill, in: Capsule())
                            .overlay(Capsule().strokeBorder(theme.cardBorder, lineWidth: theme.borderWidth))
                        }
                    }
                    .padding(.vertical, 2)
                }
                .scrollIndicators(.hidden)
            }

            if let validationMessage {
                Text(validationMessage)
                    .font(.caption)
                    .foregroundStyle(theme.danger)
            }
        }
    }

    private func addDraft() {
        let trimmed = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        guard let next = TrustedURLSchemeList.adding(trimmed, to: schemes) else {
            NSSound.beep()
            validationMessage = "Enter a valid custom URL scheme (e.g. vscode). Blocked or web schemes cannot be added."
            return
        }
        validationMessage = nil
        draft = ""
        guard next != schemes else { return }
        store.commit(item.key, next)
    }
}

/// Secure API key editor for `ai.api_key` that never pre-fills `"[REDACTED]"`.
private struct AiApiKeyRow: View {
    let item: SettingItem
    let store: SettingsStore
    @State private var draft = ""
    @State private var validationMessage: String?
    @FocusState private var focused: Bool
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .center, spacing: 16) {
                RowLabel(item: item)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                    .onTapGesture {
                        if !store.query.isEmpty {
                            store.selectSearchResult(item)
                        }
                    }

                HStack(spacing: 8) {
                    if !store.query.isEmpty {
                        let sectionLabel = store.doc?.label(ofSection: item.section) ?? item.section
                        Button {
                            store.selectSearchResult(item)
                        } label: {
                            Image(systemName: "arrow.right.circle")
                                .foregroundStyle(theme.accent)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel(
                            SettingsAccessibility.showInSectionLabel(
                                itemLabel: item.label,
                                sectionLabel: sectionLabel
                            )
                        )
                        .help("Show in \(sectionLabel)")
                    }

                    SecureField(
                        item.label,
                        text: $draft,
                        prompt: Text(AiSettingsRules.placeholder(for: item)).foregroundStyle(theme.tertiaryText)
                    )
                    .textFieldStyle(.plain)
                    .foregroundStyle(theme.primaryText)
                    .accessibilityLabel(item.label)
                    .padding(.horizontal, 9)
                    .padding(.vertical, 5)
                    .frame(width: 170)
                    .background(
                        RoundedRectangle(cornerRadius: 7, style: .continuous)
                            .fill(theme.inputBackground)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 7, style: .continuous)
                            .strokeBorder(focused ? theme.accent : theme.inputBorder, lineWidth: focused ? 1.5 : 1)
                    )
                    .focused($focused)
                    .onSubmit { saveDraft() }
                    .onChange(of: draft) { _, _ in validationMessage = nil }

                    Button("Save") { saveDraft() }
                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                        .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)

                    Button("Clear") { clearKey() }
                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                        .disabled(!AiSettingsRules.canClear(item: item))
                        .help(item.source == .file && !item.isOverridden
                              ? "Set in config.toml"
                              : "Remove saved API key from settings.toml")

                    ResetSlot(item: item, store: store)
                }
            }

            if let validationMessage {
                Text(validationMessage)
                    .font(.caption)
                    .foregroundStyle(theme.danger)
            }
        }
        .onAppear {
            draft = AiSettingsRules.initialDraft(for: item)
        }
        .onChange(of: item.text) { _, _ in
            draft = AiSettingsRules.initialDraft(for: item)
        }
    }

    private func saveDraft() {
        switch AiSettingsRules.validatedKeyForSave(draft) {
        case .success(let key):
            validationMessage = nil
            draft = ""
            store.commit(item.key, key)
        case .failure(let err):
            NSSound.beep()
            validationMessage = err.localizedDescription
        }
    }

    private func clearKey() {
        validationMessage = nil
        draft = ""
        store.commit(item.key, NSNull())
    }
}

/// The theme's light or dark row: a searchable `LazyVStack` picker button with mini color swatch.
private struct ThemeRow: View {
    enum Slot { case light, dark }

    let item: SettingItem
    let store: SettingsStore
    let slot: Slot
    @Environment(\.settingsTheme) private var theme

    private var spec: (light: String, dark: String) { ColorThemeSpec.parse(item.text) }
    private var current: String { slot == .light ? spec.light : spec.dark }
    private var choices: [ThemeChoice] { SessionManager.shared.config.themes }

    var body: some View {
        HStack(spacing: 16) {
            Group {
                if slot == .light {
                    RowLabel(item: item, title: "Light")
                } else {
                    VStack(alignment: .leading, spacing: 2.5) {
                        Text("Dark")
                            .font(.system(size: 13, weight: .regular))
                            .foregroundStyle(theme.primaryText)
                        Text("Theme used when macOS or Thurm is in dark appearance.")
                            .font(.system(size: 11.5))
                            .foregroundStyle(theme.secondaryText)
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
            .onTapGesture {
                if !store.query.isEmpty {
                    store.selectSearchResult(item)
                }
            }

            HStack(spacing: 8) {
                ThemePickerButton(
                    currentName: current,
                    choices: choices,
                    onSelect: { choose($0) },
                    onChooseFile: {
                        if let path = store.chooseThemeFile() { choose(path) }
                    },
                    maxWidth: 240,
                    accessibilityLabel: slot == .light ? "Light Theme" : "Dark Theme"
                )

                if slot == .light {
                    ResetSlot(item: item, store: store)
                } else {
                    Color.clear.frame(width: 20)
                }
            }
        }
    }

    private func choose(_ name: String) {
        let encoded = slot == .light
            ? ColorThemeSpec.encode(light: name, dark: spec.dark)
            : ColorThemeSpec.encode(light: spec.light, dark: name)
        store.commit(item.key, encoded)
    }
}

/// The notification states as rows and the fields as columns, with a Reset per state.
private struct NotificationMatrix: View {
    let items: [SettingItem]
    let store: SettingsStore
    @Environment(\.settingsTheme) private var theme

    private var states: [String] { unique(items.compactMap(\.row)) }
    private var columns: [String] { unique(items.compactMap(\.column)) }

    var body: some View {
        Grid(alignment: .center, horizontalSpacing: 20, verticalSpacing: 10) {
            GridRow {
                Text("STATE")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(theme.tertiaryText)
                    .gridColumnAlignment(.leading)
                ForEach(columns, id: \.self) { column in
                    Text(columnTitle(column).uppercased())
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(theme.tertiaryText)
                }
                Color.clear.frame(width: 20)
            }
            ForEach(states, id: \.self) { state in
                ThemedHairline()
                    .gridCellColumns(columns.count + 2)
                GridRow {
                    let rowItems = items.filter { $0.row == state }
                    Text(stateTitle(state))
                        .font(theme.font(size: 13))
                        .foregroundStyle(theme.primaryText)
                        .gridColumnAlignment(.leading)
                        .background(
                            HStack(spacing: 0) {
                                ForEach(rowItems, id: \.key) { cellItem in
                                    Color.clear.frame(width: 0, height: 0).id(cellItem.key)
                                }
                            }
                        )
                    ForEach(columns, id: \.self) { column in
                        cell(state: state, column: column)
                    }
                    if items.contains(where: { $0.row == state && $0.isOverridden }) {
                        ResetState(key: "notifications.\(state)", state: state, store: store)
                    } else {
                        Color.clear.frame(width: 20)
                    }
                }
            }
        }
        .padding(.vertical, 2)
    }

    @ViewBuilder private func cell(state: String, column: String) -> some View {
        if let item = items.first(where: { $0.row == state && $0.column == column }) {
            let cellLabel = SettingsAccessibility.notificationMatrixCellLabel(
                stateTitle: stateTitle(state),
                columnTitle: columnTitle(column)
            )
            if column == "sound" {
                SoundPicker(item: item, store: store, accessibilityLabel: cellLabel)
            } else {
                SettingControl(item: item, store: store, accessibilityLabelOverride: cellLabel)
            }
        } else {
            Text("")
        }
    }

    private func unique(_ values: [String]) -> [String] {
        var seen = Set<String>()
        return values.filter { seen.insert($0).inserted }
    }

    private func columnTitle(_ column: String) -> String {
        switch column {
        case "tab_indicator": return "Tab"
        case "notify": return "Notify"
        case "badge": return "Badge"
        case "sound": return "Sound"
        default: return column
        }
    }

    private func stateTitle(_ state: String) -> String {
        state.prefix(1).uppercased() + state.dropFirst()
    }
}

private struct ResetState: View {
    let key: String
    let state: String
    let store: SettingsStore
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        Button {
            store.commit(key, NSNull())
        } label: {
            Image(systemName: "arrow.uturn.backward")
                .font(.caption.weight(.semibold))
                .foregroundStyle(theme.secondaryText)
                .frame(width: 20, height: 20)
                .background(theme.controlFill, in: Circle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(SettingsAccessibility.resetNotificationStateLabel(for: state))
        .help("Reset this state to the config.toml or default values")
    }
}

/// A notification sound: the default, none, or an async-cached sound of the system or user.
private struct SoundPicker: View {
    let item: SettingItem
    @ObservedObject var store: SettingsStore
    var accessibilityLabel: String? = nil

    private var soundTitle: String {
        switch item.text {
        case "", "default": return "Default"
        case "none": return "None"
        default: return item.text
        }
    }

    var body: some View {
        let label = accessibilityLabel ?? item.label
        let sounds = store.systemSounds
        let known = ["default", "none"] + sounds
        return ThemedPopupPicker(title: soundTitle, isMuted: item.text == "none", accessibilityLabel: label) {
            Picker(label, selection: Binding(
                get: { item.text },
                set: { store.commit(item.key, $0) }
            )) {
                Text("Default").tag("default")
                Text("None").tag("none")
                if !item.text.isEmpty && !known.contains(item.text) {
                    Text(item.text).tag(item.text)
                }
                if !sounds.isEmpty {
                    Divider()
                    ForEach(sounds, id: \.self) { sound in
                        Text(sound).tag(sound)
                    }
                }
            }
            .pickerStyle(.inline)
            .labelsHidden()
            .accessibilityLabel(label)
        }
        .onAppear {
            store.loadSystemSoundsIfNeeded()
        }
    }
}

// MARK: - Helpers

private func numericValue(_ value: Any?) -> Double? {
    if let whole = value as? Int { return Double(whole) }
    return (value as? NSNumber)?.doubleValue
}

private func displayText(_ value: Double) -> String {
    SettingNumber.format(value)
}

private func hexString(_ color: NSColor) -> String {
    let rgb = color.usingColorSpace(.sRGB) ?? color
    return HexColor.format(red: Int(round(rgb.redComponent * 255)),
                           green: Int(round(rgb.greenComponent * 255)),
                           blue: Int(round(rgb.blueComponent * 255)))
}

private func hexString(_ rgb: (red: Int, green: Int, blue: Int)) -> String {
    HexColor.format(red: rgb.red, green: rgb.green, blue: rgb.blue)
}
