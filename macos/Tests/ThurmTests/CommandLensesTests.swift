import XCTest
@testable import Thurm

@MainActor
final class CommandLensesTests: XCTestCase {
    func testLensViewDecodesKnownAndUnknownWidgetNodes() throws {
        let json = """
        {
            "pane": 3,
            "block_id": 42,
            "lens_id": "git.status",
            "title": "Git Status",
            "exit_code": 0,
            "updated_seq": 9,
            "nodes": [
                { "kind": "badge", "text": "clean", "tone": "success" },
                { "kind": "future_widget_kind", "foo": 123 }
            ]
        }
        """
        let view = try JSONDecoder().decode(CommandLensView.self, from: Data(json.utf8))
        XCTAssertEqual(view.pane, 3)
        XCTAssertEqual(view.blockId, 42)
        XCTAssertEqual(view.lensId, "git.status")
        XCTAssertEqual(view.title, "Git Status")
        XCTAssertEqual(view.exitCode, 0)
        XCTAssertEqual(view.updatedSeq, 9)
        XCTAssertEqual(view.nodes.count, 2)
        XCTAssertEqual(view.nodes[1], .unknown)
    }

    func testExtensionsStoreEnforcesCapRejectsStaleSeqAndClears() {
        let ext = Extensions()
        let host: HostId = "local"
        let pane = PaneKey(host, 5)

        for i in 1...70 {
            ext.storeLensView(
                CommandLensView(
                    pane: pane.id,
                    blockId: UInt64(i),
                    lensId: "git.status",
                    title: "Git Status",
                    updatedSeq: UInt64(i)
                ),
                host: host
            )
        }
        XCTAssertEqual(ext.lensViews(for: pane).count, CommandLensView.maxCachedPerPane)
        XCTAssertNil(ext.lensView(for: pane, blockId: 1))
        XCTAssertNotNil(ext.lensView(for: pane, blockId: 70))

        // Older seq must not overwrite newer seq.
        ext.storeLensView(
            CommandLensView(
                pane: pane.id,
                blockId: 70,
                lensId: "stale.lens",
                title: "Stale",
                updatedSeq: 5
            ),
            host: host
        )
        XCTAssertEqual(ext.lensView(for: pane, blockId: 70)?.lensId, "git.status")

        ext.clearLenses(for: pane)
        XCTAssertTrue(ext.lensViews(for: pane).isEmpty)

        ext.storeLensView(
            CommandLensView(pane: 9, blockId: 1, lensId: "cargo.test", title: "Cargo Test", updatedSeq: 1),
            host: host
        )
        ext.clearLenses(for: host)
        XCTAssertTrue(ext.lensViews(for: PaneKey(host, 9)).isEmpty)
    }

    func testStickyCommandHeaderShowsNativeRawToggleWhenLensAvailable() {
        let header = StickyCommandHeaderView(frame: NSRect(x: 0, y: 0, width: 600, height: StickyCommandHeaderView.height))
        let block = CommandBlockInfo(
            id: 12,
            phase: .finished,
            command: "git status",
            exitCode: 0,
            durationMs: 42,
            folded: false,
            totalOutputLines: 4,
            hiddenOutputLines: 0,
            promptAbsRow: 0,
            commandAbsRow: 0,
            outputAbsRow: 1,
            endAbsRow: 4,
            viewportPromptRow: 0,
            viewportEndRow: 4
        )
        let lens = CommandLensView(pane: 1, blockId: 12, lensId: "git.status", title: "Git Status", updatedSeq: 1)
        let theme = Theme(
            name: "test-dark",
            foreground: 0xcdd6f4,
            background: 0x1e1e2e,
            cursor: 0xf5e0dc,
            cursorText: 0x1e1e2e,
            selectionForeground: 0x1e1e2e,
            selectionBackground: 0xf5e0dc,
            palette: []
        )
        let chrome = ChromePalette(theme: theme)

        header.update(block: block, chrome: chrome, lens: nil, showingLens: false)
        XCTAssertNil(header.currentLens)
        XCTAssertFalse(header.showingLens)

        header.update(block: block, chrome: chrome, lens: lens, showingLens: false)
        XCTAssertEqual(header.currentLens?.lensId, "git.status")
        XCTAssertFalse(header.showingLens)

        header.update(block: block, chrome: chrome, lens: lens, showingLens: true)
        XCTAssertTrue(header.showingLens)

        header.update(block: block, chrome: chrome, lens: nil, showingLens: false)
        XCTAssertNil(header.currentLens)
        XCTAssertFalse(header.showingLens)
    }

    func testLensViewDecodeSanitizesTitleAndLensId() throws {
        let json = """
        {
            "pane": 1,
            "block_id": 2,
            "lens_id": "bad id!\\u001b[31m",
            "title": "Git\\u001b[31m\\nStatus\\u202e",
            "updated_seq": 3,
            "nodes": []
        }
        """
        let view = try JSONDecoder().decode(CommandLensView.self, from: Data(json.utf8))
        XCTAssertEqual(view.lensId, "")
        XCTAssertFalse(view.title.contains("\u{001B}"))
        XCTAssertFalse(view.title.contains("\n"))
        XCTAssertFalse(view.title.contains("\u{202E}"))
        XCTAssertTrue(view.title.contains("Git"))
        XCTAssertTrue(view.title.contains("Status"))
    }
}
