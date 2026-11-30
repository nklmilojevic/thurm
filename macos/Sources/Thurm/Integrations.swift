import AppKit
import CThurm
import SwiftUI

/// Thurm > Integrations: what Thurm can set up outside the app, each done only when chosen
/// (the command palette lists them too). Shell integration needs nothing: the daemon injects it.
@MainActor
final class Integrations: NSObject, NSMenuDelegate {
    static let shared = Integrations()
    static let onboardingShownKey = "IntegrationsOnboardingShown"

    private let fm = FileManager.default
    private var home: URL { fm.homeDirectoryForCurrentUser }
    nonisolated private var cli: URL { Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/thurm") }
    /// `thurm-nvim`, linked next to the CLI.
    private var nvim: URL { Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/thurm-nvim") }
    private var launchAgent: URL { home.appendingPathComponent("Library/LaunchAgents/com.thurm.daemon.plist") }

    private var cachedHooks: [HookAgent] = []
    private var cachedSkills: [SkillTarget] = []
    private var statusRefreshInFlight = false
    private var statusCallbacks: [(@MainActor ([HookAgent], [SkillTarget]) -> Void)] = []
    private weak var activeMenu: NSMenu?

    private var onboardingWindow: NSWindow?
    private lazy var onboardingStore = IntegrationsOnboardingStore()
    private var pendingFirstRunOnboarding = false
    private var firstRunScheduled = false

    var hasBundledCLI: Bool { fm.isExecutableFile(atPath: cli.path) }
    var isLaunchAgentInstalled: Bool { fm.fileExists(atPath: launchAgent.path) }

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
        if ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] == nil,
           !UserDefaults.standard.bool(forKey: Self.onboardingShownKey) {
            pendingFirstRunOnboarding = true
        }
        if fm.isExecutableFile(atPath: cli.path) {
            refreshStatusAsync()
        } else if pendingFirstRunOnboarding {
            scheduleFirstRunOnboardingCheck(after: 0.8)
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

    // MARK: Onboarding

    func showOnboarding() {
        UserDefaults.standard.set(true, forKey: Self.onboardingShownKey)
        pendingFirstRunOnboarding = false
        if onboardingWindow == nil {
            let controller = NSHostingController(
                rootView: IntegrationsOnboardingView(store: onboardingStore) { [weak self] in
                    self?.onboardingWindow?.close()
                }
            )
            controller.sizingOptions = []
            let w = NSWindow(contentViewController: controller)
            w.title = "Integrations Setup"
            w.styleMask = [.titled, .closable]
            w.isReleasedWhenClosed = false
            w.setContentSize(NSSize(width: 560, height: 580))
            onboardingStore.window = w
            onboardingWindow = w
        }
        if let parent = SessionManager.shared.currentController?.window, let w = onboardingWindow {
            let pf = parent.frame
            let wf = w.frame
            w.setFrameOrigin(NSPoint(
                x: pf.midX - wf.width / 2,
                y: pf.midY - wf.height / 2
            ))
        } else {
            onboardingWindow?.center()
        }
        onboardingStore.reload()
        onboardingWindow?.makeKeyAndOrderFront(nil)
    }

    nonisolated static func shouldPresentOnboarding(
        cliInstalled: Bool,
        hooks: [HookAgent],
        skills: [SkillTarget]
    ) -> Bool {
        if !cliInstalled { return true }
        if hooks.contains(where: { $0.present && $0.installed < $0.total }) { return true }
        if skills.contains(where: { $0.present && $0.state != "current" && $0.state != "other" }) { return true }
        return false
    }

    nonisolated static func readAgentSessionTitles(from jsonText: String) -> Bool {
        guard let root = JSON.decode(jsonText) as? [String: Any] else { return true }
        let config = (root["config"] as? [String: Any]) ?? root
        guard let agents = config["agents"] as? [String: Any],
              let value = agents["session_titles"]
        else { return true }
        return jsonBool(value) ?? true
    }

    private func scheduleFirstRunOnboardingCheck(after delay: TimeInterval, attemptsRemaining: Int = 4) {
        guard pendingFirstRunOnboarding, !firstRunScheduled else { return }
        firstRunScheduled = true
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) { [weak self] in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.firstRunScheduled = false
                guard self.pendingFirstRunOnboarding,
                      !UserDefaults.standard.bool(forKey: Self.onboardingShownKey)
                else {
                    self.pendingFirstRunOnboarding = false
                    return
                }
                if self.statusRefreshInFlight || !NSApp.isActive || SessionManager.shared.currentController == nil {
                    if attemptsRemaining > 0 {
                        self.scheduleFirstRunOnboardingCheck(after: 0.5, attemptsRemaining: attemptsRemaining - 1)
                    }
                    return
                }
                self.pendingFirstRunOnboarding = false
                if Self.shouldPresentOnboarding(
                    cliInstalled: self.installedCLILink() != nil,
                    hooks: self.cachedHooks,
                    skills: self.cachedSkills
                ) {
                    self.showOnboarding()
                } else {
                    UserDefaults.standard.set(true, forKey: Self.onboardingShownKey)
                }
            }
        }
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
        let setupItem = BlockMenuItem("Setup Assistant…") { [self] in
            showOnboarding()
        }
        setupItem.toolTip = "Set up the thurm command-line tool, agent hooks, and skill"
        menu.addItem(setupItem)
        menu.addItem(.separator())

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

    func refreshStatus(done: @escaping @MainActor ([HookAgent], [SkillTarget]) -> Void) {
        statusCallbacks.append(done)
        refreshStatusAsync()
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
                    let callbacks = self.statusCallbacks
                    self.statusCallbacks.removeAll()
                    callbacks.forEach { $0(hooks, skills) }
                    if let menu = self.activeMenu {
                        self.populateMenu(menu)
                    }
                    if self.pendingFirstRunOnboarding {
                        self.scheduleFirstRunOnboardingCheck(after: 0.6)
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
        let result = performInstallCLI()
        report("Command-Line Tool", result.message, ok: result.ok)
        done()
    }

    fileprivate func installCLIForOnboarding() -> (ok: Bool, message: String) {
        performInstallCLI()
    }

    private func performInstallCLI() -> (ok: Bool, message: String) {
        let local = cliLinkCandidates[0]
        if fm.fileExists(atPath: local.deletingLastPathComponent().path) {
            if let existing = try? fm.attributesOfItem(atPath: local.path), existing[.type] as? FileAttributeType != .typeSymbolicLink {
                return (false, "\(local.path) exists and is not a link; not replacing it.")
            }
            try? fm.removeItem(at: local)
            do {
                try fm.createSymbolicLink(at: local, withDestinationURL: cli)
                linkNvim(beside: local)
                return (true, "Linked \(local.path) → \(cli.path).")
            } catch {
                return (false, error.localizedDescription)
            }
        }
        let global = cliLinkCandidates[1]
        let globalNvim = global.deletingLastPathComponent().appendingPathComponent("thurm-nvim")
        return adminResult(
            Self.globalInstallScript(cli: cli.path, global: global.path, nvim: nvim.path, globalNvim: globalNvim.path),
            done: "Linked \(global.path) → \(cli.path)."
        )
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

    struct HookAgent: Equatable, Identifiable, Sendable {
        var id: String { kind }
        let kind: String
        let name: String
        let installed: Int
        let total: Int
        let present: Bool
        let path: String
    }

    nonisolated static func decodeHookAgents(from data: Data) -> [HookAgent] {
        guard let list = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] else {
            return []
        }
        return list.compactMap { d in
            guard let kind = d["agent"] as? String, let name = d["name"] as? String else { return nil }
            return HookAgent(
                kind: kind,
                name: name,
                installed: d["installed"] as? Int ?? 0,
                total: d["total"] as? Int ?? 0,
                present: d["present"] as? Bool ?? false,
                path: d["path"] as? String ?? ""
            )
        }
    }

    nonisolated private func hookStatus() -> [HookAgent] {
        guard let out = capture(["--json", "hooks", "status"]).output.data(using: .utf8) else {
            return []
        }
        return Self.decodeHookAgents(from: out)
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

    struct SkillTarget: Equatable, Identifiable, Sendable {
        var id: String { name }
        let name: String
        let present: Bool
        let state: String
    }

    nonisolated static func decodeSkillTargets(from data: Data) -> [SkillTarget] {
        guard let list = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] else {
            return []
        }
        return list.compactMap { d in
            guard let name = d["name"] as? String else { return nil }
            return SkillTarget(
                name: name,
                present: d["present"] as? Bool ?? false,
                state: d["state"] as? String ?? ""
            )
        }
    }

    nonisolated private func skillStatus() -> [SkillTarget] {
        guard let out = capture(["--json", "skill", "status"]).output.data(using: .utf8) else {
            return []
        }
        return Self.decodeSkillTargets(from: out)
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
        runCommandAsync(args) { [weak self] ok, out, _, _ in
            self?.report(title, out, ok: ok)
        }
    }

    fileprivate func runForOnboarding(
        _ args: [String],
        done: @escaping @MainActor @Sendable (Bool, String, [HookAgent], [SkillTarget]) -> Void
    ) {
        runCommandAsync(args, done: done)
    }

    private func runCommandAsync(
        _ args: [String],
        done: @escaping @MainActor @Sendable (Bool, String, [HookAgent], [SkillTarget]) -> Void
    ) {
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            guard let self else { return }
            let (ok, rawOut) = self.capture(args, timeout: 15)
            let out = rawOut.trimmingCharacters(in: .whitespacesAndNewlines)
            let hooks = self.hookStatus()
            let skills = self.skillStatus()
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    self.cachedHooks = hooks
                    self.cachedSkills = skills
                    if let menu = self.activeMenu {
                        self.populateMenu(menu)
                    }
                    done(ok, out, hooks, skills)
                }
            }
        }
    }

    private func admin(_ script: String, done: String) {
        let result = adminResult(script, done: done)
        report("Command-Line Tool", result.message, ok: result.ok)
    }

    private func adminResult(_ script: String, done: String) -> (ok: Bool, message: String) {
        let source = "do shell script \"\(script.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\""))\" with administrator privileges"
        var error: NSDictionary?
        NSAppleScript(source: source)?.executeAndReturnError(&error)
        if let error {
            return (false, error[NSAppleScript.errorMessage] as? String ?? "Failed.")
        }
        return (true, done)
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

