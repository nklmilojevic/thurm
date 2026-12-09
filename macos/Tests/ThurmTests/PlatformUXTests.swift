import AppKit
import XCTest
@testable import Thurm

@MainActor
final class PlatformUXTests: XCTestCase {
    override func setUp() {
        super.setUp()
        MainActor.assumeIsolated {
            _ = NSApplication.shared
        }
    }

    // MARK: - AppConfig & SettingsModel

    func testAppConfigDecodesNewPlatformSettings() {
        let cfg = AppConfig()
        XCTAssertEqual(cfg.appIconVisibility, .dockOnly)
        XCTAssertEqual(cfg.customURLSchemes, .ask)
        XCTAssertEqual(cfg.trustedURLSchemes, [])
        XCTAssertFalse(cfg.quietUpdateRelaunch)

        cfg.apply([
            "config": [
                "window": [
                    "app_icon_visibility": "menu_bar_only",
                ],
                "terminal": [
                    "custom_url_schemes": "never",
                    "trusted_url_schemes": ["VSCode", "obsidian", "vscode"],
                ],
                "updates": [
                    "quiet_update_relaunch": true,
                ],
            ],
        ])

        XCTAssertEqual(cfg.appIconVisibility, .menuBarOnly)
        XCTAssertEqual(cfg.customURLSchemes, .never)
        XCTAssertEqual(cfg.trustedURLSchemes, ["vscode", "obsidian"])
        XCTAssertTrue(cfg.quietUpdateRelaunch)
    }

    func testTrustedURLSchemeListValidationAndEdits() {
        XCTAssertEqual(TrustedURLSchemeList.normalize("VSCode"), "vscode")
        XCTAssertEqual(TrustedURLSchemeList.normalize("  obsidian://  "), "obsidian")
        XCTAssertEqual(TrustedURLSchemeList.normalize("itms-apps+1.0"), "itms-apps+1.0")

        for blocked in ["javascript", "JavaScript", "data", "vbscript", "blob", "about", "file", "applescript", "osascript", "http", "https"] {
            XCTAssertNil(TrustedURLSchemeList.normalize(blocked), "expected nil for \(blocked)")
        }
        for malformed in ["", "1bad", "bad_scheme", "bad scheme", "vscode://foo"] {
            XCTAssertNil(TrustedURLSchemeList.normalize(malformed), "expected nil for \(malformed)")
        }

        XCTAssertEqual(TrustedURLSchemeList.adding("VSCode", to: ["obsidian"]), ["obsidian", "vscode"])
        XCTAssertEqual(TrustedURLSchemeList.adding("obsidian", to: ["obsidian"]), ["obsidian"])
        XCTAssertNil(TrustedURLSchemeList.adding("javascript", to: ["obsidian"]))
        XCTAssertEqual(TrustedURLSchemeList.removing("VSCODE", from: ["obsidian", "vscode"]), ["obsidian"])
    }

    // MARK: - AppVisibilityPolicy

    func testAppVisibilityPolicyMappings() {
        let dockOnly = AppVisibilityPolicy.resolve(.dockOnly)
        XCTAssertEqual(dockOnly.activationPolicy, .regular)
        XCTAssertFalse(dockOnly.showsStatusItem)

        let both = AppVisibilityPolicy.resolve(.dockAndMenuBar)
        XCTAssertEqual(both.activationPolicy, .regular)
        XCTAssertTrue(both.showsStatusItem)

        let menuBarOnly = AppVisibilityPolicy.resolve(.menuBarOnly)
        XCTAssertEqual(menuBarOnly.activationPolicy, .accessory)
        XCTAssertTrue(menuBarOnly.showsStatusItem)
    }

    // MARK: - AgentDockMenuBuilder

    func testAgentDockMenuBuilderOrderingAndFiltering() {
        let idleRead = MenuAgentEntry(
            pane: .local(1), tabTitle: "idle-read", workspaceName: "ws-a",
            agentName: "Claude", status: .idle, blockedKind: nil, hasPermissionPrompt: false, isUnread: false
        )
        let idleUnread = MenuAgentEntry(
            pane: .local(2), tabTitle: "idle-unread", workspaceName: "ws-a",
            agentName: "Claude", status: .idle, blockedKind: nil, hasPermissionPrompt: false, isUnread: true
        )
        let doneRead = MenuAgentEntry(
            pane: .local(3), tabTitle: "done-read", workspaceName: "ws-a",
            agentName: "Codex", status: .done, blockedKind: nil, hasPermissionPrompt: false, isUnread: false
        )
        let doneUnread = MenuAgentEntry(
            pane: .local(4), tabTitle: "done-unread", workspaceName: "ws-b",
            agentName: "Claude", status: .done, blockedKind: nil, hasPermissionPrompt: false, isUnread: true
        )
        let working = MenuAgentEntry(
            pane: .local(5), tabTitle: "working", workspaceName: "ws-b",
            agentName: "Gemini", status: .working, blockedKind: nil, hasPermissionPrompt: false, isUnread: false
        )
        let failed = MenuAgentEntry(
            pane: .local(6), tabTitle: "failed", workspaceName: "ws-b",
            agentName: "Codex", status: .error, blockedKind: nil, hasPermissionPrompt: false, isUnread: false
        )
        let needsInput = MenuAgentEntry(
            pane: .local(7), tabTitle: "needs-input", workspaceName: "ws-b",
            agentName: "Claude", status: .needsInput, blockedKind: .question, hasPermissionPrompt: false, isUnread: false
        )
        let permission = MenuAgentEntry(
            pane: .local(8), tabTitle: "permission", workspaceName: "ws-a",
            agentName: "Claude", status: .needsInput, blockedKind: .permission, hasPermissionPrompt: true, isUnread: false
        )

        let ordered = AgentDockMenuBuilder.orderedAgents([
            idleRead, doneRead, working, doneUnread, failed, needsInput, permission, idleUnread,
        ])
        XCTAssertEqual(
            ordered.map(\.pane),
            [.local(8), .local(7), .local(6), .local(5), .local(4), .local(3), .local(2)]
        )
    }

