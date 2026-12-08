import AppKit
import Combine
import SwiftUI
import XCTest
@testable import Thurm

@MainActor
final class AuditMacOSInspectorPerfTests: XCTestCase {
    private func makePaneInfo(id: UInt64, git: GitInfo? = nil, cwd: String = "/tmp/repo") -> PaneInfo {
        var payload: [String: Any] = [
            "id": id,
            "title": "pane-\(id)",
            "alive": true,
            "password_input": false,
            "at_prompt": true,
            "restored": false,
            "cwd": cwd,
        ]
        if let git {
            payload["git"] = [
                "root": git.root,
                "branch": git.branch,
                "added": git.added,
                "removed": git.removed,
            ]
        }
        return PaneInfo(json: payload, host: localHost)!
    }

    private func collectSubviews<T: NSView>(of type: T.Type, in root: NSView) -> [T] {
        var result: [T] = []
        if let match = root as? T {
            result.append(match)
        }
        for sub in root.subviews {
            result.append(contentsOf: collectSubviews(of: type, in: sub))
        }
        return result
    }

    private func pumpMainRunLoop(seconds: TimeInterval = 0.08) {
        RunLoop.main.run(until: Date().addingTimeInterval(seconds))
    }

    // MARK: - 1. DiffFileCard Observation Isolation

