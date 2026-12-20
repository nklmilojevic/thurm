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
        XCTAssertEqual(view.nodes[0], .badge(text: "clean", tone: .success, icon: nil))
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

    func testStickyCommandHeaderShowsNativeRawToggleWhenLensAvailable() throws {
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

        let findToggleButton: (NSView) -> NSButton? = { root in
            var stack = [root]
            while let v = stack.popLast() {
                if let btn = v as? NSButton, btn.accessibilityIdentifier() == "command-lens-toggle" {
                    return btn
                }
                stack.append(contentsOf: v.subviews)
            }
            return nil
        }
        let toggle = try XCTUnwrap(findToggleButton(header))

        header.update(block: block, chrome: chrome, lens: nil, showingLens: false)
        XCTAssertNil(header.currentLens)
        XCTAssertFalse(header.showingLens)
        XCTAssertTrue(toggle.isHidden)

        header.update(block: block, chrome: chrome, lens: lens, showingLens: false)
        XCTAssertEqual(header.currentLens?.lensId, "git.status")
        XCTAssertFalse(header.showingLens)
        XCTAssertFalse(toggle.isHidden)
        XCTAssertEqual(toggle.title, "Native")

        header.update(block: block, chrome: chrome, lens: lens, showingLens: true)
        XCTAssertTrue(header.showingLens)
        XCTAssertFalse(toggle.isHidden)
        XCTAssertEqual(toggle.title, "Raw")

        header.update(block: block, chrome: chrome, lens: nil, showingLens: false)
        XCTAssertNil(header.currentLens)
        XCTAssertFalse(header.showingLens)
        XCTAssertTrue(toggle.isHidden)
    }

    func testFetchLensesIgnoresDisconnectedReplyReconcilesRemovalsAndRespectsClearWatermark() {
        let ext = Extensions()
        let host: HostId = "remote-a"
        let pane = PaneKey(host, 7)

        // Seed existing view.
        ext.storeLensView(
            CommandLensView(pane: pane.id, blockId: 10, lensId: "git.status", title: "Old", updatedSeq: 5),
            host: host
        )
        XCTAssertNotNil(ext.lensView(for: pane, blockId: 10))

        // #55: Empty successful fetch reconciles/removes stale cached entry.
        var heldCompletion: ((Any?, String?) -> Void)?
        ext.performExtCall = { method, _, _, _, completion in
            XCTAssertEqual(method, "lenses.get")
            heldCompletion = completion
        }
        ext.fetchLenses(for: pane)
        heldCompletion?([], nil)
        XCTAssertNil(ext.lensView(for: pane, blockId: 10))

        // #54: Held RPC completion across disconnected(host:) must be ignored.
        ext.fetchLenses(for: pane)
        let staleConnCompletion = heldCompletion
        ext.disconnected(host: host)
        staleConnCompletion?([[
            "pane": 7,
            "block_id": 11,
            "lens_id": "git.status",
            "title": "Stale",
            "updated_seq": 99,
            "nodes": [],
        ]], nil)
        XCTAssertNil(ext.lensView(for: pane, blockId: 11))

        // #56: lens_cleared watermark rejects older delayed fetch snapshot even when cache was empty.
        ext.fetchLenses(for: pane)
        let delayedBeforeClear = heldCompletion
        ext.clearLenses(for: pane, blockId: nil, seq: 20)
        delayedBeforeClear?([[
            "pane": 7,
            "block_id": 12,
            "lens_id": "git.status",
            "title": "Pre-clear",
            "updated_seq": 15,
            "nodes": [],
        ]], nil)
        XCTAssertNil(ext.lensView(for: pane, blockId: 12))
    }

    func testShortBlockExposesNativeViewContextMenuAction() throws {
        let pane = PaneKey("local", 42)
        let view = TerminalView(pane: pane)
        let shortBlock = CommandBlockInfo(
            id: 1,
            daemonId: 99,
            phase: .finished,
            command: "git status",
            exitCode: 0,
            totalOutputLines: 1,
            promptAbsRow: 0,
            commandAbsRow: 0,
            outputAbsRow: 1,
            endAbsRow: 1,
            viewportPromptRow: 0,
            viewportEndRow: 1
        )
        let lens = CommandLensView(pane: pane.id, blockId: 99, lensId: "git.status", title: "Git Status", updatedSeq: 1)
        Extensions.shared.storeLensView(lens, host: pane.host)
        defer { Extensions.shared.clearLenses(for: pane) }

        let menu = view.commandBlockActionMenu(for: shortBlock)
        XCTAssertTrue(menu.items.contains { $0.title == "Show Native View" })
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

    func testOverlappingFetchLensesSerializesAndPreventsOlderEmptyOverwrite() throws {
        let host: HostId = "lens-overlap-host"
        let pane = PaneKey(host, 55)
        let ext = Extensions()
        var completions: [(Any?, String?) -> Void] = []
        ext.performExtCall = { method, _, _, _, completion in
            XCTAssertEqual(method, "lenses.get")
            if let completion {
                completions.append(completion)
            }
        }

        var firstDone = false
        var secondDone = false
        ext.fetchLenses(for: pane) { _ in firstDone = true }
        ext.fetchLenses(for: pane) { _ in secondDone = true }
        // Only one RPC should be in flight at a time.
        XCTAssertEqual(completions.count, 1)

        // First (older) snapshot returns empty; queued refresh fires next.
        completions.removeFirst()([], nil)
        XCTAssertEqual(completions.count, 1)
        XCTAssertFalse(firstDone)
        XCTAssertFalse(secondDone)

        // Second (newer) snapshot returns populated lens and wins.
        completions.removeFirst()([[
            "pane": 55,
            "block_id": 7,
            "lens_id": "git.status",
            "title": "Git Status",
            "updated_seq": 3,
            "nodes": [],
        ]], nil)
        XCTAssertTrue(firstDone)
        XCTAssertTrue(secondDone)
        XCTAssertEqual(ext.lensView(for: pane, blockId: 7)?.title, "Git Status")
    }
}
