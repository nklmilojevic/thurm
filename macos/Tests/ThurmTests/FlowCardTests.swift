import CThurm
import SwiftUI
import XCTest
@testable import Thurm

final class FlowCardTests: XCTestCase {
    func testDecodeSanitizesScalarsAndHandlesUnknownNodes() throws {
        let json = """
        [
          {
            "id": "build-1",
            "seq": 42,
            "title": "Build\\u202E\\u0007 Summary",
            "icon": "hammer.fill",
            "nodes": [
              {"kind": "badge", "text": "ok", "tone": "success"},
              {"kind": "future_widget", "foo": 123}
            ],
            "abs_row": 15,
            "viewport_row": 3
          },
          {
            "id": "bad/slash id",
            "seq": 43,
            "title": "",
            "icon": "not a valid icon",
            "nodes": [],
            "abs_row": -5,
            "viewport_row": null
          }
        ]
        """.data(using: .utf8)!

        let decoded = try JSONDecoder().decode([FlowCardInfo].self, from: json)
        XCTAssertEqual(decoded.count, 2)

        XCTAssertEqual(decoded[0].seq, 42)
        XCTAssertEqual(decoded[0].cardId, "build-1")
        XCTAssertEqual(decoded[0].title, "Build Summary")
        XCTAssertEqual(decoded[0].icon, "hammer.fill")
        XCTAssertEqual(decoded[0].nodes.count, 2)
        XCTAssertEqual(decoded[0].nodes[1], .unknown)
        XCTAssertEqual(decoded[0].absRow, 15)
        XCTAssertEqual(decoded[0].viewportRow, 3)

        XCTAssertEqual(decoded[1].seq, 43)
        XCTAssertNil(decoded[1].cardId)
        XCTAssertNil(decoded[1].title)
        XCTAssertNil(decoded[1].icon)
        XCTAssertEqual(decoded[1].absRow, 0)
        XCTAssertNil(decoded[1].viewportRow)
    }

    func testRefreshKeyAndOverlayCollapseDismissState() {
        let pane = PaneKey("local", 7)
        let k1 = FlowCardRefreshKey(
            paneKey: pane,
            snapshotValid: true,
            flowGeneration: 1,
            displayOffset: 0,
            altScreen: false
        )
        let k2 = FlowCardRefreshKey(
            paneKey: pane,
            snapshotValid: true,
            flowGeneration: 2,
            displayOffset: 0,
            altScreen: false
        )
        XCTAssertTrue(FlowCardRefreshKey.shouldFetch(lastKey: nil, nextKey: k1, force: false))
        XCTAssertFalse(FlowCardRefreshKey.shouldFetch(lastKey: k1, nextKey: k1, force: false))
        XCTAssertTrue(FlowCardRefreshKey.shouldFetch(lastKey: k1, nextKey: k1, force: true))
        XCTAssertTrue(FlowCardRefreshKey.shouldFetch(lastKey: k1, nextKey: k2, force: false))

        var state = FlowCardOverlayState()
        let cards = [
            FlowCardInfo(seq: 1, nodes: [], absRow: 0, viewportRow: -1),
            FlowCardInfo(seq: 2, nodes: [], absRow: 2, viewportRow: 2),
            FlowCardInfo(seq: 3, nodes: [], absRow: 9, viewportRow: 9),
            FlowCardInfo(seq: 4, nodes: [], absRow: 12, viewportRow: 12),
        ]
        XCTAssertEqual(state.visibleCards(from: cards, viewportRows: 10).map(\.seq), [2, 3])

        state.toggleCollapsed(2)
        XCTAssertTrue(state.collapsedSeqs.contains(2))
        state.toggleCollapsed(2)
        XCTAssertFalse(state.collapsedSeqs.contains(2))

        state.toggleCollapsed(2)
        state.dismiss(2)
        XCTAssertFalse(state.collapsedSeqs.contains(2))
        XCTAssertEqual(state.visibleCards(from: cards, viewportRows: 10).map(\.seq), [3])

        state.prune(keeping: [3, 4])
        XCTAssertTrue(state.dismissedSeqs.isEmpty)
    }

    @MainActor
    func testZOrderBelowChromeOverlaysAndLifecycleResetHiding() {
        let pane = PaneKey("local", 99)
        let view = TerminalView(pane: pane)
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 640, height: 480),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.contentView = view
        view.frame = NSRect(x: 0, y: 0, width: 640, height: 480)

