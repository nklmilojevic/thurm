import AppKit

/// Pure mapping from `AppIconVisibility` to AppKit activation policy & menu bar status item state.
enum AppVisibilityPolicy {
    struct Disposition: Equatable, Sendable {
        let activationPolicy: NSApplication.ActivationPolicy
        let showsStatusItem: Bool
    }

    static func resolve(_ visibility: AppIconVisibility) -> Disposition {
        switch visibility {
        case .dockOnly:
            return Disposition(activationPolicy: .regular, showsStatusItem: false)
        case .dockAndMenuBar:
            return Disposition(activationPolicy: .regular, showsStatusItem: true)
        case .menuBarOnly:
            return Disposition(activationPolicy: .accessory, showsStatusItem: true)
        }
    }
}

/// One active agent entry rendered into both the Dock menu and Menu Bar status item menu.
struct MenuAgentEntry: Equatable, Sendable {
    let pane: PaneKey
    let tabTitle: String
    let workspaceName: String?
    let agentName: String
    let status: AgentStatus
    let blockedKind: BlockedKind?
    let hasPermissionPrompt: Bool
    let isUnread: Bool

    var isPermissionOrAttention: Bool {
        status == .needsInput || blockedKind == .permission
    }

    /// Sorting tier: permission/attention (0) > failed (1) > working (2) > finished/unread (3) > unread idle (4).
    var sortTier: Int {
        if hasPermissionPrompt || blockedKind == .permission { return 0 }
        if status == .needsInput { return 1 }
        if status == .error { return 2 }
        if status == .working { return 3 }
        if status == .done && isUnread { return 4 }
        if status == .done { return 5 }
        return 6
    }

    var statusGlyph: String {
        if hasPermissionPrompt || blockedKind == .permission { return "\u{26A0}" } // ⚠
        switch status {
        case .needsInput: return "\u{25C9}" // ◉
        case .error: return "\u{2715}"      // ✕
        case .working: return "\u{25CF}"    // ●
        case .done: return "\u{2713}"       // ✓
        case .idle: return "\u{25CB}"       // ○
        }
    }

    var statusLabel: String {
        if hasPermissionPrompt || blockedKind == .permission { return "Permission" }
        switch status {
        case .needsInput: return "Needs input"
        case .error: return "Failed"
        case .working: return "Working"
        case .done: return isUnread ? "Finished (unread)" : "Finished"
        case .idle: return isUnread ? "Unread" : "Idle"
        }
    }

    func formattedTitle(includeWorkspace: Bool) -> String {
        var parts = ["\(statusGlyph) \(tabTitle)"]
        if includeWorkspace, let workspaceName, !workspaceName.isEmpty {
            parts.append("[\(workspaceName)]")
        }
        parts.append("\u{2014} \(agentName) (\(statusLabel))")
        return parts.joined(separator: " ")
    }
}

struct MenuWorkspaceEntry: Equatable, Sendable {
    let id: UInt64
    let name: String
    let host: HostId
    let isCurrent: Bool
    let isShown: Bool
}

enum MenuBarAction: Equatable, Sendable {
    case sectionHeader(String)
    case disabledNotice(String)
    case focusPane(PaneKey)
    case switchWorkspace(UInt64)
    case newTab
    case newWindow
    case toggleQuickTerminal
    case showSettings
    case checkForUpdates
    case quit
    case separator
}

struct AgentDockMenuSpecItem: Equatable, Sendable {
    let title: String
    let isChecked: Bool
    let action: MenuBarAction
}

/// Pure, deterministic builder for the Dock & Menu Bar menu contents.
enum AgentDockMenuBuilder {
    /// Filters to active / unread agents and sorts them deterministically:
    /// attention/permission first, then failed, then working, then finished-unread / finished.
    static func orderedAgents(_ entries: [MenuAgentEntry]) -> [MenuAgentEntry] {
        entries.filter { entry in
            entry.status != .idle || entry.isUnread || entry.hasPermissionPrompt || entry.blockedKind == .permission
        }
        .enumerated()
        .sorted { lhs, rhs in
            if lhs.element.sortTier != rhs.element.sortTier {
                return lhs.element.sortTier < rhs.element.sortTier
            }
            return lhs.offset < rhs.offset
        }
        .map(\.element)
    }

