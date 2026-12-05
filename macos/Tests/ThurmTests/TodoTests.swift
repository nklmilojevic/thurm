import XCTest
@testable import Thurm

final class TodoTests: XCTestCase {
    func testTodoListDecodeAndSummary() {
        let json: [String: Any] = [
            "list": ["pane": 42],
            "groups": [
                [
                    "title": "Build",
                    "items": [
                        ["id": 1, "text": "Wire protocol", "status": "done"],
                        ["id": 2, "text": "Build inspector", "status": "active"],
                        ["id": 3, "text": "Ship iOS", "status": "pending"],
                    ],
                ],
                [
                    "title": "Override",
                    "progress": 0.75,
                    "items": [
                        ["id": 4, "text": "Verify", "status": "pending"],
                    ],
                ],
            ],
            "next_id": 5,
            "rev": 3,
            "updated_at_ms": 1_700_000_000_000,
        ]

        let list = TodoList.decode(json)
        XCTAssertNotNil(list)
        XCTAssertEqual(list?.list, .pane(42))
        XCTAssertEqual(list?.groups.count, 2)
        XCTAssertEqual(list?.groups[0].progressFraction ?? -1, 0.5, accuracy: 0.001)
        XCTAssertEqual(list?.groups[1].progressFraction ?? -1, 0.75, accuracy: 0.001)

        let summary = list!.summary
        XCTAssertEqual(summary.done, 1)
        XCTAssertEqual(summary.active, 1)
        XCTAssertEqual(summary.total, 4)
        XCTAssertEqual(summary.progress, 1.5 / 4.0, accuracy: 0.001)
        XCTAssertEqual(summary.activeText, "Build inspector")
        XCTAssertFalse(summary.isAllDone)
    }

    func testNamedListKeyRoundTrip() {
        let named = TodoListKey.decode(["named": "sprint-1"])
        XCTAssertEqual(named, .named("sprint-1"))
        XCTAssertEqual(named?.storageKey, "named:sprint-1")
        XCTAssertEqual(named?.displayLabel, "sprint-1")
        XCTAssertNil(TodoListKey.decode(["named": ""]))
    }

    func testFuzzyMatcherSmartCaseAndMultiTerm() {
        let m1 = TodoFuzzyMatch.matchIndices(query: "bld ins", in: "Build inspector view")
        XCTAssertNotNil(m1)
        XCTAssertEqual(m1?.count, 6)

        // Smart case: uppercase letter requires exact case match.
        XCTAssertNotNil(TodoFuzzyMatch.matchIndices(query: "Build", in: "Build inspector"))
        XCTAssertNil(TodoFuzzyMatch.matchIndices(query: "Build", in: "build inspector"))

        // Order independent across space-separated terms.
        XCTAssertNotNil(TodoFuzzyMatch.matchIndices(query: "view bld", in: "Build inspector view"))
        XCTAssertNil(TodoFuzzyMatch.matchIndices(query: "xyz", in: "Build inspector view"))
    }

    @MainActor
    func testTodoStoreEventLifecycleAndHostIsolation() {
        let store = TodoStore.shared
        let host = "test-host-todo"
        defer { store.clearHost(host) }

        store.applyEvent([
            "list": ["pane": 9],
            "state": [
                "list": ["pane": 9],
                "groups": [
                    [
                        "title": "Tasks",
                        "items": [
                            ["id": 1, "text": "Step A", "status": "done"],
                            ["id": 2, "text": "Step B", "status": "active"],
                        ],
                    ],
                ],
                "next_id": 3,
                "rev": 1,
                "updated_at_ms": 123,
            ],
        ], host: host)

        let paneKey = PaneKey(host, 9)
        let summary = store.summary(for: paneKey)
        XCTAssertEqual(summary?.done, 1)
        XCTAssertEqual(summary?.active, 1)
        XCTAssertEqual(summary?.total, 2)

        // Clearing via state: null removes the checklist.
        store.applyEvent(["list": ["pane": 9], "state": NSNull()], host: host)
        XCTAssertNil(store.summary(for: paneKey))
    }

    @MainActor
    func testTodoStoreIgnoresStaleRevisionUpdates() {
        let store = TodoStore.shared
        let host = "test-host-todo-rev"
        defer { store.clearHost(host) }

        let newer = TodoList(
            list: .pane(11),
            groups: [TodoGroup(title: "Plan", progress: nil, items: [TodoItem(id: 1, text: "Newer", status: .done)])],
            nextID: 2,
            rev: 5,
            updatedAtMs: 200
        )
        let stale = TodoList(
            list: .pane(11),
            groups: [TodoGroup(title: "Plan", progress: nil, items: [TodoItem(id: 1, text: "Stale", status: .pending)])],
            nextID: 2,
            rev: 4,
            updatedAtMs: 100
        )
        store.applyUpdatedList(newer, host: host)
        store.applyUpdatedList(stale, host: host)
        XCTAssertEqual(store.list(host: host, key: .pane(11))?.rev, 5)
        XCTAssertEqual(store.list(host: host, key: .pane(11))?.groups.first?.items.first?.text, "Newer")
    }
}
