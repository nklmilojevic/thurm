import AppKit
import XCTest
@testable import Thurm

@MainActor
final class ProgramStatusTests: XCTestCase {
    func testDecodesProgramRecordsAndResistsUnknownFutureValues() throws {
        let json: [String: Any] = [
            "id": 11,
            "title": "Deploy",
            "alive": true,
            "programs": [
                [
                    "id": "",
                    "state": "working",
                    "progress": -10,
                    "app": "terraform",
                    "title": "Root",
                    "message": "Planning",
                    "seen": false,
                ] as [String: Any],
                [
                    "id": "eu-west",
                    "state": "blocked",
                    "kind": "permission",
                    "progress": 145,
                    "app": "terraform",
                    "title": "EU West",
                    "message": "Approve apply?",
                    "seen": false,
                ] as [String: Any],
                [
                    "id": "us-east",
                    "state": "blocked",
                    "kind": "future_kind",
                    "progress": true,
                    "app": "terraform",
                    "seen": false,
                ] as [String: Any],
                [
                    "id": "future",
                    "state": "future_state",
                    "app": "terraform",
                ] as [String: Any],
            ],
        ]

        let info = try XCTUnwrap(PaneInfo(json: json))
        XCTAssertEqual(info.programs.count, 3)

        XCTAssertEqual(info.programs[0].state, .working)
        XCTAssertEqual(info.programs[0].progress, 0)
        XCTAssertEqual(info.programs[0].displayText, "Planning")

        XCTAssertEqual(info.programs[1].id, "eu-west")
        XCTAssertEqual(info.programs[1].state, .blocked)
        XCTAssertEqual(info.programs[1].kind, .permission)
        XCTAssertEqual(info.programs[1].progress, 100)
        XCTAssertEqual(info.programs[1].displayText, "EU West: Approve apply?")

        XCTAssertEqual(info.programs[2].id, "us-east")
        XCTAssertEqual(info.programs[2].state, .blocked)
        XCTAssertNil(info.programs[2].kind)
        XCTAssertNil(info.programs[2].progress)

        for (raw, expected) in [
            ("idle", ProgramState.idle),
            ("working", .working),
            ("done", .done),
            ("blocked", .blocked),
            ("error", .error),
        ] {
            let rec = try XCTUnwrap(ProgramRecord(json: ["state": raw]))
            XCTAssertEqual(rec.state, expected)
        }
        for (raw, expected) in [
            ("permission", BlockedKind.permission),
            ("question", .question),
            ("auth", .auth),
        ] {
            let rec = try XCTUnwrap(ProgramRecord(json: ["state": "blocked", "kind": raw]))
            XCTAssertEqual(rec.kind, expected)
        }
    }

    func testLeadProgramRankingSkipsSeenAndPrefersMostUrgentLatest() throws {
        let info = try XCTUnwrap(PaneInfo(json: [
            "id": 5,
            "title": "Build",
            "programs": [
                ["id": "a", "state": "blocked", "kind": "permission", "seen": true] as [String: Any],
                ["id": "b", "state": "working", "seen": false] as [String: Any],
                ["id": "c", "state": "blocked", "kind": "question", "message": "First", "seen": false] as [String: Any],
                ["id": "d", "state": "blocked", "kind": "auth", "message": "Second", "seen": false] as [String: Any],
                ["id": "e", "state": "error", "seen": false] as [String: Any],
            ],
        ]))
        XCTAssertEqual(info.leadProgram?.id, "d")
        XCTAssertEqual(info.blockedKind, .auth)

        let workingOnly = try XCTUnwrap(PaneInfo(json: [
            "id": 6,
            "title": "Build",
            "programs": [
                ["id": "w", "state": "working", "kind": "permission", "seen": false] as [String: Any],
            ],
        ]))
        XCTAssertEqual(workingOnly.leadProgram?.id, "w")
        XCTAssertNil(workingOnly.blockedKind)
    }

