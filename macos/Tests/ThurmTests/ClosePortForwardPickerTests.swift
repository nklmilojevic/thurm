import AppKit
import XCTest
@testable import Thurm

private actor CloseTracker {
    var calls: [UInt64] = []
    var active = 0
    var maxActive = 0

    func enter(_ id: UInt64) {
        calls.append(id)
        active += 1
        if active > maxActive {
            maxActive = active
        }
    }

    func exit() {
        active -= 1
    }

    func snapshot() -> (calls: [UInt64], maxActive: Int) {
        (calls, maxActive)
    }
}

private actor Gate {
    private var waiters: [CheckedContinuation<Void, Never>] = []
    private var opened = false

    func wait() async {
        if opened { return }
        await withCheckedContinuation { continuation in
            waiters.append(continuation)
        }
    }

    func open() {
        opened = true
        let pending = waiters
        waiters.removeAll()
        for waiter in pending {
            waiter.resume()
        }
    }
}

@MainActor
final class ClosePortForwardPickerTests: XCTestCase {
    private func forward(
        id: UInt64,
        host: HostId,
        remote: Int,
        local: Int,
        url: String? = nil,
        connections: Int? = nil
    ) -> ForwardInfo {
        ForwardInfo(
            id: id,
            host: host,
            remotePort: remote,
            localPort: local,
            url: url,
            connections: connections
        )
    }

    // MARK: - Command Palette & MainMenu Integration