// MARK: - Onboarding Store & View

@MainActor
private final class IntegrationsOnboardingStore: ObservableObject {
    @Published private(set) var cliLink: URL?
    @Published private(set) var cliBundled = false
    @Published private(set) var hooks: [Integrations.HookAgent] = []
    @Published private(set) var skills: [Integrations.SkillTarget] = []
    @Published private(set) var isRefreshing = false
    @Published private(set) var busyAction: String?
    @Published private(set) var statusBanner: Banner?
    @Published var agentSessionTitles = true

    weak var window: NSWindow?

    struct Banner: Equatable {
        let message: String
        let isError: Bool
    }

    func reload() {
        let integrations = Integrations.shared
        cliLink = integrations.installedCLILink()
        cliBundled = integrations.hasBundledCLI
        reloadSessionTitlesSetting()

        guard cliBundled else {
            hooks = []
            skills = []
            isRefreshing = false
            return
        }
        isRefreshing = true
        integrations.refreshStatus { [weak self] hooks, skills in
            guard let self else { return }
            self.isRefreshing = false
            self.hooks = hooks
            self.skills = skills
        }
    }

    func reloadSessionTitlesSetting() {
        guard let raw = thurm_config_json(false) else {
            agentSessionTitles = true
            return
        }
        let text = String(cString: raw)
        thurm_string_free(raw)
        agentSessionTitles = Integrations.readAgentSessionTitles(from: text)
    }