    func testDiffFileCardEliminatesObservedObjectFanOutAcrossUnrelatedExpandedFiles() throws {
        let pane = PaneKey.local(9401)
        let state = GitDiffInspectorState(focusedPane: pane)
        state.isConnected = { _ in true }
        state.supportsGitDiff = { _ in true }
        state.supportsGitDiffScopes = { _ in true }

        let fileA = GitDiffFile(
            path: "Sources/FileA.swift",
            status: .modified,
            added: 2,
            removed: 1,
            patch: """
            @@ -1,3 +1,4 @@
             let keep = 1
            -let oldA = 2
            +let newA = 3
            +let extraA = 4
            """
        )
        let fileB = GitDiffFile(
            path: "Sources/FileB.swift",
            status: .modified,
            added: 1,
            removed: 1,
            patch: """
            @@ -1,2 +1,2 @@
            -let oldB = 10
            +let newB = 20
            """
        )
        let diff = GitDiff(root: "/tmp/repo", branch: "main", files: [fileA, fileB])
        state.fetchDiff = { _, _, completion in
            completion(.success(diff))
        }
        state.reloadIfNeeded(paneInfo: makePaneInfo(id: 9401), force: true)
        XCTAssertEqual(state.expandedFiles, Set([fileA.id, fileB.id]))

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 760),
            styleMask: [.titled, .resizable],
            backing: .buffered,
            defer: false
        )
        let host = NSHostingView(rootView: GitDiffInspectorView(state: state))
        host.frame = window.contentView!.bounds
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        pumpMainRunLoop(seconds: 0.12)
        host.layoutSubtreeIfNeeded()

        let contentViews = collectSubviews(of: DiffContentView.self, in: host)
        guard let viewA = contentViews.first(where: { $0.filePath == fileA.path }),
              let viewB = contentViews.first(where: { $0.filePath == fileB.path }) else {
            XCTFail("Expected both expanded DiffContentViews to be mounted; found \(contentViews.compactMap(\.filePath))")
            return
        }

        let baselineA = viewA.configureCallCountForTesting
        let baselineB = viewB.configureCallCountForTesting
        XCTAssertGreaterThan(baselineA, 0)
        XCTAssertGreaterThan(baselineB, 0)

        // Select a line in File A: File A must update, while unrelated File B must NOT re-configure.
        let selectableA = try XCTUnwrap(viewA.document.lines.firstIndex(where: \.isSelectable))
        let selectableA2 = try XCTUnwrap(viewA.document.lines.lastIndex(where: \.isSelectable))
        // Prime initial selection so DiffComposerHostSection is mounted and ScrollView height is steady.
        state.reviewCoordinator.tapLine(file: fileA, lines: viewA.document.lines, index: selectableA, extendRange: false)
        pumpMainRunLoop(seconds: 0.10)
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(viewA.selectedLineIndices, selectableA...selectableA)
        XCTAssertNil(viewB.selectedLineIndices)

        // Now change selection in File A: File A must update, while unrelated File B must NOT re-configure.
        let afterTap1A = viewA.configureCallCountForTesting
        let afterTap1B = viewB.configureCallCountForTesting
        state.reviewCoordinator.tapLine(file: fileA, lines: viewA.document.lines, index: selectableA2, extendRange: true)
        pumpMainRunLoop(seconds: 0.10)
        host.layoutSubtreeIfNeeded()

        XCTAssertEqual(viewA.selectedLineIndices, selectableA...selectableA2)
        XCTAssertGreaterThan(viewA.configureCallCountForTesting, afterTap1A, "Selected file must receive selection update")
        XCTAssertNil(viewB.selectedLineIndices)
        XCTAssertEqual(
            viewB.configureCallCountForTesting,
            afterTap1B,
            "Updating line selection in File A must not fan out MacVirtualizedDiffView.updateNSView to unrelated File B"
        )

        // Mutating unrelated inspector state (status notice / action error) must not re-configure either diff view.
        let afterSelectA = viewA.configureCallCountForTesting
        let afterSelectB = viewB.configureCallCountForTesting
        state.statusNotice = "Copied"
        state.reviewCoordinator.actionError = "Transient warning"
        pumpMainRunLoop(seconds: 0.10)
        host.layoutSubtreeIfNeeded()

        XCTAssertEqual(viewA.configureCallCountForTesting, afterSelectA)
        XCTAssertEqual(viewB.configureCallCountForTesting, afterSelectB)

        // Collapsing File A must not re-configure still-expanded File B.
        state.toggleFileExpanded(fileA.id)
        pumpMainRunLoop(seconds: 0.10)
        host.layoutSubtreeIfNeeded()

        XCTAssertEqual(viewB.configureCallCountForTesting, afterSelectB)
    }

    // MARK: - 2. TodoInspectorView Stable Group Keys & AttributedString Highlighting

    func testTodoInspectorStableGroupKeysSurviveFilteringAndDuplicateTitles() {
        let list = TodoList(
            list: .pane(9402),
            groups: [
                TodoGroup(title: "Build", progress: nil, items: [
                    TodoItem(id: 1, text: "Compile daemon", status: .done),
                ]),
                TodoGroup(title: "Verify", progress: nil, items: [
                    TodoItem(id: 2, text: "Run unit tests", status: .pending),
                ]),
                TodoGroup(title: "Verify", progress: nil, items: [
                    TodoItem(id: 3, text: "Check staging deploy", status: .active),
                ]),
                TodoGroup(title: "Ship", progress: nil, items: [
                    TodoItem(id: 4, text: "Open pull request", status: .pending),
                ]),
            ],
            nextID: 5,
            rev: 1,
            updatedAtMs: 1
        )

        let unfiltered = TodoInspectorView.filteredGroups(in: list, query: "")
        XCTAssertEqual(unfiltered.count, 4)
        XCTAssertEqual(Set(unfiltered.map(\.id)).count, 4, "Duplicate group titles must produce distinct stable IDs")
        let firstVerifyID = unfiltered[1].id
        let secondVerifyID = unfiltered[2].id
        let shipID = unfiltered[3].id
        XCTAssertNotEqual(firstVerifyID, secondVerifyID)

        // Filtering down to the last group preserves its unfiltered stable key (not positional offset 0).
        let shipFiltered = TodoInspectorView.filteredGroups(in: list, query: "pull")
        XCTAssertEqual(shipFiltered.count, 1)
        XCTAssertEqual(shipFiltered[0].id, shipID)
        XCTAssertFalse(shipFiltered[0].matches[4, default: []].isEmpty)

        // Filtering down to the second duplicate-titled group preserves its disambiguated key.
        let secondVerifyFiltered = TodoInspectorView.filteredGroups(in: list, query: "deploy")
        XCTAssertEqual(secondVerifyFiltered.count, 1)
        XCTAssertEqual(secondVerifyFiltered[0].id, secondVerifyID)
        XCTAssertNotEqual(secondVerifyFiltered[0].id, firstVerifyID)
    }

    func testTodoItemRowHighlightedAttributedTextAndHostRendering() {
        let chrome = SessionManager.shared.config.chrome
        let matched: Set<Int> = [0, 1, 5]
        let attributed = TodoItemRow.highlightedAttributedText(
            "Build check",
            matched: matched,
            done: true,
            active: false,
            chrome: chrome
        )
        XCTAssertEqual(String(attributed.characters), "Build check")
        XCTAssertGreaterThan(attributed.runs.count, 1, "Matched and unmatched runs should produce distinct attributes")
        for run in attributed.runs {
            XCTAssertNotNil(run[AttributeScopes.SwiftUIAttributes.StrikethroughStyleAttribute.self])
        }

        let todoController = TodoInspectorController(focusedPane: .local(9403))
        todoController.loadViewIfNeeded()
        let hostChild = todoController.children.first as? NSHostingController<TodoInspectorView>
        XCTAssertEqual(hostChild?.sizingOptions, [])
    }

    // MARK: - 3. InspectorController Sizing, Consolidated State Sync & ModeBar A11y

    func testInspectorControllerSizingOptionsAndConsolidatedStateSync() {
        let paneA = PaneKey.local(9410)
        let paneB = PaneKey.local(9411)
        let savedA = SessionManager.shared.panes[paneA]
        let savedB = SessionManager.shared.panes[paneB]
        let savedConfig = SessionManager.shared.config
        defer {
            if let savedA { SessionManager.shared.panes[paneA] = savedA }
            else { SessionManager.shared.panes.removeValue(forKey: paneA) }
            if let savedB { SessionManager.shared.panes[paneB] = savedB }
            else { SessionManager.shared.panes.removeValue(forKey: paneB) }
            SessionManager.shared.config = savedConfig
        }

        let gitA1 = GitInfo(root: "/repo-a", branch: "main", added: 1, removed: 0)
        let gitA2 = GitInfo(root: "/repo-a", branch: "main", added: 4, removed: 2)
        let gitB = GitInfo(root: "/repo-b", branch: "feat", added: 7, removed: 1)

        SessionManager.shared.panes[paneA] = makePaneInfo(id: 9410, git: gitA1)
        SessionManager.shared.panes[paneB] = makePaneInfo(id: 9411, git: gitB)

        let controller = InspectorController(focusedPane: paneA, mode: .tasks)
        controller.loadViewIfNeeded()
        XCTAssertEqual(controller.hostingControllerForTesting?.sizingOptions, [])
        XCTAssertEqual(controller.state.focusedGitSummary, gitA1)

        var gitEmissions = 0
        var chromeEmissions = 0
        var cancellables: Set<AnyCancellable> = []
        controller.state.$focusedGitSummary.dropFirst().sink { _ in gitEmissions += 1 }.store(in: &cancellables)
        controller.state.$chrome.dropFirst().sink { _ in chromeEmissions += 1 }.store(in: &cancellables)

        // Unrelated pane update must NOT emit focusedGitSummary.
        let updatedB = makePaneInfo(id: 9411, git: GitInfo(root: "/repo-b", branch: "feat", added: 99, removed: 0))
        SessionManager.shared.panes[paneB] = updatedB
        AgentStreamStore.shared.notePaneInfoUpdated(updatedB)
        XCTAssertEqual(gitEmissions, 0)
        XCTAssertEqual(controller.state.focusedGitSummary, gitA1)

        // Focused pane update emits once with the updated git summary.
        let updatedA = makePaneInfo(id: 9410, git: gitA2)
        SessionManager.shared.panes[paneA] = updatedA
        AgentStreamStore.shared.notePaneInfoUpdated(updatedA)
        XCTAssertEqual(gitEmissions, 1)
        XCTAssertEqual(controller.state.focusedGitSummary, gitA2)

        // Switching focus updates focusedGitSummary immediately from controller state.
        controller.updateFocus(paneB)
        XCTAssertEqual(controller.state.focusedGitSummary, updatedB.git)

        // Theme reload firing both AgentStreamStore and TodoStore theme ticks deduplicates into a single chrome publish.
        let altConfig = AppConfig()
        altConfig.theme = Theme(
            name: savedConfig.theme.isDark ? "audit-light" : "audit-dark",
            foreground: savedConfig.theme.isDark ? 0x1E222A : 0xE6EDF5,
            background: savedConfig.theme.isDark ? 0xF5F6F8 : 0x101318,
            cursor: 0x4A88E8,
            cursorText: savedConfig.theme.isDark ? 0xFFFFFF : 0x0E1116,
            selectionForeground: savedConfig.theme.isDark ? 0x1E222A : 0xE6EDF5,
            selectionBackground: 0x4A88E8,
            palette: savedConfig.theme.palette
        )
        SessionManager.shared.config = altConfig
        AgentStreamStore.shared.bumpThemeRevision()
        TodoStore.shared.bumpTheme()
        XCTAssertEqual(controller.state.chrome.isDark, altConfig.theme.isDark)
        XCTAssertEqual(chromeEmissions, 1, "Back-to-back theme ticks for the same theme should publish chrome once")

        // Teardown detaches subscriptions so subsequent pane/theme ticks no longer mutate state.
        controller.teardown()
        let postTeardownGit = GitInfo(root: "/repo-b", branch: "feat", added: 555, removed: 0)
        let postTeardownInfo = makePaneInfo(id: 9411, git: postTeardownGit)
        SessionManager.shared.panes[paneB] = postTeardownInfo
        AgentStreamStore.shared.notePaneInfoUpdated(postTeardownInfo)
        XCTAssertNotEqual(controller.state.focusedGitSummary, postTeardownGit)
    }

    func testInspectorModeBarAccessibilitySemanticsAndMultiModeHosting() {
        XCTAssertEqual(InspectorModeSegmentButton.closeButtonAccessibilityLabel, "Hide Inspector")
        XCTAssertEqual(InspectorModeSegmentButton.accessibilityTraits(selected: true), .isSelected)
        XCTAssertEqual(InspectorModeSegmentButton.accessibilityTraits(selected: false), [])
        XCTAssertEqual(
            InspectorModeSegmentButton.accessibilityLabel(
                labelText: "Tasks",
                todoSummary: TodoSummary(done: 2, active: 1, total: 5, progress: 0.5, activeText: "Work"),
                hasDirtyDiff: false
            ),
            "Tasks, 2 of 5 done"
        )
        XCTAssertEqual(
            InspectorModeSegmentButton.accessibilityLabel(labelText: "Diff", todoSummary: nil, hasDirtyDiff: true),
            "Diff, uncommitted changes"
        )
        XCTAssertEqual(
            InspectorModeSegmentButton.accessibilityLabel(labelText: "Diff", todoSummary: nil, hasDirtyDiff: false),
            "Diff"
        )

        // Verify InspectorController hosts cleanly across Tasks, Diff, and scrollable (>3) plugin modes.
        let store = PluginWidgetStore()
        let pane = PaneKey.local(9412)
        store.applySnapshot(
            PluginWidgetsSnapshot(
                badges: [],
                panels: [
                    PluginPanelInfo(plugin: "p1", id: "one", pane: 9412, title: "Alpha", icon: "sparkles", order: 0, nodes: [], updatedSeq: 1),
                    PluginPanelInfo(plugin: "p2", id: "two", pane: 9412, title: "Beta", icon: "flame", order: 1, nodes: [], updatedSeq: 1),
                ],
                seq: 1
            ),
            for: localHost
        )
        let controller = InspectorController(focusedPane: pane, mode: .diff, widgetStore: store)
        controller.setVisible(true)
        controller.loadViewIfNeeded()
        controller.view.frame = NSRect(x: 0, y: 0, width: 360, height: 500)
        controller.view.layoutSubtreeIfNeeded()
        pumpMainRunLoop(seconds: 0.08)
        XCTAssertEqual(controller.state.availableModes().count, 4)

        controller.mode = .plugin(plugin: "p1", panelId: "one")
        controller.view.layoutSubtreeIfNeeded()
        controller.mode = .tasks
        controller.view.layoutSubtreeIfNeeded()
        controller.teardown()
    }

    // MARK: - 4. PluginWidgetViews Perf, Pre-parsed Markdown, Stable IDs & Concrete Body

    func testPluginWidgetViewsConcreteBodyPreParsedMarkdownAndStableIdentities() {
        // Top-level WidgetNodeView.Body must not erase every leaf node into AnyView.
        let bodyTypeName = String(describing: WidgetNodeView.Body.self)
        XCTAssertFalse(
            bodyTypeName.hasPrefix("AnyView"),
            "WidgetNodeView.Body should be a concrete View type, got \(bodyTypeName)"
        )

        // Pre-parsed markdown caches identical input across repeated view builds.
        PluginWidgetMarkdown.resetCacheForTesting()
        let md = "# Status\n- **Build** green\n- [Logs](https://example.com/logs)"
        let chrome = SessionManager.shared.config.chrome
        let panel = PluginPanelInfo(
            plugin: "plugin:ci",
            id: "ci",
            pane: 1,
            title: "CI",
            icon: "checkmark.circle",
            order: 0,
            nodes: [
                .markdown(text: md),
                .progress(value: 3, max: 10, label: "Jobs", sublabel: "3/10", style: .bar, tone: .accent),
                .section(title: "Checks", children: [
                    .row(children: [
                        .text(text: "Lint", tone: .success, style: .caption, multiline: false),
                        .button(id: "rerun", label: "Rerun", icon: "arrow.clockwise", style: .secondary, disabled: false, action: nil),
                    ]),
                ]),
                .list(title: "Steps", items: [
                    PluginListItem(id: "s1", title: "Compile", badge: "ok", tone: .success),
                    PluginListItem(id: "s2", title: "Test", badge: "running", tone: .accent),
                ], emptyText: nil),
            ],
            updatedSeq: 1
        )

        let host1 = NSHostingView(rootView: PluginPanelView(panel: panel, pane: .local(1), chrome: chrome, onTriggerButton: { _, _ in }))
        host1.frame = NSRect(x: 0, y: 0, width: 320, height: 480)
        host1.layoutSubtreeIfNeeded()
        XCTAssertEqual(PluginWidgetMarkdown.cacheMissParseCountForTesting, 1)
        XCTAssertGreaterThan(host1.fittingSize.height, 0)

        let host2 = NSHostingView(rootView: PluginPanelView(panel: panel, pane: .local(1), chrome: chrome, onTriggerButton: { _, _ in }))
        host2.frame = NSRect(x: 0, y: 0, width: 320, height: 480)
        host2.layoutSubtreeIfNeeded()
        XCTAssertEqual(
            PluginWidgetMarkdown.cacheMissParseCountForTesting,
            1,
            "Re-rendering unchanged plugin markdown must hit the pre-parsed cache instead of re-parsing"
        )

        // Markdown cache stays bounded and deduplicates oversized inputs after sanitization.
        let oversizedA = String(repeating: "x", count: PluginWidgetBounds.maxMarkdownBytes + 128) + "A"
        let oversizedB = String(repeating: "x", count: PluginWidgetBounds.maxMarkdownBytes + 128) + "B"
        _ = PluginWidgetMarkdown.cachedIdentifiedBlocks(for: oversizedA)
        let missesAfterA = PluginWidgetMarkdown.cacheMissParseCountForTesting
        _ = PluginWidgetMarkdown.cachedIdentifiedBlocks(for: oversizedB)
        XCTAssertEqual(
            PluginWidgetMarkdown.cacheMissParseCountForTesting,
            missesAfterA,
            "Oversized markdown that sanitizes identically must hit the bounded sanitized cache"
        )
        for i in 0..<80 {
            _ = PluginWidgetMarkdown.cachedIdentifiedBlocks(for: "Entry \(i)")
        }
        XCTAssertLessThanOrEqual(PluginWidgetMarkdown.cacheEntryCountForTesting, 64)

        // Stable node & list item identities survive prepending new siblings and disambiguate duplicates.
        let baseNodes: [PluginWidgetNode] = [
            .keyValue(key: "Branch", value: "main", tone: .neutral, monospace: true),
            .progress(value: 1, max: 4, label: "Upload", sublabel: "25%", style: .bar, tone: .accent),
            .button(id: "retry", label: "Retry", icon: nil, style: .primary, disabled: false, action: nil),
        ]
        let prependedNodes: [PluginWidgetNode] = [
            .text(text: "Banner", tone: .warning, style: .caption, multiline: false),
        ] + [
            .keyValue(key: "Branch", value: "feat", tone: .neutral, monospace: true),
            .progress(value: 3, max: 4, label: "Upload", sublabel: "75%", style: .bar, tone: .accent),
            .button(id: "retry", label: "Retrying…", icon: nil, style: .primary, disabled: true, action: nil),
        ]
        let baseIDs = PluginWidgetIdentity.stableNodes(baseNodes).map(\.id)
        let prependedIDs = Array(PluginWidgetIdentity.stableNodes(prependedNodes).dropFirst().map(\.id))
        XCTAssertEqual(baseIDs, prependedIDs, "Prepending a sibling or updating live values must preserve node IDs")

        let itemsA = [
            PluginListItem(id: "job-1", title: "Build", badge: "1/2"),
            PluginListItem(title: "Dup"),
            PluginListItem(title: "Dup"),
        ]
        let itemsB = [
            PluginListItem(id: "job-0", title: "Prep"),
            PluginListItem(id: "job-1", title: "Build", badge: "2/2"),
        ]
        let stableA = PluginWidgetIdentity.stableListItems(itemsA)
        let stableB = PluginWidgetIdentity.stableListItems(itemsB)
        XCTAssertEqual(stableA[0].id, stableB[1].id, "Explicit PluginListItem.id must remain stable when prepending items")
        XCTAssertNotEqual(stableA[1].id, stableA[2].id, "Duplicate unnamed items must receive distinct disambiguated IDs")
    }
}