    func testMainMenuAndCommandPaletteExposeClosePortForwardFromAnySession() throws {
        _ = NSApplication.shared
        let previousDelegate = NSApp.delegate
        let delegate = AppDelegate()
        NSApp.delegate = delegate
        defer { NSApp.delegate = previousDelegate }

        let main = MainMenu.build()
        let menuItem = try XCTUnwrap(MainMenu.item(forAction: "close_port_forward", in: main))
        XCTAssertEqual(menuItem.title, "Close Port Forward…")
        XCTAssertEqual(menuItem.action, #selector(AppDelegate.closePortForward(_:)))
        XCTAssertTrue(delegate.validateMenuItem(menuItem))

        let paletteItems = CommandPalette.menuCommands(main)
        let exactMatches = CommandPalette.filterItems(paletteItems, query: "Close Port Forward")
        XCTAssertTrue(exactMatches.contains(where: { $0.title == "Close Port Forward…" }))

        let aliasMatches = CommandPalette.filterItems(paletteItems, query: "stop tunnel")
        XCTAssertTrue(aliasMatches.contains(where: { $0.title == "Close Port Forward…" }))
    }

    // MARK: - Collection, Ordering & Formatting

    func testCollectForwardsSortsDeterministicallyAcrossHostsAndDeduplicates() {
        let input = [
            forward(id: 9, host: "prod", remote: 8080, local: 8080),
            forward(id: 4, host: "devbox", remote: 5432, local: 15432),
            forward(id: 2, host: "Alpha", remote: 3000, local: 3000),
            forward(id: 7, host: "devbox", remote: 5173, local: 5174),
            forward(id: 3, host: "devbox", remote: 5173, local: 5173),
            forward(id: 9, host: "prod", remote: 8080, local: 8080, connections: 2),
        ]

        let sorted = ClosePortForwardPicker.collectForwards(input)
        XCTAssertEqual(sorted.map(\.id), [2, 3, 7, 4, 9])
        XCTAssertEqual(sorted.last?.connections, 2)
    }

    func testSingleForwardOmitsCloseAllAndFormatsMappingConnectionsAndStatus() {
        let idle = forward(
            id: 1,
            host: "devbox",
            remote: 5173,
            local: 5173,
            url: "http://localhost:5173/app",
            connections: 0
        )
        let idleRows = ClosePortForwardPicker.rows(for: [idle])
        XCTAssertEqual(idleRows.count, 1)
        XCTAssertEqual(idleRows[0].title, "devbox:5173 → localhost:5173")
        XCTAssertEqual(idleRows[0].detail, "http://localhost:5173/app")
        XCTAssertEqual(idleRows[0].action, .closeOne(idle))

        let busy = forward(
            id: 2,
            host: "prod",
            remote: 8443,
            local: 18443,
            url: "https://localhost:18443/",
            connections: 3
        )
        let busyRows = ClosePortForwardPicker.rows(for: [busy], hostStatus: { _ in "reconnecting" })
        XCTAssertEqual(busyRows.count, 1)
        XCTAssertEqual(busyRows[0].title, "prod:8443 → localhost:18443")
        XCTAssertEqual(busyRows[0].detail, "3 connections · reconnecting · https://localhost:18443/")
    }

    func testMultipleForwardsIncludeCloseAllWithHostSummary() {
        let f1 = forward(id: 1, host: "devbox", remote: 5173, local: 5173, connections: 1)
        let f2 = forward(id: 2, host: "devbox", remote: 5432, local: 15432)
        let f3 = forward(id: 3, host: "prod", remote: 8080, local: 8080)

        let multiHostRows = ClosePortForwardPicker.rows(for: [f3, f2, f1])
        XCTAssertEqual(multiHostRows.count, 4)
        XCTAssertEqual(multiHostRows[0].title, "devbox:5173 → localhost:5173")
        XCTAssertEqual(multiHostRows[0].detail, "1 connection · http://localhost:5173/")
        XCTAssertEqual(multiHostRows[3].title, "Close All Port Forwards (3)")
        XCTAssertEqual(multiHostRows[3].detail, "across 2 hosts · devbox, prod")
        XCTAssertEqual(multiHostRows[3].action, .closeAll([f1, f2, f3]))

        let singleHostRows = ClosePortForwardPicker.rows(for: [f2, f1])
        XCTAssertEqual(singleHostRows.count, 3)
        XCTAssertEqual(singleHostRows[2].title, "Close All Port Forwards (2)")
        XCTAssertEqual(singleHostRows[2].detail, "on devbox")
    }

    // MARK: - Empty State

    func testEmptyStatePresentationAndReport() async {
        XCTAssertEqual(
            ClosePortForwardPicker.presentation(for: []),
            .empty(message: "No active port forwards")
        )
        XCTAssertTrue(ClosePortForwardPicker.rows(for: []).isEmpty)
        XCTAssertEqual(ClosePortForwardPicker.emptyRow.title, "No active port forwards")
        XCTAssertEqual(ClosePortForwardPicker.emptyRow.action, .empty)

        let coordinator = PortForwardCloseCoordinator { _ in .closed }
        let report = await coordinator.close([])
        XCTAssertFalse(report.isError)
        XCTAssertEqual(report.toastMessage, "No active port forwards")
    }

    // MARK: - Fuzzy Filtering & Palette Interaction

    func testFuzzyFilteringByHostPortLocalPortMultiTokenAndCloseAll() {
        let f1 = forward(id: 1, host: "devbox", remote: 5173, local: 5173)
        let f2 = forward(id: 2, host: "devbox", remote: 5432, local: 15432)
        let f3 = forward(id: 3, host: "prod-eu", remote: 8080, local: 18080)
        let rows = ClosePortForwardPicker.rows(for: [f1, f2, f3])

        // Empty query preserves deterministic order.
        XCTAssertEqual(ClosePortForwardPicker.filterRows(rows, query: "   "), rows)

        // Filtering by host matches only that host's forwards and excludes Close All.
        let devboxMatches = ClosePortForwardPicker.filterRows(rows, query: "devbox")
        XCTAssertEqual(devboxMatches.map(\.action), [.closeOne(f1), .closeOne(f2)])

        // Remote port and local port both match.
        XCTAssertEqual(ClosePortForwardPicker.filterRows(rows, query: "5173").map(\.action), [.closeOne(f1)])
        XCTAssertEqual(ClosePortForwardPicker.filterRows(rows, query: "15432").map(\.action), [.closeOne(f2)])

        // Multi-token query works in any order and with fuzzy subsequences.
        XCTAssertEqual(ClosePortForwardPicker.filterRows(rows, query: "8080 prod").map(\.action), [.closeOne(f3)])
        XCTAssertEqual(ClosePortForwardPicker.filterRows(rows, query: "dvbx 5432").map(\.action), [.closeOne(f2)])

        // Bulk close matches "all" / "close all".
        XCTAssertEqual(
            ClosePortForwardPicker.filterRows(rows, query: "close all").map(\.action),
            [.closeAll([f1, f2, f3])]
        )

        // Unmatched query yields empty results cleanly.
        XCTAssertTrue(ClosePortForwardPicker.filterRows(rows, query: "9999").isEmpty)
    }

    func testCommandPalettePickerKeyboardFilteringAndSelection() throws {
        _ = NSApplication.shared
        let palette = CommandPalette()
        defer { palette.close() }

        let f1 = forward(id: 1, host: "devbox", remote: 5173, local: 5173)
        let f2 = forward(id: 2, host: "prod", remote: 8080, local: 8080)
        let allRows = ClosePortForwardPicker.rows(for: [f1, f2])

        var chosen: ClosePortForwardPicker.RowAction?
        let onSelect: @MainActor (ClosePortForwardPicker.RowAction) -> Void = { chosen = $0 }

        let previousWindows = Set(NSApp.windows.map(ObjectIdentifier.init))
        palette.show(
            items: ClosePortForwardPicker.paletteItems(from: allRows, onSelect: onSelect),
            over: nil,
            placeholder: ClosePortForwardPicker.placeholder,
            footer: ClosePortForwardPicker.footerHint,
            onQuery: { query in
                let matched = ClosePortForwardPicker.filterRows(allRows, query: query)
                palette.updateSearch(
                    items: ClosePortForwardPicker.paletteItems(from: matched, onSelect: onSelect),
                    hint: ClosePortForwardPicker.footerHint,
                    emptyStatus: ClosePortForwardPicker.emptySearchStatus
                )
            }
        )

        let panel = try XCTUnwrap(NSApp.windows.first {
            $0 is NSPanel && !previousWindows.contains(ObjectIdentifier($0))
        } as? NSPanel)
        let content = try XCTUnwrap(panel.contentView)
        func find<T: NSView>(_ type: T.Type, in view: NSView) -> T? {
            if let hit = view as? T { return hit }
            return view.subviews.lazy.compactMap { find(type, in: $0) }.first
        }
        let field = try XCTUnwrap(find(NSTextField.self, in: content))
        let table = try XCTUnwrap(find(NSTableView.self, in: content))
        let editor = try XCTUnwrap(panel.firstResponder as? NSTextView)

        XCTAssertEqual(table.numberOfRows, 3)

        // Filter to non-matching query: Enter does nothing and keeps palette open.
        field.stringValue = "nonexistent"
        palette.controlTextDidChange(Notification(name: NSControl.textDidChangeNotification, object: field))
        XCTAssertEqual(table.numberOfRows, 0)
        _ = palette.control(field, textView: editor, doCommandBy: #selector(NSResponder.insertNewline(_:)))
        XCTAssertNil(chosen)
        XCTAssertTrue(palette.isVisible)

        // Filter to prod:8080 and press Return.
        field.stringValue = "prod 8080"
        palette.controlTextDidChange(Notification(name: NSControl.textDidChangeNotification, object: field))
        XCTAssertEqual(table.numberOfRows, 1)
        _ = palette.control(field, textView: editor, doCommandBy: #selector(NSResponder.insertNewline(_:)))
        XCTAssertEqual(chosen, .closeOne(f2))
        XCTAssertFalse(palette.isVisible)
    }

    // MARK: - Outcome Parsing

    func testForwardCloseOutcomeParsing() {
        let okJSON = JSON.encode([
            "id": 7,
            "host": "devbox",
            "remote_port": 5173,
            "local_port": 5173,
            "url": "http://localhost:5173/",
        ])
        XCTAssertEqual(ForwardCloseOutcome.parse(responseJSON: okJSON), .closed)

        // Exact Rust `Forwards::close` error when forward is already gone.
        let staleJSON = JSON.encode(["error": "no forward 7"])
        XCTAssertEqual(ForwardCloseOutcome.parse(responseJSON: staleJSON), .alreadyClosed)

        let closedJSON = JSON.encode(["error": "that forward has closed"])
        XCTAssertEqual(ForwardCloseOutcome.parse(responseJSON: closedJSON), .alreadyClosed)

        let failureJSON = JSON.encode(["error": "remote manager unavailable"])
        XCTAssertEqual(
            ForwardCloseOutcome.parse(responseJSON: failureJSON),
            .failed("remote manager unavailable")
        )

        XCTAssertEqual(
            ForwardCloseOutcome.parse(responseJSON: nil),
            .failed("no response from forward manager")
        )
    }

    // MARK: - Single Close, Batch Close, Partial Failure & Stale Races

    func testClosingSingleForwardSuccessAndFailure() async {
        let f = forward(id: 10, host: "devbox", remote: 5173, local: 5173)

        let okCoordinator = PortForwardCloseCoordinator { id in
            XCTAssertEqual(id, 10)
            return .closed
        }
        let okReport = await okCoordinator.close([f])
        XCTAssertEqual(okReport.closed, [f])
        XCTAssertTrue(okReport.failed.isEmpty)
        XCTAssertFalse(okReport.isError)
        XCTAssertEqual(okReport.toastMessage, "Closed devbox:5173 → localhost:5173")

        let failCoordinator = PortForwardCloseCoordinator { _ in .failed("socket busy") }
        let failReport = await failCoordinator.close([f])
        XCTAssertTrue(failReport.closed.isEmpty)
        XCTAssertEqual(failReport.failed, [.init(forward: f, error: "socket busy")])
        XCTAssertTrue(failReport.isError)
        XCTAssertEqual(failReport.toastMessage, "Could not close devbox:5173 → localhost:5173: socket busy")
    }

    func testClosingAllForwardsBoundsConcurrencyAndReportsPartialAndCompleteFailures() async {
        let forwards = (1...6).map { i in
            forward(id: UInt64(i), host: i <= 3 ? "devbox" : "prod", remote: 5000 + i, local: 15000 + i)
        }
        let tracker = CloseTracker()
        let coordinator = PortForwardCloseCoordinator(
            closeHandler: { id in
                await tracker.enter(id)
                try? await Task.sleep(nanoseconds: 10_000_000)
                await tracker.exit()
                return .closed
            },
            maxConcurrency: 2
        )

        let allClosed = await coordinator.close(forwards)
        let stats = await tracker.snapshot()
        XCTAssertEqual(allClosed.closed, forwards)
        XCTAssertFalse(allClosed.isError)
        XCTAssertEqual(allClosed.toastMessage, "Closed 6 port forwards")
        XCTAssertEqual(stats.calls.count, 6)
        XCTAssertLessThanOrEqual(stats.maxActive, 2)
        XCTAssertEqual(coordinator.inFlightCount, 0)

        // Partial failure (2 closed, 1 failed).
        let f1 = forward(id: 1, host: "devbox", remote: 5173, local: 5173)
        let f2 = forward(id: 2, host: "devbox", remote: 5432, local: 15432)
        let f3 = forward(id: 3, host: "prod", remote: 8080, local: 8080)
        let partialCoordinator = PortForwardCloseCoordinator { id in
            id == 3 ? .failed("daemon timeout") : .closed
        }
        let partialReport = await partialCoordinator.close([f1, f2, f3])
        XCTAssertEqual(partialReport.closed, [f1, f2])
        XCTAssertEqual(partialReport.failed, [.init(forward: f3, error: "daemon timeout")])
        XCTAssertTrue(partialReport.isError)
        XCTAssertEqual(
            partialReport.toastMessage,
            "Closed 2 port forwards; could not close prod:8080: daemon timeout"
        )

        // Complete failure across multiple forwards.
        let completeFailCoordinator = PortForwardCloseCoordinator { _ in .failed("io error") }
        let completeFailReport = await completeFailCoordinator.close([f1, f3])
        XCTAssertTrue(completeFailReport.isError)
        XCTAssertEqual(
            completeFailReport.toastMessage,
            "Could not close 2 port forwards (devbox:5173, prod:8080)"
        )
    }

    func testStaleForwardRaceHandlingAndConcurrentCloseCoalescing() async {
        let f1 = forward(id: 1, host: "devbox", remote: 5173, local: 5173)
        let f2 = forward(id: 2, host: "prod", remote: 8080, local: 8080)

        // Single stale forward closed between opening picker and pressing Enter.
        let staleSingle = await PortForwardCloseCoordinator { _ in .alreadyClosed }.close([f1])
        XCTAssertFalse(staleSingle.isError)
        XCTAssertEqual(staleSingle.alreadyClosed, [f1])
        XCTAssertEqual(staleSingle.toastMessage, "Already closed devbox:5173 → localhost:5173")

        // Mixed batch: one closed, one already closed.
        let mixedBatch = await PortForwardCloseCoordinator { id in
            id == 1 ? .closed : .alreadyClosed
        }.close([f1, f2])
        XCTAssertFalse(mixedBatch.isError)
        XCTAssertEqual(mixedBatch.closed, [f1])
        XCTAssertEqual(mixedBatch.alreadyClosed, [f2])
        XCTAssertEqual(mixedBatch.toastMessage, "Closed 1 port forward (1 already closed)")

        // All stale batch.
        let allStale = await PortForwardCloseCoordinator { _ in .alreadyClosed }.close([f1, f2])
        XCTAssertFalse(allStale.isError)
        XCTAssertEqual(allStale.toastMessage, "All port forwards were already closed")

        // Concurrent calls closing the same forward id coalesce into a single backend RPC.
        let tracker = CloseTracker()
        let gate = Gate()
        let coordinator = PortForwardCloseCoordinator { id in
            await tracker.enter(id)
            if id == 1 {
                await gate.wait()
            }
            await tracker.exit()
            return .closed
        }

        async let firstClose = coordinator.close([f1])
        await Task.yield()
        async let concurrentAll = coordinator.close([f1, f2])
        await Task.yield()
        await gate.open()

        let r1 = await firstClose
        let r2 = await concurrentAll
        let stats = await tracker.snapshot()

        XCTAssertEqual(r1.closed, [f1])
        XCTAssertEqual(r2.closed, [f1, f2])
        XCTAssertEqual(stats.calls.filter { $0 == 1 }.count, 1)
        XCTAssertEqual(stats.calls.filter { $0 == 2 }.count, 1)
        XCTAssertEqual(coordinator.inFlightCount, 0)
    }
}