    func testBlockedKindRoutesPaneNoticeStateAndStatusDetailWithoutSynthesizingPermissionId() throws {
        func makeInfo(kind: String?) throws -> PaneInfo {
            var prog: [String: Any] = [
                "id": "deploy",
                "state": "blocked",
                "app": "terraform",
                "title": "Prod",
                "message": "Approve?",
                "seen": false,
            ]
            if let kind { prog["kind"] = kind }
            return try XCTUnwrap(PaneInfo(json: [
                "id": 12,
                "title": "terraform",
                "agent": [
                    "name": "terraform",
                    "kind": "terraform",
                    "status": "NeedsInput",
                    "hooked": true,
                ] as [String: Any],
                "programs": [prog],
            ]))
        }

        var cfg = AppConfig()
        cfg.notices[.blocked] = StateNotice(tabIndicator: true, notify: true, badge: true, sound: "BlockedSound")
        cfg.notices[.waiting] = StateNotice(tabIndicator: true, notify: true, badge: false, sound: "WaitingSound")

        let perm = try makeInfo(kind: "permission")
        XCTAssertNil(perm.agent?.permission)
        XCTAssertEqual(perm.noticeState, .blocked)
        XCTAssertEqual(cfg.notice(for: perm).sound, "BlockedSound")
        XCTAssertEqual(perm.agent?.statusDetail(blockedKind: perm.blockedKind), "Needs permission")

        let question = try makeInfo(kind: "question")
        XCTAssertEqual(question.noticeState, .waiting)
        XCTAssertEqual(cfg.notice(for: question).sound, "WaitingSound")
        XCTAssertEqual(question.agent?.statusDetail(blockedKind: question.blockedKind), "Needs answer")

        let auth = try makeInfo(kind: "auth")
        XCTAssertEqual(auth.noticeState, .waiting)
        XCTAssertEqual(cfg.notice(for: auth).sound, "WaitingSound")
        XCTAssertEqual(auth.agent?.statusDetail(blockedKind: auth.blockedKind), "Needs authentication")

        let none = try makeInfo(kind: nil)
        XCTAssertEqual(none.noticeState, .waiting)
        XCTAssertEqual(none.agent?.statusDetail(blockedKind: none.blockedKind), "Needs input")

        let withMsg = AgentState(name: "terraform", kind: "terraform", status: .needsInput, message: "Approve apply?")
        XCTAssertEqual(withMsg.statusDetail(blockedKind: .permission), "Approve apply?")
    }

    func testPaneHeaderSurfacesProgramStatusAndTooltip() throws {
        _ = NSApplication.shared
        let manager = SessionManager.shared
        let savedPanes = manager.panes
        defer { manager.panes = savedPanes }

        let key = PaneKey.local(901)
        let info = try XCTUnwrap(PaneInfo(json: [
            "id": 901,
            "title": "terraform",
            "cwd": "/tmp/infra",
            "agent": [
                "name": "terraform",
                "kind": "terraform",
                "status": "NeedsInput",
                "message": "EU West: Approve apply?",
                "hooked": true,
            ] as [String: Any],
            "programs": [
                [
                    "id": "eu-west",
                    "state": "blocked",
                    "kind": "permission",
                    "progress": 65,
                    "app": "terraform",
                    "title": "EU West",
                    "message": "Approve apply?",
                    "seen": false,
                ] as [String: Any],
            ],
        ]))
        manager.panes[key] = info

        let header = PaneHeader(pane: key)
        header.update(focused: true)

        let labels = header.subviews.compactMap { $0 as? NSTextField }.filter { !$0.isHidden }.map(\.stringValue)
        XCTAssertTrue(labels.contains("terraform"), "expected pane title: \(labels)")
        XCTAssertEqual(PaneHeader.programSummary(info: info), "Needs permission · EU West: Approve apply? · 65%")
        XCTAssertTrue(labels.contains("Needs permission · EU West: Approve apply? · 65%"), "expected status label: \(labels)")

        let tip = try XCTUnwrap(header.toolTip)
        XCTAssertTrue(tip.contains("eu-west"), "tooltip missing program id: \(tip)")
        XCTAssertTrue(tip.contains("blocked (permission)"), "tooltip missing blocked kind: \(tip)")
        XCTAssertTrue(tip.contains("65%"), "tooltip missing progress: \(tip)")
        XCTAssertTrue(tip.contains("EU West: Approve apply?"), "tooltip missing title/message: \(tip)")
    }

