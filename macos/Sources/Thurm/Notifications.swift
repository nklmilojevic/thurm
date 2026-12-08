import AppKit
@preconcurrency import UserNotifications

/// The states of the notification matrix (`[notifications]` in config.toml).
enum NoticeState: String, CaseIterable, Sendable {
    case working, waiting, blocked, finished, failed, idle
}

/// One state's row of the matrix: its tab indicator, notification, Dock badge and sound.
struct StateNotice: Equatable, Sendable {
    var tabIndicator = true
    var notify = false
    var badge = false
    /// "default", "none", or a sound file's name.
    var sound = "none"
}

extension AgentState {
    func noticeState(blockedKind: BlockedKind?) -> NoticeState {
        switch status {
        case .working: return .working
        case .idle: return .idle
        case .needsInput:
            return (permission != nil || blockedKind == .permission) ? .blocked : .waiting
        case .done: return .finished
        case .error: return .failed
        }
    }

    var noticeState: NoticeState {
        noticeState(blockedKind: nil)
    }
}

extension PaneInfo {
    var noticeState: NoticeState? {
        agent?.noticeState(blockedKind: blockedKind)
    }
}

extension AppConfig {
    func notice(for info: PaneInfo) -> StateNotice {
        guard let state = info.noticeState else { return StateNotice() }
        return notices[state] ?? StateNotice()
    }
}

/// Desktop notifications through UNUserNotificationCenter. Only works for a real, bundled and
/// signed app; when run as a bare executable (e.g. `swift run`) everything is a no-op, because
/// `UNUserNotificationCenter.current()` raises for processes without a bundle identifier.
@MainActor
final class Notifications: NSObject, UNUserNotificationCenterDelegate {
    static let shared = Notifications()

    nonisolated static let paneKey = "pane"
    nonisolated static let hostKey = "host"
    nonisolated static let permissionKey = "permission"
    nonisolated static let urlKey = "url"
    nonisolated static let escalatedKey = "escalated"
    nonisolated static let policyRuleKey = "policy_rule"

    /// A coding agent's permission prompt, answerable from the notification.
    private nonisolated static let permissionCategory = "agent-permission"
    private static let approveAction = "approve"
    private static let denyAction = "deny"

    static let maxWaitingForAuthorization = 50
    private var authorizationRequested = false
    private(set) var authorized = false
    /// Notifications posted while the first authorization prompt is still open: sent once it is
    /// answered (posting before then loses them). Bounded to the newest `maxWaitingForAuthorization`
    /// requests so an unanswered prompt cannot accumulate notifications indefinitely.
    private var waitingForAuthorization: [UNNotificationRequest]? = []
    var waitingForAuthorizationIdentifiersForTesting: [String]? {
        waitingForAuthorization?.map(\.identifier)
    }
    func resetWaitingForAuthorizationForTesting(_ requests: [UNNotificationRequest]? = []) {
        waitingForAuthorization = requests
    }
    /// Test hook invoked when a pane notification passes gating (before `isAvailable` check).
    var onPostForTesting: ((PaneKey, String, String, String, UInt64?) -> Void)?
    /// Additive test hook receiving the policy `escalated` flag alongside `onPostForTesting`.
    var onPostEscalatedForTesting: ((PaneKey, String, String, String, UInt64?, Bool) -> Void)?

    var isAvailable: Bool {
        Bundle.main.bundleIdentifier != nil && Bundle.main.bundleURL.pathExtension == "app"
    }

    func setup() {
        guard isAvailable else {
            tlog("not running from an app bundle; desktop notifications disabled")
            return
        }
        let center = UNUserNotificationCenter.current()
        center.delegate = self
        let approve = UNNotificationAction(identifier: Notifications.approveAction, title: "Approve",
                                           options: [.authenticationRequired])
        let deny = UNNotificationAction(identifier: Notifications.denyAction, title: "Deny",
                                        options: [.destructive])
        center.setNotificationCategories([
            UNNotificationCategory(identifier: Notifications.permissionCategory,
                                   actions: [approve, deny], intentIdentifiers: [], options: []),
        ])
    }