    func testAgentDockMenuBuilderMenuItemsAndTargetAction() throws {
        let agents = [
            MenuAgentEntry(
                pane: PaneKey("devbox", 42),
                tabTitle: "Fix build",
                workspaceName: "backend",
                agentName: "Claude",
                status: .needsInput,
                blockedKind: .permission,
                hasPermissionPrompt: true,
                isUnread: false
            ),
        ]
        let workspaces = [
            MenuWorkspaceEntry(id: 1, name: "main", host: localHost, isCurrent: true, isShown: true),
            MenuWorkspaceEntry(id: 2, name: "backend", host: "devbox", isCurrent: false, isShown: false),
        ]

        var triggered: [MenuBarAction] = []
        let dockMenu = AgentDockMenuBuilder.buildMenu(
            agents: agents,
            workspaces: workspaces,
            isMenuBarItem: false,
            onAction: { triggered.append($0) }
        )
        let dockTitles = dockMenu.items.map(\.title)
        XCTAssertTrue(dockTitles.contains("Active Agents"))
        XCTAssertTrue(dockTitles.contains("Workspaces"))
        XCTAssertTrue(dockTitles.contains("New Tab"))
        XCTAssertTrue(dockTitles.contains("New Window"))
        XCTAssertTrue(dockTitles.contains("Toggle Quick Terminal"))
        XCTAssertFalse(dockTitles.contains("Quit Thurm"))

        let agentItem = try XCTUnwrap(dockMenu.items.first { $0.title.contains("Fix build") && $0.title.contains("Claude") })
        XCTAssertTrue(agentItem.title.contains(agents[0].statusGlyph))
        XCTAssertTrue(agentItem.title.contains("[backend]"))
        let target = try XCTUnwrap(agentItem.target as? NSObject)
        let action = try XCTUnwrap(agentItem.action)
        _ = target.perform(action, with: agentItem)
        XCTAssertEqual(triggered, [.focusPane(PaneKey("devbox", 42))])

        let wsItem = try XCTUnwrap(dockMenu.items.first { $0.title == "main" })
        XCTAssertEqual(wsItem.state, .on)

        let emptyMenuBar = AgentDockMenuBuilder.buildMenu(
            agents: [],
            workspaces: [workspaces[0]],
            isMenuBarItem: true,
            onAction: { triggered.append($0) }
        )
        let barTitles = emptyMenuBar.items.map(\.title)
        XCTAssertTrue(barTitles.contains("No Active Agents"))
        XCTAssertFalse(barTitles.contains("Workspaces"))
        XCTAssertTrue(barTitles.contains("Settings\u{2026}"))
        XCTAssertTrue(barTitles.contains("Check for Updates\u{2026}"))
        XCTAssertTrue(barTitles.contains("Quit Thurm"))
    }

    // MARK: - TerminalURLPolicy & TerminalURLRouter

    func testTerminalURLPolicyDecisions() throws {
        // HTTP and HTTPS are always allowed, even under .never.
        for raw in ["http://localhost:3000/test", "HTTPS://example.com/path?a=1"] {
            let url = try XCTUnwrap(URL(string: raw))
            XCTAssertEqual(
                TerminalURLPolicy.evaluate(url, policy: .never, trustedSchemes: []),
                .allow(normalizedScheme: raw.lowercased().hasPrefix("https") ? "https" : "http")
            )
        }

        // Dangerous schemes are ALWAYS blocked, even under .always or trustedSchemes.
        for raw in [
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,hello",
            "vbscript:msgbox(1)",
            "blob:https://example.com/1",
            "about:blank",
            "file:///etc/passwd",
            "applescript://com.apple.scripteditor",
            "osascript:test",
        ] {
            let url = try XCTUnwrap(URL(string: raw))
            let decision = TerminalURLPolicy.evaluate(
                url,
                policy: .always,
                trustedSchemes: ["javascript", "data", "vbscript", "blob", "about", "file", "applescript", "osascript"]
            )
            if case .deny(.blockedScheme) = decision {
                // expected
            } else {
                XCTFail("Expected blockedScheme deny for \(raw), got \(decision)")
            }
        }

        // Custom schemes follow allowlist > policy (with case normalization).
        let customSchemes = [
            "VSCode://file/tmp/a.swift",
            "obsidian://open?vault=notes",
            "mailto:hello@example.com",
            "cursor://file/a",
            "linear://issue/1",
            "slack://open",
            "raycast://extensions",
            "itms-apps://itunes.apple.com/app/id1",
        ]
        for raw in customSchemes {
            let url = try XCTUnwrap(URL(string: raw))
            let expected = try XCTUnwrap(url.scheme?.lowercased())
            XCTAssertEqual(TerminalURLPolicy.evaluate(url, policy: .ask, trustedSchemes: []), .prompt(scheme: expected))
            XCTAssertEqual(TerminalURLPolicy.evaluate(url, policy: .never, trustedSchemes: []), .deny(.policyNever(expected)))
            XCTAssertEqual(TerminalURLPolicy.evaluate(url, policy: .always, trustedSchemes: []), .allow(normalizedScheme: expected))
            XCTAssertEqual(
                TerminalURLPolicy.evaluate(url, policy: .ask, trustedSchemes: [expected.uppercased()]),
                .allow(normalizedScheme: expected)
            )
        }
    }

