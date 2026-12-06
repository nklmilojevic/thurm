import AppKit
@preconcurrency import Sparkle

/// Pure eligibility context & state machine for Sparkle quiet background relaunch when idle.
struct QuietRelaunchContext: Equatable, Sendable {
    let enabled: Bool
    let quitTerminates: Bool
    let hasPendingInstall: Bool
    let isAppActive: Bool
    let hasVisibleNonMiniaturizedWindow: Bool
    let hasModalWindow: Bool
    let hasActiveTransferOrDrag: Bool
    let idleSeconds: TimeInterval
    let backgroundDwellSeconds: TimeInterval?
    let idleThreshold: TimeInterval

    var isEligible: Bool {
        guard enabled,
              !quitTerminates,
              hasPendingInstall,
              !hasModalWindow,
              !hasActiveTransferOrDrag,
              idleSeconds >= idleThreshold
        else { return false }

        if !hasVisibleNonMiniaturizedWindow {
            return true
        }
        return !isAppActive && (backgroundDwellSeconds ?? 0) >= idleThreshold
    }
}

/// Coordinates deferred Sparkle update installation when Thurm is idle in the background.
@MainActor
final class QuietRelaunchScheduler {
    static let defaultIdleThreshold: TimeInterval = 600
    static let evaluationInterval: TimeInterval = 60

    private let now: () -> Date
    let idleThreshold: TimeInterval
    private(set) var lastInteractionAt: Date
    private(set) var resignedActiveAt: Date?
    private var pendingInstall: (() -> Void)?

    var hasPendingInstall: Bool { pendingInstall != nil }

    init(
        idleThreshold: TimeInterval = QuietRelaunchScheduler.defaultIdleThreshold,
        now: @escaping () -> Date = { Date() }
    ) {
        self.idleThreshold = idleThreshold
        self.now = now
        self.lastInteractionAt = now()
    }

    func recordInteraction() {
        lastInteractionAt = now()
    }

    func recordAppDidResignActive() {
        if resignedActiveAt == nil {
            resignedActiveAt = now()
        }
    }

    func recordAppDidBecomeActive() {
        resignedActiveAt = nil
        lastInteractionAt = now()
    }

    func stagePendingUpdate(_ installHandler: @escaping () -> Void) {
        pendingInstall = installHandler
    }

    func clearPendingUpdate() {
        pendingInstall = nil
    }

    static func hasVisibleUserWindow(_ windows: [NSWindow]) -> Bool {
        windows.contains { isVisibleUserWindow($0) }
    }

    static func isVisibleUserWindow(_ window: NSWindow) -> Bool {
        isVisibleUserWindow(
            isVisible: window.isVisible,
            isMiniaturized: window.isMiniaturized,
            level: window.level,
            className: NSStringFromClass(type(of: window)),
            isThurmWindow: window is TerminalWindow || window is QuickTerminalWindow
        )
    }

    /// Excludes system status-bar windows (`NSStatusBarWindow` at level 25), popup menus, and
    /// floating utility panels so `menu_bar_only` / background apps aren't permanently blocked.
    static func isVisibleUserWindow(
        isVisible: Bool,
        isMiniaturized: Bool,
        level: NSWindow.Level,
        className: String,
        isThurmWindow: Bool
    ) -> Bool {
        guard isVisible, !isMiniaturized else { return false }
        if isThurmWindow { return true }
        if className.contains("StatusBar") || className.contains("PopupMenu") {
            return false
        }
        return level == .normal
    }

    /// Returns `true` and invokes the pending install closure once if all idle/background
    /// preconditions hold; otherwise returns `false` and keeps the update pending.
    @discardableResult
    func evaluate(
        enabled: Bool,
        quitTerminates: Bool = false,
        isAppActive: Bool,
        hasVisibleNonMiniaturizedWindow: Bool,
        hasModalWindow: Bool,
        hasActiveTransferOrDrag: Bool,
        onWillRelaunch: (() -> Void)? = nil
    ) -> Bool {
        let currentNow = now()
        let idle = currentNow.timeIntervalSince(lastInteractionAt)
        let dwell = isAppActive ? nil : resignedActiveAt.map { currentNow.timeIntervalSince($0) }
        let context = QuietRelaunchContext(
            enabled: enabled,
            quitTerminates: quitTerminates,
            hasPendingInstall: pendingInstall != nil,
            isAppActive: isAppActive,
            hasVisibleNonMiniaturizedWindow: hasVisibleNonMiniaturizedWindow,
            hasModalWindow: hasModalWindow,
            hasActiveTransferOrDrag: hasActiveTransferOrDrag,
            idleSeconds: idle,
            backgroundDwellSeconds: dwell,
            idleThreshold: idleThreshold
        )
        guard context.isEligible, let handler = pendingInstall else {
            return false
        }
        pendingInstall = nil
        onWillRelaunch?()
        handler()
        return true
    }
}

