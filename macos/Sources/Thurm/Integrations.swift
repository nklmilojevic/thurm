import AppKit

/// Thurm > Integrations: what Thurm can set up outside the app, each done only when chosen
/// (the command palette lists them too). Shell integration needs nothing: the daemon injects it.
@MainActor
final class Integrations: NSObject, NSMenuDelegate {
    static let shared = Integrations()

    private let fm = FileManager.default
    private var home: URL { fm.homeDirectoryForCurrentUser }
    nonisolated private var cli: URL { Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/thurm") }
    /// `thurm-nvim`, linked next to the CLI.
    private var nvim: URL { Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/thurm-nvim") }
    private var launchAgent: URL { home.appendingPathComponent("Library/LaunchAgents/com.thurm.daemon.plist") }

    private var cachedHooks: [HookAgent] = []
    private var cachedSkills: [SkillTarget] = []
    private var statusRefreshInFlight = false
    private weak var activeMenu: NSMenu?

    /// Migrates an existing LaunchAgent that still points at this bundle's old flat
    /// `Contents/Helpers/thurmd` to the nested `Thurm Daemon.app` executable and adds
    /// `AssociatedBundleIdentifiers` for macOS Local Network Privacy. Only touches a regular
    /// plist belonging to this app bundle (refuses symlinks).
    ///
    /// Note: `launchctl bootout`/`bootstrap` is intentionally NOT called during automatic launch
    /// migration because `bootout` kills the running `thurmd` and every live terminal PTY.
    /// Instead, the running daemon upgrades in place (`upgradeDaemonInPlace`) and `launchd` picks
    /// up the migrated plist on next login (or on explicit `install-launchd`).
    func migrateLaunchAgentIfNeeded() {
        let oldPath = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/thurmd").path
        let newPath = Bundle.main.bundleURL
            .appendingPathComponent("Contents/Helpers/\(Core.bundledDaemonRelativePath)").path
        migrateLaunchAgentIfNeeded(oldPath: oldPath, newPath: newPath, launchAgent: launchAgent,
                                   bundleId: Bundle.main.bundleIdentifier)
        if fm.isExecutableFile(atPath: cli.path) {
            refreshStatusAsync()
        }
    }

    func migrateLaunchAgentIfNeeded(oldPath: String, newPath: String, launchAgent: URL, bundleId: String?) {
        guard fm.isExecutableFile(atPath: newPath),
              let data = try? PhonePairing.readRegularFileData(launchAgent),
              var plist = (try? PropertyListSerialization.propertyList(from: data, format: nil)) as? [String: Any],
              var args = plist["ProgramArguments"] as? [String],
              args.first == oldPath
        else { return }
        args[0] = newPath
        plist["ProgramArguments"] = args
        if plist["AssociatedBundleIdentifiers"] == nil {
            plist["AssociatedBundleIdentifiers"] = [bundleId ?? "com.thurm.terminal"]
        }
        do {
            try PhonePairing.ensureNotSymlink(launchAgent)
            let updated = try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
            try updated.write(to: launchAgent, options: .atomic)
            tlog("migrated LaunchAgent \(launchAgent.lastPathComponent) to Thurm Daemon.app")
        } catch {
            tlog("could not migrate LaunchAgent \(launchAgent.lastPathComponent): \(error)")
        }
    }
    /// `~/.local/bin` when it exists (no password needed), else `/usr/local/bin`.
    private var cliLinkCandidates: [URL] {
        [home.appendingPathComponent(".local/bin/thurm"), URL(fileURLWithPath: "/usr/local/bin/thurm")]
    }

    // MARK: Menu

    func menuNeedsUpdate(_ menu: NSMenu) {
        activeMenu = menu
        populateMenu(menu)
        refreshStatusAsync()
    }

    func menuDidClose(_ menu: NSMenu) {
        if activeMenu === menu {
            activeMenu = nil
        }
    }

    private func populateMenu(_ menu: NSMenu) {
        menu.removeAllItems()
        let cliLink = installedCLILink()
        add(menu, cliLink == nil ? "Install Command-Line Tool" : "Uninstall Command-Line Tool",
            on: cliLink != nil, tip: cliLink.map { "Linked at \($0.path)" }) { [self] in
            cliLink == nil ? installCLI() : uninstallCLI(cliLink!)
        }
        for agent in cachedHooks where agent.present {
            let complete = agent.installed == agent.total
            let title = complete ? "Uninstall \(agent.name) Hooks" : "Install \(agent.name) Hooks"
            add(menu, title, on: complete, tip: "Agent status in tabs and the sidebar (\(agent.path))") { [self] in
                toggleHooks(agent, install: !complete)
            }
        }
        // A skill of the user's own by that name is theirs to keep.
        let skills = cachedSkills.filter { $0.present && $0.state != "other" }
        if !skills.isEmpty {
            let on = skills.allSatisfy { $0.state == "current" }
            let names = skills.map(\.name).joined(separator: ", ")
            add(menu, on ? "Uninstall thurm Skill for Agents" : "Install thurm Skill for Agents",
                on: on, tip: "Lets \(names) open panes and read other panes' output") { [self] in
                run(["skill", on ? "remove" : "setup"], title: "thurm Skill")
            }
        }
        let agentOn = fm.fileExists(atPath: launchAgent.path)
        add(menu, agentOn ? "Don't Start Daemon at Login" : "Start Daemon at Login", on: agentOn,
            tip: "Sessions are running before Thurm is opened") { [self] in
            run(["daemon", agentOn ? "uninstall-launchd" : "install-launchd"], title: "Daemon at Login")
        }
    }

    private func refreshStatusAsync() {
        guard !statusRefreshInFlight else { return }
        statusRefreshInFlight = true
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            guard let self else { return }
            let hooks = self.hookStatus()
            let skills = self.skillStatus()
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self.statusRefreshInFlight = false
                    self.cachedHooks = hooks
                    self.cachedSkills = skills
                    if let menu = self.activeMenu {
                        self.populateMenu(menu)
                    }
                }
            }
        }
    }

    private func add(_ menu: NSMenu, _ title: String, on: Bool, tip: String?, _ block: @escaping () -> Void) {
        let item = BlockMenuItem(title, block: block)
        item.state = on ? .on : .off
        item.toolTip = tip
        menu.addItem(item)
    }

    // MARK: Command-line tool

    func installedCLILink() -> URL? {
        let target = cli.resolvingSymlinksInPath().path
        return cliLinkCandidates.first { link in
            (try? fm.destinationOfSymbolicLink(atPath: link.path)).map {
                URL(fileURLWithPath: $0, relativeTo: link.deletingLastPathComponent()).resolvingSymlinksInPath().path
            } == target
        }
    }

    /// `done` runs once the attempt has been reported, whether or not it linked the tool.
    func installCLI(done: @escaping () -> Void = {}) {
        defer { done() }
        let local = cliLinkCandidates[0]
        if fm.fileExists(atPath: local.deletingLastPathComponent().path) {
            if let existing = try? fm.attributesOfItem(atPath: local.path), existing[.type] as? FileAttributeType != .typeSymbolicLink {
                report("Command-Line Tool", "\(local.path) exists and is not a link; not replacing it.", ok: false)
                return
            }
            try? fm.removeItem(at: local)
            do {
                try fm.createSymbolicLink(at: local, withDestinationURL: cli)
                linkNvim(beside: local)
                report("Command-Line Tool", "Linked \(local.path) → \(cli.path).", ok: true)
            } catch {
                report("Command-Line Tool", error.localizedDescription, ok: false)
            }
            return
        }
        let global = cliLinkCandidates[1]
        let globalNvim = global.deletingLastPathComponent().appendingPathComponent("thurm-nvim")
        admin(Self.globalInstallScript(cli: cli.path, global: global.path, nvim: nvim.path, globalNvim: globalNvim.path),
              done: "Linked \(global.path) → \(cli.path).")
    }

    static func globalInstallScript(cli: String, global: String, nvim: String, globalNvim: String) -> String {
        let dir = URL(fileURLWithPath: global).deletingLastPathComponent().path
        return "mkdir -p \(quoted(dir))"
            + " && { [ ! -e \(quoted(global)) ] || [ -L \(quoted(global)) ]; }"
            + " && ln -sfn \(quoted(cli)) \(quoted(global))"
            + " && if [ ! -e \(quoted(globalNvim)) ] || [ -L \(quoted(globalNvim)) ]; then ln -sfn \(quoted(nvim)) \(quoted(globalNvim)); fi"
    }

    /// `thurm-nvim` next to the CLI's link `link`, unless a file of the user's own is there.
    private func linkNvim(beside link: URL) {
        let target = link.deletingLastPathComponent().appendingPathComponent("thurm-nvim")
        if let existing = try? fm.attributesOfItem(atPath: target.path),
           existing[.type] as? FileAttributeType != .typeSymbolicLink { return }
        try? fm.removeItem(at: target)
        try? fm.createSymbolicLink(at: target, withDestinationURL: nvim)
    }

    /// The `thurm-nvim` link next to the CLI's link `link`, if it points into an app.
    private func nvimLink(beside link: URL) -> URL? {
        let target = link.deletingLastPathComponent().appendingPathComponent("thurm-nvim")
        guard let dest = try? fm.destinationOfSymbolicLink(atPath: target.path),
              dest.hasSuffix("Contents/Helpers/thurm-nvim") else { return nil }
        return target
    }

    private func uninstallCLI(_ link: URL) {
        let nvimLink = nvimLink(beside: link)
        if fm.isWritableFile(atPath: link.deletingLastPathComponent().path) {
            try? fm.removeItem(at: link)
            if let nvimLink { try? fm.removeItem(at: nvimLink) }
            report("Command-Line Tool", "Removed \(link.path).", ok: true)
        } else {
            let both = [link] + (nvimLink.map { [$0] } ?? [])
            admin("rm -f " + both.map { quoted($0.path) }.joined(separator: " "), done: "Removed \(link.path).")
        }
    }

    // MARK: Agent hooks

    private struct HookAgent: Sendable {
        let kind: String
        let name: String
        let installed: Int
        let total: Int
        let present: Bool
        let path: String
    }

    nonisolated private func hookStatus() -> [HookAgent] {
        guard let out = capture(["--json", "hooks", "status"]).output.data(using: .utf8),
              let list = try? JSONSerialization.jsonObject(with: out) as? [[String: Any]]
        else { return [] }
        return list.compactMap { d in
            guard let kind = d["agent"] as? String, let name = d["name"] as? String else { return nil }
            return HookAgent(kind: kind, name: name, installed: d["installed"] as? Int ?? 0,
                             total: d["total"] as? Int ?? 0, present: d["present"] as? Bool ?? false,
                             path: d["path"] as? String ?? "")
        }
    }

    private func toggleHooks(_ agent: HookAgent, install: Bool) {
        let alert = NSAlert()
        alert.messageText = install ? "Install \(agent.name) hooks?" : "Remove \(agent.name) hooks?"
        alert.informativeText = install
            ? "Adds Thurm's hooks to \(agent.path) (a backup of the current file is kept), so Thurm shows when "
                + "\(agent.name) is working, waiting for you or done. Running sessions pick them up after a restart."
            : "Removes Thurm's hooks from \(agent.path); your other hooks stay."
        alert.addButton(withTitle: install ? "Install" : "Remove")
        alert.addButton(withTitle: "Cancel")
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        run(["hooks", install ? "install" : "uninstall", "--agent", agent.kind], title: "\(agent.name) Hooks")
    }

    // MARK: Agent skill

    private struct SkillTarget: Sendable {
        let name: String
        let present: Bool
        let state: String
    }

    nonisolated private func skillStatus() -> [SkillTarget] {
        guard let out = capture(["--json", "skill", "status"]).output.data(using: .utf8),
              let list = try? JSONSerialization.jsonObject(with: out) as? [[String: Any]]
        else { return [] }
        return list.compactMap { d in
            guard let name = d["name"] as? String else { return nil }
            return SkillTarget(name: name, present: d["present"] as? Bool ?? false,
                               state: d["state"] as? String ?? "")
        }
    }

    // MARK: Running things

    nonisolated private func capture(_ args: [String], timeout: TimeInterval = 3) -> (ok: Bool, output: String) {
        switch BoundedProcess.run(executable: cli.path, arguments: args, combineStderr: true, timeout: timeout) {
        case .exited(let status, let data):
            return (status == 0, String(decoding: data, as: UTF8.self))
        case .timedOut:
            return (false, "Timed out.")
        case .outputLimitExceeded:
            return (false, "Output exceeded limit.")
        case .launchFailed(let message):
            return (false, message)
        }
    }

    private func run(_ args: [String], title: String) {
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            guard let self else { return }
            let (ok, out) = self.capture(args, timeout: 15)
            let hooks = self.hookStatus()
            let skills = self.skillStatus()
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self.cachedHooks = hooks
                    self.cachedSkills = skills
                    if let menu = self.activeMenu {
                        self.populateMenu(menu)
                    }
                    self.report(title, out.trimmingCharacters(in: .whitespacesAndNewlines), ok: ok)
                }
            }
        }
    }

    private func admin(_ script: String, done: String) {
        let source = "do shell script \"\(script.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\""))\" with administrator privileges"
        var error: NSDictionary?
        NSAppleScript(source: source)?.executeAndReturnError(&error)
        if let error {
            report("Command-Line Tool", error[NSAppleScript.errorMessage] as? String ?? "Failed.", ok: false)
        } else {
            report("Command-Line Tool", done, ok: true)
        }
    }

    static func quoted(_ s: String) -> String {
        "'" + s.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    private func quoted(_ s: String) -> String {
        Self.quoted(s)
    }

    private func report(_ title: String, _ message: String, ok: Bool) {
        if ok, let view = SessionManager.shared.currentController?.content.focusedView {
            view.showToast(message.isEmpty ? title : message, duration: 4)
            return
        }
        let alert = NSAlert()
        alert.messageText = title
        alert.informativeText = message
        alert.alertStyle = ok ? .informational : .warning
        alert.runModal()
    }
}