    static func buildSpec(
        agents: [MenuAgentEntry],
        workspaces: [MenuWorkspaceEntry],
        isMenuBarItem: Bool
    ) -> [AgentDockMenuSpecItem] {
        var items: [AgentDockMenuSpecItem] = []
        let sortedAgents = orderedAgents(agents)
        let multiWorkspace = workspaces.count > 1

        items.append(AgentDockMenuSpecItem(title: "Active Agents", isChecked: false, action: .sectionHeader("Active Agents")))
        if sortedAgents.isEmpty {
            items.append(AgentDockMenuSpecItem(title: "No Active Agents", isChecked: false, action: .disabledNotice("No Active Agents")))
        } else {
            for agent in sortedAgents {
                items.append(AgentDockMenuSpecItem(
                    title: agent.formattedTitle(includeWorkspace: multiWorkspace),
                    isChecked: false,
                    action: .focusPane(agent.pane)
                ))
            }
        }

        if multiWorkspace {
            items.append(AgentDockMenuSpecItem(title: "", isChecked: false, action: .separator))
            items.append(AgentDockMenuSpecItem(title: "Workspaces", isChecked: false, action: .sectionHeader("Workspaces")))
            for ws in workspaces {
                let label = ws.host == localHost ? ws.name : "\(ws.name) (\(ws.host))"
                items.append(AgentDockMenuSpecItem(
                    title: label,
                    isChecked: ws.isCurrent,
                    action: .switchWorkspace(ws.id)
                ))
            }
        }

        items.append(AgentDockMenuSpecItem(title: "", isChecked: false, action: .separator))
        items.append(AgentDockMenuSpecItem(title: "New Tab", isChecked: false, action: .newTab))
        items.append(AgentDockMenuSpecItem(title: "New Window", isChecked: false, action: .newWindow))
        items.append(AgentDockMenuSpecItem(title: "Toggle Quick Terminal", isChecked: false, action: .toggleQuickTerminal))

        if isMenuBarItem {
            items.append(AgentDockMenuSpecItem(title: "", isChecked: false, action: .separator))
            items.append(AgentDockMenuSpecItem(title: "Settings\u{2026}", isChecked: false, action: .showSettings))
            items.append(AgentDockMenuSpecItem(title: "Check for Updates\u{2026}", isChecked: false, action: .checkForUpdates))
            items.append(AgentDockMenuSpecItem(title: "", isChecked: false, action: .separator))
            items.append(AgentDockMenuSpecItem(title: "Quit Thurm", isChecked: false, action: .quit))
        }

        return items
    }

    @MainActor
    static func buildMenu(
        agents: [MenuAgentEntry],
        workspaces: [MenuWorkspaceEntry],
        isMenuBarItem: Bool,
        onAction: @escaping @MainActor (MenuBarAction) -> Void
    ) -> NSMenu {
        let menu = NSMenu(title: "Thurm")
        menu.autoenablesItems = false
        for spec in buildSpec(agents: agents, workspaces: workspaces, isMenuBarItem: isMenuBarItem) {
            switch spec.action {
            case .separator:
                menu.addItem(.separator())
            case .sectionHeader(let title):
                menu.addItem(.sectionHeader(title: title))
            case .disabledNotice(let title):
                let item = NSMenuItem(title: title, action: nil, keyEquivalent: "")
                item.isEnabled = false
                menu.addItem(item)
            default:
                let action = spec.action
                let item = BlockMenuItem(spec.title) {
                    onAction(action)
                }
                item.state = spec.isChecked ? .on : .off
                menu.addItem(item)
            }
        }
        return menu
    }
}

/// Manages `NSStatusItem`, `NSApplication.ActivationPolicy`, and shared Dock / Menu Bar menus.
@MainActor
final class MenuBarController: NSObject, NSMenuDelegate {
    static let shared = MenuBarController()

    private var statusItem: NSStatusItem?
    private(set) var currentPolicy: NSApplication.ActivationPolicy?
    private(set) var currentVisibility: AppIconVisibility = .dockOnly

    private lazy var statusMenu: NSMenu = {
        let menu = NSMenu(title: "Thurm")
        menu.delegate = self
        return menu
    }()

    func applyConfig(_ config: AppConfig, application: NSApplication? = NSApp) {
        currentVisibility = config.appIconVisibility
        let disposition = AppVisibilityPolicy.resolve(config.appIconVisibility)

        if disposition.showsStatusItem {
            ensureStatusItem()
        } else {
            removeStatusItem()
        }

        if let application {
            let previous = currentPolicy
            if previous != disposition.activationPolicy {
                application.setActivationPolicy(disposition.activationPolicy)
                currentPolicy = disposition.activationPolicy
                // Switching from menu-bar-only (.accessory) back to .regular requires reactivating
                // so macOS shows the Dock icon and main menu bar immediately.
                if previous == .accessory, disposition.activationPolicy == .regular {
                    application.activate()
                }
            }
        }
    }

    var hasStatusItem: Bool { statusItem != nil }

    private func ensureStatusItem() {
        guard statusItem == nil else { return }
        let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        if let button = item.button {
            let image = NSImage(systemSymbolName: "terminal", accessibilityDescription: "Thurm")
            image?.isTemplate = true
            button.image = image
            button.toolTip = "Thurm"
        }
        item.menu = statusMenu
        statusItem = item
    }

    private func removeStatusItem() {
        guard let item = statusItem else { return }
        NSStatusBar.system.removeStatusItem(item)
        statusItem = nil
    }