    func testTerminalURLPolicyRejectsUnsafeUnicodeScalarsAndSanitizesDisplay() throws {
        // Bidi override, C0 control, Arabic prepend, line separator, and NUL must be rejected
        // (both raw and percent-encoded after Foundation URL normalization).
        for raw in [
            "https://example.com/\u{202E}txt.exe",
            "https://example.com/%E2%80%AEtxt.exe",
            "vscode://file/\u{0600}test",
            "vscode://file/line\u{2028}break",
            "vscode://file/%00evil",
        ] {
            if let url = URL(string: raw) {
                XCTAssertEqual(
                    TerminalURLPolicy.evaluate(url, policy: .always, trustedSchemes: ["vscode"]),
                    .deny(.unsafeScalars),
                    "expected unsafeScalars deny for \(raw)"
                )
            }
        }

        // Legitimate percent-encoded newline in an https query remains allowed.
        let queryNewline = try XCTUnwrap(URL(string: "https://github.com/org/repo/issues/new?body=hello%0Aworld"))
        XCTAssertEqual(
            TerminalURLPolicy.evaluate(queryNewline, policy: .ask, trustedSchemes: []),
            .allow(normalizedScheme: "https")
        )

        let controlString = "https://example.com/a\u{0007}b\u{202E}c\u{2066}d"
        XCTAssertTrue(TerminalURLPolicy.hasUnsafeScalars(controlString))
        XCTAssertEqual(TerminalURLPolicy.sanitizedDisplayString(controlString), "https://example.com/abcd")

        let longString = "vscode://open/" + String(repeating: "a", count: 300)
        let truncated = TerminalURLPolicy.sanitizedDisplayString(longString, maxScalars: 20)
        XCTAssertEqual(truncated, "vscode://open/aaaaaa\u{2026}")
    }

    func testTerminalURLRouterSeamsAndAlwaysAllowPersistence() throws {
        let router = TerminalURLRouter()
        var opened: [URL] = []
        var persisted: [String] = []
        var capturedHandlers: [String] = []
        var nextOutcome: TerminalURLPolicy.PromptOutcome = .cancel

        router.openURL = { url in
            opened.append(url)
            return true
        }
        router.resolveHandlerAppName = { _ in "Visual Studio Code" }
        router.persistTrustedScheme = { scheme in persisted.append(scheme) }
        router.confirmHandler = { _, _, handler, _ in
            capturedHandlers.append(handler)
            return nextOutcome
        }

        let cfg = AppConfig()
        cfg.customURLSchemes = .ask
        cfg.trustedURLSchemes = []
        let vscodeURL = try XCTUnwrap(URL(string: "VSCode://file/tmp/main.swift"))

        // Cancel
        nextOutcome = .cancel
        XCTAssertFalse(router.open(vscodeURL, config: cfg))
        XCTAssertTrue(opened.isEmpty)
        XCTAssertTrue(persisted.isEmpty)
        XCTAssertEqual(capturedHandlers, ["Visual Studio Code"])

        // Open Once
        nextOutcome = .openOnce
        XCTAssertTrue(router.open(vscodeURL, config: cfg))
        XCTAssertEqual(opened, [vscodeURL])
        XCTAssertTrue(persisted.isEmpty)

        // Always Allow persists normalized lowercase scheme and opens
        opened.removeAll()
        nextOutcome = .alwaysAllow
        XCTAssertTrue(router.open(vscodeURL, config: cfg))
        XCTAssertEqual(persisted, ["vscode"])
        XCTAssertEqual(opened, [vscodeURL])

        // Blocked scheme never invokes confirmHandler or openURL
        opened.removeAll()
        capturedHandlers.removeAll()
        let jsURL = try XCTUnwrap(URL(string: "javascript:alert(1)"))
        cfg.customURLSchemes = .always
        cfg.trustedURLSchemes = ["javascript"]
        XCTAssertFalse(router.open(jsURL, config: cfg))
        XCTAssertTrue(opened.isEmpty)
        XCTAssertTrue(capturedHandlers.isEmpty)
    }

    // MARK: - QuietRelaunchScheduler

    func testQuietRelaunchSchedulerStateMachine() {
        var now = Date(timeIntervalSince1970: 1_000_000)
        let scheduler = QuietRelaunchScheduler(idleThreshold: 600, now: { now })
        var installCount = 0

        scheduler.stagePendingUpdate { installCount += 1 }
        XCTAssertTrue(scheduler.hasPendingInstall)

        // Advance past idle threshold.
        now = now.addingTimeInterval(600)

        // 1. Disabled -> no relaunch, remains pending.
        XCTAssertFalse(scheduler.evaluate(
            enabled: false, isAppActive: false, hasVisibleNonMiniaturizedWindow: false,
            hasModalWindow: false, hasActiveTransferOrDrag: false
        ))
        XCTAssertEqual(installCount, 0)
        XCTAssertTrue(scheduler.hasPendingInstall)

        // 2. App active WITH visible non-miniaturized window -> postpone.
        XCTAssertFalse(scheduler.evaluate(
            enabled: true, isAppActive: true, hasVisibleNonMiniaturizedWindow: true,
            hasModalWindow: false, hasActiveTransferOrDrag: false
        ))
        XCTAssertEqual(installCount, 0)

        // 3. Modal window or sheet open -> postpone.
        XCTAssertFalse(scheduler.evaluate(
            enabled: true, isAppActive: false, hasVisibleNonMiniaturizedWindow: false,
            hasModalWindow: true, hasActiveTransferOrDrag: false
        ))
        XCTAssertEqual(installCount, 0)

        // 4. Active transfer or drag -> postpone.
        XCTAssertFalse(scheduler.evaluate(
            enabled: true, isAppActive: false, hasVisibleNonMiniaturizedWindow: false,
            hasModalWindow: false, hasActiveTransferOrDrag: true
        ))
        XCTAssertEqual(installCount, 0)

        // 5. User interaction resets idle clock -> insufficient idle -> postpone.
        scheduler.recordAppDidResignActive()
        scheduler.recordInteraction()
        now = now.addingTimeInterval(599)
        XCTAssertFalse(scheduler.evaluate(
            enabled: true, isAppActive: false, hasVisibleNonMiniaturizedWindow: true,
            hasModalWindow: false, hasActiveTransferOrDrag: false
        ))
        XCTAssertEqual(installCount, 0)

        // 6. Idle >= threshold + background -> invokes install block exactly once.
        now = now.addingTimeInterval(1)
        XCTAssertTrue(scheduler.evaluate(
            enabled: true, isAppActive: false, hasVisibleNonMiniaturizedWindow: true,
            hasModalWindow: false, hasActiveTransferOrDrag: false
        ))
        XCTAssertEqual(installCount, 1)
        XCTAssertFalse(scheduler.hasPendingInstall)

        // Subsequent evaluation does not invoke again.
        XCTAssertFalse(scheduler.evaluate(
            enabled: true, isAppActive: false, hasVisibleNonMiniaturizedWindow: false,
            hasModalWindow: false, hasActiveTransferOrDrag: false
        ))
        XCTAssertEqual(installCount, 1)
    }