    func installCLI() {
        let result = Integrations.shared.installCLIForOnboarding()
        cliLink = Integrations.shared.installedCLILink()
        statusBanner = Banner(
            message: result.message.isEmpty ? (result.ok ? "Command-line tool installed." : "Could not install command-line tool.") : result.message,
            isError: !result.ok
        )
    }

    func installHooks(agent kind: String) {
        runAction("hooks-\(kind)", args: ["hooks", "install", "--agent", kind], fallbackSuccess: "Installed hooks.")
    }

    func installAllHooks() {
        runAction("hooks-all", args: ["hooks", "install"], fallbackSuccess: "Installed hooks for detected agents.")
    }

    func installSkill() {
        runAction("skill", args: ["skill", "setup"], fallbackSuccess: "Installed thurm skill.")
    }

    func setAgentSessionTitles(_ enabled: Bool) {
        let raw = thurm_settings_set("agents.session_titles", JSON.encode(enabled))
        var failure: String?
        if let raw {
            failure = String(cString: raw)
            thurm_string_free(raw)
        }
        if let failure {
            let alert = NSAlert()
            alert.messageText = "The setting was not saved"
            alert.informativeText = failure
            if let window { alert.beginSheetModal(for: window) } else { alert.runModal() }
            reloadSessionTitlesSetting()
            return
        }
        agentSessionTitles = enabled
        SessionManager.shared.reloadConfig(notifyDaemon: true)
    }

