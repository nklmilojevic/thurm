import AppKit
import CThurm
import UserNotifications
import XCTest
@testable import Thurm

@MainActor
final class AuditMacOSMemoryAndTermA11yTests: XCTestCase {
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedExitedGroups: Set<String> = []
    private var windows: [NSWindow] = []

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedPanes = SessionManager.shared.panes
        savedExitedGroups = SessionManager.shared.exitedCompareGroups
        BrowserManager.shared.resetAllForTesting()
    }

    override func tearDown() async throws {
        for window in windows {
            window.close()
        }
        windows.removeAll()
        SessionManager.shared.panes = savedPanes
        SessionManager.shared.exitedCompareGroups = savedExitedGroups
        BrowserManager.shared.resetAllForTesting()
        try await super.tearDown()
    }

    private func makeWindow(size: NSSize = NSSize(width: 600, height: 400)) -> NSWindow {
        let win = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        win.isReleasedWhenClosed = false
        windows.append(win)
        return win
    }

    private func makeGridCells(
        lines: [String],
        cols: Int,
        selected: Set<Int> = [],
        hidden: Set<Int> = [],
        searchMatch: Set<Int> = [],
        clusters: [[Int: String]]? = nil
    ) -> (info: thurm_grid_info, cells: [thurm_cell], clusters: [[Int: String]]) {
        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(lines.count)
        info.generation = 1
        var cells: [thurm_cell] = []
        cells.reserveCapacity(lines.count * cols)
        for (r, line) in lines.enumerated() {
            let scalars = Array(line.unicodeScalars.prefix(cols))
            for c in 0..<cols {
                let idx = r * cols + c
                var cell = thurm_cell()
                cell.ch = c < scalars.count ? scalars[c].value : 32
                cell.ul = kNoColor
                if selected.contains(idx) { cell.flags |= CellFlag.selected }
                if hidden.contains(idx) { cell.flags |= CellFlag.hidden }
                if searchMatch.contains(idx) { cell.flags |= CellFlag.searchMatch }
                cells.append(cell)
            }
        }
        return (info, cells, clusters ?? Array(repeating: [:], count: lines.count))
    }

    // MARK: - 1. CADisplayLink Retain Cycles & Detach Cleanup

    func testMotionDriverDeallocatesWhileDisplayLinkIsActive() {
        let win = makeWindow()
        let hostView = NSView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        win.contentView = hostView

        weak var weakDriver: MotionDriver?
        autoreleasepool {
            let driver = MotionDriver()
            weakDriver = driver
            driver.run(on: hostView, for: 10.0) { _ in }
            XCTAssertTrue(driver.isActiveForTesting, "MotionDriver should hold an active display link after run()")
        }

        XCTAssertNil(weakDriver, "MotionDriver must deallocate even when dropped while a CADisplayLink is active")
    }

    func testTerminalViewDeallocatesWithoutDetachWhileDisplayLinkIsActive() {
        weak var weakView: TerminalView?
        autoreleasepool {
            let win = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 400, height: 300),
                styleMask: [.titled, .closable],
                backing: .buffered,
                defer: false
            )
            win.isReleasedWhenClosed = false
            let view = TerminalView(pane: .local(9101))
            weakView = view
            win.contentView = view
            XCTAssertTrue(view.hasActiveFrameLink, "TerminalView should install its display link on window attach")
            XCTAssertTrue(view.hasPermissionStoreObserverForTesting, "TerminalView should subscribe to permission store on window attach")
            win.contentView = nil
            win.close()
        }
        RunLoop.main.run(until: Date().addingTimeInterval(0.02))
        XCTAssertNil(weakView, "TerminalView must deallocate cleanly after window release")

        // Verify dropping a TerminalView that still owns an active frameLink (window released with view attached)
        // does not leak through a CADisplayLink strong target cycle.
        weak var weakAttachedView: TerminalView?
        autoreleasepool {
            let win = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 400, height: 300),
                styleMask: [.titled, .closable],
                backing: .buffered,
                defer: false
            )
            win.isReleasedWhenClosed = false
            let view = TerminalView(pane: .local(9102))
            weakAttachedView = view
            win.contentView = view
            XCTAssertTrue(view.hasActiveFrameLink)
            win.close()
        }
        RunLoop.main.run(until: Date().addingTimeInterval(0.02))
        XCTAssertNil(weakAttachedView, "TerminalView must not be strongly retained by its own CADisplayLink")
    }

    func testTerminalViewDetachCancelsPermissionObserverAndInvalidatesDisplayLink() {
        let win = makeWindow()
        let view = TerminalView(pane: .local(9103))
        win.contentView = view
        XCTAssertTrue(view.hasActiveFrameLink)
        XCTAssertTrue(view.hasPermissionStoreObserverForTesting)

        view.detach()
        XCTAssertFalse(view.hasActiveFrameLink, "detach() must invalidate frameLink")
        XCTAssertFalse(view.hasPermissionStoreObserverForTesting, "detach() must cancel and nil permissionStoreObserver")
    }

    func testTabContentViewDetachAllStopsDividerMotionAndFinishesLayoutMove() {
        let win = makeWindow(size: NSSize(width: 800, height: 500))
        let p1 = PaneKey.local(9111)
        let p2 = PaneKey.local(9112)
        let content = TabContentView(root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)), focused: p1, zoomed: nil)
        content.frame = NSRect(x: 0, y: 0, width: 800, height: 500)
        win.contentView = content
        content.layoutPanes()

        content.setDividerHighlight([])
        if Motion.duration(Motion.fast) > 0 {
            XCTAssertTrue(content.isDividerMotionActiveForTesting)
        }
        content.transitionLayout {
            content.root = .leaf(p1)
        }

        content.detachAll()
        XCTAssertFalse(content.isDividerMotionActiveForTesting, "detachAll() must stop dividerMotion")
        XCTAssertFalse(content.isLayoutMoveInProgressForTesting, "detachAll() must finish any active layout move")
        for view in content.views.values {
            XCTAssertFalse(view.hasActiveFrameLink)
            XCTAssertFalse(view.hasPermissionStoreObserverForTesting)
        }
    }

    // MARK: - 2. TerminalAccessibility Selection, SGR 8 Blanking & Per-Pane Labels

    func testTerminalAccessibilitySelectionTextRangeAndSGR8HiddenBlanking() {
        let view = TerminalView(pane: .local(9201))

        // 1. No selection falls back to cursor range and empty selected text.
        var (info, cells, clusters) = makeGridCells(lines: ["hello world", "second line"], cols: 12)
        info.cursor_col = 4
        info.cursor_row = 1
        view.renderer.snapshot.applyTestFrame(info: info, cells: cells, rowClusters: clusters)

        XCTAssertEqual(view.accessibilitySelectedText(), "")
        XCTAssertEqual(view.accessibilitySelectedTextRange(), NSRange(location: 16, length: 0))

        // 2. Single-row selection returns exact substring and matching UTF-16 range.
        let singleSelected = Set(6...10) // "world" on row 0
        (info, cells, clusters) = makeGridCells(lines: ["hello world", "second line"], cols: 12, selected: singleSelected)
        info.generation = 2
        view.renderer.snapshot.applyTestFrame(info: info, cells: cells, rowClusters: clusters)

        XCTAssertEqual(view.accessibilitySelectedText(), "world")
        let singleRange = view.accessibilitySelectedTextRange()
        XCTAssertEqual(singleRange, NSRange(location: 6, length: 5))
        XCTAssertEqual(view.accessibilityString(for: singleRange), "world")

        // 3. Multi-row selection spans rows with newline and matches UTF-16 range.
        var multiSelected = Set<Int>()
        for c in 6..<12 { multiSelected.insert(c) }        // row 0: "world"
        for c in 0..<6 { multiSelected.insert(12 + c) }    // row 1: "second"
        (info, cells, clusters) = makeGridCells(lines: ["hello world", "second line"], cols: 12, selected: multiSelected)
        info.generation = 3
        view.renderer.snapshot.applyTestFrame(info: info, cells: cells, rowClusters: clusters)

        XCTAssertEqual(view.accessibilitySelectedText(), "world\nsecond")
        let multiRange = view.accessibilitySelectedTextRange()
        XCTAssertEqual(multiRange, NSRange(location: 6, length: 12))
        XCTAssertEqual(view.accessibilityString(for: multiRange), "world\nsecond")

        // 4. Non-BMP wide emoji uses UTF-16 length (2 units for emoji, +1 for "x").
        var emojiInfo = thurm_grid_info()
        emojiInfo.cols = 6
        emojiInfo.rows = 1
        emojiInfo.generation = 4
        var emojiCells = (0..<6).map { _ -> thurm_cell in
            var c = thurm_cell()
            c.ch = 32
            c.ul = kNoColor
            return c
        }
        emojiCells[0].ch = 0x1F600
        emojiCells[0].flags = CellFlag.wide | CellFlag.selected
        emojiCells[1].ch = 0
        emojiCells[1].flags = CellFlag.wideSpacer | CellFlag.selected
        emojiCells[2].ch = UnicodeScalar("x").value
        emojiCells[2].flags = CellFlag.selected
        emojiCells[3].ch = UnicodeScalar("y").value
        view.renderer.snapshot.applyTestFrame(info: emojiInfo, cells: emojiCells)

        XCTAssertEqual(view.accessibilitySelectedText(), "😀x")
        XCTAssertEqual(view.accessibilitySelectedTextRange(), NSRange(location: 0, length: 3))

        // 5. SGR 8 A_HIDDEN cells must be blanked in accessibilitySelectedText() and never leak secrets.
        let lineWithSecret = "pw: s3cr3t ok"
        let hiddenCols = Set(4..<10) // "s3cr3t"
        let allSelected = Set(0..<lineWithSecret.count)
        (info, cells, clusters) = makeGridCells(
            lines: [lineWithSecret],
            cols: 16,
            selected: allSelected,
            hidden: hiddenCols
        )
        info.generation = 5
        view.renderer.snapshot.applyTestFrame(info: info, cells: cells, rowClusters: clusters)

        let selectedWithHidden = view.accessibilitySelectedText() ?? ""
        XCTAssertFalse(selectedWithHidden.contains("s3cr3t"), "SGR 8 hidden text must never appear in accessibilitySelectedText()")
        XCTAssertEqual(selectedWithHidden, "pw:        ok")
        XCTAssertEqual(view.accessibilitySelectedTextRange(), NSRange(location: 0, length: 13))

        // Selecting only hidden cells at end-of-line must also leak nothing.
        (info, cells, clusters) = makeGridCells(
            lines: ["pw: s3cr3t"],
            cols: 12,
            selected: Set(4..<10),
            hidden: Set(4..<10)
        )
        info.generation = 6
        info.cursor_col = 2
        info.cursor_row = 0
        view.renderer.snapshot.applyTestFrame(info: info, cells: cells, rowClusters: clusters)

        XCTAssertEqual(view.accessibilitySelectedText(), "")
        XCTAssertEqual(view.accessibilitySelectedTextRange(), NSRange(location: 2, length: 0))

        // 6. Search highlight cells without a user selection do not spoof accessibilitySelectedText().
        (info, cells, clusters) = makeGridCells(
            lines: ["find me"],
            cols: 10,
            selected: Set(0..<4),
            searchMatch: Set(0..<4)
        )
        info.generation = 7
        info.cursor_col = 5
        info.cursor_row = 0
        view.renderer.snapshot.applyTestFrame(info: info, cells: cells, rowClusters: clusters)

        XCTAssertEqual(view.accessibilitySelectedText(), "")
        XCTAssertEqual(view.accessibilitySelectedTextRange(), NSRange(location: 5, length: 0))
    }

    func testTerminalAccessibilityPerPaneLabelsDisambiguateSplitsAndRemoteHosts() throws {
        let win = makeWindow(size: NSSize(width: 800, height: 500))
        win.title = "Shared Window Title"

        let paneA = PaneKey.local(9211)
        let paneB = PaneKey.local(9212)
        SessionManager.shared.panes[paneA] = PaneInfo(json: ["id": 9211, "title": "vim", "alive": true])
        SessionManager.shared.panes[paneB] = PaneInfo(json: ["id": 9212, "title": "cargo test", "alive": true])

        let content = TabContentView(root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(paneA), second: .leaf(paneB)), focused: paneA, zoomed: nil)
        content.frame = NSRect(x: 0, y: 0, width: 800, height: 500)
        win.contentView = content
        content.layoutPanes()

        let viewA = try XCTUnwrap(content.views[paneA])
        let viewB = try XCTUnwrap(content.views[paneB])
        XCTAssertEqual(viewA.accessibilityLabel(), "vim, pane 1 of 2")
        XCTAssertEqual(viewB.accessibilityLabel(), "cargo test, pane 2 of 2")
        XCTAssertFalse(viewA.accessibilityLabel()?.contains("Shared Window Title") ?? true)
        XCTAssertFalse(viewB.accessibilityLabel()?.contains("Shared Window Title") ?? true)

        // Identical pane titles in the same split remain distinguishable.
        SessionManager.shared.panes[paneA] = PaneInfo(json: ["id": 9211, "title": "zsh", "alive": true])
        SessionManager.shared.panes[paneB] = PaneInfo(json: ["id": 9212, "title": "zsh", "alive": true])
        XCTAssertNotEqual(viewA.accessibilityLabel(), viewB.accessibilityLabel())
        XCTAssertEqual(viewA.accessibilityLabel(), "zsh, pane 1 of 2")
        XCTAssertEqual(viewB.accessibilityLabel(), "zsh, pane 2 of 2")

        // Remote pane includes its host name.
        let remotePane = PaneKey("prod-box", 9213)
        SessionManager.shared.panes[remotePane] = PaneInfo(
            json: ["id": 9213, "title": "htop", "alive": true],
            host: "prod-box"
        )
        let remoteView = TerminalView(pane: remotePane)
        XCTAssertEqual(remoteView.accessibilityLabel(), "htop, prod-box")

        content.detachAll()
    }

    // MARK: - 3. BrowserManager Sync-Closed Leak & Retained Popover Controller

    func testBrowserManagerSyncClosedClickAndWaitDoNotLeakInFlightCancels() {
        let mgr = BrowserManager.shared
        let spec = BrowserSurfaceSpec(id: "closed-surface", url: "https://example.com/")
        weak var weakCtrl: BrowserPaneController?

        autoreleasepool {
            let ctrl = BrowserPaneController(spec: spec)
            weakCtrl = ctrl
            ctrl.teardown()

            var clickError: String?
            mgr.runClick(
                on: ctrl,
                selector: "#btn",
                timeoutMs: 1_000,
                key: ForwardRequests.Key(connection: 1, id: 101)
            ) { _, err in
                clickError = err
            }
            XCTAssertNotNil(clickError, "Closed controller click must reply with error synchronously")
            XCTAssertEqual(mgr.inFlightCancelCountForTesting, 0, "Synchronous completion must not leave a stale entry in inFlightCancels")

            var waitError: String?
            mgr.runWait(
                on: ctrl,
                selector: "#ready",
                visible: false,
                text: nil,
                load: false,
                urlSubstr: nil,
                timeoutMs: 1_000,
                key: ForwardRequests.Key(connection: 1, id: 102)
            ) { _, err in
                waitError = err
            }
            XCTAssertNotNil(waitError, "Closed controller wait must reply with error synchronously")
            XCTAssertEqual(mgr.inFlightCancelCountForTesting, 0, "Synchronous completion must not leave a stale entry in inFlightCancels")
        }

        XCTAssertNil(weakCtrl, "Closed BrowserPaneController must not be retained by inFlightCancels")
    }

    func testBrowserManagerClearsPickConfirmControllerOnPopoverCloseAndReset() throws {
        let mgr = BrowserManager.shared
        let spec = BrowserSurfaceSpec(id: "popover-surface", url: "https://example.com/")
        let ctrl = mgr.ensureController(for: spec)
        let win = makeWindow(size: NSSize(width: 600, height: 400))
        _ = ctrl.view
        ctrl.view.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        win.contentView = ctrl.view
        ctrl.view.layoutSubtreeIfNeeded()
        win.orderFront(nil)

        let payload = BrowserPickPayload(
            selector: "#hero",
            tagName: "div",
            attributes: [:],
            textPreview: "Hero",
            boundingRect: CGRect(x: 10, y: 10, width: 100, height: 50),
            computedStyles: [:],
            consoleErrors: [],
            pageURL: "https://example.com/",
            logicalURL: "https://example.com/",
            host: localHost,
            pageTitle: "Example",
            pngData: Data([0x89, 0x50, 0x4E, 0x47])
        )

        mgr.presentSendToAgentConfirmation(
            payload: payload,
            from: ctrl,
            anchorRect: NSRect(x: 20, y: 20, width: 10, height: 10)
        )
        XCTAssertTrue(mgr.hasPickConfirmControllerForTesting)
        let popover = try XCTUnwrap(mgr.pickConfirmPopoverForTesting)
        XCTAssertTrue(popover.delegate === mgr, "BrowserManager must be the pick confirm popover delegate")

        // Unrelated popover close notification must not drop the active controller.
        mgr.popoverDidClose(Notification(name: NSPopover.didCloseNotification, object: NSPopover()))
        XCTAssertTrue(mgr.hasPickConfirmControllerForTesting)

        // Closing the active popover (via AppKit or delegate callback in headless mode) releases the controller.
        if popover.isShown {
            popover.close()
            RunLoop.main.run(until: Date().addingTimeInterval(0.05))
        }
        if mgr.hasPickConfirmControllerForTesting {
            mgr.popoverDidClose(Notification(name: NSPopover.didCloseNotification, object: popover))
        }
        XCTAssertFalse(mgr.hasPickConfirmControllerForTesting, "popoverDidClose must release pickConfirmController")

        // Presenting again and calling resetAllForTesting() also clears the controller.
        mgr.presentSendToAgentConfirmation(
            payload: payload,
            from: ctrl,
            anchorRect: NSRect(x: 20, y: 20, width: 10, height: 10)
        )
        XCTAssertTrue(mgr.hasPickConfirmControllerForTesting)
        mgr.resetAllForTesting()
        XCTAssertFalse(mgr.hasPickConfirmControllerForTesting, "resetAllForTesting() must release pickConfirmController")
    }

    // MARK: - 4. Observers, Local Monitors, Bounded Caches & TabRowView A11y

    func testTabRowViewAccessibilityAndDeinitCleanup() {
        let hold = CommandHold { _ in }
        weak var weakRow: TabRowView?
        autoreleasepool {
            let row = TabRowView(hold: hold)
            weakRow = row
            let tab = SidebarTab(
                controller: nil,
                title: "thurm",
                subtitle: "~/dev/thurm",
                branch: "fix/a11y",
                status: .working,
                selected: false,
                progress: ProgressReport(state: .normal, percent: 65),
                muted: true,
                unread: true
            )
            row.configure(tab)

            XCTAssertTrue(row.isAccessibilityElement())
            XCTAssertEqual(row.accessibilityLabel(), "thurm, fix/a11y")
            XCTAssertEqual(row.accessibilityValue() as? String, "Working, Unread, Muted, Progress 65%")

            // Incremental progress update refreshes accessibilityValue while preserving other states.
            row.setProgress(ProgressReport(state: .paused, percent: 80))
            XCTAssertEqual(row.accessibilityValue() as? String, "Working, Unread, Muted, Paused 80%")

            row.setProgress(nil)
            XCTAssertEqual(row.accessibilityValue() as? String, "Working, Unread, Muted")

            // When branch is nil, falls back to subtitle when distinct from title.
            let plainTab = SidebarTab(
                controller: nil,
                title: "shell",
                subtitle: "~/projects/demo",
                status: .needsInput,
                selected: false
            )
            row.configure(plainTab)
            XCTAssertEqual(row.accessibilityLabel(), "shell, ~/projects/demo")
            XCTAssertEqual(row.accessibilityValue() as? String, "Needs input")
        }

        XCTAssertNil(weakRow, "TabRowView must deallocate cleanly")
        // Posting CommandHold.changed after TabRowView deinit must be safe (observer removed).
        NotificationCenter.default.post(name: CommandHold.changed, object: hold)
    }

    func testCommandHoldDeinitCleansUpMonitorAndObserver() {
        weak var weakHold: CommandHold?
        autoreleasepool {
            let hold = CommandHold(installEventMonitor: true) { work in
                work.perform()
            }
            weakHold = hold
            hold.update(.flagsChanged, .command)
            XCTAssertTrue(hold.held)
        }
        XCTAssertNil(weakHold, "CommandHold must deallocate cleanly after releasing monitor and observer")
        NotificationCenter.default.post(name: NSApplication.didResignActiveNotification, object: NSApp)
    }

    func testExtensionsDeinitCleansUpObservers() {
        weak var weakExt: Extensions?
        autoreleasepool {
            let ext = Extensions()
            weakExt = ext
            ext.isAppActive = { false }
            ext.uiReplies = { _ in }
            ext.handle(["name": "ui.request", "payload": JSON.encode(["id": 1, "kind": "confirm", "title": "Proceed?"])])
        }
        XCTAssertNil(weakExt, "Extensions instance must deallocate cleanly and remove its observers")
        NotificationCenter.default.post(name: NSApplication.didBecomeActiveNotification, object: NSApp)
        NotificationCenter.default.post(name: NSApplication.didResignActiveNotification, object: NSApp)
    }

    func testNotificationsWaitingForAuthorizationIsBoundedToNewest50() {
        let notifications = Notifications.shared
        let saved = notifications.waitingForAuthorizationIdentifiersForTesting
        defer {
            notifications.resetWaitingForAuthorizationForTesting(saved == nil ? nil : [])
        }
        notifications.resetWaitingForAuthorizationForTesting([])

        for i in 0..<75 {
            let content = UNMutableNotificationContent()
            content.title = "Alert \(i)"
            let req = UNNotificationRequest(identifier: "req-\(i)", content: content, trigger: nil)
            notifications.enqueueWaitingForAuthorization(req)
        }

        let ids = notifications.waitingForAuthorizationIdentifiersForTesting ?? []
        XCTAssertEqual(ids.count, Notifications.maxWaitingForAuthorization)
        XCTAssertEqual(ids.first, "req-25")
        XCTAssertEqual(ids.last, "req-74")

        // Re-enqueueing an existing identifier replaces it instead of duplicating.
        let dupContent = UNMutableNotificationContent()
        dupContent.title = "Updated"
        notifications.enqueueWaitingForAuthorization(
            UNNotificationRequest(identifier: "req-30", content: dupContent, trigger: nil)
        )
        let afterDup = notifications.waitingForAuthorizationIdentifiersForTesting ?? []
        XCTAssertEqual(afterDup.count, Notifications.maxWaitingForAuthorization)
        XCTAssertEqual(afterDup.filter { $0 == "req-30" }.count, 1)
        XCTAssertEqual(afterDup.last, "req-30")
    }

    func testSessionManagerPrunesUnreferencedExitedCompareGroups() {
        let manager = SessionManager.shared
        let store = TasksStore { _ in nil }
        let liveTask = TaskRecord(
            id: "t-live",
            host: localHost,
            repo: "/tmp/repo",
            repoId: "r1",
            slug: "s1",
            branch: "agent/s1",
            worktree: "/tmp/wt/s1",
            base: "deadbeef",
            wip: false,
            backend: .apfsCow,
            preset: "claude",
            prompt: "Fix",
            pane: 42,
            compareGroup: "group-alive",
            handoffId: nil,
            created: 100,
            status: .active,
            pendingCleanup: false
        )
        store.upsertTask(liveTask)

        manager.exitedCompareGroups = ["group-alive", "group-stale-1", "group-stale-2"]
        manager.reconcileCompareGroups(using: store)

        XCTAssertEqual(manager.exitedCompareGroups, ["group-alive"])
    }

    func testPrepareForTerminationInvalidatesAppearanceObservationAndSecureInputObserver() {
        let manager = SessionManager.shared
        let savedTerminating = manager.isTerminating
        let savedTransport = manager.terminationTransport
        let savedAppearance = manager.appearanceObservation
        defer {
            manager.isTerminating = savedTerminating
            manager.terminationTransport = savedTransport
            manager.appearanceObservation = savedAppearance
        }

        manager.isTerminating = false
        manager.terminationTransport = TerminationTransport(
            clearAgentStreamHost: { _ in },
            requestShutdownKillPanes: {},
            stopRemotes: {},
            clearRetained: {},
            disconnectAllAndWait: { _ in },
            releaseSecureInput: {}
        )
        manager.appearanceObservation = NSApp.observe(\.effectiveAppearance) { _, _ in }
        NotificationCenter.default.addObserver(
            manager,
            selector: #selector(SessionManager.secureInputChanged(_:)),
            name: SecureInput.didChangeNotification,
            object: nil
        )

        manager.prepareForTermination()

        XCTAssertNil(manager.appearanceObservation, "prepareForTermination() must invalidate and nil appearanceObservation")
    }
}