    func testTabIndicatorsRouteBlockedPermissionToBlockedMatrixAcrossSidebarStripAndWindowTitle() throws {
        func makePane(id: UInt64, name: String, kind: String?, message: String) throws -> PaneInfo {
            var prog: [String: Any] = [
                "id": "job-\(id)",
                "state": "blocked",
                "app": name,
                "message": message,
                "seen": false,
            ]
            if let kind { prog["kind"] = kind }
            return try XCTUnwrap(PaneInfo(json: [
                "id": id,
                "title": name,
                "agent": [
                    "name": name,
                    "kind": name,
                    "status": "NeedsInput",
                    "message": message,
                    "hooked": true,
                ] as [String: Any],
                "programs": [prog],
            ]))
        }

        let permKey = PaneKey.local(401)
        let questionKey = PaneKey.local(402)
        let authKey = PaneKey.local(403)
        let plainKey = PaneKey.local(404)

        let permPane = try makePane(id: 401, name: "terraform", kind: "permission", message: "Approve apply?")
        let questionPane = try makePane(id: 402, name: "installer", kind: "question", message: "Continue?")
        let authPane = try makePane(id: 403, name: "gh", kind: "auth", message: "Log in")
        let plainPane = try makePane(id: 404, name: "cli", kind: nil, message: "Ready")

        let info: [PaneKey: PaneInfo] = [
            permKey: permPane,
            questionKey: questionPane,
            authKey: authPane,
            plainKey: plainPane,
        ]

        var cfg = AppConfig()
        cfg.notices[.waiting] = StateNotice(tabIndicator: false, notify: true, badge: false, sound: "WaitingSound")
        cfg.notices[.blocked] = StateNotice(tabIndicator: true, notify: true, badge: true, sound: "BlockedSound")

        // Single-pane evaluation routes BlockedKind.permission through [notifications.blocked]
        // and non-permission blocked kinds through [notifications.waiting].
        XCTAssertEqual(
            TabSidebarModel.status([permKey], info: info, showsPaneIndicator: { cfg.notice(for: $0).tabIndicator }),
            .needsInput
        )
        XCTAssertNil(
            TabSidebarModel.status([questionKey], info: info, showsPaneIndicator: { cfg.notice(for: $0).tabIndicator })
        )
        XCTAssertNil(
            TabSidebarModel.status([authKey], info: info, showsPaneIndicator: { cfg.notice(for: $0).tabIndicator })
        )
        XCTAssertNil(
            TabSidebarModel.status([plainKey], info: info, showsPaneIndicator: { cfg.notice(for: $0).tabIndicator })
        )

        XCTAssertEqual(TabSidebarViewController.status([permKey], info: info, config: cfg), .needsInput)
        XCTAssertNil(TabSidebarViewController.status([questionKey], info: info, config: cfg))
        XCTAssertNil(TabSidebarViewController.status([authKey], info: info, config: cfg))
        XCTAssertNil(TabSidebarViewController.status([plainKey], info: info, config: cfg))

        XCTAssertEqual(TabStrip.status([permKey], info: info, config: cfg), .needsInput)
        XCTAssertNil(TabStrip.status([questionKey], info: info, config: cfg))
        XCTAssertNil(TabStrip.status([authKey], info: info, config: cfg))
        XCTAssertNil(TabStrip.status([plainKey], info: info, config: cfg))

        XCTAssertEqual(TerminalWindowController.tabAgentSummary(panes: [permKey], info: info, config: cfg).status, .needsInput)
        XCTAssertNil(TerminalWindowController.tabAgentSummary(panes: [questionKey], info: info, config: cfg).status)
        XCTAssertNil(TerminalWindowController.tabAgentSummary(panes: [authKey], info: info, config: cfg).status)
        XCTAssertNil(TerminalWindowController.tabAgentSummary(panes: [plainKey], info: info, config: cfg).status)

        // Split tab containing both a waiting (question) pane and a blocked (permission) pane
        // still shows the tab indicator because permission routes to [notifications.blocked].
        XCTAssertEqual(
            TabSidebarModel.status([questionKey, permKey], info: info, showsPaneIndicator: { cfg.notice(for: $0).tabIndicator }),
            .needsInput
        )
        XCTAssertEqual(TabSidebarViewController.status([questionKey, permKey], info: info, config: cfg), .needsInput)
        XCTAssertEqual(TabStrip.status([questionKey, permKey], info: info, config: cfg), .needsInput)
        XCTAssertEqual(
            TerminalWindowController.tabAgentSummary(panes: [questionKey, permKey], info: info, config: cfg).status,
            .needsInput
        )

        // When both waiting and blocked show tab indicators, permission takes tooltip precedence
        // over equal-urgency question regardless of pane order.
        cfg.notices[.waiting] = StateNotice(tabIndicator: true, notify: true, badge: false, sound: "WaitingSound")
        let summary = TerminalWindowController.tabAgentSummary(panes: [questionKey, permKey], info: info, config: cfg)
        XCTAssertEqual(summary.status, .needsInput)
        XCTAssertEqual(summary.agentName, "terraform")
        XCTAssertEqual(summary.detail, "Approve apply?")
    }

