import AppKit
import SwiftUI
import XCTest
@testable import Thurm

@MainActor
final class PluginWidgetsTests: XCTestCase {
    private func repoRootURL() -> URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
    }

    private func loadWidgetContract() throws -> [String: Any] {
        let url = repoRootURL().appendingPathComponent("crates/thurm-proto/tests/widget_contract.json")
        let data = try Data(contentsOf: url)
        return try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    // MARK: - Contract & Forward Compatibility

    func testWidgetContractSnapshotForwardCompatAndActionParity() throws {
        let contract = try loadWidgetContract()

        // 1. Canonical snapshot
        let snapshotData = try JSONSerialization.data(withJSONObject: try XCTUnwrap(contract["snapshot"]))
        let snapshot = try JSONDecoder().decode(PluginWidgetsSnapshot.self, from: snapshotData)
        XCTAssertEqual(snapshot.seq, 42)
        XCTAssertEqual(snapshot.badges.count, 3)
        XCTAssertEqual(snapshot.panels.count, 2)

        let gitBadge = snapshot.badges[0]
        XCTAssertEqual(gitBadge.plugin, "plugin:workspace-pulse")
        XCTAssertEqual(gitBadge.id, "git-dirty")
        XCTAssertEqual(gitBadge.pane, 4)
        XCTAssertEqual(gitBadge.text, "main (+2)")
        XCTAssertEqual(gitBadge.icon, "git-branch")
        XCTAssertEqual(gitBadge.tone, .accent)
        XCTAssertEqual(gitBadge.tooltip, "2 uncommitted changes")
        XCTAssertEqual(gitBadge.target, .both)
        XCTAssertEqual(gitBadge.order, 10)
        XCTAssertEqual(gitBadge.updatedSeq, 40)

        let pulsePanel = snapshot.panels[0]
        XCTAssertEqual(pulsePanel.id, "pulse")
        XCTAssertEqual(pulsePanel.pane, 4)
        XCTAssertEqual(pulsePanel.title, "Workspace Pulse")
        XCTAssertEqual(pulsePanel.icon, "waveform.path.ecg")
        XCTAssertEqual(pulsePanel.nodes.count, 7)

        // 2. Forward-compatibility: unknown node kind + extra fields
        let fcData = try JSONSerialization.data(withJSONObject: try XCTUnwrap(contract["forward_compat"]))
        let fc = try JSONDecoder().decode(PluginWidgetsSnapshot.self, from: fcData)
        XCTAssertEqual(fc.seq, 99)
        XCTAssertEqual(fc.badges.count, 1)
        XCTAssertEqual(fc.badges[0].tone, .neutral)
        XCTAssertEqual(fc.badges[0].target, .both)
        XCTAssertEqual(fc.panels.count, 1)
        XCTAssertEqual(fc.panels[0].nodes.count, 2)
        XCTAssertEqual(fc.panels[0].nodes[0], .unknown)
        XCTAssertEqual(
            fc.panels[0].nodes[1],
            .text(text: "known sibling", tone: .neutral, style: .body, multiline: false)
        )

        // 3. Forward-compatibility: unknown enum variants map to safe defaults
        let enumsData = try JSONSerialization.data(
            withJSONObject: try XCTUnwrap(contract["forward_compat_unknown_enums"])
        )
        let enumsSnap = try JSONDecoder().decode(PluginWidgetsSnapshot.self, from: enumsData)
        XCTAssertEqual(enumsSnap.seq, 100)
        XCTAssertEqual(enumsSnap.badges[0].tone, .neutral)
        XCTAssertEqual(enumsSnap.badges[0].target, .both)
        let panelNodes = enumsSnap.panels[0].nodes
        XCTAssertEqual(panelNodes[0], .text(text: "hi", tone: .neutral, style: .body, multiline: false))
        XCTAssertEqual(
            panelNodes[1],
            .progress(value: 0.5, max: 1.0, label: nil, sublabel: nil, style: .ring, tone: .neutral)
        )
        XCTAssertEqual(
            panelNodes[2],
            .button(id: "b1", label: "Click", icon: nil, style: .secondary, disabled: false, action: nil)
        )

        // 4. Notice & action invoke parity
        let noticeData = try JSONSerialization.data(
            withJSONObject: try XCTUnwrap(contract["notice_widgets_changed"])
        )
        let notice = try JSONDecoder().decode(PluginWidgetsChangedNotice.self, from: noticeData)
        XCTAssertEqual(notice.kind, .all)
        XCTAssertEqual(notice.seq, 42)
        XCTAssertEqual(notice.pane, 4)
        XCTAssertEqual(notice.plugin, "plugin:workspace-pulse")

        let expectedInvoke = try XCTUnwrap(contract["action_invoke"] as? NSDictionary)
        let encodedInvoke = try JSONEncoder().encode(
            PluginPanelActionInvoke(
                plugin: "plugin:workspace-pulse",
                panelId: "pulse",
                buttonId: "add-todo",
                pane: 4
            )
        )
        let decodedInvoke = try XCTUnwrap(JSONSerialization.jsonObject(with: encodedInvoke) as? NSDictionary)
        XCTAssertEqual(decodedInvoke, expectedInvoke)
    }

    func testUiContractRemainsUntouchedAndCompatible() throws {
        let url = repoRootURL().appendingPathComponent("crates/thurm-proto/tests/ui_contract.json")
        let contract = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: url)) as? [String: Any])
        let requests = try XCTUnwrap(contract["requests"] as? [[String: Any]])
        let replies = try XCTUnwrap(contract["replies"] as? [[String: Any]])
        XCTAssertGreaterThanOrEqual(requests.count, 6)
        XCTAssertEqual(requests.count, replies.count)
        XCTAssertEqual(requests.compactMap { UIQuestion($0) }.count, requests.count)
    }

    // MARK: - Sanitization, Clamping, Icons & URL Safety

    func testUnicodeScalarSanitizationBlocksGraphemeClusterTricksAndControls() {
        // U+0600 (Prepend/format) + U+202E (RLO) + U+0301 (Extend/combining)
        let prependTrick = "\u{0600}\u{202E}safe\u{202E}evil"
        XCTAssertEqual(PluginWidgetSanitizer.sanitizeText(prependTrick), "safeevil")

        let extendTrick = "a\u{0301}\u{202E}b\u{2066}c\u{200F}d\u{061C}e"
        XCTAssertEqual(PluginWidgetSanitizer.sanitizeText(extendTrick), "a\u{0301}bcde")

        // Controls, DEL, C1, U+2028/U+2029
        let controls = "hi\u{0000}\u{0007}\u{007F}\u{0085}\u{2028}\u{2029}there"
        XCTAssertEqual(PluginWidgetSanitizer.sanitizeText(controls), "hithere")

        // Single-line strips \n and \t; multiline keeps \n and \t while stripping \u{2028}/\u{202E}
        XCTAssertEqual(PluginWidgetSanitizer.sanitizeText("a\nb\tc", allowMultiline: false), "abc")
        XCTAssertEqual(PluginWidgetSanitizer.sanitizeText("a\nb\tc\u{2028}\u{202E}d", allowMultiline: true), "a\nb\tcd")

        // Identifier and icon validation reject grapheme-prefix tricks & whitespace
        XCTAssertNil(PluginWidgetSanitizer.sanitizeId(""))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeId("\u{0301}plus"))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeId("\u{0600}plus"))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeId("bad/id"))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeIcon("bad icon!"))
        XCTAssertEqual(PluginWidgetSanitizer.sanitizeIcon("waveform.path.ecg"), "waveform.path.ecg")

        // UTF-8 byte boundary truncation never splits multi-byte scalars
        let emoji = String(repeating: "🚀", count: 20) // 80 bytes
        let clamped = PluginWidgetSanitizer.sanitizeText(emoji, maxBytes: 10)
        XCTAssertEqual(clamped.utf8.count, 8)
    }

    func testClampingConversionsAndProgressSanitization() throws {
        let json = """
        {
          "seq": 999999999999999999999,
          "badges": [
            {
              "plugin": "p",
              "id": "b1",
              "text": "ok",
              "order": 999999999999,
              "updated_seq": -5
            },
            {
              "plugin": "p",
              "id": "b2",
              "text": "ok2",
              "order": -999999999999
            }
          ],
          "panels": [
            {
              "plugin": "p",
              "id": "p1",
              "title": "T",
              "order": 999999999999,
              "nodes": [
                { "kind": "progress", "value": -5.0, "max": 0.0 }
              ]
            }
          ]
        }
        """
        let snap = try JSONDecoder().decode(PluginWidgetsSnapshot.self, from: Data(json.utf8))
        XCTAssertEqual(snap.badges[0].order, Int32.max)
        XCTAssertEqual(snap.badges[0].updatedSeq, 0)
        XCTAssertEqual(snap.badges[1].order, Int32.min)
        XCTAssertEqual(snap.panels[0].order, Int32.max)
        XCTAssertEqual(
            snap.panels[0].nodes[0],
            .progress(value: 0, max: 1.0, label: nil, sublabel: nil, style: .ring, tone: .neutral)
        )
    }

    func testSFSymbolWhitelistAndFallback() {
        XCTAssertEqual(PluginWidgetIcons.resolveSFSymbol("git-branch"), "arrow.triangle.branch")
        XCTAssertEqual(PluginWidgetIcons.resolveSFSymbol("waveform.path.ecg"), "waveform.path.ecg")
        XCTAssertEqual(PluginWidgetIcons.resolveSFSymbol("bad icon!"), "puzzlepiece.extension")
        XCTAssertEqual(PluginWidgetIcons.resolveSFSymbol("\u{0301}plus"), "puzzlepiece.extension")
        XCTAssertEqual(PluginWidgetIcons.resolveSFSymbol("untrusted.custom.symbol"), "puzzlepiece.extension")
        XCTAssertEqual(PluginWidgetIcons.resolveSFSymbol(nil), "puzzlepiece.extension")
        XCTAssertNil(PluginWidgetIcons.resolveOptionalSFSymbol(nil))
        XCTAssertEqual(PluginWidgetIcons.resolveOptionalSFSymbol("untrusted.symbol"), "puzzlepiece.extension")
    }

    func testMarkdownLinkValidationBlocksUnsafeSchemes() {
        XCTAssertNotNil(PluginWidgetSanitizer.sanitizeURL("https://example.com/docs"))
        XCTAssertNotNil(PluginWidgetSanitizer.sanitizeURL("http://localhost:8080/health"))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeURL("javascript:alert(1)"))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeURL("data:text/html,<script>alert(1)</script>"))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeURL("file:///etc/passwd"))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeURL("vbscript:msgbox(1)"))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeURL("https://\u{202E}evil.com"))

        let blocks = PluginWidgetMarkdown.parse(
            "### Title\n- Safe [docs](https://example.com/docs)\n- Evil [xss](javascript:alert(1)) and [local](file:///etc/passwd)"
        )
        XCTAssertEqual(blocks.count, 3)
        guard case .bullet(let safeSpans) = blocks[1] else {
            return XCTFail("expected bullet block")
        }
        XCTAssertTrue(safeSpans.contains {
            if case .link(let label, let url) = $0 {
                return label == "docs" && url.absoluteString == "https://example.com/docs"
            }
            return false
        })

        guard case .bullet(let unsafeSpans) = blocks[2] else {
            return XCTFail("expected bullet block")
        }
        XCTAssertFalse(unsafeSpans.contains {
            if case .link = $0 { return true }
            return false
        })
    }

    // MARK: - Store Caps, Depth Bounds & Extensions Lifecycle

    func testStoreEnforcesScopePartitioningTargetsAndCaps() {
        let store = PluginWidgetStore()
        var badges: [PluginBadgeInfo] = []
        for i in 0..<6 {
            badges.append(PluginBadgeInfo(
                plugin: "p",
                id: "pane-\(i)",
                pane: 4,
                text: "P\(i)",
                icon: nil,
                tone: .neutral,
                tooltip: nil,
                target: .both,
                order: Int32(i),
                updatedSeq: 1
            ))
        }
        badges.append(PluginBadgeInfo(
            plugin: "p",
            id: "sidebar-only",
            pane: 4,
            text: "SO",
            icon: nil,
            tone: .accent,
            tooltip: nil,
            target: .sidebar,
            order: -1,
            updatedSeq: 1
        ))
        badges.append(PluginBadgeInfo(
            plugin: "p",
            id: "header-only",
            pane: 4,
            text: "HO",
            icon: nil,
            tone: .warning,
            tooltip: nil,
            target: .header,
            order: -2,
            updatedSeq: 1
        ))
        for i in 0..<10 {
            badges.append(PluginBadgeInfo(
                plugin: "p",
                id: "global-\(i)",
                pane: nil,
                text: "G\(i)",
                icon: nil,
                tone: .neutral,
                tooltip: nil,
                target: .both,
                order: Int32(i),
                updatedSeq: 1
            ))
        }

        store.applySnapshot(PluginWidgetsSnapshot(badges: badges, panels: [], seq: 1), for: localHost)

        let paneHeader = store.paneBadges(for: .local(4), target: .header)
        XCTAssertEqual(paneHeader.count, PluginWidgetBounds.maxBadgesPerPane)
        XCTAssertEqual(paneHeader.map(\.id), ["header-only", "pane-0", "pane-1", "pane-2"])
        XCTAssertFalse(paneHeader.contains { $0.id == "sidebar-only" })

        let paneSidebar = store.paneBadges(for: .local(4), target: .sidebar)
        XCTAssertEqual(paneSidebar.count, PluginWidgetBounds.maxBadgesPerPane)
        XCTAssertEqual(paneSidebar.map(\.id), ["sidebar-only", "pane-0", "pane-1", "pane-2"])
        XCTAssertFalse(paneSidebar.contains { $0.id == "header-only" })

        let global = store.globalBadges(for: localHost)
        XCTAssertEqual(global.count, PluginWidgetBounds.maxGlobalBadges)
    }

    func testPanelDepthAndNodeClamping() {
        var node: PluginWidgetNode = .text(text: "depth-7", tone: .neutral, style: .body, multiline: false)
        for idx in (1...6).reversed() {
            node = .section(title: "L\(idx)", children: [node])
        }
        let panel = PluginPanelInfo(
            plugin: "p",
            id: "deep",
            pane: 1,
            title: "Deep",
            icon: nil,
            order: 0,
            nodes: [node],
            updatedSeq: 1
        )
        // Walk down to depth 6: depth-7 child was pruned cleanly.
        var cur = panel.nodes[0]
        for level in 1...5 {
            guard case .section(_, let children) = cur else {
                return XCTFail("expected section at level \(level)")
            }
            XCTAssertEqual(children.count, 1)
            cur = children[0]
        }
        guard case .section(_, let leafChildren) = cur else {
            return XCTFail("expected level 6 section")
        }
        XCTAssertTrue(leafChildren.isEmpty)
    }

    func testExtensionsLifecycleFetchWidgetsChangedButtonActionAndDisconnect() {
        let ext = Extensions()
        var calls: [(method: String, host: HostId, params: [String: Any]?)] = []
        var snapshotReply: [String: Any] = [
            "seq": 1,
            "badges": [
                ["plugin": "plugin:demo", "id": "b1", "pane": 7, "text": "ok", "tone": "success"],
            ],
            "panels": [
                [
                    "plugin": "plugin:demo",
                    "id": "p1",
                    "pane": 7,
                    "title": "Demo",
                    "nodes": [
                        ["kind": "button", "id": "go", "label": "Go"],
                    ],
                ],
                [
                    "plugin": "plugin:demo",
                    "id": "g1",
                    "title": "Global",
                    "nodes": [
                        ["kind": "button", "id": "run", "label": "Run"],
                    ],
                ],
            ],
        ]

        ext.performExtCall = { method, params, host, _, completion in
            calls.append((method, host, params as? [String: Any]))
            if method == "actions.list" {
                completion?(["actions": [], "bindings": [], "modes": []], nil)
            } else if method == "ui.widgets.list" {
                completion?(snapshotReply, nil)
            } else if method == "ui.panel.action" {
                completion?(["ok": true], nil)
            }
        }

        // Connect fetches widgets
        ext.connected(host: "devbox")
        XCTAssertEqual(ext.widgets.paneBadges(for: PaneKey("devbox", 7), target: .both).map(\.text), ["ok"])
        XCTAssertEqual(ext.widgets.panels(for: PaneKey("devbox", 7)).map(\.id), ["g1", "p1"])

        // Live ui.widgets_changed refreshes snapshot
        snapshotReply = [
            "seq": 2,
            "badges": [
                ["plugin": "plugin:demo", "id": "b1", "pane": 7, "text": "updated", "tone": "warning"],
            ],
            "panels": [],
        ]
        ext.handle([
            "name": "ui.widgets_changed",
            "payload": JSON.encode(["kind": "all", "seq": 2, "pane": 7]),
        ], host: "devbox")
        XCTAssertEqual(ext.widgets.paneBadges(for: PaneKey("devbox", 7), target: .both).map(\.text), ["updated"])
        XCTAssertTrue(ext.widgets.panels(for: PaneKey("devbox", 7)).isEmpty)

        // Button action preserves pane vs nil for global panels
        ext.triggerPanelButton(host: "devbox", plugin: "plugin:demo", panelId: "p1", buttonId: "go", pane: 7)
        ext.triggerPanelButton(host: "devbox", plugin: "plugin:demo", panelId: "g1", buttonId: "run", pane: nil)

        let actionCalls = calls.filter { $0.method == "ui.panel.action" }
        XCTAssertEqual(actionCalls.count, 2)
        XCTAssertEqual(actionCalls[0].host, "devbox")
        XCTAssertEqual(actionCalls[0].params?["pane"] as? NSNumber, 7)
        XCTAssertNil(actionCalls[1].params?["pane"])

        // Older daemon unknown error stays silent and clears safely
        ext.performExtCall = { method, _, _, _, completion in
            if method == "ui.widgets.list" {
                completion?(nil, "unknown method ui.widgets.list")
            }
        }
        ext.refreshWidgets(host: "devbox")
        XCTAssertTrue(ext.widgets.paneBadges(for: PaneKey("devbox", 7), target: .both).isEmpty)

        // Disconnect clears host widgets
        ext.performExtCall = { method, _, _, _, completion in
            if method == "ui.widgets.list" {
                completion?([
                    "seq": 3,
                    "badges": [["plugin": "p", "id": "b", "text": "g"]],
                    "panels": [],
                ], nil)
            }
        }
        ext.refreshWidgets(host: "devbox")
        XCTAssertEqual(ext.widgets.globalBadges(for: "devbox").count, 1)
        ext.disconnected(host: "devbox")
        XCTAssertTrue(ext.widgets.globalBadges(for: "devbox").isEmpty)
    }

    func testReconnectWhileOldWidgetsListIsInFlightDoesNotWedgeRefreshWidgets() {
        let ext = Extensions()
        var pendingWidgetCallbacks: [((Any?, String?) -> Void)] = []
        ext.performExtCall = { method, _, _, _, completion in
            if method == "actions.list" {
                completion?(["actions": [], "bindings": [], "modes": []], nil)
            } else if method == "ui.widgets.list" {
                if let completion {
                    pendingWidgetCallbacks.append(completion)
                }
            }
        }

        // Start initial fetch (in flight, unanswered).
        ext.refreshWidgets(host: "devbox")
        XCTAssertEqual(pendingWidgetCallbacks.count, 1)

        // Reconnect without an intervening disconnected(host:): must reset in-flight state
        // and immediately issue a fresh ui.widgets.list request.
        ext.connected(host: "devbox")
        XCTAssertEqual(pendingWidgetCallbacks.count, 2)

        // Old callback completes late: ignored because connection epoch bumped.
        pendingWidgetCallbacks[0]([
            "seq": 1,
            "badges": [["plugin": "plugin:stale", "id": "old", "pane": 7, "text": "stale"]],
            "panels": [],
        ], nil)
        XCTAssertTrue(ext.widgets.paneBadges(for: PaneKey("devbox", 7), target: .both).isEmpty)

        // New callback completes: applied cleanly.
        pendingWidgetCallbacks[1]([
            "seq": 2,
            "badges": [["plugin": "plugin:fresh", "id": "new", "pane": 7, "text": "fresh"]],
            "panels": [],
        ], nil)
        XCTAssertEqual(ext.widgets.paneBadges(for: PaneKey("devbox", 7), target: .both).map(\.text), ["fresh"])

        // Subsequent refreshWidgets is not wedged.
        ext.refreshWidgets(host: "devbox")
        XCTAssertEqual(pendingWidgetCallbacks.count, 3)
        pendingWidgetCallbacks[2]([
            "seq": 3,
            "badges": [["plugin": "plugin:fresh", "id": "new", "pane": 7, "text": "third"]],
            "panels": [],
        ], nil)
        XCTAssertEqual(ext.widgets.paneBadges(for: PaneKey("devbox", 7), target: .both).map(\.text), ["third"])
    }

    func testSessionEventRouterRoutesWidgetsChangedToExtensionsShared() {
        let saved = Extensions.shared.performExtCall
        defer {
            Extensions.shared.performExtCall = saved
            Extensions.shared.disconnected(host: "router-test-host")
        }

        var widgetListCalls = 0
        Extensions.shared.performExtCall = { method, _, host, _, completion in
            if method == "ui.widgets.list", host == "router-test-host" {
                widgetListCalls += 1
                completion?([
                    "seq": 10,
                    "badges": [["plugin": "plugin:r", "id": "rb", "pane": 2, "text": "routed"]],
                    "panels": [],
                ], nil)
            }
        }

        SessionManager.shared.coreDidReceiveEvent(
            "Ext",
            payload: [
                "name": "ui.widgets_changed",
                "payload": JSON.encode(["kind": "badges", "seq": 10, "pane": 2]),
            ],
            host: "router-test-host"
        )

        XCTAssertEqual(widgetListCalls, 1)
        XCTAssertEqual(
            Extensions.shared.widgets.paneBadges(for: PaneKey("router-test-host", 2), target: .both).map(\.text),
            ["routed"]
        )
    }

    // MARK: - InspectorMode, PaneHeader, Sidebar & Deep View Rendering

    func testInspectorModeDynamicTabsAndFallbackToTasksOnPanelRemoval() {
        let store = PluginWidgetStore()
        let pane1 = PaneKey.local(1)
        let pane2 = PaneKey.local(2)
        store.applySnapshot(
            PluginWidgetsSnapshot(
                badges: [],
                panels: [
                    PluginPanelInfo(
                        plugin: "plugin:pulse",
                        id: "pulse",
                        pane: 1,
                        title: "Pulse",
                        icon: "waveform.path.ecg",
                        order: 1,
                        nodes: [],
                        updatedSeq: 1
                    ),
                ],
                seq: 1
            ),
            for: localHost
        )

        let controller = InspectorController(focusedPane: pane1, mode: .tasks, widgetStore: store)
        XCTAssertEqual(
            controller.state.availableModes(),
            [.tasks, .diff, .plugin(plugin: "plugin:pulse", panelId: "pulse")]
        )

        controller.mode = .plugin(plugin: "plugin:pulse", panelId: "pulse")
        XCTAssertEqual(controller.mode, .plugin(plugin: "plugin:pulse", panelId: "pulse"))

        // Switching focus to pane2 (where pane-1 panel is absent) falls back to .tasks
        controller.updateFocus(pane2)
        XCTAssertEqual(controller.mode, .tasks)

        // Reselect on pane1, then unregister panel -> falls back to .tasks
        controller.updateFocus(pane1)
        controller.mode = .plugin(plugin: "plugin:pulse", panelId: "pulse")
        store.applySnapshot(PluginWidgetsSnapshot(badges: [], panels: [], seq: 2), for: localHost)
        XCTAssertEqual(controller.mode, .tasks)
    }

    func testPaneHeaderShowsCappedHeaderBadgesAndHidesOnBrowserSurface() {
        let store = PluginWidgetStore()
        var badges: [PluginBadgeInfo] = (0..<5).map { i in
            PluginBadgeInfo(
                plugin: "p",
                id: "h-\(i)",
                pane: 12,
                text: "H\(i)",
                icon: "checkmark.circle",
                tone: .success,
                tooltip: "Tip \(i)",
                target: .header,
                order: Int32(i),
                updatedSeq: 1
            )
        }
        badges.append(PluginBadgeInfo(
            plugin: "p",
            id: "s-only",
            pane: 12,
            text: "SidebarOnly",
            icon: nil,
            tone: .neutral,
            tooltip: nil,
            target: .sidebar,
            order: -1,
            updatedSeq: 1
        ))
        store.applySnapshot(PluginWidgetsSnapshot(badges: badges, panels: [], seq: 1), for: localHost)

        let paneHeader = PaneHeader(pane: .local(12))
        paneHeader.widgetStore = store
        paneHeader.update(focused: true)
        XCTAssertFalse(paneHeader.isPluginBadgesHiddenForTesting)
        XCTAssertEqual(paneHeader.pluginBadgeTextsForTesting, ["H0", "H1", "H2", "H3"])

        let browserHeader = PaneHeader(surface: .browser("b-1"))
        browserHeader.widgetStore = store
        browserHeader.update(focused: true)
        XCTAssertTrue(browserHeader.isPluginBadgesHiddenForTesting)
        XCTAssertTrue(browserHeader.pluginBadgeTextsForTesting.isEmpty)
    }

    func testSidebarRowAndHostHeadingBadgeRenderingAndLayoutSafety() {
        let store = PluginWidgetStore()
        var badges: [PluginBadgeInfo] = (0..<5).map { i in
            PluginBadgeInfo(
                plugin: "p",
                id: "s-\(i)",
                pane: 33,
                text: "S\(i)",
                icon: "git-branch",
                tone: .accent,
                tooltip: nil,
                target: .sidebar,
                order: Int32(i),
                updatedSeq: 1
            )
        }
        badges.append(PluginBadgeInfo(
            plugin: "p",
            id: "h-only",
            pane: 33,
            text: "HeaderOnly",
            icon: nil,
            tone: .neutral,
            tooltip: nil,
            target: .header,
            order: -1,
            updatedSeq: 1
        ))
        for i in 0..<10 {
            badges.append(PluginBadgeInfo(
                plugin: "p",
                id: "g-\(i)",
                pane: nil,
                text: "G\(i)",
                icon: nil,
                tone: .warning,
                tooltip: nil,
                target: .both,
                order: Int32(i),
                updatedSeq: 1
            ))
        }
        store.applySnapshot(PluginWidgetsSnapshot(badges: badges, panels: [], seq: 1), for: "devbox")

        let row = TabRowView()
        row.widgetStore = store
        var tab = SidebarTab(controller: nil, title: "agent", subtitle: "~/src", status: .working, selected: false)
        tab.pane = PaneKey("devbox", 33)
        row.configure(tab, compact: false)
        row.frame = NSRect(x: 0, y: 0, width: 220, height: TabRowView.normalHeight)
        row.layoutSubtreeIfNeeded()
        XCTAssertFalse(row.isPluginBadgesHiddenForTesting)
        XCTAssertFalse(row.hasAmbiguousLayout)
        XCTAssertEqual(row.pluginBadgeTextsForTesting, ["S0", "S1", "S2", "S3"])

        // Compact mode hides subtitle-row badges cleanly
        row.configure(tab, compact: true)
        row.layoutSubtreeIfNeeded()
        XCTAssertTrue(row.isPluginBadgesHiddenForTesting)
        XCTAssertFalse(row.hasAmbiguousLayout)

        // Host heading renders up to 8 global badges without overlapping label or detail
        let heading = SidebarHeadingView(
            "devbox",
            symbol: "globe",
            detail: "reconnecting",
            host: "devbox",
            widgetStore: store
        )
        heading.frame = NSRect(x: 0, y: 0, width: 260, height: SidebarHeadingView.hostHeight)
        heading.layoutSubtreeIfNeeded()
        XCTAssertEqual(heading.globalBadgeTextsForTesting.count, PluginWidgetBounds.maxGlobalBadges)
        let detail = heading.subviews.compactMap { $0 as? NSTextField }.first { $0.stringValue == "reconnecting" }!
        XCTAssertLessThanOrEqual(heading.label.frame.maxX, detail.frame.minX)

        // Clearing badges returns row to empty/hidden badge state without ambiguous layout
        store.applySnapshot(PluginWidgetsSnapshot(badges: [], panels: [], seq: 2), for: "devbox")
        row.configure(tab, compact: false)
        row.layoutSubtreeIfNeeded()
        XCTAssertTrue(row.isPluginBadgesHiddenForTesting)
        XCTAssertFalse(row.hasAmbiguousLayout)
        XCTAssertEqual(row.subtitleTrailingSpacingForTesting, 0)

        // Non-compact row with shortcut hint and no plugin badges keeps the 4pt trailing gap
        var tabWithShortcut = tab
        tabWithShortcut.trailingDetail = "2s ago"
        row.configure(tabWithShortcut, compact: false)
        row.layoutSubtreeIfNeeded()
        XCTAssertTrue(row.isPluginBadgesHiddenForTesting)
        XCTAssertEqual(row.shownShortcut, "2s ago")
        XCTAssertEqual(row.subtitleTrailingSpacingForTesting, -4)
        XCTAssertFalse(row.hasAmbiguousLayout)
    }

    func testSidebarHeadingUsesExplicitHostAndNeverGuessesFromTitle() {
        let store = PluginWidgetStore()
        store.applySnapshot(
            PluginWidgetsSnapshot(
                badges: [
                    PluginBadgeInfo(
                        plugin: "p",
                        id: "local-g",
                        pane: nil,
                        text: "LocalOnly",
                        icon: nil,
                        tone: .neutral,
                        tooltip: nil,
                        target: .both,
                        order: 0,
                        updatedSeq: 1
                    ),
                ],
                panels: [],
                seq: 1
            ),
            for: localHost
        )
        store.applySnapshot(
            PluginWidgetsSnapshot(
                badges: [
                    PluginBadgeInfo(
                        plugin: "p",
                        id: "remote-g",
                        pane: nil,
                        text: "RemoteMac",
                        icon: nil,
                        tone: .accent,
                        tooltip: nil,
                        target: .both,
                        order: 0,
                        updatedSeq: 1
                    ),
                ],
                panels: [],
                seq: 1
            ),
            for: "remote-mac"
        )

        let remoteTitledLocal = SidebarHeadingView(
            "This Mac",
            symbol: "globe",
            detail: nil,
            host: "remote-mac",
            widgetStore: store
        )
        XCTAssertEqual(remoteTitledLocal.globalBadgeTextsForTesting, ["RemoteMac"])

        let nilHostHeading = SidebarHeadingView("This Mac", symbol: "desktopcomputer", host: nil, widgetStore: store)
        XCTAssertTrue(nilHostHeading.globalBadgeTextsForTesting.isEmpty)

        let emptyHostHeading = SidebarHeadingView("This Mac", symbol: "desktopcomputer", host: "", widgetStore: store)
        XCTAssertTrue(emptyHostHeading.globalBadgeTextsForTesting.isEmpty)
    }

    func testDeepPluginPanelViewHostsCleanly() {
        var deep: PluginWidgetNode = .text(text: "leaf", tone: .accent, style: .caption, multiline: false)
        for i in (1...5).reversed() {
            deep = .section(title: "Depth \(i)", children: [deep])
        }
        let panel = PluginPanelInfo(
            plugin: "plugin:deep",
            id: "deep",
            pane: 1,
            title: "Deep Panel",
            icon: "sparkles",
            order: 0,
            nodes: [
                deep,
                .markdown(text: "### Hi\n- [link](https://example.com)"),
                .progress(value: 2, max: 4, label: "Steps", sublabel: "2/4", style: .bar, tone: .success),
                .list(title: "Items", items: [PluginListItem(title: "First", badge: "ok")], emptyText: nil),
            ],
            updatedSeq: 1
        )
        let view = PluginPanelView(
            panel: panel,
            pane: .local(1),
            chrome: SessionManager.shared.config.chrome,
            onTriggerButton: { _, _ in }
        )
        let host = NSHostingView(rootView: view)
        host.frame = NSRect(x: 0, y: 0, width: 320, height: 480)
        host.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(host.fittingSize.height, 0)
    }

    func testBadgeStripFitWithinSupportsLegibleTruncationAndHeaderBorderlessStyle() {
        let chrome = SessionManager.shared.config.chrome
        let headerStrip = PluginBadgeStripView(
            pillHeight: 22,
            fontSize: 11,
            maxPillWidth: 112,
            spacing: 4,
            style: .header
        )
        let badges = [
            PluginBadgeInfo(
                plugin: "plugin:workspace-pulse",
                id: "git-dirty",
                pane: 1,
                text: "main (+2)",
                icon: "git-branch",
                tone: .accent,
                tooltip: nil,
                target: .both,
                order: 10,
                updatedSeq: 1
            ),
            PluginBadgeInfo(
                plugin: "plugin:workspace-pulse",
                id: "ahead",
                pane: 1,
                text: "2 ahead",
                icon: nil,
                tone: .neutral,
                tooltip: nil,
                target: .header,
                order: 20,
                updatedSeq: 1
            ),
        ]
        headerStrip.update(badges: badges, chrome: chrome)
        XCTAssertEqual(headerStrip.pillViewsForTesting.count, 2)
        for pill in headerStrip.pillViewsForTesting {
            XCTAssertEqual(pill.borderWidthForTesting, 0, accuracy: 0.01)
            XCTAssertEqual(pill.cornerRadiusForTesting, 5, accuracy: 0.01)
        }

        // Moderate width keeps first pill cleanly truncated above minTruncatedWidth and hides second.
        let fitted = headerStrip.fitWithin(maxWidth: 64, minTruncatedWidth: 56)
        XCTAssertGreaterThan(fitted.width, 0)
        XCTAssertLessThanOrEqual(fitted.width, 64)
        XCTAssertEqual(headerStrip.visibleBadgeTexts, ["main (+2)"])

        // Too narrow for minTruncatedWidth hides all pills rather than squeezing into "ma...".
        let collapsed = headerStrip.fitWithin(maxWidth: 40, minTruncatedWidth: 56)
        XCTAssertEqual(collapsed, .zero)
        XCTAssertTrue(headerStrip.visibleBadgeTexts.isEmpty)

        // Sidebar/pill style retains 0.5pt border and capsule corner radius.
        let sidebarStrip = PluginBadgeStripView(pillHeight: 15, fontSize: 9.5, maxPillWidth: 80, spacing: 3)
        sidebarStrip.update(badges: [badges[0]], chrome: chrome)
        XCTAssertEqual(sidebarStrip.pillViewsForTesting[0].borderWidthForTesting, 0.5, accuracy: 0.01)
        XCTAssertEqual(sidebarStrip.pillViewsForTesting[0].cornerRadiusForTesting, 7.5, accuracy: 0.01)
    }

    func testExtendedWidgetNodesAndBlockContractParity() throws {
        let root = try loadWidgetContract()

        let extendedData = try JSONSerialization.data(withJSONObject: try XCTUnwrap(root["extended_nodes"]))
        let nodes = try JSONDecoder().decode([PluginWidgetNode].self, from: extendedData)
        XCTAssertEqual(nodes.count, 7)

        if case .tabs(let id, let tabs, let active) = nodes[0] {
            XCTAssertEqual(id, "view-tabs")
            XCTAssertEqual(tabs.count, 2)
            XCTAssertEqual(active, "overview")
        } else {
            XCTFail("expected tabs node")
        }
        if case .stats(let items) = nodes[1] {
            XCTAssertEqual(items.count, 2)
            XCTAssertEqual(items[0].delta, "+1")
        } else {
            XCTFail("expected stats node")
        }
        if case .badge(let text, let tone, let icon) = nodes[2] {
            XCTAssertEqual(text, "CI green")
            XCTAssertEqual(tone, .success)
            XCTAssertEqual(icon, "checkmark.circle")
        } else {
            XCTFail("expected badge node")
        }
        if case .input(let id, let value, let placeholder, let submitLabel) = nodes[3] {
            XCTAssertEqual(id, "filter-input")
            XCTAssertEqual(value, "status:open")
            XCTAssertEqual(placeholder, "Filter issues...")
            XCTAssertEqual(submitLabel, "Apply")
        } else {
            XCTFail("expected input node")
        }
        if case .table(let id, let cols, let rows, let emptyText, let selectable, let selectedRow) = nodes[4] {
            XCTAssertEqual(id, "items-table")
            XCTAssertEqual(cols.count, 3)
            XCTAssertEqual(cols[2].align, .right)
            XCTAssertEqual(rows.count, 2)
            XCTAssertEqual(emptyText, "No rows")
            XCTAssertTrue(selectable)
            XCTAssertEqual(selectedRow, "row-1")
        } else {
            XCTFail("expected table node")
        }
        if case .code(let text, let lang, let startLine) = nodes[5] {
            XCTAssertEqual(lang, "rust")
            XCTAssertEqual(startLine, 10)
            XCTAssertTrue(text.contains("println!"))
        } else {
            XCTFail("expected code node")
        }
        if case .diff(let text, let path) = nodes[6] {
            XCTAssertEqual(path, "src/main.rs")
            XCTAssertTrue(text.contains("+let x = 2;"))
        } else {
            XCTFail("expected diff node")
        }

        let blockData = try JSONSerialization.data(withJSONObject: root["block_sample"]!)
        let block = try JSONDecoder().decode(PluginBlockInfo.self, from: blockData)
        XCTAssertEqual(block.id, "blk-1")
        XCTAssertEqual(block.plugin, "plugin:dashboard")
        XCTAssertEqual(block.nodes.count, 2)
        XCTAssertEqual(block.dock.count, 1)

        // Extended bounds parity.
        let eb = root["extended_bounds"] as! [String: Int]
        XCTAssertEqual(eb["max_table_columns"], PluginWidgetBounds.maxTableColumns)
        XCTAssertEqual(eb["max_table_rows"], PluginWidgetBounds.maxTableRows)
        XCTAssertEqual(eb["max_code_bytes"], PluginWidgetBounds.maxCodeBytes)
        XCTAssertEqual(eb["max_diff_bytes"], PluginWidgetBounds.maxDiffBytes)
        XCTAssertEqual(eb["max_tabs"], PluginWidgetBounds.maxTabs)
        XCTAssertEqual(eb["max_stats"], PluginWidgetBounds.maxStats)
        XCTAssertEqual(eb["max_input_bytes"], PluginWidgetBounds.maxInputBytes)
        XCTAssertEqual(eb["block_max_nodes"], PluginWidgetBounds.blockMaxNodes)
        XCTAssertEqual(eb["block_max_dock_nodes"], PluginWidgetBounds.blockMaxDockNodes)

        // SplitNode + LayoutNode pluginBlock roundtrip.
        let spec = block.toSpec(host: localHost)
        let key = spec.key
        let tree = SplitNode.leaf(.local(1)).insertingSurface(.pluginBlock(spec), at: .pane(.local(1)), direction: .right)
        XCTAssertEqual(tree.pluginBlocks, [spec])
        XCTAssertTrue(tree.containsPluginBlock(key))
        XCTAssertTrue(tree.containsPluginBlock("blk-1", host: localHost))
        XCTAssertFalse(tree.containsPluginBlock("blk-1", host: "other-host"))
        let encoded = try JSONEncoder().encode(tree.layoutNode)
        let decoded = try JSONDecoder().decode(LayoutNode.self, from: encoded)
        var canonicalSpec = spec
        canonicalSpec.host = nil
        XCTAssertEqual(decoded.pluginBlocks, [canonicalSpec])
        let restored = SplitNode(layout: decoded)
        XCTAssertEqual(restored.pluginBlocks, [canonicalSpec])
        XCTAssertTrue(restored.containsPluginBlock(key))
        let removed = restored.removingSurface(.pluginBlock(key))
        XCTAssertEqual(removed?.panes, [.local(1)])
        XCTAssertEqual(removed?.pluginBlocks, [])

        // Host-scoped SurfaceKey distinguishes identical block IDs on different hosts.
        let localKey = PluginBlockKey(host: nil, id: "blk-1")
        let explicitLocalKey = PluginBlockKey(host: localHost, id: "blk-1")
        let remoteKey = PluginBlockKey(host: "remote-box", id: "blk-1")
        XCTAssertEqual(localKey, explicitLocalKey)
        XCTAssertNotEqual(localKey, remoteKey)
        XCTAssertEqual(SurfaceKey.pluginBlock(localKey).pluginBlockID, "blk-1")
        XCTAssertEqual(SurfaceKey.pluginBlock(remoteKey).pluginBlockKey, remoteKey)
    }

    func testFloatingPluginBlockSanitizationMatchesDaemonBounds() {
        let valid = FloatingPluginBlock(
            id: "blk-valid",
            plugin: "plugin:dash",
            kind: "panel",
            title: "Valid",
            frame: [0.0, 0.25, 1.0, 0.5],
            chip: [0.0, 0.9]
        )
        let offEdge = FloatingPluginBlock(
            id: "blk-edge",
            plugin: "plugin:dash",
            kind: "panel",
            title: "Edge",
            frame: [-0.05, 1.05, 0.4, 0.3],
            chip: [-0.1, 0.9]
        )
        let badChip = FloatingPluginBlock(
            id: "blk-chip",
            plugin: "plugin:dash",
            kind: "panel",
            title: "Bad Chip",
            frame: [0.1, 0.1, 0.4, 0.3],
            chip: [.nan, 0.5]
        )
        let emptyWidth = FloatingPluginBlock(
            id: "blk-zero",
            plugin: "plugin:dash",
            kind: "panel",
            title: "Zero",
            frame: [0.1, 0.1, 0.0, 0.3]
        )
        let tab = TabLayout(
            root: .pane(.local(1)),
            focused: 1,
            floatingPluginBlocks: [valid, offEdge, badChip, emptyWidth]
        )
        let sanitized = tab.sanitizingBrowsers()
        XCTAssertEqual(sanitized?.floatingPluginBlocks?.map(\.id), ["blk-valid"])
    }

    func testRemoteLayoutExportIncludesLocalOnlyPluginBlockWindow() {
        let localBlockTab = TabLayout(
            root: .pluginBlock(PluginBlockSpec(id: "blk-local", plugin: "plugin:p", kind: "k", title: "Local")),
            focused: 0,
            focusedPluginBlock: "blk-local"
        )
        let base = Layout(
            windows: [WindowLayout(frame: nil, tabs: [localBlockTab], selectedTab: 0, fullscreen: false, workspace: 1)],
            workspaces: [WorkspaceLayout(id: 1, name: "Work", lastActive: 1, tabs: [], selectedTab: 0, host: nil)]
        )
        let updatedTab = TabLayout(
            root: .pluginBlock(PluginBlockSpec(id: "blk-local", plugin: "plugin:p", kind: "k", title: "Updated", host: "box")),
            focused: 0,
            focusedPluginBlock: "blk-local"
        )
        let exported = RemoteLayoutTransform.exportLayout(
            host: "box",
            snapshots: [RemoteLayoutTransform.ExportWorkspaceSnapshot(
                remoteID: 1,
                name: "Work",
                lastActive: Date(timeIntervalSince1970: 1),
                tabs: [updatedTab],
                selectedTab: 0
            )],
            base: base
        )
        XCTAssertEqual(exported?.windows.first?.tabs.first?.allPluginBlocks.first?.title, "Updated")
    }

    func testFloatingPluginBlockOmitsLocalHostWhenEncoded() throws {
        let localExplicit = FloatingPluginBlock(
            id: "blk-1",
            plugin: "plugin:p",
            kind: "k",
            title: "Local",
            host: localHost,
            frame: [0.1, 0.1, 0.4, 0.4]
        )
        let data = try JSONEncoder().encode(localExplicit)
        let obj = try JSONSerialization.jsonObject(with: data) as? [String: Any]
        XCTAssertNil(obj?["host"])

        let remote = FloatingPluginBlock(
            id: "blk-2",
            plugin: "plugin:p",
            kind: "k",
            title: "Remote",
            host: "box",
            frame: [0.1, 0.1, 0.4, 0.4]
        )
        let rdata = try JSONEncoder().encode(remote)
        let robj = try JSONSerialization.jsonObject(with: rdata) as? [String: Any]
        XCTAssertEqual(robj?["host"] as? String, "box")
    }

    func testRewriteTabRewritesFloatingPaneOrderAndFiltersForeignPanes() {
        let remotePane = PaneKey("box", 10)
        let localPane = PaneKey(localHost, 20)
        let remoteBlock = FloatingPluginBlock(
            id: "blk-r",
            plugin: "plugin:p",
            kind: "k",
            title: "R",
            host: "box",
            frame: [0.1, 0.1, 0.4, 0.4]
        )
        let tab = TabLayout(
            root: .pane(remotePane),
            focused: 10,
            floating: [
                FloatingPane(pane: remotePane, frame: [0.1, 0.1, 0.4, 0.4]),
                FloatingPane(pane: localPane, frame: [0.2, 0.2, 0.4, 0.4]),
            ],
            floatingPluginBlocks: [remoteBlock],
            floatingOrder: [
                .pane(localPane),
                .pane(remotePane),
                .pluginBlock(PluginBlockKey(host: "box", id: "blk-r")),
            ]
        )
        let rewritten = RemoteLayoutTransform.rewriteTab(
            tab,
            onlyHost: "box",
            to: localHost,
            stripHandoff: false
        )
        XCTAssertEqual(
            rewritten?.floatingOrder,
            [
                .pane(PaneKey(localHost, 10)),
                .pluginBlock(PluginBlockKey(host: nil, id: "blk-r")),
            ]
        )
    }

    func testRewriteTabDoesNotTransferFocusOrZoomFromLocalToSameIDRemoteBlock() {
        let localBlock = PluginBlockSpec(id: "blk-same", plugin: "plugin:p", kind: "k", title: "L", host: nil)
        let remoteBlock = PluginBlockSpec(id: "blk-same", plugin: "plugin:p", kind: "k", title: "R", host: "box")
        let tab = TabLayout(
            root: .split(dir: .right, ratio: 0.5, first: .pluginBlock(localBlock), second: .pluginBlock(remoteBlock)),
            focused: 0,
            focusedPluginBlock: "blk-same",
            focusedPluginBlockHost: localHost,
            zoomedPluginBlock: "blk-same",
            zoomedPluginBlockHost: localHost
        )
        let rewritten = RemoteLayoutTransform.rewriteTab(
            tab,
            onlyHost: "box",
            to: localHost,
            stripHandoff: false
        )
        XCTAssertEqual(rewritten?.root, .pluginBlock(PluginBlockSpec(id: "blk-same", plugin: "plugin:p", kind: "k", title: "R", host: nil)))
        XCTAssertNil(rewritten?.focusedPluginBlock)
        XCTAssertNil(rewritten?.focusedPluginBlockHost)
        XCTAssertNil(rewritten?.zoomedPluginBlock)
        XCTAssertNil(rewritten?.zoomedPluginBlockHost)
    }

    func testTiledPluginBlockOmitsLocalHostAndResolvesExplicitLocalBeforeRemote() throws {
        let explicitLocal = PluginBlockSpec(
            id: "blk-dup",
            plugin: "plugin:p",
            kind: "k",
            title: "Local",
            host: localHost
        )
        let remote = PluginBlockSpec(
            id: "blk-dup",
            plugin: "plugin:p",
            kind: "k",
            title: "Remote",
            host: "box"
        )
        let encoded = try JSONEncoder().encode(LayoutNode.pluginBlock(explicitLocal))
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: encoded) as? [String: Any])
        XCTAssertNil(object["host"])

        // Remote appears first in the tree; nil-host focus/zoom must still pick explicit local.
        let tab = TabLayout(
            root: .split(dir: .right, ratio: 0.5, first: .pluginBlock(remote), second: .pluginBlock(explicitLocal)),
            focused: 0,
            focusedPluginBlock: "blk-dup",
            focusedPluginBlockHost: nil,
            zoomedPluginBlock: "blk-dup",
            zoomedPluginBlockHost: nil
        )
        XCTAssertEqual(tab.focusedSurface, .pluginBlock(PluginBlockKey(host: nil, id: "blk-dup")))
        XCTAssertEqual(tab.zoomedSurface, .pluginBlock(PluginBlockKey(host: nil, id: "blk-dup")))

        let rewritten = RemoteLayoutTransform.rewriteTab(
            tab,
            onlyHost: "box",
            to: localHost,
            stripHandoff: false
        )
        XCTAssertNil(rewritten?.focusedPluginBlock)
        XCTAssertNil(rewritten?.zoomedPluginBlock)

        // Even when only a remote block with the same ID exists, a nil-host selector stays local.
        let remoteOnly = TabLayout(
            root: .pluginBlock(remote),
            focused: 0,
            focusedPluginBlock: "blk-dup",
            focusedPluginBlockHost: nil,
            zoomedPluginBlock: "blk-dup",
            zoomedPluginBlockHost: nil
        )
        let rewrittenRemoteOnly = RemoteLayoutTransform.rewriteTab(
            remoteOnly,
            onlyHost: "box",
            to: localHost,
            stripHandoff: false
        )
        XCTAssertNil(rewrittenRemoteOnly?.focusedPluginBlock)
        XCTAssertNil(rewrittenRemoteOnly?.zoomedPluginBlock)
    }

    func testSendBlockKeyCoalescesErrorsNonModallyAndIgnoresStaleConnection() {
        let ext = Extensions()
        var alertsShown = 0
        var seenErrors: [(HostId, String, String)] = []
        var pending: [((Any?, String?) -> Void)?] = []
        ext.presentAlert = { _, _, done in
            alertsShown += 1
            done(.alertFirstButtonReturn)
        }
        ext.onBlockKeyError = { host, id, message in
            seenErrors.append((host, id, message))
        }
        ext.performExtCall = { method, _, _, _, completion in
            XCTAssertEqual(method, "blocks.key")
            pending.append(completion)
        }

        // Send a burst of keys that all fail with busy/rate-limit/disconnected errors.
        ext.sendBlockKey(host: "box", id: "blk-1", key: "a")
        ext.sendBlockKey(host: "box", id: "blk-1", key: "b")
        ext.sendBlockKey(host: "box", id: "blk-1", key: "c")
        ext.sendBlockKey(host: "box", id: "blk-1", key: "d")

        pending[0]?(nil, "block is busy; in-flight queue full")
        pending[1]?(nil, "block is busy; retry later")
        pending[2]?(nil, "rate limit exceeded")
        // Simulate reconnect before the last reply from the previous connection lands.
        ext.disconnected(host: "box")
        pending[3]?(nil, "disconnected from daemon")

        XCTAssertEqual(alertsShown, 0, "rejected block keystrokes must never present modal alerts")
        XCTAssertEqual(seenErrors.count, 3, "stale connection reply must be ignored")
        XCTAssertEqual(seenErrors[0].2, "Block is busy; some keystrokes were not sent.")
        XCTAssertEqual(seenErrors[1].2, "Block is busy; some keystrokes were not sent.")
        XCTAssertEqual(seenErrors[2].2, "Sending keys too fast; some keystrokes were dropped.")

        let ctrl = PluginBlockPaneController(
            spec: PluginBlockSpec(id: "blk-1", plugin: "plugin:demo", kind: "notes", title: "Notes", host: "box")
        )
        ctrl.showKeyError("block is busy; in-flight queue full")
        XCTAssertEqual(ctrl.displayedKeyError, "Block is busy; some keystrokes were not sent.")
        ctrl.showKeyError("rate limit exceeded")
        XCTAssertEqual(ctrl.displayedKeyError, "Sending keys too fast; some keystrokes were dropped.")
        ctrl.showKeyError("not connected to daemon")
        XCTAssertEqual(ctrl.displayedKeyError, "Block disconnected; keystrokes could not be sent.")
        ctrl.clearKeyError()
        XCTAssertNil(ctrl.displayedKeyError)
    }

    func testPruneClosedPluginBlocksDoesNotRemountAfterPermanentBlockClosedNotice() {
        let ext = Extensions.shared
        let manager = SessionManager.shared
        let savedPerform = ext.performExtCall
        let savedPresent = ext.presentAlert
        let savedWorkspaces = manager.workspaces
        let savedSidebarTabs = manager.config.sidebarTabs
        defer {
            for c in manager.liveControllers {
                c.closingWithoutConfirmation = true
                c.window?.close()
            }
            ext.performExtCall = savedPerform
            ext.presentAlert = savedPresent
            ext.disconnected(host: "prune-host")
            manager.workspaces = savedWorkspaces
            manager.config.sidebarTabs = savedSidebarTabs
        }

        manager.workspaces = []
        manager.config.sidebarTabs = true
        ext.presentAlert = { _, _, done in done(.alertFirstButtonReturn) }
        var closeCompletion: ((Any?, String?) -> Void)?
        ext.performExtCall = { method, _, _, _, completion in
            if method == "blocks.close" {
                closeCompletion = completion
            } else {
                completion?(nil, nil)
            }
        }

        let info = PluginBlockInfo(
            id: "blk-prune",
            plugin: "plugin:demo",
            kind: "notes",
            title: "Prune Me",
            hasRendered: true,
            updatedSeq: 5
        )
        ext.handle([
            "name": "block_updated",
            "payload": JSON.encode([
                "id": info.id,
                "plugin": info.plugin,
                "kind": info.kind,
                "title": info.title,
                "has_rendered": true,
                "updated_seq": info.updatedSeq,
            ]),
        ], host: "prune-host")
        XCTAssertNotNil(ext.pluginBlock(id: "blk-prune", host: "prune-host"))

        let key = PluginBlockKey(host: "prune-host", id: "blk-prune")
        manager.pruneClosedPluginBlocks([key])
        XCTAssertNotNil(closeCompletion)

        // Daemon broadcasts permanent block_closed before replying with persistence failure.
        ext.handle([
            "name": "block_closed",
            "payload": JSON.encode([
                "id": "blk-prune",
                "seq": 9,
            ]),
        ], host: "prune-host")
        XCTAssertNil(ext.pluginBlock(id: "blk-prune", host: "prune-host"))

        closeCompletion?(nil, "failed to persist blocks.json")

        let mounted = manager.liveTabs.contains { $0.content.containsPluginBlock("blk-prune", host: "prune-host") }
        XCTAssertFalse(mounted, "must not resurrect pre-close block data after permanent block_closed notice")
    }

    func testBlockOnlyTabStaysOpenUnavailableWhenBlockClosedArrivesBeforeError() throws {
        let ext = Extensions.shared
        let manager = SessionManager.shared
        let savedPerform = ext.performExtCall
        let savedPresent = ext.presentAlert
        let savedWorkspaces = manager.workspaces
        let savedSidebarTabs = manager.config.sidebarTabs
        let savedConfirmClose = manager.config.confirmClose
        defer {
            for c in manager.liveControllers {
                c.closingWithoutConfirmation = true
                c.window?.close()
            }
            ext.performExtCall = savedPerform
            ext.presentAlert = savedPresent
            ext.disconnected(host: "sole-host")
            manager.workspaces = savedWorkspaces
            manager.config.sidebarTabs = savedSidebarTabs
            manager.config.confirmClose = savedConfirmClose
        }

        manager.workspaces = []
        manager.config.sidebarTabs = true
        manager.config.confirmClose = false
        ext.presentAlert = { _, _, done in done(.alertFirstButtonReturn) }
        var closeCompletion: ((Any?, String?) -> Void)?
        ext.performExtCall = { method, _, _, _, completion in
            if method == "blocks.close" {
                closeCompletion = completion
            } else {
                completion?(nil, nil)
            }
        }

        let spec = PluginBlockSpec(id: "blk-sole", plugin: "plugin:demo", kind: "notes", title: "Sole", host: "sole-host")
        let ws = manager.makeWorkspace(name: "sole-ws")
        let c = manager.makeController(tabs: [TabItem(layout: TabLayout(root: .pluginBlock(spec), focused: 0, focusedPluginBlock: spec.id, focusedPluginBlockHost: "sole-host"))], frame: nil)
        c.workspaceID = ws.id
        let window = try XCTUnwrap(c.window)

        ext.handle([
            "name": "block_updated",
            "payload": JSON.encode([
                "id": spec.id,
                "plugin": spec.plugin,
                "kind": spec.kind,
                "title": spec.title,
                "has_rendered": true,
                "updated_seq": 2,
            ]),
        ], host: "sole-host")

        XCTAssertFalse(c.windowShouldClose(window))
        XCTAssertNotNil(closeCompletion)

        // Permanent block_closed arrives before the persistence error RPC reply.
        ext.handle([
            "name": "block_closed",
            "payload": JSON.encode([
                "id": spec.id,
                "seq": 6,
            ]),
        ], host: "sole-host")
        XCTAssertFalse(c.isClosed, "block-only tab must stay open while close RPC is pending")
        XCTAssertTrue(c.content.containsPluginBlock(spec.id, host: "sole-host"))

        closeCompletion?(nil, "failed to persist blocks.json")

        XCTAssertFalse(c.isClosed, "block-only tab must remain open when close RPC fails after block_closed")
        XCTAssertTrue(c.content.containsPluginBlock(spec.id, host: "sole-host"))
        let ctrl = try XCTUnwrap(c.content.blockControllers[PluginBlockKey(host: "sole-host", id: spec.id)])
        XCTAssertTrue(ctrl.isUnavailable, "retained placement must be marked unavailable after failed persistence")
    }

    func testAsyncBlockTabCloseRechecksNewlyAddedBusyTerminalPane() throws {
        let ext = Extensions.shared
        let manager = SessionManager.shared
        let savedPerform = ext.performExtCall
        let savedPresent = ext.presentAlert
        let savedWorkspaces = manager.workspaces
        let savedSidebarTabs = manager.config.sidebarTabs
        let savedConfirmClose = manager.config.confirmClose
        let savedAskBusy = manager.askBusyCloseHandlerForTesting
        let savedPanes = manager.panes
        defer {
            for c in manager.liveControllers {
                c.closingWithoutConfirmation = true
                c.window?.close()
            }
            ext.performExtCall = savedPerform
            ext.presentAlert = savedPresent
            ext.disconnected(host: "race-host")
            manager.workspaces = savedWorkspaces
            manager.config.sidebarTabs = savedSidebarTabs
            manager.config.confirmClose = savedConfirmClose
            manager.askBusyCloseHandlerForTesting = savedAskBusy
            manager.panes = savedPanes
        }

        manager.workspaces = []
        manager.config.sidebarTabs = true
        manager.config.confirmClose = true
        ext.presentAlert = { _, _, done in done(.alertFirstButtonReturn) }
        var closeCompletion: ((Any?, String?) -> Void)?
        ext.performExtCall = { method, _, _, _, completion in
            if method == "blocks.close" {
                closeCompletion = completion
            } else {
                completion?(nil, nil)
            }
        }
        var askedBusyIds: [[PaneKey]] = []
        manager.askBusyCloseHandlerForTesting = { busy in
            askedBusyIds.append(busy.map { PaneKey(localHost, $0.id) })
            return false // User cancels close when re-prompted for the newly added busy pane.
        }

        let spec = PluginBlockSpec(id: "blk-race", plugin: "plugin:demo", kind: "notes", title: "Race", host: "race-host")
        let ws = manager.makeWorkspace(name: "race-ws")
        let c = manager.makeController(tabs: [TabItem(layout: TabLayout(root: .pluginBlock(spec), focused: 0, focusedPluginBlock: spec.id, focusedPluginBlockHost: "race-host"))], frame: nil)
        c.workspaceID = ws.id
        let window = try XCTUnwrap(c.window)

        XCTAssertFalse(c.windowShouldClose(window))
        XCTAssertNotNil(closeCompletion)
        XCTAssertTrue(askedBusyIds.isEmpty)

        // Add a busy terminal pane to the same tab while blocks.close is in flight.
        let busyPane = PaneKey(localHost, 999)
        manager.panes[busyPane] = PaneInfo(json: ["id": busyPane.id, "alive": true, "at_prompt": false, "foreground": ["name": "vim"]])
        c.content.splitSurface(
            target: .pluginBlock(PluginBlockKey(host: "race-host", id: spec.id)),
            newNode: .leaf(busyPane),
            direction: .right
        )
        XCTAssertTrue(c.content.paneIds.contains(busyPane))

        closeCompletion?(nil, nil)

        XCTAssertEqual(askedBusyIds, [[busyPane]], "must re-confirm newly added busy terminal pane before closing tab")
        XCTAssertFalse(c.isClosed, "cancelling re-confirmation must keep window open")
        XCTAssertTrue(c.content.paneIds.contains(busyPane), "newly added terminal pane must survive cancelled close")
    }

    func testReopenedBlockDuringPendingTabCloseSurvivesOldCloseSuccess() throws {
        let ext = Extensions.shared
        let manager = SessionManager.shared
        let savedPerform = ext.performExtCall
        let savedPresent = ext.presentAlert
        let savedWorkspaces = manager.workspaces
        let savedSidebarTabs = manager.config.sidebarTabs
        let savedConfirmClose = manager.config.confirmClose
        defer {
            for c in manager.liveControllers {
                c.closingWithoutConfirmation = true
                c.window?.close()
            }
            ext.performExtCall = savedPerform
            ext.presentAlert = savedPresent
            ext.disconnected(host: "reopen-host")
            manager.workspaces = savedWorkspaces
            manager.config.sidebarTabs = savedSidebarTabs
            manager.config.confirmClose = savedConfirmClose
        }

        manager.workspaces = []
        manager.config.sidebarTabs = true
        manager.config.confirmClose = false
        var alertsPresented = 0
        ext.presentAlert = { _, _, done in
            alertsPresented += 1
            done(.alertFirstButtonReturn)
        }
        var closeCompletion: ((Any?, String?) -> Void)?
        ext.performExtCall = { method, _, _, _, completion in
            if method == "blocks.close" {
                closeCompletion = completion
            } else {
                completion?(nil, nil)
            }
        }

        let spec = PluginBlockSpec(id: "blk-reopen", plugin: "plugin:demo", kind: "notes", title: "Original", host: "reopen-host")
        let ws = manager.makeWorkspace(name: "reopen-ws")
        let c = manager.makeController(tabs: [TabItem(layout: TabLayout(root: .pluginBlock(spec), focused: 0, focusedPluginBlock: spec.id, focusedPluginBlockHost: "reopen-host"))], frame: nil)
        c.workspaceID = ws.id
        let key = PluginBlockKey(host: "reopen-host", id: spec.id)

        ext.handle([
            "name": "block_updated",
            "payload": JSON.encode([
                "id": spec.id,
                "plugin": spec.plugin,
                "kind": spec.kind,
                "title": "Original",
                "has_rendered": true,
                "updated_seq": 2,
            ]),
        ], host: "reopen-host")

        var closeResult: Bool?
        manager.closePluginBlocksForTabClose([key]) { ok in
            closeResult = ok
        }
        XCTAssertNotNil(closeCompletion)

        // Permanent block_closed arrives while the tab close RPC is still pending (deferred).
        ext.handle([
            "name": "block_closed",
            "payload": JSON.encode([
                "id": spec.id,
                "seq": 6,
            ]),
        ], host: "reopen-host")
        XCTAssertNil(ext.pluginBlock(id: spec.id, host: "reopen-host"))
        XCTAssertTrue(c.content.containsPluginBlock(spec.id, host: "reopen-host"))

        // Plugin reopens the same explicit block ID with a newer sequence before the old close replies.
        ext.handle([
            "name": "block_updated",
            "payload": JSON.encode([
                "id": spec.id,
                "plugin": spec.plugin,
                "kind": spec.kind,
                "title": "Reopened",
                "has_rendered": true,
                "updated_seq": 7,
                "open": true,
            ]),
        ], host: "reopen-host")
        XCTAssertEqual(ext.pluginBlock(id: spec.id, host: "reopen-host")?.title, "Reopened")
        XCTAssertEqual(ext.pluginBlock(id: spec.id, host: "reopen-host")?.updatedSeq, 7)

        // The old blocks.close RPC now replies with success.
        closeCompletion?(["ok": true], nil)

        XCTAssertEqual(closeResult, false, "superseded tab close must not complete tab teardown")
        XCTAssertEqual(alertsPresented, 0, "superseded tab close must not present an error alert")
        XCTAssertEqual(ext.pluginBlock(id: spec.id, host: "reopen-host")?.updatedSeq, 7, "replacement snapshot must stay cached")
        XCTAssertEqual(ext.pluginBlock(id: spec.id, host: "reopen-host")?.title, "Reopened")
        XCTAssertFalse(c.isClosed, "closing tab must stay open for the reopened block")
        XCTAssertTrue(c.content.containsPluginBlock(spec.id, host: "reopen-host"))
        let ctrl = try XCTUnwrap(c.content.blockControllers[key])
        XCTAssertEqual(ctrl.spec.title, "Reopened")
        XCTAssertFalse(ctrl.isUnavailable, "reopened block placement must remain live")
    }

    func testMultiBlockTabCloseKeepsTabOpenWhenFirstBlockReopensBeforeSecondCompletes() throws {
        let ext = Extensions.shared
        let manager = SessionManager.shared
        let savedPerform = ext.performExtCall
        let savedPresent = ext.presentAlert
        let savedWorkspaces = manager.workspaces
        let savedSidebarTabs = manager.config.sidebarTabs
        let savedConfirmClose = manager.config.confirmClose
        let host = "multi-reopen-host"
        defer {
            for c in manager.liveControllers {
                c.closingWithoutConfirmation = true
                c.window?.close()
            }
            ext.performExtCall = savedPerform
            ext.presentAlert = savedPresent
            ext.disconnected(host: host)
            manager.workspaces = savedWorkspaces
            manager.config.sidebarTabs = savedSidebarTabs
            manager.config.confirmClose = savedConfirmClose
        }

        manager.workspaces = []
        manager.config.sidebarTabs = true
        manager.config.confirmClose = false
        var alertsPresented = 0
        ext.presentAlert = { _, _, done in
            alertsPresented += 1
            done(.alertFirstButtonReturn)
        }
        var closeCompletions: [String: (Any?, String?) -> Void] = [:]
        ext.performExtCall = { method, params, _, _, completion in
            if method == "blocks.close", let dict = params as? [String: Any], let id = dict["id"] as? String, let completion {
                closeCompletions[id] = completion
            } else {
                completion?(nil, nil)
            }
        }

        let specA = PluginBlockSpec(id: "blk-a", plugin: "plugin:demo", kind: "notes", title: "Original A", host: host)
        let specB = PluginBlockSpec(id: "blk-b", plugin: "plugin:demo", kind: "notes", title: "Original B", host: host)
        let keyA = PluginBlockKey(host: host, id: specA.id)
        let keyB = PluginBlockKey(host: host, id: specB.id)
        let ws = manager.makeWorkspace(name: "multi-reopen-ws")
        let layout = TabLayout(
            root: .split(dir: .right, ratio: 0.5, first: .pluginBlock(specA), second: .pluginBlock(specB)),
            focused: 0,
            focusedPluginBlock: specA.id,
            focusedPluginBlockHost: host
        )
        let c = manager.makeController(tabs: [TabItem(layout: layout)], frame: nil)
        c.workspaceID = ws.id

        for (spec, seq) in [(specA, 2), (specB, 3)] {
            ext.handle([
                "name": "block_updated",
                "payload": JSON.encode([
                    "id": spec.id,
                    "plugin": spec.plugin,
                    "kind": spec.kind,
                    "title": spec.title,
                    "has_rendered": true,
                    "updated_seq": seq,
                ]),
            ], host: host)
        }

        var closeResult: Bool?
        manager.closePluginBlocksForTabClose([keyA, keyB]) { ok in
            closeResult = ok
        }
        let closeA = try XCTUnwrap(closeCompletions[specA.id])
        let closeB = try XCTUnwrap(closeCompletions[specB.id])

        // 1. A's close notice and successful reply arrive while B is still pending.
        ext.handle([
            "name": "block_closed",
            "payload": JSON.encode(["id": specA.id, "seq": 6]),
        ], host: host)
        closeA(["ok": true], nil)
        XCTAssertNil(closeResult, "tab close must wait for sibling block B")
        XCTAssertTrue(c.content.containsPluginBlock(specA.id, host: host))
        XCTAssertTrue(c.content.containsPluginBlock(specB.id, host: host))

        // 2. A reopens with the same explicit ID while B's close is still pending.
        ext.handle([
            "name": "block_updated",
            "payload": JSON.encode([
                "id": specA.id,
                "plugin": specA.plugin,
                "kind": specA.kind,
                "title": "Reopened A",
                "has_rendered": true,
                "updated_seq": 7,
                "open": true,
            ]),
        ], host: host)
        XCTAssertEqual(ext.pluginBlock(id: specA.id, host: host)?.title, "Reopened A")
        XCTAssertEqual(ext.pluginBlock(id: specA.id, host: host)?.updatedSeq, 7)

        // 3. B's close notice and successful reply complete the batch.
        ext.handle([
            "name": "block_closed",
            "payload": JSON.encode(["id": specB.id, "seq": 10]),
        ], host: host)
        closeB(["ok": true], nil)

        XCTAssertEqual(closeResult, false, "multi-block tab close must stay open when A reopened")
        XCTAssertEqual(alertsPresented, 0, "superseded tab close must not present an error alert")
        XCTAssertFalse(c.isClosed, "closing tab must stay open for reopened block A")
        XCTAssertTrue(c.content.containsPluginBlock(specA.id, host: host), "reopened block A must stay mounted")
        XCTAssertEqual(ext.pluginBlock(id: specA.id, host: host)?.updatedSeq, 7, "reopened block A snapshot must stay cached")
        XCTAssertEqual(ext.pluginBlock(id: specA.id, host: host)?.title, "Reopened A")
        let ctrlA = try XCTUnwrap(c.content.blockControllers[keyA])
        XCTAssertEqual(ctrlA.spec.title, "Reopened A")
        XCTAssertFalse(ctrlA.isUnavailable, "reopened block A must remain live")
        XCTAssertFalse(c.content.containsPluginBlock(specB.id, host: host), "sibling block B's deferred close must be flushed")
        XCTAssertNil(ext.pluginBlock(id: specB.id, host: host), "sibling block B must remain removed from cache")
    }

    func testReplacementClosedAfterSupersededReplyIsFlushedWhenSiblingCompletes() throws {
        let ext = Extensions.shared
        let manager = SessionManager.shared
        let savedPerform = ext.performExtCall
        let savedPresent = ext.presentAlert
        let savedWorkspaces = manager.workspaces
        let savedSidebarTabs = manager.config.sidebarTabs
        let savedConfirmClose = manager.config.confirmClose
        let host = "superseded-replacement-close-host"
        defer {
            for c in manager.liveControllers {
                c.closingWithoutConfirmation = true
                c.window?.close()
            }
            ext.performExtCall = savedPerform
            ext.presentAlert = savedPresent
            ext.disconnected(host: host)
            manager.workspaces = savedWorkspaces
            manager.config.sidebarTabs = savedSidebarTabs
            manager.config.confirmClose = savedConfirmClose
        }

        manager.workspaces = []
        manager.config.sidebarTabs = true
        manager.config.confirmClose = false
        var alertsPresented = 0
        ext.presentAlert = { _, _, done in
            alertsPresented += 1
            done(.alertFirstButtonReturn)
        }
        var closeCompletions: [String: (Any?, String?) -> Void] = [:]
        ext.performExtCall = { method, params, _, _, completion in
            if method == "blocks.close", let dict = params as? [String: Any], let id = dict["id"] as? String, let completion {
                closeCompletions[id] = completion
            } else {
                completion?(nil, nil)
            }
        }

        let specA = PluginBlockSpec(id: "blk-a", plugin: "plugin:demo", kind: "notes", title: "Original A", host: host)
        let specB = PluginBlockSpec(id: "blk-b", plugin: "plugin:demo", kind: "notes", title: "Original B", host: host)
        let specC = PluginBlockSpec(id: "blk-c", plugin: "plugin:demo", kind: "notes", title: "Survivor C", host: host)
        let keyA = PluginBlockKey(host: host, id: specA.id)
        let keyB = PluginBlockKey(host: host, id: specB.id)
        let ws = manager.makeWorkspace(name: "superseded-replacement-close-ws")
        let layout = TabLayout(
            root: .split(
                dir: .right,
                ratio: 0.5,
                first: .pluginBlock(specA),
                second: .split(dir: .down, ratio: 0.5, first: .pluginBlock(specB), second: .pluginBlock(specC))
            ),
            focused: 0,
            focusedPluginBlock: specA.id,
            focusedPluginBlockHost: host
        )
        let c = manager.makeController(tabs: [TabItem(layout: layout)], frame: nil)
        c.workspaceID = ws.id

        for (spec, seq) in [(specA, 2), (specB, 3), (specC, 4)] {
            ext.handle([
                "name": "block_updated",
                "payload": JSON.encode([
                    "id": spec.id,
                    "plugin": spec.plugin,
                    "kind": spec.kind,
                    "title": spec.title,
                    "has_rendered": true,
                    "updated_seq": seq,
                ]),
            ], host: host)
        }

        // 1. Start closePluginBlocksForTabClose for blocks A and B in one tab.
        var closeResult: Bool?
        manager.closePluginBlocksForTabClose([keyA, keyB]) { ok in
            closeResult = ok
        }
        let closeA = try XCTUnwrap(closeCompletions[specA.id])
        let closeB = try XCTUnwrap(closeCompletions[specB.id])

        // 2. Deliver A's permanent close notice and same-ID reopen notice before A's reply.
        ext.handle([
            "name": "block_closed",
            "payload": JSON.encode(["id": specA.id, "seq": 6]),
        ], host: host)
        ext.handle([
            "name": "block_updated",
            "payload": JSON.encode([
                "id": specA.id,
                "plugin": specA.plugin,
                "kind": specA.kind,
                "title": "Reopened A",
                "has_rendered": true,
                "updated_seq": 7,
                "open": true,
            ]),
        ], host: host)
        XCTAssertEqual(ext.pluginBlock(id: specA.id, host: host)?.title, "Reopened A")

        // 3. Deliver A's old close success reply (.superseded).
        closeA(["ok": true], nil)
        XCTAssertNil(closeResult, "tab close must wait for sibling block B")
        XCTAssertTrue(c.content.containsPluginBlock(specA.id, host: host))

        // 4. Deliver a permanent block_closed notice for A's replacement while B is still pending.
        ext.handle([
            "name": "block_closed",
            "payload": JSON.encode(["id": specA.id, "seq": 8]),
        ], host: host)
        XCTAssertNil(ext.pluginBlock(id: specA.id, host: host))
        XCTAssertTrue(c.content.containsPluginBlock(specA.id, host: host), "close remains deferred until sibling B finishes")

        // 5. Deliver B's permanent close notice and success reply.
        ext.handle([
            "name": "block_closed",
            "payload": JSON.encode(["id": specB.id, "seq": 10]),
        ], host: host)
        closeB(["ok": true], nil)

        XCTAssertEqual(closeResult, false, "superseded original RPC must not report full tab close success")
        XCTAssertEqual(alertsPresented, 0, "superseded tab close must not present an error alert")
        XCTAssertFalse(c.isClosed, "stale superseded close must not tear down the whole tab")
        XCTAssertFalse(c.content.containsPluginBlock(specA.id, host: host), "A's closed replacement placement must be flushed")
        XCTAssertNil(ext.pluginBlock(id: specA.id, host: host), "A's closed replacement must remain removed from cache")
        XCTAssertFalse(c.content.containsPluginBlock(specB.id, host: host), "sibling block B's deferred close must be flushed")
        XCTAssertNil(ext.pluginBlock(id: specB.id, host: host), "sibling block B must remain removed from cache")
        XCTAssertTrue(c.content.containsPluginBlock(specC.id, host: host), "unrelated sibling block C must stay mounted")
    }
}
