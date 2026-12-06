import AppKit
import XCTest
@testable import Thurm

@MainActor
final class PlatformUXTests: XCTestCase {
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
}