        func applyFrame(modes: UInt32) {
            var info = thurm_grid_info()
            info.cols = 80
            info.rows = 24
            info.foreground = 0xCDD6F4
            info.background = 0x1E1E2E
            info.modes = modes
            info.display_offset = 0
            let cells = Array(repeating: thurm_cell(), count: 80 * 24)
            view.renderer.snapshot.applyTestFrame(info: info, cells: cells)
        }

        let card = FlowCardInfo(
            seq: 1,
            title: "Build",
            nodes: [.badge(text: "ok", tone: .success, icon: nil)],
            absRow: 2,
            viewportRow: 2
        )
        applyFrame(modes: 0)
        view.flowGenerationFetcherForTesting = { _ in 1 }
        view.flowCardsFetcherForTesting = { _ in [card] }

        // Add security, chrome, and IME composition overlays BEFORE laying out flow cards.
        let sticky = StickyCommandHeaderView(frame: NSRect(x: 0, y: 0, width: 640, height: 28))
        view.stickyCommandHeader = sticky
        view.addSubview(sticky)
        let dock = PermissionDockOverlayView(pane: pane, info: nil, chrome: TerminalView.currentChromeColors())
        dock.frame = NSRect(x: 0, y: 400, width: 640, height: 60)
        view.permissionDockOverlay = dock
        view.addSubview(dock)
        let marked = NSTextField(labelWithString: "IME")
        marked.frame = NSRect(x: 10, y: 40, width: 40, height: 18)
        view.markedLabel = marked
        view.addSubview(marked)

        view.refreshFlowCards(force: true)
        guard let host = view.flowCardHostViews[1] else {
            return XCTFail("expected flow card host view to be mounted")
        }
        let hostIdx = view.subviews.firstIndex(of: host)!
        let stickyIdx = view.subviews.firstIndex(of: sticky)!
        let dockIdx = view.subviews.firstIndex(of: dock)!
        let markedIdx = view.subviews.firstIndex(of: marked)!
        XCTAssertLessThan(hostIdx, stickyIdx, "flow card must stay below stickyCommandHeader")
        XCTAssertLessThan(hostIdx, dockIdx, "flow card must stay below permissionDockOverlay")
        XCTAssertLessThan(hostIdx, markedIdx, "flow card must stay below IME markedLabel")

        // resubscribe() resets flowCardOverlayState so daemon restart resetting seq=1 stays visible.
        view.flowCardOverlayState.dismiss(1)
        view.flowCardOverlayState.toggleCollapsed(2)
        view.resubscribe()
        XCTAssertTrue(view.flowCardOverlayState.dismissedSeqs.isEmpty)
        XCTAssertTrue(view.flowCardOverlayState.collapsedSeqs.isEmpty)
        XCTAssertTrue(view.flowCardHostViews.isEmpty)

        // Alt screen hides flow cards.
        applyFrame(modes: TermMode.altScreen)
        view.refreshFlowCards(force: true)
        XCTAssertTrue(view.flowCards.isEmpty)
        XCTAssertTrue(view.flowCardHostViews.isEmpty)

        // Copy mode hides flow cards.
        applyFrame(modes: 0)
        view.refreshFlowCards(force: true)
        XCTAssertEqual(view.flowCardHostViews.count, 1)
        view.copyModeState = CopyModeState(cursorRow: 2, cursorCol: 0, viewportTopRow: 0)
        view.refreshFlowCards(force: true)
        XCTAssertTrue(view.flowCardHostViews.isEmpty)
        view.copyModeState = nil