/// Automatic updates with Sparkle, from the appcast in `SUFeedURL` (set by release builds).
///
/// Two channels: *release* gets tagged releases; *tip* also gets the nightly build of main.
/// `[updates]` in the config picks one (the menu writes it there); `auto`, the default, is the
/// channel of the running build, so a tip build keeps getting tip builds. The appcast
/// marks tip builds with `<sparkle:channel>tip</sparkle:channel>`, so the channel only changes
/// which items Sparkle may pick. Development builds carry no feed or key, and never update.
///
/// Scheduled checks don't open Sparkle's window over the terminal: a notice (`Notices`) in the
/// bottom right of each window says an update is waiting, and clicking it opens the window. Checks
/// from the menu open the window right away.
///
/// After an update the new app finds the daemon still running the old build and replaces it
/// in place (see `SessionManager.connectAndHello`), so the shells keep running.
@MainActor
final class Updater: NSObject, SPUUpdaterDelegate, @preconcurrency SPUStandardUserDriverDelegate, NSMenuItemValidation {
    static let shared = Updater()

    enum Channel: String, CaseIterable, Sendable {
        case release, tip

        var title: String {
            switch self {
            case .release: "Release"
            case .tip: "Tip (nightly builds of main)"
            }
        }
    }

    private var controller: SPUStandardUpdaterController?
    private var quietRelaunchTimer: Timer?
    private nonisolated(unsafe) var activityMonitor: Any?
    let quietRelaunch = QuietRelaunchScheduler()

    /// True while Sparkle is terminating this process to install and relaunch an update, so
    /// `SessionManager.prepareForTermination` detaches instead of killing all shells even when
    /// `session.quit = "terminate"`.
    private(set) var isRelaunchingForUpdate = false

    /// Text of the update badge while a scheduled update waits for the user, else nil.
    private(set) var badgeText: String?

    var canCheckForUpdates: Bool { controller?.updater.canCheckForUpdates ?? false }

    /// `updates.channel`, with `auto` resolved to this build's channel.
    var channel: Channel {
        Channel(rawValue: SessionManager.shared.config.updateChannel) ?? Self.buildChannel
    }

    /// `ThurmChannel` in Info.plist, set by build.sh.
    private static var buildChannel: Channel {
        (Bundle.main.infoDictionary?["ThurmChannel"] as? String) == Channel.tip.rawValue ? .tip : .release
    }

    func start() {
        let app: NSApplication? = NSApp
        if app?.isActive == false {
            quietRelaunch.recordAppDidResignActive()
        }
        startActivityMonitor()
        let info = Bundle.main.infoDictionary ?? [:]
        guard let feed = info["SUFeedURL"] as? String, !feed.isEmpty,
              let key = info["SUPublicEDKey"] as? String, !key.isEmpty
        else {
            tlog("updates off: this build has no SUFeedURL / SUPublicEDKey")
            return
        }
        controller = SPUStandardUpdaterController(startingUpdater: true, updaterDelegate: self,
                                                  userDriverDelegate: self)
        configChanged()
    }

    /// Applies `[updates]`; called at start and after every config reload.
    func configChanged() {
        guard let updater = controller?.updater else { return }
        let cfg = SessionManager.shared.config
        if updater.automaticallyChecksForUpdates != cfg.checkForUpdates {
            updater.automaticallyChecksForUpdates = cfg.checkForUpdates
        }
        if updater.automaticallyDownloadsUpdates != cfg.downloadUpdates {
            updater.automaticallyDownloadsUpdates = cfg.downloadUpdates
        }
        if cfg.quietUpdateRelaunch && !cfg.quitTerminates {
            if quietRelaunch.hasPendingInstall {
                startQuietRelaunchTimerIfNeeded()
                evaluateQuietRelaunchIfEligible()
            }
        } else {
            stopQuietRelaunchTimer()
            if quietRelaunch.hasPendingInstall {
                quietRelaunch.clearPendingUpdate()
                if badgeText == nil {
                    setBadge("Update ready to install")
                } else {
                    Notices.shared.refresh()
                }
                updater.resetUpdateCycleAfterShortDelay()
            }
        }
    }

