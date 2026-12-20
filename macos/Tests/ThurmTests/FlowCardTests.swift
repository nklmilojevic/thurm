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
}