        // Detach hides flow cards.
        view.refreshFlowCards(force: true)
        XCTAssertEqual(view.flowCardHostViews.count, 1)
        view.detach()
        XCTAssertTrue(view.flowCardHostViews.isEmpty)
        XCTAssertTrue(view.flowCards.isEmpty)
    }

    func testSanitizeURLRejectsUserinfoAndNonHTTP() {
        XCTAssertNil(PluginWidgetSanitizer.sanitizeURL("https://user:pass@example.com/"))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeURL("https://user@example.com/"))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeURL("javascript:alert(1)"))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeURL("file:///etc/passwd"))
        XCTAssertNil(PluginWidgetSanitizer.sanitizeURL("data:text/html,hi"))
        XCTAssertNotNil(PluginWidgetSanitizer.sanitizeURL("https://example.com/docs"))
    }

    @MainActor
    func testCollisionAvoidanceBottomPlacementSmoothScrollAndThemeNoRefetch() {
        let pane = PaneKey("local", 101)
        let view = TerminalView(pane: pane)
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 640, height: 480),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.contentView = view
        view.frame = NSRect(x: 0, y: 0, width: 640, height: 480)

        var info = thurm_grid_info()
        info.cols = 80
        info.rows = 24
        info.foreground = 0xCDD6F4
        info.background = 0x1E1E2E
        info.modes = 0
        info.display_offset = 0
        let cells = Array(repeating: thurm_cell(), count: 80 * 24)
        view.renderer.snapshot.applyTestFrame(info: info, cells: cells)

        // Two cards on the same row (5) and a third on row 6 must never overlap.
        let c1 = FlowCardInfo(seq: 1, title: "One", nodes: [.text(text: "first", tone: .neutral, style: .body, multiline: false)], absRow: 5, viewportRow: 5)
        let c2 = FlowCardInfo(seq: 2, title: "Two", nodes: [.text(text: "second", tone: .neutral, style: .body, multiline: false)], absRow: 5, viewportRow: 5)
        let c3 = FlowCardInfo(seq: 3, title: "Three", nodes: [.text(text: "third", tone: .neutral, style: .body, multiline: false)], absRow: 6, viewportRow: 6)

        var fetchCount = 0
        view.flowGenerationFetcherForTesting = { _ in 1 }
        view.flowCardsFetcherForTesting = { _ in
            fetchCount += 1
            return [c1, c2, c3]
        }

        view.refreshFlowCards(force: true)
        XCTAssertEqual(fetchCount, 1)
        guard let h1 = view.flowCardHostViews[1],
              let h2 = view.flowCardHostViews[2],
              let h3 = view.flowCardHostViews[3]
        else { return XCTFail("expected all 3 cards mounted") }
        XCTAssertLessThanOrEqual(h1.frame.maxY, h2.frame.minY, "same-row cards must not overlap")
        XCTAssertLessThanOrEqual(h2.frame.maxY, h3.frame.minY, "adjacent-row cards must not overlap")

        // Theme-only change must NOT refetch from FFI.
        view.lastFlowCardsThemeKey = FlowCardThemeKey(isDark: false, surfaceRGBA: 0xFFFFFFFF, strokeRGBA: 0x000000FF, accentRGBA: 0x112233FF)
        view.refreshFlowCards()
        XCTAssertEqual(fetchCount, 1, "theme-only update must not refetch card JSON")

        // Fractional smoothScrollY change with identical fetch key must reposition hosts.
        let beforeY = h1.frame.origin.y
        view.flowCardAnchorOffsetOverrideForTesting = 12
        view.refreshFlowCards()
        XCTAssertEqual(fetchCount, 1, "smooth scroll reposition must not refetch card JSON")
        XCTAssertNotEqual(h1.frame.origin.y, beforeY, "host frame must track fractional smoothScrollY")

        // Tall expanded card anchored on the last row must still get a usable body height.
        let tallNodes: [PluginWidgetNode] = (0..<12).map { i in
            .text(text: "row \(i) detail", tone: .neutral, style: .body, multiline: false)
        }
        let bottomCard = FlowCardInfo(seq: 10, title: "Bottom", nodes: tallNodes, absRow: 23, viewportRow: 23)
        view.flowGenerationFetcherForTesting = { _ in 2 }
        view.flowCardsFetcherForTesting = { _ in [bottomCard] }
        view.flowCardAnchorOffsetOverrideForTesting = 0
        view.refreshFlowCards()
        guard let hBottom = view.flowCardHostViews[10] else {
            return XCTFail("expected bottom card mounted")
        }
        XCTAssertGreaterThan(
            hBottom.frame.height,
            FlowCardOverlayView.estimatedHeaderHeight + 40,
            "expanded bottom-row card must reserve usable body viewport"
        )
        XCTAssertLessThanOrEqual(hBottom.frame.maxY, view.bounds.height)

        // Flow card button interaction defaults to display-only mode.
        let btnCard = FlowCardInfo(
            seq: 11,
            title: "Buttons",
            nodes: [.button(id: "b1", label: "No-op", icon: nil, style: .primary, disabled: false, action: nil)],
            absRow: 1,
            viewportRow: 1
        )
        let overlay = FlowCardOverlayView(
            card: btnCard,
            collapsed: false,
            chrome: SessionManager.shared.config.chrome,
            onToggleCollapse: {},
            onDismiss: {}
        )
        let btnHost = NSHostingView(rootView: overlay)
        XCTAssertGreaterThan(btnHost.fittingSize.height, FlowCardOverlayView.estimatedHeaderHeight)
    }
}