    func recordUserInteraction() {
        quietRelaunch.recordInteraction()
    }

    func recordAppDidResignActive() {
        quietRelaunch.recordAppDidResignActive()
    }

    func recordAppDidBecomeActive() {
        quietRelaunch.recordAppDidBecomeActive()
    }

    func startActivityMonitor() {
        guard activityMonitor == nil else { return }
        activityMonitor = NSEvent.addLocalMonitorForEvents(
            matching: [.keyDown, .leftMouseDown, .rightMouseDown, .otherMouseDown, .scrollWheel]
        ) { event in
            MainActor.assumeIsolated {
                Updater.shared.recordUserInteraction()
            }
            return event
        }
    }

    func stopQuietRelaunchTimer() {
        quietRelaunchTimer?.invalidate()
        quietRelaunchTimer = nil
    }

    func stopBackgroundWork() {
        stopQuietRelaunchTimer()
        if let monitor = activityMonitor {
            NSEvent.removeMonitor(monitor)
            activityMonitor = nil
        }
    }

    private func startQuietRelaunchTimerIfNeeded() {
        guard controller != nil, quietRelaunchTimer == nil else { return }
        let timer = Timer.scheduledTimer(
            withTimeInterval: QuietRelaunchScheduler.evaluationInterval,
            repeats: true
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                _ = self?.evaluateQuietRelaunchIfEligible()
            }
        }
        timer.tolerance = 5
        quietRelaunchTimer = timer
    }

    @discardableResult
    func evaluateQuietRelaunchIfEligible() -> Bool {
        let app: NSApplication? = NSApp
        let isActive = app?.isActive ?? false
        let windows = app?.windows ?? []
        let hasVisibleWindow = QuietRelaunchScheduler.hasVisibleUserWindow(windows)
        let hasModal = app?.modalWindow != nil || windows.contains { $0.attachedSheet != nil }
        let cfg = SessionManager.shared.config
        let fired = quietRelaunch.evaluate(
            enabled: cfg.quietUpdateRelaunch,
            quitTerminates: cfg.quitTerminates,
            isAppActive: isActive,
            hasVisibleNonMiniaturizedWindow: hasVisibleWindow,
            hasModalWindow: hasModal,
            hasActiveTransferOrDrag: SessionManager.shared.hasActiveTransferOrDrag,
            onWillRelaunch: { [weak self] in
                self?.isRelaunchingForUpdate = true
            }
        )
        if fired {
            stopQuietRelaunchTimer()
            tlog("quiet update relaunch triggered while idle")
        }
        return fired
    }

    // MARK: Actions

    /// Also brings a waiting scheduled update into focus (the badge's action).
    @objc func checkForUpdates(_ sender: Any?) {
        controller?.checkForUpdates(sender)
    }

    @objc func selectChannel(_ sender: NSMenuItem) {
        guard let picked = sender.representedObject as? String, let ch = Channel(rawValue: picked),
              ch != channel || SessionManager.shared.config.updateChannel != picked
        else { return }
        // Into the config file, like `thurm set updates.channel tip`; the daemon reloads us.
        let resp = Core.shared.request(object: ["SetSetting": ["key": "updates.channel", "value": "\"\(picked)\""]])
        if let d = resp as? [String: Any], let e = d["error"] as? String {
            SessionManager.shared.currentController?.content.focusedView?.showToast("Update channel: \(e)", duration: 6)
            return
        }
        SessionManager.shared.reloadConfig(notifyDaemon: false)
        tlog("update channel: \(ch.rawValue)")
        // Look right away: someone switching to tip wants the latest build now.
        if ch == .tip { controller?.updater.checkForUpdatesInBackground() }
    }

    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        switch item.action {
        case #selector(checkForUpdates(_:)):
            return canCheckForUpdates
        case #selector(selectChannel(_:)):
            item.state = (item.representedObject as? String) == channel.rawValue ? .on : .off
            return controller != nil
        default:
            return true
        }
    }

    /// Menu items for the app menu: Check for Updates… and the channel picker.
    func menuItems() -> [NSMenuItem] {
        let check = NSMenuItem(title: "Check for Updates…", action: #selector(checkForUpdates(_:)),
                               keyEquivalent: "")
        check.target = self
        let channels = NSMenu(title: "Update Channel")
        for ch in Channel.allCases {
            let item = NSMenuItem(title: ch.title, action: #selector(selectChannel(_:)), keyEquivalent: "")
            item.representedObject = ch.rawValue
            item.target = self
            channels.addItem(item)
        }
        let channelItem = NSMenuItem(title: "Update Channel", action: nil, keyEquivalent: "")
        channelItem.submenu = channels
        return [check, channelItem]
    }

    // MARK: SPUUpdaterDelegate

    func allowedChannels(for updater: SPUUpdater) -> Set<String> {
        channel == .tip ? ["tip"] : []
    }

    /// Sparkle always adds default-channel (release) items to the allowed channels. A release
    /// is published before the nightly tip build of its commit, so it would briefly be the
    /// newest item and move a tip app onto the release build. On tip, pick only tip items;
    /// Sparkle has already dropped the ones this system can't run.
    func bestValidUpdate(in appcast: SUAppcast, for updater: SPUUpdater) -> SUAppcastItem? {
        guard channel == .tip else { return nil }
        let comparator = SUStandardVersionComparator.default
        let tips = appcast.items.filter { $0.channel == Channel.tip.rawValue }
        return tips.max { comparator.compareVersion($0.versionString, toVersion: $1.versionString) == .orderedAscending }
    }

    func updater(
        _ updater: SPUUpdater,
        willInstallUpdateOnQuit item: SUAppcastItem,
        immediateInstallationBlock immediateInstallHandler: @escaping () -> Void
    ) -> Bool {
        let cfg = SessionManager.shared.config
        guard cfg.quietUpdateRelaunch, !cfg.quitTerminates, !item.isCriticalUpdate else {
            return false
        }
        quietRelaunch.stagePendingUpdate(immediateInstallHandler)
        startQuietRelaunchTimerIfNeeded()
        // Evaluate asynchronously on the next runloop turn after returning `true` to Sparkle.
        DispatchQueue.main.async { [weak self] in
            _ = self?.evaluateQuietRelaunchIfEligible()
        }
        return true
    }

    func updaterWillRelaunchApplication(_ updater: SPUUpdater) {
        isRelaunchingForUpdate = true
        quietRelaunch.clearPendingUpdate()
        stopQuietRelaunchTimer()
    }

    func updater(_ updater: SPUUpdater, didAbortWithError error: Error) {
        isRelaunchingForUpdate = false
    }

    func updater(_ updater: SPUUpdater, didFinishUpdateCycleFor updateCheck: SPUUpdateCheck, error: Error?) {
        // Only clear on error: a normal relaunch finishes with `error == nil` right before
        // Sparkle terminates the app, and clearing here would undo the relaunch guard.
        if error != nil {
            isRelaunchingForUpdate = false
        }
    }

    // MARK: SPUStandardUserDriverDelegate

    var supportsGentleScheduledUpdateReminders: Bool { true }

    @objc(standardUserDriverShouldHandleShowingScheduledUpdate:andInImmediateFocus:)
    func standardUserDriverShouldHandleShowingScheduledUpdate(_ update: SUAppcastItem,
                                                             andInImmediateFocus immediateFocus: Bool) -> Bool {
        false
    }

    @objc(standardUserDriverWillHandleShowingUpdate:forUpdate:state:)
    func standardUserDriverWillHandleShowingUpdate(_ handleShowingUpdate: Bool, forUpdate update: SUAppcastItem,
                                                   state: SPUUserUpdateState) {
        guard !handleShowingUpdate else { return }
        let version = update.displayVersionString
        setBadge(state.stage == .notDownloaded ? "Update available: \(version)" : "Update ready: \(version)")
    }

    @objc(standardUserDriverDidReceiveUserAttentionForUpdate:)
    func standardUserDriverDidReceiveUserAttention(forUpdate update: SUAppcastItem) {
        setBadge(nil)
    }

    @objc(standardUserDriverWillFinishUpdateSession)
    func standardUserDriverWillFinishUpdateSession() {
        setBadge(nil)
    }

    private func setBadge(_ text: String?) {
        badgeText = text
        if let text { tlog("update badge: \(text)") }
        Notices.shared.refresh()
    }
}