    func activateAppForWindowFocus(application: NSApplication? = NSApp) {
        NSRunningApplication.current.activate(options: [.activateAllWindows])
        application?.activate()
    }

    // MARK: NSMenuDelegate

    func menuNeedsUpdate(_ menu: NSMenu) {
        guard menu === statusMenu else { return }
        let built = buildMenu(isMenuBarItem: true)
        menu.removeAllItems()
        menu.autoenablesItems = false
        for item in built.items {
            built.removeItem(item)
            menu.addItem(item)
        }
    }

    func buildDockMenu() -> NSMenu {
        buildMenu(isMenuBarItem: false)
    }

    func buildMenu(isMenuBarItem: Bool) -> NSMenu {
        let manager = SessionManager.shared
        let (agents, workspaces) = collectMenuInputs(from: manager)
        return AgentDockMenuBuilder.buildMenu(
            agents: agents,
            workspaces: workspaces,
            isMenuBarItem: isMenuBarItem
        ) { [weak self] action in
            self?.performAction(action)
        }
    }

    func collectMenuInputs(from manager: SessionManager) -> ([MenuAgentEntry], [MenuWorkspaceEntry]) {
        var agents: [MenuAgentEntry] = []
        var seenPanes = Set<PaneKey>()

        func appendPane(_ pane: PaneKey, tabTitle: String, workspaceName: String?, isUnread: Bool) {
            guard seenPanes.insert(pane).inserted,
                  let info = manager.panes[pane],
                  let agent = info.agent
            else { return }
            let resolvedTitle = tabTitle.isEmpty ? agent.title(paneTitle: info.title, cwd: info.cwd) : tabTitle
            agents.append(MenuAgentEntry(
                pane: pane,
                tabTitle: resolvedTitle,
                workspaceName: workspaceName,
                agentName: agent.name,
                status: agent.status,
                blockedKind: info.blockedKind,
                hasPermissionPrompt: agent.permission != nil,
                isUnread: isUnread
            ))
        }

        for controller in manager.liveControllers {
            let wsName = manager.workspace(controller.workspaceID)?.name
            for tab in controller.tabs where !tab.isClosed {
                let tabTitle = tab.displayTitle(panes: manager.panes)
                for pane in tab.content.paneIds {
                    appendPane(pane, tabTitle: tabTitle, workspaceName: wsName, isUnread: tab.unread)
                }
            }
        }

        for ws in manager.workspaces where !manager.isShown(ws) {
            if let cached = ws.cachedTabs {
                for tab in cached where !tab.isClosed {
                    let tabTitle = tab.displayTitle(panes: manager.panes)
                    for pane in tab.content.paneIds {
                        appendPane(pane, tabTitle: tabTitle, workspaceName: ws.name, isUnread: tab.unread)
                    }
                }
            } else {
                for layout in ws.hiddenTabs {
                    let fallbackTitle = layout.title ?? manager.panes[layout.focusedKey]?.displayTitle ?? ws.name
                    for pane in layout.panes {
                        appendPane(pane, tabTitle: fallbackTitle, workspaceName: ws.name, isUnread: layout.unread == true)
                    }
                }
            }
        }

        let currentID = manager.currentRegularController?.workspaceID
        let workspaces = manager.workspacesByRecency.map { ws in
            MenuWorkspaceEntry(
                id: ws.id,
                name: ws.name,
                host: ws.host,
                isCurrent: ws.id == currentID,
                isShown: manager.isShown(ws)
            )
        }
        return (agents, workspaces)
    }

    func performAction(_ action: MenuBarAction) {
        let manager = SessionManager.shared
        switch action {
        case .sectionHeader, .disabledNotice, .separator:
            break
        case .focusPane(let pane):
            manager.focusPane(pane, activate: true, from: manager.currentRegularController)
            activateAppForWindowFocus()
        case .switchWorkspace(let id):
            guard let ws = manager.workspace(id) else { return }
            if let shown = manager.controllerShowing(ws) {
                (shown.window?.tabGroup?.selectedWindow ?? shown.window)?.makeKeyAndOrderFront(nil)
            } else if let regular = manager.currentRegularController {
                manager.switchWorkspace(in: regular, to: ws)
            } else {
                manager.openWorkspaceInNewWindow(ws)
            }
            activateAppForWindowFocus()
        case .newTab:
            manager.newTab(from: manager.currentRegularController ?? manager.currentController)
            activateAppForWindowFocus()
        case .newWindow:
            manager.openNewRegularWindow()
            activateAppForWindowFocus()
        case .toggleQuickTerminal:
            QuickTerminal.shared.toggle()
        case .showSettings:
            SettingsWindow.shared.show()
            activateAppForWindowFocus()
        case .checkForUpdates:
            activateAppForWindowFocus()
            Updater.shared.checkForUpdates(nil)
        case .quit:
            let app: NSApplication? = NSApp
            app?.terminate(nil)
        }
    }
}
