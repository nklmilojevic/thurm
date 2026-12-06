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
    static let maxTitleLength = 60

    let pane: PaneKey
    let tabTitle: String
    let workspaceName: String?
    let agentName: String
    let status: AgentStatus
    let blockedKind: BlockedKind?
    let hasPermissionPrompt: Bool
    let isUnread: Bool

    /// Sorting tier: permission (0) > needs input (1) > failed (2) > working (3) > finished-unread (4) > finished (5) > unread idle (6).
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
        let safeTitle = TerminalURLPolicy.sanitizedDisplayString(tabTitle, maxScalars: Self.maxTitleLength)
        let safeAgent = TerminalURLPolicy.sanitizedDisplayString(agentName, maxScalars: 32)
        var parts = ["\(statusGlyph) \(safeTitle)"]
        if includeWorkspace, let workspaceName, !workspaceName.isEmpty {
            let safeWorkspace = TerminalURLPolicy.sanitizedDisplayString(workspaceName, maxScalars: 32)
            if !safeWorkspace.isEmpty {
                parts.append("[\(safeWorkspace)]")
            }
        }
        parts.append("\u{2014} \(safeAgent) (\(statusLabel))")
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
    let isEnabled: Bool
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
        isMenuBarItem: Bool,
        canCheckForUpdates: Bool = true
    ) -> [AgentDockMenuSpecItem] {
        var items: [AgentDockMenuSpecItem] = []
        let sortedAgents = orderedAgents(agents)
        let multiWorkspace = workspaces.count > 1

        items.append(AgentDockMenuSpecItem(title: "Active Agents", isChecked: false, isEnabled: false, action: .sectionHeader("Active Agents")))
        if sortedAgents.isEmpty {
            items.append(AgentDockMenuSpecItem(title: "No Active Agents", isChecked: false, isEnabled: false, action: .disabledNotice("No Active Agents")))
        } else {
            for agent in sortedAgents {
                items.append(AgentDockMenuSpecItem(
                    title: agent.formattedTitle(includeWorkspace: multiWorkspace),
                    isChecked: false,
                    isEnabled: true,
                    action: .focusPane(agent.pane)
                ))
            }
        }

        if multiWorkspace {
            items.append(AgentDockMenuSpecItem(title: "", isChecked: false, isEnabled: false, action: .separator))
            items.append(AgentDockMenuSpecItem(title: "Workspaces", isChecked: false, isEnabled: false, action: .sectionHeader("Workspaces")))
            for ws in workspaces {
                let label = ws.host == localHost ? ws.name : "\(ws.name) (\(ws.host))"
                items.append(AgentDockMenuSpecItem(
                    title: label,
                    isChecked: ws.isCurrent,
                    isEnabled: true,
                    action: .switchWorkspace(ws.id)
                ))
            }
        }

        items.append(AgentDockMenuSpecItem(title: "", isChecked: false, isEnabled: false, action: .separator))
        items.append(AgentDockMenuSpecItem(title: "New Tab", isChecked: false, isEnabled: true, action: .newTab))
        items.append(AgentDockMenuSpecItem(title: "New Window", isChecked: false, isEnabled: true, action: .newWindow))
        items.append(AgentDockMenuSpecItem(title: "Toggle Quick Terminal", isChecked: false, isEnabled: true, action: .toggleQuickTerminal))

        if isMenuBarItem {
            items.append(AgentDockMenuSpecItem(title: "", isChecked: false, isEnabled: false, action: .separator))
            items.append(AgentDockMenuSpecItem(title: "Settings\u{2026}", isChecked: false, isEnabled: true, action: .showSettings))
            items.append(AgentDockMenuSpecItem(title: "Check for Updates\u{2026}", isChecked: false, isEnabled: canCheckForUpdates, action: .checkForUpdates))
            items.append(AgentDockMenuSpecItem(title: "", isChecked: false, isEnabled: false, action: .separator))
            items.append(AgentDockMenuSpecItem(title: "Quit Thurm", isChecked: false, isEnabled: true, action: .quit))
        }

        return items
    }

    @MainActor
    static func buildMenu(
        agents: [MenuAgentEntry],
        workspaces: [MenuWorkspaceEntry],
        isMenuBarItem: Bool,
        canCheckForUpdates: Bool = true,
        onAction: @escaping @MainActor (MenuBarAction) -> Void
    ) -> NSMenu {
        let menu = NSMenu(title: "Thurm")
        menu.autoenablesItems = false
        for spec in buildSpec(
            agents: agents,
            workspaces: workspaces,
            isMenuBarItem: isMenuBarItem,
            canCheckForUpdates: canCheckForUpdates
        ) {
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
                item.isEnabled = spec.isEnabled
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
                let previousKey = application.keyWindow
                application.setActivationPolicy(disposition.activationPolicy)
                currentPolicy = disposition.activationPolicy
                // Switching between .accessory and .regular can temporarily drop focus/key window;
                // reactivate and re-key the active window on the next runloop turn.
                if previous != nil {
                    activateAppForWindowFocus(application: application)
                    DispatchQueue.main.async {
                        MainActor.assumeIsolated {
                            let front = previousKey
                                ?? application.keyWindow
                                ?? SessionManager.shared.currentRegularController?.window
                            front?.makeKeyAndOrderFront(nil)
                            MenuBarController.shared.activateAppForWindowFocus(application: application)
                        }
                    }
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
            isMenuBarItem: isMenuBarItem,
            canCheckForUpdates: Updater.shared.canCheckForUpdates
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
            activateAppForWindowFocus()
            manager.focusPane(pane, activate: true, from: manager.currentRegularController)
            activateAppForWindowFocus()
        case .switchWorkspace(let id):
            guard let ws = manager.workspace(id) else { return }
            activateAppForWindowFocus()
            if let shown = manager.controllerShowing(ws) {
                let win = shown.window?.tabGroup?.selectedWindow ?? shown.window
                if win?.isMiniaturized == true { win?.deminiaturize(nil) }
                win?.makeKeyAndOrderFront(nil)
            } else if let regular = manager.currentRegularController {
                manager.switchWorkspace(in: regular, to: ws)
            } else {
                manager.openWorkspaceInNewWindow(ws)
            }
            activateAppForWindowFocus()
        case .newTab:
            activateAppForWindowFocus()
            manager.newTab(from: manager.currentRegularController ?? manager.currentController)
            activateAppForWindowFocus()
        case .newWindow:
            activateAppForWindowFocus()
            manager.openNewRegularWindow()
            activateAppForWindowFocus()
        case .toggleQuickTerminal:
            QuickTerminal.shared.toggleFromMenu()
        case .showSettings:
            activateAppForWindowFocus()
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
