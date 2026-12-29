import AppKit
import Metal
import XCTest
@testable import Thurm

@MainActor
final class PaneHeaderBadgesTests: XCTestCase {
    private let testHost: HostId = "test-host-pane-header-badges"

    private func requireMetal() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        _ = try XCTUnwrap(MetalContext.shared, "Metal pipeline initialization failed")
    }

    private func makePaneInfo(
        host: HostId,
        id: UInt64,
        git: GitInfo? = nil
    ) -> PaneInfo {
        var payload: [String: Any] = [
            "id": id,
            "title": "Pane \(id)",
            "alive": true,
            "password_input": false,
            "at_prompt": true,
            "restored": false,
        ]
        if let git {
            payload["git"] = [
                "root": git.root,
                "branch": git.branch,
                "added": git.added,
                "removed": git.removed,
            ]
        }
        return PaneInfo(json: payload, host: host)!
    }

    private func makeTodoList(
        paneID: UInt64,
        done: Int,
        active: Int,
        pending: Int,
        activeText: String? = nil,
        rev: UInt64 = 1
    ) -> TodoList {
        var items: [TodoItem] = []
        var nextID: UInt64 = 1
        for i in 0..<done {
            items.append(TodoItem(id: nextID, text: "Done \(i)", status: .done))
            nextID += 1
        }
        for i in 0..<active {
            let text = (i == 0 ? activeText : nil) ?? "Active \(i)"
            items.append(TodoItem(id: nextID, text: text, status: .active))
            nextID += 1
        }
        for i in 0..<pending {
            items.append(TodoItem(id: nextID, text: "Pending \(i)", status: .pending))
            nextID += 1
        }
        return TodoList(
            list: .pane(paneID),
            groups: [TodoGroup(title: "Plan", progress: nil, items: items)],
            nextID: nextID,
            rev: rev,
            updatedAtMs: 1_700_000_000_000
        )
    }

    private func assertColorsMatch(
        _ actual: NSColor?,
        _ expected: NSColor,
        accuracy: CGFloat = 0.02,
        file: StaticString = #filePath,
        line: UInt = #line
    ) {
        guard let actualRGB = actual?.usingColorSpace(.sRGB),
              let expectedRGB = expected.usingColorSpace(.sRGB) else {
            XCTFail("Expected sRGB-convertible colors, got \(String(describing: actual)) vs \(expected)", file: file, line: line)
            return
        }
        XCTAssertEqual(actualRGB.redComponent, expectedRGB.redComponent, accuracy: accuracy, file: file, line: line)
        XCTAssertEqual(actualRGB.greenComponent, expectedRGB.greenComponent, accuracy: accuracy, file: file, line: line)
        XCTAssertEqual(actualRGB.blueComponent, expectedRGB.blueComponent, accuracy: accuracy, file: file, line: line)
        XCTAssertEqual(actualRGB.alphaComponent, expectedRGB.alphaComponent, accuracy: accuracy, file: file, line: line)
    }

    func testFramelessAtRestAndHoverOnlyBackdropAlignedWithHeaderButton() throws {
        let prevPanes = SessionManager.shared.panes
        let prevConfig = SessionManager.shared.config
        defer {
            TodoStore.shared.clearHost(testHost)
            SessionManager.shared.panes = prevPanes
            SessionManager.shared.config = prevConfig
        }

        let pane = PaneKey(testHost, 101)
        SessionManager.shared.panes[pane] = makePaneInfo(
            host: testHost,
            id: 101,
            git: GitInfo(root: "/tmp/repo", branch: "main", added: 12, removed: 3)
        )
        TodoStore.shared.applyUpdatedList(
            makeTodoList(paneID: 101, done: 360, active: 2, pending: 6, activeText: "Polish badges"),
            host: testHost
        )

        let header = PaneHeader(pane: pane)
        header.frame = NSRect(x: 0, y: 0, width: 480, height: PaneHeader.height)
        header.update(focused: true)
        header.layoutSubtreeIfNeeded()

        XCTAssertTrue(header.isTodoBadgeVisibleForTesting)
        XCTAssertTrue(header.isDiffBadgeVisibleForTesting)

        let todoBackdrop = header.todoBadgeBackdropLayerForTesting
        let diffBackdrop = header.diffBadgeBackdropLayerForTesting
        XCTAssertNil(todoBackdrop.backgroundColor)
        XCTAssertNil(diffBackdrop.backgroundColor)

        let expectedBackdropFrame = try XCTUnwrap(header.visibleHeaderButtonBackdropFrameInHeaderForTesting)
        XCTAssertEqual(expectedBackdropFrame.minY, 4, accuracy: 0.5)
        XCTAssertEqual(expectedBackdropFrame.height, 22, accuracy: 0.5)

        header.setTodoBadgeHoveringForTesting(true)
        XCTAssertNotNil(todoBackdrop.backgroundColor)
        XCTAssertEqual(todoBackdrop.cornerRadius, 5, accuracy: 0.1)
        XCTAssertEqual(todoBackdrop.frame.height, 22, accuracy: 0.5)
        let todoBackdropInHeader = header.convert(todoBackdrop.frame, from: header.todoBadgeViewForTesting)
        XCTAssertEqual(todoBackdropInHeader.minY, expectedBackdropFrame.minY, accuracy: 0.5)
        XCTAssertEqual(todoBackdropInHeader.height, expectedBackdropFrame.height, accuracy: 0.5)
        header.setTodoBadgeHoveringForTesting(false)
        XCTAssertNil(todoBackdrop.backgroundColor)

        header.setDiffBadgeHoveringForTesting(true)
        XCTAssertNotNil(diffBackdrop.backgroundColor)
        XCTAssertEqual(diffBackdrop.cornerRadius, 5, accuracy: 0.1)
        XCTAssertEqual(diffBackdrop.frame.height, 22, accuracy: 0.5)
        let diffBackdropInHeader = header.convert(diffBackdrop.frame, from: header.diffBadgeViewForTesting)
        XCTAssertEqual(diffBackdropInHeader.minY, expectedBackdropFrame.minY, accuracy: 0.5)
        XCTAssertEqual(diffBackdropInHeader.height, expectedBackdropFrame.height, accuracy: 0.5)
        header.setDiffBadgeHoveringForTesting(false)
        XCTAssertNil(diffBackdrop.backgroundColor)

        // Full 30pt header height around each badge routes hits to the badge button, not PaneHeader.
        let todoFrame = header.convert(header.todoBadgeViewForTesting.bounds, from: header.todoBadgeViewForTesting)
        XCTAssertEqual(todoFrame.height, PaneHeader.height, accuracy: 0.5)
        XCTAssertTrue(header.hitTest(NSPoint(x: todoFrame.midX, y: todoFrame.minY + 1)) === header.todoBadgeViewForTesting)

        let diffFrame = header.convert(header.diffBadgeViewForTesting.bounds, from: header.diffBadgeViewForTesting)
        XCTAssertEqual(diffFrame.height, PaneHeader.height, accuracy: 0.5)
        XCTAssertTrue(header.hitTest(NSPoint(x: diffFrame.midX, y: diffFrame.minY + 1)) === header.diffBadgeViewForTesting)
    }

    func testRealAutoLayoutInsetsNoSpacePaddingAndMonospacedTypography() throws {
        let prevPanes = SessionManager.shared.panes
        let prevConfig = SessionManager.shared.config
        defer {
            TodoStore.shared.clearHost(testHost)
            SessionManager.shared.panes = prevPanes
            SessionManager.shared.config = prevConfig
        }

        let pane = PaneKey(testHost, 102)
        SessionManager.shared.panes[pane] = makePaneInfo(
            host: testHost,
            id: 102,
            git: GitInfo(root: "/tmp/repo", branch: "feat/badges", added: 12, removed: 3)
        )
        TodoStore.shared.applyUpdatedList(
            makeTodoList(paneID: 102, done: 360, active: 1, pending: 7),
            host: testHost
        )

        let header = PaneHeader(pane: pane)
        header.frame = NSRect(x: 0, y: 0, width: 520, height: PaneHeader.height)
        header.update(focused: true)
        header.layoutSubtreeIfNeeded()

        XCTAssertEqual(header.todoBadgeTextForTesting, "360/368")
        XCTAssertEqual(header.diffBadgeTextForTesting, "+12/-3")

        let todoInsets = try XCTUnwrap(header.todoBadgeInsetsForTesting)
        XCTAssertEqual(todoInsets.leading, 6, accuracy: 0.5)
        XCTAssertEqual(todoInsets.iconLabelGap, 4, accuracy: 0.5)
        XCTAssertEqual(todoInsets.trailing, 6, accuracy: 0.5)

        let diffInsets = try XCTUnwrap(header.diffBadgeInsetsForTesting)
        XCTAssertEqual(diffInsets.leading, 6, accuracy: 0.5)
        XCTAssertEqual(diffInsets.iconLabelGap, 4, accuracy: 0.5)
        XCTAssertEqual(diffInsets.trailing, 6, accuracy: 0.5)

        let expectedFont = NSFont.monospacedDigitSystemFont(ofSize: 11, weight: .medium)
        XCTAssertEqual(header.todoBadgeLabelFontForTesting, expectedFont)
        XCTAssertEqual(header.diffBadgeLabelFontForTesting, expectedFont)

        // Added-only and removed-only diff variants also omit space padding.
        SessionManager.shared.panes[pane] = makePaneInfo(
            host: testHost,
            id: 102,
            git: GitInfo(root: "/tmp/repo", branch: "main", added: 5, removed: 0)
        )
        header.update(focused: true)
        XCTAssertEqual(header.diffBadgeTextForTesting, "+5")

        SessionManager.shared.panes[pane] = makePaneInfo(
            host: testHost,
            id: 102,
            git: GitInfo(root: "/tmp/repo", branch: "main", added: 0, removed: 4)
        )
        header.update(focused: true)
        XCTAssertEqual(header.diffBadgeTextForTesting, "-4")
    }

    func testCollapseThresholdBrowserHidingAndHoverResetOnHide() {
        let prevPanes = SessionManager.shared.panes
        let prevConfig = SessionManager.shared.config
        defer {
            TodoStore.shared.clearHost(testHost)
            SessionManager.shared.panes = prevPanes
            SessionManager.shared.config = prevConfig
        }

        let pane = PaneKey(testHost, 103)
        SessionManager.shared.panes[pane] = makePaneInfo(
            host: testHost,
            id: 103,
            git: GitInfo(root: "/tmp/repo", branch: "main", added: 7, removed: 2)
        )
        TodoStore.shared.applyUpdatedList(
            makeTodoList(paneID: 103, done: 1, active: 1, pending: 0),
            host: testHost
        )

        let header = PaneHeader(pane: pane)
        header.frame = NSRect(x: 0, y: 0, width: PaneHeader.minDiffBadgeHeaderWidth - 1, height: PaneHeader.height)
        header.update(focused: true)
        header.layoutSubtreeIfNeeded()
        XCTAssertFalse(header.isDiffBadgeVisibleForTesting)
        XCTAssertTrue(header.isTodoBadgeVisibleForTesting)

        header.frame = NSRect(x: 0, y: 0, width: PaneHeader.minDiffBadgeHeaderWidth, height: PaneHeader.height)
        header.layoutSubtreeIfNeeded()
        XCTAssertTrue(header.isDiffBadgeVisibleForTesting)

        // Hovering then shrinking below threshold resets hover state cleanly.
        header.frame = NSRect(x: 0, y: 0, width: 400, height: PaneHeader.height)
        header.layoutSubtreeIfNeeded()
        header.setDiffBadgeHoveringForTesting(true)
        XCTAssertNotNil(header.diffBadgeBackdropLayerForTesting.backgroundColor)

        header.frame = NSRect(x: 0, y: 0, width: 300, height: PaneHeader.height)
        header.layoutSubtreeIfNeeded()
        XCTAssertFalse(header.isDiffBadgeVisibleForTesting)
        XCTAssertNil(header.diffBadgeBackdropLayerForTesting.backgroundColor)

        header.frame = NSRect(x: 0, y: 0, width: 400, height: PaneHeader.height)
        header.layoutSubtreeIfNeeded()
        XCTAssertTrue(header.isDiffBadgeVisibleForTesting)
        XCTAssertNil(header.diffBadgeBackdropLayerForTesting.backgroundColor)

        let browserHeader = PaneHeader(surface: .browser("b-1"))
        browserHeader.frame = NSRect(x: 0, y: 0, width: 480, height: PaneHeader.height)
        browserHeader.update(focused: true)
        browserHeader.layoutSubtreeIfNeeded()
        XCTAssertFalse(browserHeader.isDiffBadgeVisibleForTesting)
        XCTAssertFalse(browserHeader.isTodoBadgeVisibleForTesting)
    }

    func testTooltipsAccessibilityLabelsAndSemanticColoring() throws {
        let prevPanes = SessionManager.shared.panes
        let prevConfig = SessionManager.shared.config
        defer {
            TodoStore.shared.clearHost(testHost)
            SessionManager.shared.panes = prevPanes
            SessionManager.shared.config = prevConfig
        }

        let cfg = SessionManager.shared.config
        let fg = colorFromRGB(cfg.theme.foreground)

        let pane = PaneKey(testHost, 104)
        SessionManager.shared.panes[pane] = makePaneInfo(
            host: testHost,
            id: 104,
            git: GitInfo(root: "/tmp/repo", branch: "feat/ux", added: 12, removed: 3)
        )

        // 1. Active todo item -> checklist + info semantic tint.
        TodoStore.shared.applyUpdatedList(
            makeTodoList(paneID: 104, done: 1, active: 1, pending: 1, activeText: "Ship fix", rev: 1),
            host: testHost
        )
        let header = PaneHeader(pane: pane)
        header.frame = NSRect(x: 0, y: 0, width: 520, height: PaneHeader.height)
        header.update(focused: true)
        header.layoutSubtreeIfNeeded()

        XCTAssertEqual(header.diffBadgeToolTipForTesting, "Git diff on feat/ux: +12 -3 (⌥⌘G)")
        XCTAssertEqual(header.diffBadgeAccessibilityLabelForTesting, "Git diff: +12, -3")
        XCTAssertEqual(header.todoBadgeToolTipForTesting, "Active: Ship fix (1/3)")
        XCTAssertEqual(header.todoBadgeAccessibilityLabelForTesting, "Tasks: 1 of 3, active: Ship fix")
        XCTAssertEqual(header.todoBadgeSymbolNameForTesting, "checklist")
        assertColorsMatch(header.todoBadgeIconTintForTesting, cfg.chrome.info.withAlphaComponent(0.88))

        // Verify diff semantic colors at rest vs hover.
        let restDiffAttr = try XCTUnwrap(header.diffBadgeAttributedTextForTesting)
        let restAddedColor = restDiffAttr.attribute(.foregroundColor, at: 0, effectiveRange: nil) as? NSColor
        let restRemovedColor = restDiffAttr.attribute(.foregroundColor, at: restDiffAttr.length - 1, effectiveRange: nil) as? NSColor
        assertColorsMatch(restAddedColor, cfg.chrome.success.withAlphaComponent(0.88))
        assertColorsMatch(restRemovedColor, cfg.chrome.danger.withAlphaComponent(0.88))

        header.setDiffBadgeHoveringForTesting(true)
        let hoverDiffAttr = try XCTUnwrap(header.diffBadgeAttributedTextForTesting)
        let hoverAddedColor = hoverDiffAttr.attribute(.foregroundColor, at: 0, effectiveRange: nil) as? NSColor
        let hoverRemovedColor = hoverDiffAttr.attribute(.foregroundColor, at: hoverDiffAttr.length - 1, effectiveRange: nil) as? NSColor
        assertColorsMatch(hoverAddedColor, cfg.chrome.success.withAlphaComponent(1.0))
        assertColorsMatch(hoverRemovedColor, cfg.chrome.danger.withAlphaComponent(1.0))
        header.setDiffBadgeHoveringForTesting(false)

        // 2. Pending-only todo items -> checklist + neutral fg tint (no activeText in tooltip).
        TodoStore.shared.applyUpdatedList(
            makeTodoList(paneID: 104, done: 1, active: 0, pending: 2, rev: 2),
            host: testHost
        )
        header.update(focused: true)
        XCTAssertEqual(header.todoBadgeToolTipForTesting, "Todo checklist (1/3)")
        XCTAssertEqual(header.todoBadgeAccessibilityLabelForTesting, "Tasks: 1 of 3")
        XCTAssertEqual(header.todoBadgeSymbolNameForTesting, "checklist")
        assertColorsMatch(header.todoBadgeIconTintForTesting, fg.withAlphaComponent(0.60))

        header.setTodoBadgeHoveringForTesting(true)
        assertColorsMatch(header.todoBadgeIconTintForTesting, fg.withAlphaComponent(0.95))
        header.setTodoBadgeHoveringForTesting(false)

        // 3. All-done todo items -> checkmark.circle.fill + success semantic tint.
        TodoStore.shared.applyUpdatedList(
            makeTodoList(paneID: 104, done: 3, active: 0, pending: 0, rev: 3),
            host: testHost
        )
        header.update(focused: true)
        XCTAssertEqual(header.todoBadgeSymbolNameForTesting, "checkmark.circle.fill")
        assertColorsMatch(header.todoBadgeIconTintForTesting, cfg.chrome.success.withAlphaComponent(0.88))

        header.setTodoBadgeHoveringForTesting(true)
        assertColorsMatch(header.todoBadgeIconTintForTesting, cfg.chrome.success.withAlphaComponent(1.0))
        header.setTodoBadgeHoveringForTesting(false)
    }

    func testClickActionsOpenAndToggleDiffAndTodoInspectors() throws {
        try requireMetal()
        _ = NSApplication.shared

        let prevPanes = SessionManager.shared.panes
        let prevConfig = SessionManager.shared.config
        defer {
            TodoStore.shared.clearHost(testHost)
            SessionManager.shared.panes = prevPanes
            SessionManager.shared.config = prevConfig
        }

        SessionManager.shared.config.paneHeaders = .always

        let p1 = PaneKey(testHost, 201)
        let p2 = PaneKey(testHost, 202)
        SessionManager.shared.panes[p1] = makePaneInfo(
            host: testHost,
            id: 201,
            git: GitInfo(root: "/tmp/repo", branch: "main", added: 8, removed: 2)
        )
        SessionManager.shared.panes[p2] = makePaneInfo(host: testHost, id: 202)
        TodoStore.shared.applyUpdatedList(
            makeTodoList(paneID: 201, done: 2, active: 1, pending: 1, activeText: "Verify inspector"),
            host: testHost
        )

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        let wc = SessionManager.shared.makeController(
            tabs: [tab],
            selectedIndex: 0,
            frame: NSRect(x: 0, y: 0, width: 1100, height: 640)
        )
        defer {
            wc.keySequenceController.teardown()
            tab.content.detachAll()
            wc.close()
        }
        wc.window?.makeKeyAndOrderFront(nil)
        tab.content.layoutPanes()
        wc.window?.layoutIfNeeded()

        let header = try XCTUnwrap(tab.content.headerForTesting(p1))
        header.update(focused: true)
        header.layoutSubtreeIfNeeded()
        XCTAssertTrue(header.isDiffBadgeVisibleForTesting)
        XCTAssertTrue(header.isTodoBadgeVisibleForTesting)
        XCTAssertFalse(wc.isInspectorOpen)

        header.clickDiffBadgeForTesting()
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.inspectorMode, .diff)

        header.clickDiffBadgeForTesting()
        XCTAssertFalse(wc.isInspectorOpen)

        header.clickTodoBadgeForTesting()
        XCTAssertTrue(wc.isInspectorOpen)
        XCTAssertEqual(wc.inspectorMode, .tasks)

        header.clickTodoBadgeForTesting()
        XCTAssertFalse(wc.isInspectorOpen)
    }

    func testPluginBadgesNeverOverlapTodoOrDiffButtonsAcrossSplitWidths() throws {
        let prevPanes = SessionManager.shared.panes
        let prevConfig = SessionManager.shared.config
        defer {
            TodoStore.shared.clearHost(testHost)
            SessionManager.shared.panes = prevPanes
            SessionManager.shared.config = prevConfig
        }

        let pane = PaneKey(testHost, 105)
        SessionManager.shared.panes[pane] = makePaneInfo(
            host: testHost,
            id: 105,
            git: GitInfo(root: "/tmp/repo", branch: "feat/polish", added: 12, removed: 3)
        )
        TodoStore.shared.applyUpdatedList(
            makeTodoList(paneID: 105, done: 1, active: 1, pending: 1, activeText: "Verify layout"),
            host: testHost
        )

        let store = PluginWidgetStore()
        store.applySnapshot(
            PluginWidgetsSnapshot(
                badges: [
                    PluginBadgeInfo(
                        plugin: "plugin:workspace-pulse",
                        id: "git-dirty",
                        pane: 105,
                        text: "main (+2)",
                        icon: "git-branch",
                        tone: .accent,
                        tooltip: "2 uncommitted changes",
                        target: .both,
                        order: 10,
                        updatedSeq: 1
                    ),
                    PluginBadgeInfo(
                        plugin: "plugin:workspace-pulse",
                        id: "extra-stat",
                        pane: 105,
                        text: "3 ahead",
                        icon: "arrow.up.right",
                        tone: .neutral,
                        tooltip: nil,
                        target: .header,
                        order: 20,
                        updatedSeq: 1
                    ),
                ],
                panels: [],
                seq: 1
            ),
            for: testHost
        )

        let header = PaneHeader(pane: pane)
        header.widgetStore = store
        header.update(focused: true)

        // Wide header fits plugin badge, diff badge, and todo badge cleanly without overlap,
        // and uses borderless header chip styling matching frameless HeaderBadgeButtons.
        header.frame = NSRect(x: 0, y: 0, width: 620, height: PaneHeader.height)
        header.layoutSubtreeIfNeeded()
        XCTAssertFalse(header.isPluginBadgesHiddenForTesting)
        XCTAssertEqual(header.visiblePluginBadgeTextsForTesting, ["main (+2)", "3 ahead"])
        for pill in header.pluginBadgePillViewsForTesting {
            XCTAssertEqual(pill.borderWidthForTesting, 0, accuracy: 0.01)
            XCTAssertEqual(pill.cornerRadiusForTesting, 5, accuracy: 0.01)
        }

        // Sweep across realistic split-pane widths including narrow <320pt splits:
        // pluginBadgeStack and its visible pills must never overlap todoButton or diffButton,
        // and no visible pill may squeeze below a legible width ("ma...").
        for width in [620, 520, 440, 380, 340, 319, 280, 220] as [CGFloat] {
            header.frame = NSRect(x: 0, y: 0, width: width, height: PaneHeader.height)
            header.layoutSubtreeIfNeeded()

            let todoFrame = header.convert(header.todoBadgeViewForTesting.bounds, from: header.todoBadgeViewForTesting)
            let badgeStackView = header.pluginBadgeStackViewForTesting
            let pluginStackFrame = header.convert(badgeStackView.bounds, from: badgeStackView)

            XCTAssertLessThanOrEqual(
                pluginStackFrame.maxX,
                todoFrame.minX + 0.01,
                "pluginBadgeStack overlapped todoButton at width \(width)"
            )
            if header.isDiffBadgeVisibleForTesting {
                let diffFrame = header.convert(header.diffBadgeViewForTesting.bounds, from: header.diffBadgeViewForTesting)
                XCTAssertLessThanOrEqual(
                    pluginStackFrame.maxX,
                    diffFrame.minX + 0.01,
                    "pluginBadgeStack overlapped diffButton at width \(width)"
                )
            }
            if !header.isPluginBadgesHiddenForTesting {
                for pill in header.pluginBadgePillViewsForTesting where !pill.isHidden {
                    let pillInHeader = header.convert(pill.bounds, from: pill)
                    XCTAssertLessThanOrEqual(
                        pillInHeader.maxX,
                        pluginStackFrame.maxX + 0.5,
                        "pill overflowed pluginBadgeStack at width \(width)"
                    )
                    XCTAssertLessThanOrEqual(
                        pillInHeader.maxX,
                        todoFrame.minX + 0.01,
                        "pill overlapped todoButton at width \(width)"
                    )
                    XCTAssertGreaterThanOrEqual(
                        pillInHeader.width,
                        PaneHeader.minPluginBadgeWidth - 0.5,
                        "pill squeezed below legible minimum width at width \(width)"
                    )
                }
            }
        }

        // Very narrow split hides plugin badges gracefully rather than squeezing or overlapping.
        header.frame = NSRect(x: 0, y: 0, width: 280, height: PaneHeader.height)
        header.layoutSubtreeIfNeeded()
        XCTAssertTrue(header.isPluginBadgesHiddenForTesting)
        XCTAssertTrue(header.visiblePluginBadgeTextsForTesting.isEmpty)
        XCTAssertTrue(header.isTodoBadgeVisibleForTesting)
    }
}