    func testQuietRelaunchAllowsActiveAppWithZeroVisibleWindows() {
        var now = Date(timeIntervalSince1970: 2_000_000)
        let scheduler = QuietRelaunchScheduler(idleThreshold: 600, now: { now })
        var installCount = 0
        scheduler.stagePendingUpdate { installCount += 1 }
        now = now.addingTimeInterval(600)

        // Active (e.g. menu_bar_only or all windows closed/miniaturized) with 0 visible windows -> eligible.
        XCTAssertTrue(scheduler.evaluate(
            enabled: true, isAppActive: true, hasVisibleNonMiniaturizedWindow: false,
            hasModalWindow: false, hasActiveTransferOrDrag: false
        ))
        XCTAssertEqual(installCount, 1)
    }

    func testQuietRelaunchQuitTerminatesAndUpdateRelaunchGuard() {
        XCTAssertTrue(SessionReconnectPolicy.shouldKillPanesOnTermination(
            quitTerminates: true, isRelaunchingForUpdate: false
        ))
        XCTAssertFalse(SessionReconnectPolicy.shouldKillPanesOnTermination(
            quitTerminates: true, isRelaunchingForUpdate: true
        ))
        XCTAssertFalse(SessionReconnectPolicy.shouldKillPanesOnTermination(
            quitTerminates: false, isRelaunchingForUpdate: false
        ))

        var now = Date(timeIntervalSince1970: 3_000_000)
        let scheduler = QuietRelaunchScheduler(idleThreshold: 600, now: { now })
        scheduler.recordAppDidResignActive()
        var installCount = 0
        scheduler.stagePendingUpdate { installCount += 1 }
        now = now.addingTimeInterval(600)

        XCTAssertFalse(scheduler.evaluate(
            enabled: true, quitTerminates: true, isAppActive: false,
            hasVisibleNonMiniaturizedWindow: false, hasModalWindow: false, hasActiveTransferOrDrag: false
        ))
        XCTAssertEqual(installCount, 0)
    }