    func testSessionPaneUpdatePlanHandlesProgramProgressOnlyAndBlockedKindTransitions() throws {
        func makePane(kind: String?, progProgress: Int?, paneProgress: Int? = nil) throws -> PaneInfo {
            var prog: [String: Any] = [
                "id": "deploy",
                "state": "blocked",
                "app": "terraform",
                "title": "Prod",
                "message": "Proceed?",
                "seen": false,
            ]
            if let kind { prog["kind"] = kind }
            if let progProgress { prog["progress"] = progProgress }
            var json: [String: Any] = [
                "id": 77,
                "title": "terraform",
                "alive": true,
                "agent": [
                    "name": "terraform",
                    "kind": "terraform",
                    "status": "NeedsInput",
                    "message": "Proceed?",
                    "hooked": true,
                ] as [String: Any],
                "programs": [prog],
            ]
            if let paneProgress {
                json["progress"] = ["state": "normal", "percent": paneProgress] as [String: Any]
            }
            return try XCTUnwrap(PaneInfo(json: json))
        }

        let q40 = try makePane(kind: "question", progProgress: 40)
        let q80 = try makePane(kind: "question", progProgress: 80)
        let p40 = try makePane(kind: "permission", progProgress: 40)
        let p80 = try makePane(kind: "permission", progProgress: 80)

        // ProgramRecord.progress tick alone stays progress-only (no full sidebar or header refresh).
        let progTickOnly = SessionPaneUpdatePlan.plan(
            old: q40, new: q80, hasLiveTab: true, isSelectedTab: true,
            sidebarAllWorkspaces: false, sidebarByHost: false, sidebarActiveOnly: true,
            isFocused: false, iconChanged: false
        )
        XCTAssertTrue(progTickOnly.progressChanged)
        XCTAssertFalse(progTickOnly.nonProgressDisplayChanged)
        XCTAssertTrue(progTickOnly.isProgressOnly)
        XCTAssertFalse(progTickOnly.shouldRefreshHeadersAndToast)
        XCTAssertFalse(progTickOnly.shouldClearSeenAlert)
        XCTAssertFalse(progTickOnly.needsFullSidebarRefresh)
        XCTAssertTrue(progTickOnly.shouldAttemptInPlaceSidebarProgress)

        // PaneInfo.progress tick alone alongside unchanged programs also stays progress-only.
        let paneTick = try makePane(kind: "question", progProgress: 40, paneProgress: 90)
        let paneTickOnly = SessionPaneUpdatePlan.plan(
            old: q40, new: paneTick, hasLiveTab: true, isSelectedTab: true,
            sidebarAllWorkspaces: false, sidebarByHost: false, sidebarActiveOnly: false,
            isFocused: false, iconChanged: false
        )
        XCTAssertTrue(paneTickOnly.isProgressOnly)
        XCTAssertFalse(paneTickOnly.nonProgressDisplayChanged)
        XCTAssertFalse(paneTickOnly.shouldRefreshHeadersAndToast)

        // Question -> Permission without progress tick refreshes headers/sidebar and clears seen alert.
        let promoted = SessionPaneUpdatePlan.plan(
            old: q40, new: p40, hasLiveTab: true, isSelectedTab: true,
            sidebarAllWorkspaces: false, sidebarByHost: false, sidebarActiveOnly: false,
            isFocused: false, iconChanged: false
        )
        XCTAssertTrue(promoted.nonProgressDisplayChanged)
        XCTAssertFalse(promoted.isProgressOnly)
        XCTAssertTrue(promoted.shouldRefreshHeadersAndToast)
        XCTAssertTrue(promoted.shouldClearSeenAlert)
        XCTAssertTrue(promoted.needsFullSidebarRefresh)

        // Question -> Permission WITH a simultaneous progress tick is NOT progress-only.
        let promotedWithTick = SessionPaneUpdatePlan.plan(
            old: q40, new: p80, hasLiveTab: true, isSelectedTab: true,
            sidebarAllWorkspaces: false, sidebarByHost: false, sidebarActiveOnly: false,
            isFocused: false, iconChanged: false
        )
        XCTAssertTrue(promotedWithTick.nonProgressDisplayChanged)
        XCTAssertFalse(promotedWithTick.isProgressOnly)
        XCTAssertTrue(promotedWithTick.shouldRefreshHeadersAndToast)
        XCTAssertTrue(promotedWithTick.shouldClearSeenAlert)
        XCTAssertTrue(promotedWithTick.needsFullSidebarRefresh)
    }