    private func runAction(_ id: String, args: [String], fallbackSuccess: String) {
        guard busyAction == nil else { return }
        busyAction = id
        Integrations.shared.runForOnboarding(args) { [weak self] ok, output, hooks, skills in
            guard let self else { return }
            self.busyAction = nil
            self.hooks = hooks
            self.skills = skills
            let msg = output.isEmpty ? (ok ? fallbackSuccess : "Action failed.") : output
            self.statusBanner = Banner(message: msg, isError: !ok)
        }
    }
}

private struct IntegrationsOnboardingView: View {
    @ObservedObject var store: IntegrationsOnboardingStore
    let onDone: () -> Void

    private var presentHooks: [Integrations.HookAgent] {
        store.hooks.filter(\.present)
    }

    private var hasMissingHooks: Bool {
        presentHooks.contains { $0.installed < $0.total }
    }

    private var presentSkills: [Integrations.SkillTarget] {
        store.skills.filter(\.present)
    }

    private var hasActionableSkill: Bool {
        presentSkills.contains { $0.state != "current" && $0.state != "other" }
    }

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    if let banner = store.statusBanner {
                        bannerView(banner)
                    }
                    cliSection
                    hooksSection
                    skillSection
                    sessionTitlesSection
                }
                .padding(20)
            }
            Divider()
            footer
        }
    }

    private var header: some View {
        HStack(spacing: 12) {
            Image(systemName: "puzzlepiece.extension.fill")
                .font(.system(size: 26))
                .foregroundStyle(.tint)
            VStack(alignment: .leading, spacing: 2) {
                Text("Agent & CLI Integrations")
                    .font(.headline)
                Text("Connect the thurm CLI, coding-agent status hooks, and the thurm skill.")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
            Spacer()
        }
        .padding(18)
    }

    private func bannerView(_ banner: IntegrationsOnboardingStore.Banner) -> some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: banner.isError ? "exclamationmark.triangle.fill" : "checkmark.circle.fill")
                .foregroundStyle(banner.isError ? .orange : .green)
            Text(banner.message)
                .font(.callout)
                .textSelection(.enabled)
            Spacer()
        }
        .padding(10)
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(banner.isError ? Color.orange.opacity(0.12) : Color.green.opacity(0.12))
        )
    }

    private var cliSection: some View {
        GroupBox {
            HStack {
                VStack(alignment: .leading, spacing: 3) {
                    Text("thurm CLI")
                        .font(.body.weight(.medium))
                    if let link = store.cliLink {
                        Text("Linked at \(link.path)")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    } else if store.cliBundled {
                        Text("Links thurm into ~/.local/bin or /usr/local/bin for scripts and agents.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    } else {
                        Text("Bundled CLI binary not present in this build.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer()
                if store.cliLink != nil {
                    Label("Installed", systemImage: "checkmark.circle.fill")
                        .font(.callout)
                        .foregroundStyle(.green)
                    Button("Reinstall") {
                        store.installCLI()
                    }
                    .disabled(!store.cliBundled || store.busyAction != nil)
                } else {
                    Button("Install CLI") {
                        store.installCLI()
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(!store.cliBundled || store.busyAction != nil)
                }
            }
            .padding(6)
        } label: {
            Text("Command-Line Tool")
                .font(.subheadline.weight(.semibold))
        }
    }

    private var hooksSection: some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 10) {
                if store.isRefreshing && store.hooks.isEmpty {
                    ProgressView("Checking detected agents…")
                        .controlSize(.small)
                } else if presentHooks.isEmpty {
                    Text("No coding agent config directories found yet (Claude Code, Codex, Pi, Antigravity, OpenCode). Run an agent once, then refresh.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                } else {
                    ForEach(presentHooks) { agent in
                        HStack {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(agent.name)
                                    .font(.body.weight(.medium))
                                Text(agent.path)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                            }
                            Spacer()
                            if agent.installed >= agent.total && agent.total > 0 {
                                Label("Installed (\(agent.installed)/\(agent.total))", systemImage: "checkmark.circle.fill")
                                    .font(.callout)
                                    .foregroundStyle(.green)
                            } else {
                                Text("\(agent.installed)/\(agent.total)")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                Button("Install Hooks") {
                                    store.installHooks(agent: agent.kind)
                                }
                                .disabled(store.busyAction != nil)
                            }
                        }
                        if agent.id != presentHooks.last?.id {
                            Divider()
                        }
                    }
                }
            }
            .padding(6)
        } label: {
            HStack {
                Text("Detected Coding Agents")
                    .font(.subheadline.weight(.semibold))
                Spacer()
                if hasMissingHooks {
                    Button("Install All Hooks") {
                        store.installAllHooks()
                    }
                    .controlSize(.small)
                    .disabled(store.busyAction != nil)
                }
            }
        }
    }

    private var skillSection: some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 10) {
                if store.isRefreshing && store.skills.isEmpty {
                    ProgressView("Checking skill targets…")
                        .controlSize(.small)
                } else if presentSkills.isEmpty {
                    Text("No agent skill directories detected yet.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                } else {
                    ForEach(presentSkills) { target in
                        HStack {
                            Text(target.name)
                                .font(.body.weight(.medium))
                            Spacer()
                            skillStateBadge(target.state)
                        }
                        if target.id != presentSkills.last?.id {
                            Divider()
                        }
                    }
                    if hasActionableSkill {
                        HStack {
                            Spacer()
                            Button("Install Skill") {
                                store.installSkill()
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(store.busyAction != nil)
                        }
                        .padding(.top, 4)
                    }
                }
            }
            .padding(6)
        } label: {
            Text("thurm Skill for Agents")
                .font(.subheadline.weight(.semibold))
        }
    }

    @ViewBuilder
    private func skillStateBadge(_ state: String) -> some View {
        switch state {
        case "current":
            Label("Installed", systemImage: "checkmark.circle.fill")
                .font(.callout)
                .foregroundStyle(.green)
        case "outdated":
            Text("Update available")
                .font(.caption)
                .foregroundStyle(.orange)
        case "other":
            Text("Custom skill kept")
                .font(.caption)
                .foregroundStyle(.secondary)
        default:
            Text("Not installed")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }

    private var sessionTitlesSection: some View {
        GroupBox {
            HStack {
                Toggle(
                    "Generate automatic agent session titles",
                    isOn: Binding(
                        get: { store.agentSessionTitles },
                        set: { store.setAgentSessionTitles($0) }
                    )
                )
                Spacer()
            }
            .padding(6)
        } label: {
            Text("Session Titles (agents.session_titles)")
                .font(.subheadline.weight(.semibold))
        }
    }

    private var footer: some View {
        HStack {
            Button("Refresh") {
                store.reload()
            }
            .disabled(store.isRefreshing || store.busyAction != nil)
            Spacer()
            Button("Done", action: onDone)
                .keyboardShortcut(.defaultAction)
        }
        .padding(14)
    }
}