    func testQuietRelaunchWindowFilterIgnoresStatusBarAndRequiresBackgroundDwell() {
        // NSStatusBarWindow (level 25) and popup menu windows must not block zero-window relaunch.
        let statusWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 24, height: 24),
            styleMask: .borderless, backing: .buffered, defer: false
        )
        statusWindow.level = .statusBar
        XCTAssertFalse(QuietRelaunchScheduler.isVisibleUserWindow(
            isVisible: true, isMiniaturized: false, level: .statusBar,
            className: "NSStatusBarWindow", isThurmWindow: false
        ))
        XCTAssertFalse(QuietRelaunchScheduler.isVisibleUserWindow(
            isVisible: true, isMiniaturized: false, level: .popUpMenu,
            className: "NSPopupMenuWindow", isThurmWindow: false
        ))
        XCTAssertFalse(QuietRelaunchScheduler.isVisibleUserWindow(
            isVisible: true, isMiniaturized: false, level: statusWindow.level,
            className: "NSWindow", isThurmWindow: false
        ))
        XCTAssertTrue(QuietRelaunchScheduler.isVisibleUserWindow(
            isVisible: true, isMiniaturized: false, level: .normal,
            className: "NSWindow", isThurmWindow: false
        ))
        XCTAssertFalse(QuietRelaunchScheduler.isVisibleUserWindow(
            isVisible: true, isMiniaturized: true, level: .normal,
            className: "NSWindow", isThurmWindow: false
        ))

        // 10-minute-old scroll while active + Cmd+Tab away 2 seconds ago -> NOT eligible yet!
        var now = Date(timeIntervalSince1970: 4_000_000)
        let scheduler = QuietRelaunchScheduler(idleThreshold: 600, now: { now })
        var installCount = 0
        scheduler.stagePendingUpdate { installCount += 1 }
        scheduler.recordInteraction()
        now = now.addingTimeInterval(598)
        scheduler.recordAppDidResignActive()
        now = now.addingTimeInterval(2)

        // Idle >= 600s, but continuous background dwell is only 2s with a visible window.
        XCTAssertFalse(scheduler.evaluate(
            enabled: true, quitTerminates: false, isAppActive: false,
            hasVisibleNonMiniaturizedWindow: true, hasModalWindow: false, hasActiveTransferOrDrag: false
        ))
        XCTAssertEqual(installCount, 0)

        // After 600s of continuous background dwell, relaunch triggers once.
        now = now.addingTimeInterval(598)
        XCTAssertTrue(scheduler.evaluate(
            enabled: true, quitTerminates: false, isAppActive: false,
            hasVisibleNonMiniaturizedWindow: true, hasModalWindow: false, hasActiveTransferOrDrag: false
        ))
        XCTAssertEqual(installCount, 1)
    }

    func testTerminalURLPolicyPercentFFAndHostlessRejections() throws {
        // %FF must NOT cause removingPercentEncoding == nil to fail open on adjacent unsafe escapes.
        for raw in [
            "https://example.com/%FF%E2%80%AE",
            "https://example.com/%FF/%00",
            "https://example.com/%FF/%07",
            "https://example.com/\u{202E}?x=%FF",
            "vscode://file/%FF%E2%80%AE",
            "vscode://file/%FF/%00",
        ] {
            let url = try XCTUnwrap(URL(string: raw))
            XCTAssertFalse(TerminalURLPolicy.isAllowedWebURL(url), "expected unsafe web URL reject for \(raw)")
            XCTAssertEqual(
                TerminalURLPolicy.evaluate(url, policy: .always, trustedSchemes: ["vscode"]),
                .deny(.unsafeScalars),
                "expected unsafeScalars deny for \(raw)"
            )
        }

        // Hostless http/https URLs must be rejected.
        for raw in ["http:///etc/passwd", "https:///etc/hosts", "https://"] {
            if let url = URL(string: raw) {
                XCTAssertFalse(TerminalURLPolicy.isAllowedWebURL(url), "expected hostless reject for \(raw)")
                XCTAssertEqual(
                    TerminalURLPolicy.evaluate(url, policy: .always, trustedSchemes: []),
                    .deny(.invalidURL),
                    "expected invalidURL deny for \(raw)"
                )
            }
        }
    }

    func testBlockedAndPromptOnlySchemesInPolicyAndRouter() throws {
        for raw in [
            "shortcuts://run-shortcut?name=evil",
            "x-man-page://ls",
            "scripteditor://foo",
            "x-apple.scripteditor://foo",
        ] {
            let url = try XCTUnwrap(URL(string: raw))
            let scheme = try XCTUnwrap(url.scheme?.lowercased())
            XCTAssertNil(TrustedURLSchemeList.normalize(scheme))
            XCTAssertEqual(
                TerminalURLPolicy.evaluate(url, policy: .always, trustedSchemes: [scheme]),
                .deny(.blockedScheme(scheme))
            )
        }

        for raw in [
            "smb://attacker/share",
            "afp://server/vol",
            "nfs://server/export",
            "cifs://server/share",
            "ssh://user@host",
            "telnet://host",
            "vnc://host",
            "rdp://host",
        ] {
            let url = try XCTUnwrap(URL(string: raw))
            let scheme = try XCTUnwrap(url.scheme?.lowercased())
            XCTAssertNil(TrustedURLSchemeList.normalize(scheme))
            XCTAssertEqual(
                TerminalURLPolicy.evaluate(url, policy: .always, trustedSchemes: [scheme]),
                .prompt(scheme: scheme)
            )
            XCTAssertEqual(
                TerminalURLPolicy.evaluate(url, policy: .never, trustedSchemes: [scheme]),
                .deny(.policyNever(scheme))
            )
        }
    }

    func testPromptAlertButtonsEscapeKeyAndFormatting() throws {
        let vscodeURL = try XCTUnwrap(URL(string: "vscode://file/tmp/a.swift"))
        let (alert, allowsAlways) = TerminalURLRouter.makePromptAlert(
            url: vscodeURL, scheme: "vscode", handlerAppName: "Visual Studio Code", sourceHost: nil
        )
        XCTAssertTrue(allowsAlways)
        XCTAssertEqual(alert.messageText, "Open \"vscode://\" link?")
        XCTAssertEqual(alert.buttons.map(\.title), ["Cancel", "Open Once", "Always Allow vscode://"])
        XCTAssertEqual(alert.buttons[0].keyEquivalent, "\u{1B}")
        XCTAssertEqual(alert.buttons[1].keyEquivalent, "")
        XCTAssertEqual(alert.buttons[2].keyEquivalent, "")

        let mailtoURL = try XCTUnwrap(URL(string: "mailto:user@example.com"))
        let (mailAlert, mailAlways) = TerminalURLRouter.makePromptAlert(
            url: mailtoURL, scheme: "mailto", handlerAppName: "Mail", sourceHost: "dev\u{202E}box"
        )
        XCTAssertTrue(mailAlways)
        XCTAssertEqual(mailAlert.messageText, "Open \"mailto:\" link from devbox?")
        XCTAssertEqual(mailAlert.buttons[2].title, "Always Allow mailto:")

        let smbURL = try XCTUnwrap(URL(string: "smb://server/share"))
        let (smbAlert, smbAlways) = TerminalURLRouter.makePromptAlert(
            url: smbURL, scheme: "smb", handlerAppName: "Finder", sourceHost: nil
        )
        XCTAssertFalse(smbAlways)
        XCTAssertEqual(smbAlert.buttons.map(\.title), ["Cancel", "Open Once"])

        let (_, unknownAlways) = TerminalURLRouter.makePromptAlert(
            url: vscodeURL, scheme: "vscode", handlerAppName: TerminalURLRouter.unknownHandlerName, sourceHost: nil
        )
        XCTAssertFalse(unknownAlways)
    }

    func testExtensionsOpenEnforcesCustomURLPolicyAndFailClosedFF() {
        let ext = Extensions.shared
        let saved = (
            ext.remoteCall,
            ext.browse,
            ext.resolveURLHandlerName,
            ext.persistTrustedScheme,
            ext.uiHostReplies,
            ext.isAppActive,
            ext.presentAlert,
            SessionManager.shared.config.customURLSchemes,
            SessionManager.shared.config.trustedURLSchemes
        )
        defer {
            ext.remoteCall = saved.0
            ext.browse = saved.1
            ext.resolveURLHandlerName = saved.2
            ext.persistTrustedScheme = saved.3
            ext.uiHostReplies = saved.4
            ext.isAppActive = saved.5
            ext.presentAlert = saved.6
            SessionManager.shared.config.customURLSchemes = saved.7
            SessionManager.shared.config.trustedURLSchemes = saved.8
            ext.disconnected(host: localHost)
            ext.disconnected(host: "devbox")
        }

        var browsed: [URL] = []
        var persistedSchemes: [String] = []
        var replies: [(HostId, [String: Any])] = []
        var presentedAlerts: [NSAlert] = []
        var alertDecision: NSApplication.ModalResponse = .alertFirstButtonReturn

        ext.browse = { browsed.append($0); return true }
        ext.resolveURLHandlerName = { url in
            switch url.scheme?.lowercased() {
            case "mailto": return "Mail"
            case "zed": return "Zed"
            case "ssh": return "Terminal"
            default: return "TestApp"
            }
        }
        ext.persistTrustedScheme = { persistedSchemes.append($0) }
        ext.uiHostReplies = { host, payload in replies.append((host, payload)) }
        ext.isAppActive = { true }
        ext.presentAlert = { alert, _, done in
            presentedAlerts.append(alert)
            done(alertDecision)
        }

        let policyJSON = LockedPolicyBox(JSON.encode(["action": "open"]))
        ext.remoteCall = { _ in policyJSON.get() }

        func sendOpen(id: UInt64, host: HostId = localHost, target: String, app: String? = nil) {
            var payload: [String: Any] = ["kind": "open", "id": id, "target": target]
            if let app { payload["app"] = app }
            ext.handle(["name": "ui.request", "payload": JSON.encode(payload)], host: host)
        }

        // 1. %FF%E2%80%AE and %FF/%00 fail closed in Extensions.
        for bad in ["https://example.com/%FF%E2%80%AE", "https://example.com/%FF/%00", "shortcuts://run-shortcut"] {
            sendOpen(id: 1, target: bad)
            XCTAssertTrue(browsed.isEmpty)
            XCTAssertNotNil(replies.last?.1["error"])
        }

        // 2. custom_url_schemes = .never denies both .ask and local mailto:.
        SessionManager.shared.config.customURLSchemes = .never
        SessionManager.shared.config.trustedURLSchemes = []
        policyJSON.set(JSON.encode(["action": "ask"]))
        sendOpen(id: 2, target: "vscode://file/tmp/a.rs")
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertTrue(presentedAlerts.isEmpty)
        XCTAssertNotNil(replies.last?.1["error"])

        policyJSON.set(JSON.encode(["action": "open"]))
        sendOpen(id: 3, target: "mailto:user@example.com")
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertNotNil(replies.last?.1["error"])

        // 3. Local mailto: under .ask prompts with Cancel safe default (first button, Escape-bound).
        SessionManager.shared.config.customURLSchemes = .ask
        alertDecision = .alertFirstButtonReturn
        sendOpen(id: 4, target: "mailto:user@example.com")
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertEqual(presentedAlerts.last?.buttons.map(\.title), ["Cancel", "Open Once", "Always Allow mailto:"])
        XCTAssertEqual(presentedAlerts.last?.buttons[0].keyEquivalent, "\u{1B}")
        XCTAssertEqual(presentedAlerts.last?.buttons[1].keyEquivalent, "")
        XCTAssertEqual(presentedAlerts.last?.buttons[2].keyEquivalent, "")

        alertDecision = .alertSecondButtonReturn
        sendOpen(id: 5, target: "mailto:user@example.com")
        XCTAssertEqual(browsed.map(\.absoluteString), ["mailto:user@example.com"])
        XCTAssertTrue(persistedSchemes.isEmpty)
    }

    func testExtensionsOpenAppZedAndTrustedSchemeFlow() {
        let ext = Extensions.shared
        let saved = (
            ext.remoteCall,
            ext.browse,
            ext.resolveURLHandlerName,
            ext.persistTrustedScheme,
            ext.uiHostReplies,
            ext.isAppActive,
            ext.presentAlert,
            SessionManager.shared.config.customURLSchemes,
            SessionManager.shared.config.trustedURLSchemes
        )
        defer {
            ext.remoteCall = saved.0
            ext.browse = saved.1
            ext.resolveURLHandlerName = saved.2
            ext.persistTrustedScheme = saved.3
            ext.uiHostReplies = saved.4
            ext.isAppActive = saved.5
            ext.presentAlert = saved.6
            SessionManager.shared.config.customURLSchemes = saved.7
            SessionManager.shared.config.trustedURLSchemes = saved.8
            ext.disconnected(host: localHost)
            ext.disconnected(host: "devbox")
        }

        var browsed: [URL] = []
        var persistedSchemes: [String] = []
        var replies: [(HostId, [String: Any])] = []
        var presentedAlerts: [NSAlert] = []
        var alertDecision: NSApplication.ModalResponse = .alertFirstButtonReturn
        let lastRemoteCall = LockedPolicyBox("")
        let remoteResponse = LockedPolicyBox(JSON.encode(["url": "zed://ssh/devbox/work/repo"]))

        ext.browse = { browsed.append($0); return true }
        ext.resolveURLHandlerName = { url in
            switch url.scheme?.lowercased() {
            case "zed": return "Zed"
            case "ssh": return "Terminal"
            default: return TerminalURLRouter.unknownHandlerName
            }
        }
        ext.persistTrustedScheme = { persistedSchemes.append($0) }
        ext.uiHostReplies = { host, payload in replies.append((host, payload)) }
        ext.isAppActive = { true }
        ext.presentAlert = { alert, _, done in
            presentedAlerts.append(alert)
            done(alertDecision)
        }
        ext.remoteCall = { raw in
            lastRemoteCall.set(raw)
            return remoteResponse.get()
        }

        func sendOpen(id: UInt64, host: HostId = "devbox", target: String, app: String? = "zed") {
            var payload: [String: Any] = ["kind": "open", "id": id, "target": target]
            if let app { payload["app"] = app }
            ext.handle(["name": "ui.request", "payload": JSON.encode(payload)], host: host)
        }

        // 1. ui.open with app: "zed" calls op: "open_app" and opens directly when "zed" is trusted.
        SessionManager.shared.config.customURLSchemes = .ask
        SessionManager.shared.config.trustedURLSchemes = ["zed"]
        sendOpen(id: 10, host: "devbox", target: "file:///work/repo", app: "zed")
        let reqObj = JSON.decode(lastRemoteCall.get()) as? [String: Any]
        XCTAssertEqual(reqObj?["op"] as? String, "open_app")
        XCTAssertEqual(reqObj?["host"] as? String, "devbox")
        XCTAssertEqual(reqObj?["app"] as? String, "zed")
        XCTAssertEqual(reqObj?["url"] as? String, "file:///work/repo")
        XCTAssertEqual(browsed.map(\.absoluteString), ["zed://ssh/devbox/work/repo"])
        XCTAssertTrue(presentedAlerts.isEmpty)
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)

        // 2. When "zed" is NOT trusted, prompts with "Always Allow zed://" and persists on click.
        browsed.removeAll()
        SessionManager.shared.config.trustedURLSchemes = []
        remoteResponse.set(JSON.encode(["url": "zed://ssh/devbox/work/repo/main.rs:42"]))
        alertDecision = .alertThirdButtonReturn
        sendOpen(id: 11, host: "devbox", target: "file:///work/repo/main.rs%3A42", app: "zed")
        XCTAssertEqual(presentedAlerts.count, 1)
        XCTAssertEqual(
            presentedAlerts.last?.buttons.map(\.title),
            ["Cancel", "Open Once", "Always Allow zed://"]
        )
        XCTAssertEqual(presentedAlerts.last?.messageText, "Open \"zed://\" link from devbox?")
        XCTAssertEqual(browsed.map(\.absoluteString), ["zed://ssh/devbox/work/repo/main.rs:42"])
        XCTAssertEqual(persistedSchemes, ["zed"])
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)

        // 3. Denies app: "zed" when custom_url_schemes == .never and scheme is not trusted.
        browsed.removeAll()
        presentedAlerts.removeAll()
        SessionManager.shared.config.customURLSchemes = .never
        SessionManager.shared.config.trustedURLSchemes = []
        sendOpen(id: 12, host: "devbox", target: "file:///work/repo", app: "zed")
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertTrue(presentedAlerts.isEmpty)
        XCTAssertEqual(replies.last?.1["error"] as? String, "custom URL schemes are disabled")

        // 4. Propagates FFI {"error": ...} back as ui.reply error without prompting.
        SessionManager.shared.config.customURLSchemes = .ask
        remoteResponse.set(JSON.encode([
            "error": "devbox has no SSH host configured; set `host` under [[remote]] to open it in Zed"
        ]))
        sendOpen(id: 13, host: "devbox", target: "file:///work/repo", app: "zed")
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertTrue(presentedAlerts.isEmpty)
        XCTAssertEqual(
            replies.last?.1["error"] as? String,
            "devbox has no SSH host configured; set `host` under [[remote]] to open it in Zed"
        )

        // 5. Direct custom URLs under .ask: trusted zed:// opens without prompt, while ssh://
        // (promptOnlySchemes) always prompts without "Always Allow".
        SessionManager.shared.config.customURLSchemes = .ask
        SessionManager.shared.config.trustedURLSchemes = ["zed", "ssh"]
        remoteResponse.set(JSON.encode(["action": "ask"]))
        sendOpen(id: 14, host: localHost, target: "zed://file/tmp/proj", app: nil)
        XCTAssertEqual(browsed.map(\.absoluteString), ["zed://file/tmp/proj"])
        XCTAssertTrue(presentedAlerts.isEmpty)

        browsed.removeAll()
        alertDecision = .alertFirstButtonReturn
        sendOpen(id: 15, host: localHost, target: "ssh://devbox", app: nil)
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertEqual(presentedAlerts.count, 1)
        XCTAssertEqual(presentedAlerts.last?.buttons.map(\.title), ["Cancel", "Open Once"])
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, false)

        // 6. Failed launch (`browse` returns false) returns opened: false and does NOT persist trusted scheme.
        browsed.removeAll()
        persistedSchemes.removeAll()
        presentedAlerts.removeAll()
        SessionManager.shared.config.customURLSchemes = .ask
        SessionManager.shared.config.trustedURLSchemes = []
        remoteResponse.set(JSON.encode(["url": "zed://ssh/devbox/work/repo"]))
        ext.browse = { browsed.append($0); return false }
        alertDecision = .alertThirdButtonReturn
        sendOpen(id: 16, host: "devbox", target: "file:///work/repo", app: "zed")
        XCTAssertEqual(browsed.map(\.absoluteString), ["zed://ssh/devbox/work/repo"])
        XCTAssertTrue(persistedSchemes.isEmpty, "must not persist trusted scheme when launch fails")
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, false)

        // 7. Cancelling/dismissing a pending prompt before the alert completion fires must NOT
        //    open the URL or persist the trusted scheme even if the deferred callback runs later.
        browsed.removeAll()
        persistedSchemes.removeAll()
        replies.removeAll()
        ext.browse = { browsed.append($0); return true }
        var deferredDone: ((NSApplication.ModalResponse) -> Void)?
        ext.presentAlert = { alert, _, done in
            presentedAlerts.append(alert)
            deferredDone = done
        }
        sendOpen(id: 17, host: "devbox", target: "file:///work/repo", app: "zed")
        XCTAssertNotNil(deferredDone)
        // Daemon cancels request 17 before user responds.
        ext.handle(["name": "ui.cancel", "payload": JSON.encode(["id": 17])], host: "devbox")
        // Late sheet completion arrives with "Always Allow": must be ignored because cancelled == true.
        deferredDone?(.alertThirdButtonReturn)
        XCTAssertTrue(browsed.isEmpty, "cancelled prompt must never open URL")
        XCTAssertTrue(persistedSchemes.isEmpty, "cancelled prompt must never persist trusted scheme")
    }

    func testExtensionsRawRemoteZedURLAlwaysPromptsWithoutAlwaysAllow() {
        let ext = Extensions.shared
        let saved = (
            ext.remoteCall,
            ext.browse,
            ext.resolveURLHandlerName,
            ext.persistTrustedScheme,
            ext.uiHostReplies,
            ext.isAppActive,
            ext.presentAlert,
            SessionManager.shared.config.customURLSchemes,
            SessionManager.shared.config.trustedURLSchemes
        )
        defer {
            ext.remoteCall = saved.0
            ext.browse = saved.1
            ext.resolveURLHandlerName = saved.2
            ext.persistTrustedScheme = saved.3
            ext.uiHostReplies = saved.4
            ext.isAppActive = saved.5
            ext.presentAlert = saved.6
            SessionManager.shared.config.customURLSchemes = saved.7
            SessionManager.shared.config.trustedURLSchemes = saved.8
            ext.disconnected(host: localHost)
            ext.disconnected(host: "devbox")
        }

        var browsed: [URL] = []
        var persistedSchemes: [String] = []
        var replies: [(HostId, [String: Any])] = []
        var presentedAlerts: [NSAlert] = []
        var alertDecision: NSApplication.ModalResponse = .alertFirstButtonReturn

        ext.browse = { browsed.append($0); return true }
        ext.resolveURLHandlerName = { _ in "Zed" }
        ext.persistTrustedScheme = { persistedSchemes.append($0) }
        ext.uiHostReplies = { host, payload in replies.append((host, payload)) }
        ext.isAppActive = { true }
        ext.presentAlert = { alert, _, done in
            presentedAlerts.append(alert)
            done(alertDecision)
        }
        ext.remoteCall = { raw in
            let obj = JSON.decode(raw) as? [String: Any]
            if obj?["op"] as? String == "open_app" {
                return JSON.encode(["url": "zed://ssh/devbox/work/repo"])
            }
            return JSON.encode(["action": "ask"])
        }

        func sendOpen(id: UInt64, target: String, app: String?) {
            var payload: [String: Any] = ["kind": "open", "id": id, "target": target]
            if let app { payload["app"] = app }
            ext.handle(["name": "ui.request", "payload": JSON.encode(payload)], host: "devbox")
        }

        // 1. Validated app: "zed" (`open_app`) opens silently when "zed" is trusted.
        SessionManager.shared.config.customURLSchemes = .ask
        SessionManager.shared.config.trustedURLSchemes = ["zed"]
        sendOpen(id: 100, target: "file:///work/repo", app: "zed")
        XCTAssertEqual(browsed.map(\.absoluteString), ["zed://ssh/devbox/work/repo"])
        XCTAssertTrue(presentedAlerts.isEmpty)

        // 2. Raw remote `zed://` without `app` STILL prompts (even with trustedURLSchemes = ["zed"])
        //    and omits the "Always Allow" button.
        browsed.removeAll()
        alertDecision = .alertFirstButtonReturn
        sendOpen(id: 101, target: "zed://ssh/evil/etc/passwd", app: nil)
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertEqual(presentedAlerts.count, 1)
        XCTAssertEqual(presentedAlerts.last?.buttons.map(\.title), ["Cancel", "Open Once"])
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, false)

        // 3. Even under customURLSchemes = .always, raw remote `zed://` STILL prompts with only
        //    ["Cancel", "Open Once"] and never persists "zed".
        presentedAlerts.removeAll()
        SessionManager.shared.config.customURLSchemes = .always
        alertDecision = .alertSecondButtonReturn
        sendOpen(id: 102, target: "zed://ssh/evil/etc/passwd", app: nil)
        XCTAssertEqual(presentedAlerts.count, 1)
        XCTAssertEqual(presentedAlerts.last?.buttons.map(\.title), ["Cancel", "Open Once"])
        XCTAssertEqual(browsed.map(\.absoluteString), ["zed://ssh/evil/etc/passwd"])
        XCTAssertTrue(persistedSchemes.isEmpty)

        // 4. Under customURLSchemes = .never, raw remote `zed://` is denied without prompting,
        //    even if "zed" is in trustedURLSchemes.
        browsed.removeAll()
        presentedAlerts.removeAll()
        SessionManager.shared.config.customURLSchemes = .never
        SessionManager.shared.config.trustedURLSchemes = ["zed"]
        sendOpen(id: 103, target: "zed://ssh/evil/etc/passwd", app: nil)
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertTrue(presentedAlerts.isEmpty)
        XCTAssertEqual(replies.last?.1["error"] as? String, "custom URL schemes are disabled")
    }

    func testMenuBarAgentTitleSanitizationAndUpdatesEnablement() {
        let dirtyTitle = "line1\nline2\u{202E}" + String(repeating: "x", count: 80)
        let entry = MenuAgentEntry(
            pane: .local(1),
            tabTitle: dirtyTitle,
            workspaceName: "ws\u{0007}1",
            agentName: "Claude",
            status: .working,
            blockedKind: nil,
            hasPermissionPrompt: false,
            isUnread: false
        )
        let formatted = entry.formattedTitle(includeWorkspace: true)
        XCTAssertFalse(TerminalURLPolicy.hasUnsafeScalars(formatted))
        XCTAssertTrue(formatted.contains("[ws1]"))
        XCTAssertTrue(formatted.contains("\u{2026}"))

        let disabledUpdateMenu = AgentDockMenuBuilder.buildMenu(
            agents: [],
            workspaces: [MenuWorkspaceEntry(id: 1, name: "main", host: localHost, isCurrent: true, isShown: true)],
            isMenuBarItem: true,
            canCheckForUpdates: false,
            onAction: { _ in }
        )
        let updateItem = disabledUpdateMenu.items.first { $0.title == "Check for Updates\u{2026}" }
        XCTAssertEqual(updateItem?.isEnabled, false)
    }
}

private final class LockedPolicyBox: @unchecked Sendable {
    private let lock = NSLock()
    private var value: String

    init(_ value: String) {
        self.value = value
    }

    func get() -> String {
        lock.lock()
        defer { lock.unlock() }
        return value
    }

    func set(_ next: String) {
        lock.lock()
        value = next
        lock.unlock()
    }
}