    func testDockBadgeRoutesBlockedKindThroughPaneNoticeState() throws {
        _ = NSApplication.shared
        let manager = SessionManager.shared
        let savedConfig = manager.config
        let key = PaneKey.local(900_751)
        let savedPane = manager.panes[key]
        defer {
            manager.panes[key] = savedPane
            manager.config = savedConfig
            manager.updateDockBadge()
        }

        let cfg = AppConfig()
        cfg.notices[.waiting] = StateNotice(tabIndicator: true, notify: true, badge: false, sound: "none")
        cfg.notices[.blocked] = StateNotice(tabIndicator: true, notify: true, badge: true, sound: "none")
        manager.config = cfg
        manager.panes[key] = nil
        manager.updateDockBadge()
        let baseline = Int(NSApp.dockTile.badgeLabel ?? "") ?? 0

        func payload(kind: String) -> [String: Any] {
            [
                "id": NSNumber(value: key.id),
                "title": "terraform",
                "alive": true,
                "agent": [
                    "name": "terraform",
                    "kind": "terraform",
                    "status": "NeedsInput",
                    "message": "Proceed?",
                    "hooked": true,
                ] as [String: Any],
                "programs": [
                    [
                        "id": "deploy",
                        "state": "blocked",
                        "kind": kind,
                        "app": "terraform",
                        "message": "Proceed?",
                        "seen": false,
                    ] as [String: Any],
                ],
            ]
        }

        manager.coreDidReceiveEvent("PaneInfo", payload: payload(kind: "question"), host: localHost)
        XCTAssertFalse(cfg.notice(for: try XCTUnwrap(manager.panes[key])).badge)
        XCTAssertEqual(Int(NSApp.dockTile.badgeLabel ?? "") ?? 0, baseline)

        manager.coreDidReceiveEvent("PaneInfo", payload: payload(kind: "permission"), host: localHost)
        XCTAssertTrue(cfg.notice(for: try XCTUnwrap(manager.panes[key])).badge)
        XCTAssertEqual(Int(NSApp.dockTile.badgeLabel ?? "") ?? 0, baseline + 1)
    }

    func testAgentPaneHoverCardSidebarAndNavigationPickerSurfaceBlockedKindFallbacks() throws {
        _ = NSApplication.shared
        let manager = SessionManager.shared
        let savedPanes = manager.panes
        let savedWorkspaces = manager.workspaces
        defer {
            manager.panes = savedPanes
            manager.workspaces = savedWorkspaces
        }

        func makeBlockedPane(id: UInt64, kind: String?) throws -> PaneInfo {
            var prog: [String: Any] = [
                "id": "job-\(id)",
                "state": "blocked",
                "seen": false,
            ]
            if let kind { prog["kind"] = kind }
            return try XCTUnwrap(PaneInfo(json: [
                "id": id,
                "title": "cli",
                "alive": true,
                "agent": [
                    "name": "cli",
                    "kind": "cli",
                    "status": "NeedsInput",
                    "hooked": true,
                ] as [String: Any],
                "programs": [prog],
            ]))
        }

        let cases: [(UInt64, String?, String)] = [
            (910_001, "permission", "Needs permission"),
            (910_002, "question", "Needs answer"),
            (910_003, "auth", "Needs authentication"),
            (910_004, nil, "Needs input"),
        ]

        var panesMap: [PaneKey: PaneInfo] = [:]
        var hiddenTabs: [TabLayout] = []
        for (id, kind, expected) in cases {
            let key = PaneKey.local(id)
            let info = try makeBlockedPane(id: id, kind: kind)
            let agent = try XCTUnwrap(info.agent)
            panesMap[key] = info
            manager.panes[key] = info
            hiddenTabs.append(TabLayout(title: nil, root: .pane(key), focused: id, zoomed: nil))

            let agentPane = AgentPane(pane: key, info: info, agent: agent, controller: nil, hidden: nil)
            XCTAssertEqual(agentPane.statusDetail, expected)

            let row = TabSidebarViewController.agentRow(agentPane, selected: false, workspace: nil)
            XCTAssertTrue(row.subtitle?.contains(expected) == true, "sidebar subtitle missing \(expected): \(row.subtitle ?? "")")

            let hover = HoverCardModel.make(
                root: .leaf(key), focused: key, zoomed: nil, titleOverride: nil, host: localHost, panes: panesMap
            )
            XCTAssertEqual(hover.panes.first?.detail, expected)
        }

        let ws = Workspace(id: 910_000, name: "BlockedKindTestWS", hiddenTabs: hiddenTabs, host: localHost)
        manager.workspaces.append(ws)
        let targets = manager.navigationTargets()
        for (id, _, expected) in cases {
            let key = PaneKey.local(id)
            let paneTarget = try XCTUnwrap(targets.first { $0.destination == .pane(key) })
            XCTAssertTrue(paneTarget.detail.contains(expected), "navigation target missing \(expected): \(paneTarget.detail)")
        }
    }
}
