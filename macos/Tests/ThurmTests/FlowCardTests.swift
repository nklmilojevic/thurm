import CThurm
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
        let darkTheme = FlowCardThemeKey(isDark: true, surfaceRGBA: 0x111111FF, strokeRGBA: 0x333333FF, accentRGBA: 0x0088FFFF)
        let lightTheme = FlowCardThemeKey(isDark: false, surfaceRGBA: 0xFFFFFFFF, strokeRGBA: 0xCCCCCCFF, accentRGBA: 0x0066CCFF)
        let k1 = FlowCardRefreshKey(
            paneKey: pane,
            snapshotValid: true,
            flowGeneration: 1,
            displayOffset: 0,
            altScreen: false,
            theme: darkTheme
        )
        let k2 = FlowCardRefreshKey(
            paneKey: pane,
            snapshotValid: true,
            flowGeneration: 2,
            displayOffset: 0,
            altScreen: false,
            theme: darkTheme
        )
        let kLight = FlowCardRefreshKey(
            paneKey: pane,
            snapshotValid: true,
            flowGeneration: 1,
            displayOffset: 0,
            altScreen: false,
            theme: lightTheme
        )
        XCTAssertTrue(FlowCardRefreshKey.shouldFetch(lastKey: nil, nextKey: k1, force: false))
        XCTAssertFalse(FlowCardRefreshKey.shouldFetch(lastKey: k1, nextKey: k1, force: false))
        XCTAssertTrue(FlowCardRefreshKey.shouldFetch(lastKey: k1, nextKey: k1, force: true))
        XCTAssertTrue(FlowCardRefreshKey.shouldFetch(lastKey: k1, nextKey: k2, force: false))
        XCTAssertTrue(FlowCardRefreshKey.shouldFetch(lastKey: k1, nextKey: kLight, force: false))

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

        // Add security & chrome overlays BEFORE laying out flow cards.
        let sticky = StickyCommandHeaderView(frame: NSRect(x: 0, y: 0, width: 640, height: 28))
        view.stickyCommandHeader = sticky
        view.addSubview(sticky)
        let dock = PermissionDockOverlayView(pane: pane, info: nil, chrome: TerminalView.currentChromeColors())
        dock.frame = NSRect(x: 0, y: 400, width: 640, height: 60)
        view.permissionDockOverlay = dock
        view.addSubview(dock)

        view.refreshFlowCards(force: true)
        guard let host = view.flowCardHostViews[1] else {
            return XCTFail("expected flow card host view to be mounted")
        }
        let hostIdx = view.subviews.firstIndex(of: host)!
        let stickyIdx = view.subviews.firstIndex(of: sticky)!
        let dockIdx = view.subviews.firstIndex(of: dock)!
        XCTAssertLessThan(hostIdx, stickyIdx, "flow card must stay below stickyCommandHeader")
        XCTAssertLessThan(hostIdx, dockIdx, "flow card must stay below permissionDockOverlay")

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
}
