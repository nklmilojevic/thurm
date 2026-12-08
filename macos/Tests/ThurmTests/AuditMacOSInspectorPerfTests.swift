import AppKit
import Observation
import os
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

    private func extractAccessibility(from value: Any) -> (labels: [String], traitMasks: [(value: UInt64, mask: UInt64)]) {
        var labels: [String] = []
        var traitMasks: [(UInt64, UInt64)] = []
        var visited = Set<ObjectIdentifier>()

        func collectStrings(_ v: Any, into out: inout [String], depth: Int) {
            guard depth > 0 else { return }
            if let s = v as? String {
                out.append(s)
                return
            }
            let mirror = Mirror(reflecting: v)
            if mirror.displayStyle == .class {
                let oid = ObjectIdentifier(v as AnyObject)
                guard visited.insert(oid).inserted else { return }
            }
            for child in mirror.children {
                collectStrings(child.value, into: &out, depth: depth - 1)
            }
        }

        func rawInt(_ v: Any) -> UInt64? {
            if let n = v as? any BinaryInteger { return UInt64(n) }
            for child in Mirror(reflecting: v).children {
                if child.label == "rawValue", let n = child.value as? any BinaryInteger {
                    return UInt64(n)
                }
            }
            return nil
        }

        func walk(_ v: Any, depth: Int) {
            guard depth > 0 else { return }
            let mirror = Mirror(reflecting: v)
            if mirror.displayStyle == .class {
                let oid = ObjectIdentifier(v as AnyObject)
                guard visited.insert(oid).inserted else { return }
            }
            let byLabel = Dictionary(
                mirror.children.compactMap { c in c.label.map { ($0, c.value) } },
                uniquingKeysWith: { first, _ in first }
            )
            if let key = byLabel["key"], let val = byLabel["value"] {
                let keyType = String(reflecting: type(of: key))
                if keyType.contains("LabelKey") {
                    collectStrings(val, into: &labels, depth: 8)
                    return
                } else if keyType.contains("TraitsKey") {
                    let valByLabel = Dictionary(
                        Mirror(reflecting: val).children.compactMap { c in c.label.map { ($0, c.value) } },
                        uniquingKeysWith: { first, _ in first }
                    )
                    if let tv = valByLabel["value"].flatMap(rawInt),
                       let tm = valByLabel["mask"].flatMap(rawInt) {
                        traitMasks.append((tv, tm))
                    }
                    return
                }
            }
            for child in mirror.children {
                walk(child.value, depth: depth - 1)
            }
        }

        walk(value, depth: 20)
        return (labels, traitMasks)
    }

    // MARK: - 1. DiffFileCard Observation Isolation & Callback Freshness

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

        // Collapsing File A must unmount A, preserve the same mounted DiffContentView instance for B,
        // and avoid re-configuring B.
        state.toggleFileExpanded(fileA.id)
        pumpMainRunLoop(seconds: 0.10)
        host.layoutSubtreeIfNeeded()

        let mountedAfterCollapse = collectSubviews(of: DiffContentView.self, in: host)
        XCTAssertNil(
            mountedAfterCollapse.first(where: { $0.filePath == fileA.path }),
            "Collapsed File A's DiffContentView should be unmounted"
        )
        let mountedB = try XCTUnwrap(
            mountedAfterCollapse.first(where: { $0.filePath == fileB.path }),
            "File B's DiffContentView should remain mounted after collapsing File A"
        )
        XCTAssertTrue(mountedB === viewB, "Collapsing File A must not destroy and recreate File B's DiffContentView")
        XCTAssertEqual(mountedB.configureCallCountForTesting, afterSelectB)
    }

    func testDiffFileCardAndPatchHostUpdateCustomHooksAndCoordinatorOverrideAcrossEqualInputs() throws {
        let pane = PaneKey.local(9405)
        let state = GitDiffInspectorState(focusedPane: pane)
        state.isConnected = { _ in true }
        state.supportsGitDiff = { _ in true }
        state.supportsGitDiffScopes = { _ in true }

        let file = GitDiffFile(
            path: "Sources/HookTarget.swift",
            status: .modified,
            added: 1,
            removed: 1,
            patch: """
            @@ -1,2 +1,2 @@
            -let before = 1
            +let after = 2
            """
        )
        state.fetchDiff = { _, _, completion in
            completion(.success(GitDiff(root: "/tmp/repo", branch: "main", files: [file])))
        }
        state.reloadIfNeeded(paneInfo: makePaneInfo(id: 9405), force: true)

        var firstHandlerCalls = 0
        var secondHandlerCalls = 0
        var hooks1 = GitDiffInspectorHooks()
        hooks1.onTapDiffLine = { _, _, _, _ in firstHandlerCalls += 1 }
        var hooks2 = GitDiffInspectorHooks()
        hooks2.onTapDiffLine = { _, _, _, _ in secondHandlerCalls += 1 }

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 480),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        let host = NSHostingView(rootView: GitDiffInspectorView(state: state, hooks: hooks1))
        host.frame = window.contentView!.bounds
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        pumpMainRunLoop(seconds: 0.10)
        host.layoutSubtreeIfNeeded()

        let contentView = try XCTUnwrap(collectSubviews(of: DiffContentView.self, in: host).first)
        let row = try XCTUnwrap(contentView.document.lines.firstIndex(where: \.isSelectable))
        let tapPoint = NSPoint(
            x: contentView.codeStartX + 12,
            y: DiffContentView.verticalPadding + (CGFloat(row) + 0.5) * contentView.rowHeight
        )
        let winPoint = contentView.convert(tapPoint, to: nil)
        let down1 = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown, location: winPoint, modifierFlags: [], timestamp: 0,
            windowNumber: window.windowNumber, context: nil, eventNumber: 1, clickCount: 1, pressure: 1
        ))
        let up1 = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseUp, location: winPoint, modifierFlags: [], timestamp: 0,
            windowNumber: window.windowNumber, context: nil, eventNumber: 2, clickCount: 1, pressure: 0
        ))
        contentView.mouseDown(with: down1)
        contentView.mouseUp(with: up1)
        XCTAssertEqual(firstHandlerCalls, 1)
        XCTAssertEqual(secondHandlerCalls, 0)

        // Replace custom callback without changing any rendered diff values.
        host.rootView = GitDiffInspectorView(state: state, hooks: hooks2)
        pumpMainRunLoop(seconds: 0.10)
        host.layoutSubtreeIfNeeded()

        contentView.mouseDown(with: down1)
        contentView.mouseUp(with: up1)
        XCTAssertEqual(firstHandlerCalls, 1, "Old custom hook must not fire after hooks replacement")
        XCTAssertEqual(secondHandlerCalls, 1, "Updated custom hook must fire even when display inputs are unchanged")

        // Also verify swapping reviewCoordinatorOverride on the default path routes taps to the new coordinator.
        let coord1 = GitDiffReviewCoordinator()
        let coord2 = GitDiffReviewCoordinator()
        host.rootView = GitDiffInspectorView(state: state, reviewCoordinatorOverride: coord1)
        pumpMainRunLoop(seconds: 0.10)
        host.layoutSubtreeIfNeeded()
        contentView.mouseDown(with: down1)
        contentView.mouseUp(with: up1)
        XCTAssertEqual(coord1.selectedFilePath, file.path)
        XCTAssertNil(coord2.selectedFilePath)

        host.rootView = GitDiffInspectorView(state: state, reviewCoordinatorOverride: coord2)
        pumpMainRunLoop(seconds: 0.10)
        host.layoutSubtreeIfNeeded()
        contentView.mouseDown(with: down1)
        contentView.mouseUp(with: up1)
        XCTAssertEqual(coord2.selectedFilePath, file.path)
    }

    func testDiffReviewCommentTextViewDeferredHeightMeasuresCurrentText() {
        var text = ""
        var measuredHeight: CGFloat = 34
        let chrome = SessionManager.shared.config.chrome

        func makeView() -> DiffReviewCommentTextView {
            DiffReviewCommentTextView(
                text: Binding(get: { text }, set: { text = $0 }),
                measuredHeight: Binding(get: { measuredHeight }, set: { measuredHeight = $0 }),
                focusToken: 0,
                chrome: chrome,
                onSubmit: {},
                onCancel: {}
            )
        }

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 320, height: 200),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        let host = NSHostingView(rootView: makeView())
        host.frame = NSRect(x: 0, y: 0, width: 320, height: 120)
        window.contentView = host
        host.layoutSubtreeIfNeeded()

        // Measure genuine single-line and multiline heights first.
        text = "One line"
        host.rootView = makeView()
        host.layoutSubtreeIfNeeded()
        pumpMainRunLoop(seconds: 0.08)
        let singleLineHeight = measuredHeight

        let multiline = "Line 1\nLine 2\nLine 3\nLine 4\nLine 5"
        text = multiline
        host.rootView = makeView()
        host.layoutSubtreeIfNeeded()
        pumpMainRunLoop(seconds: 0.08)
        let multilineHeight = measuredHeight
        XCTAssertGreaterThan(multilineHeight, singleLineHeight + 20, "Multiline draft must measure taller than single line")

        // Reset back to single line and settle.
        text = "One line"
        host.rootView = makeView()
        host.layoutSubtreeIfNeeded()
        pumpMainRunLoop(seconds: 0.08)
        XCTAssertEqual(measuredHeight, singleLineHeight, accuracy: 0.5)

        // Update to multiline (queues deferred updateHeight()), then immediately reset to single-line
        // BEFORE the main queue runs the deferred callback.
        text = multiline
        host.rootView = makeView()
        host.layoutSubtreeIfNeeded()

        text = "One line"
        host.rootView = makeView()
        host.layoutSubtreeIfNeeded()

        pumpMainRunLoop(seconds: 0.10)
        XCTAssertEqual(
            measuredHeight,
            singleLineHeight,
            accuracy: 0.5,
            "Deferred height update must measure current single-line contents rather than stale multiline height"
        )
    }

    // MARK: - 2. TodoInspectorView Stable Group Keys, Edit Draft Preservation & Highlighting

    func testTodoInspectorStableGroupKeysSurviveFilteringDuplicateTitlesAndLiteralSuffixes() {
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
                TodoGroup(title: "Verify#1", progress: nil, items: [
                    TodoItem(id: 4, text: "Audit literal suffix", status: .pending),
                ]),
                TodoGroup(title: "Ship", progress: nil, items: [
                    TodoItem(id: 5, text: "Open pull request", status: .pending),
                ]),
            ],
            nextID: 6,
            rev: 1,
            updatedAtMs: 1
        )

        let unfiltered = TodoInspectorView.filteredGroups(in: list, query: "")
        XCTAssertEqual(unfiltered.count, 5)
        XCTAssertEqual(
            Set(unfiltered.map(\.id)).count,
            5,
            "Duplicate group titles and literal #1 suffixes must all produce distinct stable IDs"
        )
        let firstVerifyID = unfiltered[1].id
        let secondVerifyID = unfiltered[2].id
        let literalSuffixID = unfiltered[3].id
        let shipID = unfiltered[4].id
        XCTAssertNotEqual(firstVerifyID, secondVerifyID)
        XCTAssertNotEqual(secondVerifyID, literalSuffixID)

        // Filtering down to the last group preserves its unfiltered stable key (not positional offset 0).
        let shipFiltered = TodoInspectorView.filteredGroups(in: list, query: "pull")
        XCTAssertEqual(shipFiltered.count, 1)
        XCTAssertEqual(shipFiltered[0].id, shipID)
        XCTAssertFalse(shipFiltered[0].matches[5, default: []].isEmpty)

        // Filtering down to the second duplicate-titled group preserves its disambiguated key.
        let secondVerifyFiltered = TodoInspectorView.filteredGroups(in: list, query: "deploy")
        XCTAssertEqual(secondVerifyFiltered.count, 1)
        XCTAssertEqual(secondVerifyFiltered[0].id, secondVerifyID)
        XCTAssertNotEqual(secondVerifyFiltered[0].id, firstVerifyID)
        XCTAssertNotEqual(secondVerifyFiltered[0].id, literalSuffixID)

        // Filtering down to the literal "Verify#1" group preserves its distinct key.
        let literalFiltered = TodoInspectorView.filteredGroups(in: list, query: "literal")
        XCTAssertEqual(literalFiltered.count, 1)
        XCTAssertEqual(literalFiltered[0].id, literalSuffixID)
    }

    func testTodoEditSessionPreservesUnfinishedDraftAcrossRowDisappearanceWithoutInvalidatingChecklist() {
        let session = TodoEditSession()
        let item = TodoItem(id: 42, text: "Original text", status: .pending)
        let listA = TodoListKey.pane(9406)
        let listB = TodoListKey.pane(9407)

        let sessionChanges = OSAllocatedUnfairLock(initialState: 0)
        let draftChanges = OSAllocatedUnfairLock(initialState: 0)

        withObservationTracking {
            _ = session.activeTarget
        } onChange: {
            sessionChanges.withLock { $0 += 1 }
        }
        withObservationTracking {
            _ = session.draftBox.text
        } onChange: {
            draftChanges.withLock { $0 += 1 }
        }

        session.beginEditing(host: localHost, list: listA, item: item)
        XCTAssertTrue(session.isEditing(host: localHost, list: listA, itemID: 42))
        XCTAssertFalse(session.isEditing(host: localHost, list: listB, itemID: 42))
        XCTAssertEqual(session.draftBox.text, "Original text")
        XCTAssertEqual(sessionChanges.withLock { $0 }, 1)
        XCTAssertEqual(draftChanges.withLock { $0 }, 1)

        // Typing keystrokes mutates only draftBox without invalidating TodoEditSession observers.
        let baselineSessionChanges = sessionChanges.withLock { $0 }
        let baselineDraftChanges = draftChanges.withLock { $0 }
        withObservationTracking {
            _ = session.activeTarget
        } onChange: {
            sessionChanges.withLock { $0 += 1 }
        }
        withObservationTracking {
            _ = session.draftBox.text
        } onChange: {
            draftChanges.withLock { $0 += 1 }
        }
        session.draftBox.text = "Unfinished edit draft"
        XCTAssertEqual(sessionChanges.withLock { $0 }, baselineSessionChanges, "Draft keystrokes must not invalidate checklist observers")
        XCTAssertGreaterThan(draftChanges.withLock { $0 }, baselineDraftChanges)

        // Simulate collapsing/reopening the group or filtering the row out and back in:
        // creating a fresh TodoItemRow for the same item reads the preserved draft from session.draftBox.
        let chrome = SessionManager.shared.config.chrome
        let rowView = TodoItemRow(
            item: item,
            matchedIndices: [],
            isEditing: session.isEditing(host: localHost, list: listA, itemID: item.id),
            editDraftBox: session.draftBox,
            chrome: chrome,
            onToggle: {},
            onSetActive: {},
            onDelete: {},
            onBeginEdit: {},
            onCommitEdit: { _ in },
            onCancelEdit: {}
        )
        let host = NSHostingView(rootView: rowView)
        host.frame = NSRect(x: 0, y: 0, width: 320, height: 60)
        host.layoutSubtreeIfNeeded()
        pumpMainRunLoop(seconds: 0.05)

        XCTAssertEqual(
            session.draftBox.text,
            "Unfinished edit draft",
            "Re-mounting an editing TodoItemRow after collapse/filter must preserve the unfinished draft"
        )

        // Ending edit discards active target and draft.
        session.endEditing()
        XCTAssertFalse(session.isEditing(host: localHost, list: listA, itemID: 42))
        XCTAssertEqual(session.draftBox.text, "")
    }

    func testTodoItemRowHighlightedAttributedTextAndHostRendering() {
        let chrome = SessionManager.shared.config.chrome
        let text = "Build check"
        let matched: Set<Int> = [0, 1, 5]
        let attributed = TodoItemRow.highlightedAttributedText(
            text,
            matched: matched,
            done: true,
            active: false,
            chrome: chrome
        )
        XCTAssertEqual(String(attributed.characters), text)

        let expectedMatchColor = Color(nsColor: chrome.info)
        let expectedBaseColor = Color(nsColor: chrome.contentTertiary)
        let expectedMatchFont = Font.system(size: 12.5, weight: .bold)
        let expectedBaseFont = Font.system(size: 12.5, weight: .regular)

        var idx = 0
        var cursor = attributed.startIndex
        while cursor < attributed.endIndex {
            let next = attributed.characters.index(after: cursor)
            let slice = attributed[cursor..<next]
            let color = slice[AttributeScopes.SwiftUIAttributes.ForegroundColorAttribute.self]
            let font = slice[AttributeScopes.SwiftUIAttributes.FontAttribute.self]
            let strike = slice[AttributeScopes.SwiftUIAttributes.StrikethroughStyleAttribute.self]
            if matched.contains(idx) {
                XCTAssertEqual(color, expectedMatchColor, "Matched character at index \(idx) must use accent color")
                XCTAssertEqual(font, expectedMatchFont, "Matched character at index \(idx) must use bold font")
            } else {
                XCTAssertEqual(color, expectedBaseColor, "Unmatched character at index \(idx) must use base color")
                XCTAssertEqual(font, expectedBaseFont, "Unmatched character at index \(idx) must use base font")
            }
            XCTAssertNotNil(strike, "Done task character at index \(idx) must keep strikethrough style")
            cursor = next
            idx += 1
        }
        XCTAssertEqual(idx, text.count)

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

        let gitEmissions = OSAllocatedUnfairLock(initialState: 0)
        let chromeEmissions = OSAllocatedUnfairLock(initialState: 0)
        func armGitTracking() {
            withObservationTracking {
                _ = controller.state.focusedGitSummary
            } onChange: {
                gitEmissions.withLock { $0 += 1 }
            }
        }
        func armChromeTracking() {
            withObservationTracking {
                _ = controller.state.chrome
            } onChange: {
                chromeEmissions.withLock { $0 += 1 }
            }
        }
        armGitTracking()
        armChromeTracking()

        // Unrelated pane update must NOT emit focusedGitSummary.
        let updatedB = makePaneInfo(id: 9411, git: GitInfo(root: "/repo-b", branch: "feat", added: 99, removed: 0))
        SessionManager.shared.panes[paneB] = updatedB
        AgentStreamStore.shared.notePaneInfoUpdated(updatedB)
        XCTAssertEqual(gitEmissions.withLock { $0 }, 0)
        XCTAssertEqual(controller.state.focusedGitSummary, gitA1)

        // Focused pane update emits once with the updated git summary.
        let updatedA = makePaneInfo(id: 9410, git: gitA2)
        SessionManager.shared.panes[paneA] = updatedA
        AgentStreamStore.shared.notePaneInfoUpdated(updatedA)
        XCTAssertEqual(gitEmissions.withLock { $0 }, 1)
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
        XCTAssertEqual(chromeEmissions.withLock { $0 }, 1)
        armChromeTracking()
        TodoStore.shared.bumpTheme()
        XCTAssertEqual(controller.state.chrome.isDark, altConfig.theme.isDark)
        XCTAssertEqual(chromeEmissions.withLock { $0 }, 1, "Back-to-back theme ticks for the same theme should publish chrome once")

        // Teardown detaches BOTH pane and theme subscriptions so subsequent ticks no longer mutate state.
        controller.teardown()
        let postTeardownGit = GitInfo(root: "/repo-b", branch: "feat", added: 555, removed: 0)
        let postTeardownInfo = makePaneInfo(id: 9411, git: postTeardownGit)
        SessionManager.shared.panes[paneB] = postTeardownInfo
        AgentStreamStore.shared.notePaneInfoUpdated(postTeardownInfo)
        XCTAssertNotEqual(controller.state.focusedGitSummary, postTeardownGit)

        SessionManager.shared.config = savedConfig
        AgentStreamStore.shared.bumpThemeRevision()
        TodoStore.shared.bumpTheme()
        XCTAssertEqual(chromeEmissions.withLock { $0 }, 1, "Theme subscriptions must stay detached after teardown")
        XCTAssertEqual(controller.state.chrome.isDark, altConfig.theme.isDark)
    }

    func testInspectorModeBarAccessibilityModifiersAndModeSwitching() {
        let store = PluginWidgetStore()
        let pane = PaneKey.local(9412)
        let savedPane = SessionManager.shared.panes[pane]
        defer {
            if let savedPane { SessionManager.shared.panes[pane] = savedPane }
            else { SessionManager.shared.panes.removeValue(forKey: pane) }
        }
        SessionManager.shared.panes[pane] = makePaneInfo(
            id: 9412,
            git: GitInfo(root: "/repo", branch: "main", added: 3, removed: 1)
        )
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

        // Derive the exact SwiftUI bitmask for .isSelected so assertions reject unrelated traits.
        let selectedRef = extractAccessibility(from: EmptyView().accessibilityAddTraits(.isSelected))
        let headerRef = extractAccessibility(from: EmptyView().accessibilityAddTraits(.isHeader))
        let selectedBit = selectedRef.traitMasks.first?.value ?? 0
        XCTAssertNotEqual(selectedBit, 0)
        XCTAssertNotEqual(selectedBit, headerRef.traitMasks.first?.value ?? 0)

        func hasSelectedTrait(_ value: Any) -> Bool {
            extractAccessibility(from: value).traitMasks.contains { ($0.value & selectedBit) == selectedBit }
        }

        let modeBar = InspectorModeBar(
            state: controller.state,
            todoStore: TodoStore.shared,
            widgetStore: store,
            chrome: controller.state.chrome,
            onClose: {}
        )

        // Inspect actual AccessibilityProperties attached to InspectorCloseButton (distinct from .help).
        let closeA11y = extractAccessibility(from: modeBar.closeButton.renderBody(isHovered: false))
        XCTAssertEqual(
            closeA11y.labels,
            ["Hide Inspector"],
            "InspectorCloseButton must attach exact 'Hide Inspector' accessibilityLabel"
        )

        let diffSelectedView = modeBar.modeSegment(.diff, allowTruncation: false).renderBody(isHovered: false)
        let tasksUnselectedView = modeBar.modeSegment(.tasks, allowTruncation: false).renderBody(isHovered: false)
        XCTAssertEqual(extractAccessibility(from: diffSelectedView).labels, ["Diff, uncommitted changes"])
        XCTAssertTrue(hasSelectedTrait(diffSelectedView), "Selected Diff segment must carry .isSelected trait")
        XCTAssertEqual(extractAccessibility(from: tasksUnselectedView).labels, ["Tasks"])
        XCTAssertFalse(hasSelectedTrait(tasksUnselectedView), "Unselected Tasks segment must not carry .isSelected trait")

        // Switch mode to .tasks and confirm .isSelected moves from Diff to Tasks.
        controller.mode = .tasks
        controller.view.layoutSubtreeIfNeeded()
        let diffAfterSwitch = modeBar.modeSegment(.diff, allowTruncation: false).renderBody(isHovered: false)
        let tasksAfterSwitch = modeBar.modeSegment(.tasks, allowTruncation: false).renderBody(isHovered: false)
        XCTAssertFalse(hasSelectedTrait(diffAfterSwitch), "Deselected Diff segment must drop .isSelected trait")
        XCTAssertTrue(hasSelectedTrait(tasksAfterSwitch), "Newly selected Tasks segment must carry .isSelected trait")

        controller.mode = .plugin(plugin: "p1", panelId: "one")
        controller.view.layoutSubtreeIfNeeded()
        let pluginSelected = modeBar.modeSegment(.plugin(plugin: "p1", panelId: "one"), allowTruncation: false).renderBody(isHovered: false)
        XCTAssertEqual(extractAccessibility(from: pluginSelected).labels, ["Alpha"])
        XCTAssertTrue(hasSelectedTrait(pluginSelected), "Selected plugin segment must carry .isSelected trait")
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

        // Canonically equivalent Unicode link paths (composed vs decomposed é) must key by UTF-8 bytes
        // so each preserves its exact destination URL.
        let composedMD = "[Menu](https://example.com/caf\u{00E9})"
        let decomposedMD = "[Menu](https://example.com/cafe\u{0301})"
        let composedBlocks = PluginWidgetMarkdown.cachedIdentifiedBlocks(for: composedMD)
        let decomposedBlocks = PluginWidgetMarkdown.cachedIdentifiedBlocks(for: decomposedMD)
        let expectedComposed = PluginWidgetMarkdown.parse(composedMD)
        let expectedDecomposed = PluginWidgetMarkdown.parse(decomposedMD)
        XCTAssertEqual(composedBlocks.map(\.block), expectedComposed)
        XCTAssertEqual(decomposedBlocks.map(\.block), expectedDecomposed)
        XCTAssertNotEqual(
            composedBlocks.map(\.block),
            decomposedBlocks.map(\.block),
            "Composed and decomposed Unicode URLs must not collide in the Markdown cache"
        )

        // Markdown block IDs stay unique even when literal text contains occurrence-like suffixes.
        let suffixBlocks = PluginWidgetMarkdown.identify(PluginWidgetMarkdown.parse("- x\n- x\n- x#1"))
        XCTAssertEqual(suffixBlocks.count, 3)
        XCTAssertEqual(Set(suffixBlocks.map(\.id)).count, 3, "Literal #1 suffix must not collide with duplicate block IDs")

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

        // Stable node & list item identities survive prepending new siblings, preserve row identity,
        // and keep occurrence numbers separate from literal content suffixes.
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

        // Prepending a row alongside existing rows with distinct buttons preserves existing row IDs.
        let rowA: PluginWidgetNode = .row(children: [
            .button(id: "btn-a", label: "A", icon: nil, style: .secondary, disabled: false, action: nil),
        ])
        let rowB: PluginWidgetNode = .row(children: [
            .button(id: "btn-b", label: "B", icon: nil, style: .secondary, disabled: false, action: nil),
        ])
        let rowNew: PluginWidgetNode = .row(children: [
            .button(id: "btn-new", label: "New", icon: nil, style: .primary, disabled: false, action: nil),
        ])
        let originalRowIDs = PluginWidgetIdentity.stableNodes([rowA, rowB]).map(\.id)
        let prependedRowIDs = Array(PluginWidgetIdentity.stableNodes([rowNew, rowA, rowB]).dropFirst().map(\.id))
        XCTAssertEqual(originalRowIDs, prependedRowIDs, "Prepending a row must preserve existing row identities")

        // Updating live status text beside a stable progress ring or button must NOT change the enclosing row ID.
        let overviewReady: PluginWidgetNode = .row(children: [
            .progress(value: 1, max: 4, label: "Overview", sublabel: "25%", style: .ring, tone: .accent),
            .text(text: "Workspace ready", tone: .neutral, style: .caption, multiline: false),
            .button(id: "refresh", label: "Refresh", icon: nil, style: .secondary, disabled: false, action: nil),
        ])
        let overviewWorking: PluginWidgetNode = .row(children: [
            .progress(value: 2, max: 4, label: "Overview", sublabel: "50%", style: .ring, tone: .accent),
            .text(text: "Agent actively working", tone: .accent, style: .caption, multiline: false),
            .button(id: "refresh", label: "Refresh", icon: nil, style: .secondary, disabled: false, action: nil),
        ])
        XCTAssertEqual(
            PluginWidgetIdentity.stableNodes([overviewReady]).map(\.id),
            PluginWidgetIdentity.stableNodes([overviewWorking]).map(\.id),
            "Live status text changes beside stable controls must preserve the enclosing row identity"
        )

        // Sibling nodes and list items with literal "#1" suffixes never collide with duplicate disambiguators.
        let suffixTextNodes: [PluginWidgetNode] = [
            .text(text: "Build", tone: .neutral, style: .body, multiline: false),
            .text(text: "Build", tone: .neutral, style: .body, multiline: false),
            .text(text: "Build#1", tone: .neutral, style: .body, multiline: false),
        ]
        XCTAssertEqual(Set(PluginWidgetIdentity.stableNodes(suffixTextNodes).map(\.id)).count, 3)

        let itemsA = [
            PluginListItem(id: "job-1", title: "Build", badge: "1/2"),
            PluginListItem(title: "Build"),
            PluginListItem(title: "Build"),
            PluginListItem(title: "Build#1"),
            PluginListItem(title: "a|b", subtitle: ""),
            PluginListItem(title: "a", subtitle: "b"),
        ]
        let itemsB = [
            PluginListItem(id: "job-0", title: "Prep"),
            PluginListItem(id: "job-1", title: "Build", badge: "2/2"),
        ]
        let stableA = PluginWidgetIdentity.stableListItems(itemsA)
        let stableB = PluginWidgetIdentity.stableListItems(itemsB)
        XCTAssertEqual(stableA[0].id, stableB[1].id, "Explicit PluginListItem.id must remain stable when prepending items")
        XCTAssertEqual(Set(stableA.map(\.id)).count, itemsA.count, "Duplicate titles, literal suffixes, and delimiter chars must stay unique")
    }
}