    private func requestAuthorizationIfNeeded() {
        guard isAvailable, !authorizationRequested else { return }
        authorizationRequested = true
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound, .badge]) { granted, error in
            if let error = error {
                tlog("notification authorization failed: \(error.localizedDescription)")
            }
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let n = Notifications.shared
                    n.authorized = granted
                    let waiting = n.waitingForAuthorization ?? []
                    n.waitingForAuthorization = nil
                    if granted {
                        waiting.filter { req in
                            guard let pane = Notifications.pane(of: req.content.userInfo) else { return true }
                            return !SessionManager.shared.isPaneMuted(pane)
                        }.forEach(n.add)
                    }
                }
            }
        }
    }

    /// Builds a `UNMutableNotificationContent` and identifier for a pane notification.
    /// Escalated notifications use `.timeSensitive` (never `.critical`) and record `escalated: true`
    /// in `userInfo`, keeping sound audible unless explicitly `"none"`.
    nonisolated static func makeNotificationContent(
        pane: PaneKey,
        title: String,
        body: String,
        sound: String = "default",
        permission: UInt64? = nil,
        escalated: Bool = false,
        policyRule: String? = nil
    ) -> (identifier: String, content: UNMutableNotificationContent) {
        let content = UNMutableNotificationContent()
        content.title = title.isEmpty ? "Thurm" : title
        content.body = body
        switch sound {
        case "none":
            content.sound = nil
        case "default", "":
            content.sound = .default
        default:
            content.sound = UNNotificationSound(named: UNNotificationSoundName(sound))
        }
        var userInfo: [AnyHashable: Any] = [
            Notifications.paneKey: pane.number,
            Notifications.hostKey: pane.host,
        ]
        var identifier = "pane-\(pane.host)-\(pane.id)-\(UUID().uuidString)"
        if let permission {
            content.categoryIdentifier = Notifications.permissionCategory
            userInfo[Notifications.permissionKey] = NSNumber(value: permission)
            identifier = Notifications.permissionIdentifier(pane: pane)
        }
        if escalated {
            content.interruptionLevel = .timeSensitive
            userInfo[Notifications.escalatedKey] = true
        }
        if let policyRule, !policyRule.isEmpty {
            userInfo[Notifications.policyRuleKey] = policyRule
        }
        content.userInfo = userInfo
        return (identifier, content)
    }

    func enqueueWaitingForAuthorization(_ request: UNNotificationRequest) {
        guard waitingForAuthorization != nil else { return }
        waitingForAuthorization?.removeAll { $0.identifier == request.identifier }
        waitingForAuthorization?.append(request)
        if let count = waitingForAuthorization?.count, count > Self.maxWaitingForAuthorization {
            waitingForAuthorization?.removeFirst(count - Self.maxWaitingForAuthorization)
        }
    }

    /// Posts a notification for `pane`. Clicking it focuses the pane. With `permission` (the
    /// agent's permission prompt) it also offers to approve or deny it.
    func post(pane: PaneKey, title: String, body: String, sound: String = "default",
              permission: UInt64? = nil, escalated: Bool = false, policyRule: String? = nil) {
        guard !SessionManager.shared.isPaneMuted(pane) else { return }
        onPostForTesting?(pane, title, body, sound, permission)
        onPostEscalatedForTesting?(pane, title, body, sound, permission, escalated)
        guard isAvailable else { return }
        requestAuthorizationIfNeeded()
        let (identifier, content) = Self.makeNotificationContent(
            pane: pane,
            title: title,
            body: body,
            sound: sound,
            permission: permission,
            escalated: escalated,
            policyRule: policyRule
        )
        let request = UNNotificationRequest(identifier: identifier, content: content, trigger: nil)
        if waitingForAuthorization != nil {
            enqueueWaitingForAuthorization(request)
        } else {
            add(request)
        }
    }

    /// Posts a notification of Thurm itself, not a pane's. One per `id`: a new one replaces it.
    /// Clicking it opens `url`.
    func post(id: String, title: String, body: String, url: URL?) {
        guard isAvailable else { return }
        requestAuthorizationIfNeeded()
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = body
        content.sound = .default
        if let url { content.userInfo = [Notifications.urlKey: url.absoluteString] }
        let request = UNNotificationRequest(identifier: id, content: content, trigger: nil)
        if waitingForAuthorization != nil {
            enqueueWaitingForAuthorization(request)
        } else {
            add(request)
        }
    }

    private func add(_ request: UNNotificationRequest) {
        UNUserNotificationCenter.current().add(request) { error in
            if let error = error {
                tlog("could not post notification: \(error.localizedDescription)")
            }
        }
    }

    /// One per pane: a new prompt replaces the last one's notification.
    private nonisolated static func permissionIdentifier(pane: PaneKey) -> String { "permission-\(pane.host)-\(pane.id)" }

    /// The pane's permission prompt was answered (or went away): its buttons would do nothing.
    func withdrawPermission(pane: PaneKey) {
        let id = Notifications.permissionIdentifier(pane: pane)
        waitingForAuthorization?.removeAll { $0.identifier == id }
        guard isAvailable else { return }
        UNUserNotificationCenter.current().removeDeliveredNotifications(withIdentifiers: [id])
    }

    /// The pane was read (here, or on a phone): none of its notifications is news any more.
    func withdraw(pane: PaneKey) {
        withdraw(panes: [pane])
    }

    /// These panes were read: their notifications come down, delivered or still waiting for
    /// the authorization prompt.
    func withdraw(panes: Set<PaneKey>) {
        guard isAvailable, !panes.isEmpty else { return }
        waitingForAuthorization?.removeAll {
            Notifications.pane(of: $0.content.userInfo).map(panes.contains) ?? false
        }
        let center = UNUserNotificationCenter.current()
        center.getDeliveredNotifications { delivered in
            let ids = Notifications.identifiers(
                of: delivered.map { (identifier: $0.request.identifier, userInfo: $0.request.content.userInfo) },
                for: panes)
            if !ids.isEmpty { center.removeDeliveredNotifications(withIdentifiers: ids) }
        }
    }

    /// The identifiers of the notifications that belong to one of `panes`. Thurm's own (an
    /// update, a remote host) belong to no pane and stay.
    nonisolated static func identifiers(of notifications: [(identifier: String, userInfo: [AnyHashable: Any])],
                                        for panes: Set<PaneKey>) -> [String] {
        notifications
            .filter { pane(of: $0.userInfo).map(panes.contains) ?? false }
            .map(\.identifier)
    }

    nonisolated private static func pane(of info: [AnyHashable: Any]) -> PaneKey? {
        jsonUInt64(info[paneKey]).map { PaneKey((info[hostKey] as? String) ?? localHost, $0) }
    }

    /// Handles a clicked notification (or its approve/deny action) on the main thread.
    static func handleResponse(userInfo info: [AnyHashable: Any], action: String,
                               openURL: (URL) -> Void = { NSWorkspace.shared.open($0) },
                               answerPermission: (PaneKey, UInt64, Bool) -> Bool = { pane, permission, allow in
                                   let resp = Core.shared.request(object: ["AnswerPermission": [
                                       "pane": pane.number, "prompt": NSNumber(value: permission),
                                       "allow": allow,
                                   ]], host: pane.host)
                                   return resp != nil && (resp as? [String: Any])?["error"] == nil
                               },
                               focusPane: (PaneKey) -> Void = { SessionManager.shared.focusPane($0, activate: true) }) {
        let urlString = info[Notifications.urlKey] as? String
        let pane = info[Notifications.urlKey] == nil ? Notifications.pane(of: info) : nil
        let permission = jsonUInt64(info[Notifications.permissionKey])
        handleResponse(urlString: urlString, pane: pane, permission: permission, action: action,
                       openURL: openURL, answerPermission: answerPermission, focusPane: focusPane)
    }

    private static func handleResponse(
        urlString: String?,
        pane: PaneKey?,
        permission: UInt64?,
        action: String,
        openURL: (URL) -> Void = { NSWorkspace.shared.open($0) },
        answerPermission: (PaneKey, UInt64, Bool) -> Bool = { pane, permission, allow in
            let resp = Core.shared.request(object: ["AnswerPermission": [
                "pane": pane.number, "prompt": NSNumber(value: permission),
                "allow": allow,
            ]], host: pane.host)
            return resp != nil && (resp as? [String: Any])?["error"] == nil
        },
        focusPane: (PaneKey) -> Void = { SessionManager.shared.focusPane($0, activate: true) }
    ) {
        guard action != UNNotificationDismissActionIdentifier else { return }
        if let urlString {
            if let url = TailscaleStatus.validWebURL(urlString) {
                openURL(url)
            }
            return
        }
        guard let pane else { return }
        if let permission,
           action == Notifications.approveAction || action == Notifications.denyAction {
            // Answered in the terminal meanwhile, or the agent moved on: show what it is at.
            if answerPermission(pane, permission, action == Notifications.approveAction) { return }
        }
        focusPane(pane)
    }

    // MARK: UNUserNotificationCenterDelegate

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter,
                                            willPresent notification: UNNotification,
                                            withCompletionHandler completionHandler: @escaping @Sendable (UNNotificationPresentationOptions) -> Void) {
        let info = notification.request.content.userInfo
        let escalated = (info[Notifications.escalatedKey] as? Bool)
            ?? ((info[Notifications.escalatedKey] as? NSNumber)?.boolValue ?? false)
        completionHandler(escalated ? [.banner, .list, .sound] : [.banner, .sound])
    }

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter,
                                            didReceive response: UNNotificationResponse,
                                            withCompletionHandler completionHandler: @escaping @Sendable () -> Void) {
        let info = response.notification.request.content.userInfo
        let urlString = info[Notifications.urlKey] as? String
        let pane = info[Notifications.urlKey] == nil ? Notifications.pane(of: info) : nil
        let permission = jsonUInt64(info[Notifications.permissionKey])
        let action = response.actionIdentifier
        DispatchQueue.main.async {
            MainActor.assumeIsolated {
                defer { completionHandler() }
                Notifications.handleResponse(urlString: urlString, pane: pane, permission: permission, action: action)
            }
        }
    }
}
