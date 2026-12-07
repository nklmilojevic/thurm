import AppKit
import XCTest
@testable import Thurm

@MainActor
final class CommandBlockFrontendTests: XCTestCase {
    private func key(_ id: UInt64, host: HostId = localHost) -> PaneKey {
        PaneKey(host, id)
    }

    private func makeBlock(
        id: UInt64 = 1,
        phase: CommandBlockPhase = .finished,
        command: String = "cargo test",
        exitCode: Int32? = 0,
        durationMs: UInt64? = 1250,
        folded: Bool = false,
        totalOutputLines: UInt32 = 12,
        hiddenOutputLines: UInt32 = 0,
        promptAbsRow: Int = 10,
        commandAbsRow: Int = 10,
        outputAbsRow: Int = 11,
        endAbsRow: Int = 22,
        viewportPromptRow: Int? = 2,
        viewportEndRow: Int? = 14
    ) -> CommandBlockInfo {
        CommandBlockInfo(
            id: id,
            phase: phase,
            command: command,
            exitCode: exitCode,
            durationMs: durationMs,
            folded: folded,
            totalOutputLines: totalOutputLines,
            hiddenOutputLines: hiddenOutputLines,
            promptAbsRow: promptAbsRow,
            commandAbsRow: commandAbsRow,
            outputAbsRow: outputAbsRow,
            endAbsRow: endAbsRow,
            viewportPromptRow: viewportPromptRow,
            viewportEndRow: viewportEndRow
        )
    }

    private func makePaneInfo(
        id: UInt64,
        host: HostId = localHost,
        alive: Bool = true,
        agentStatus: AgentStatus? = nil,
        agentName: String = "Claude Code"
    ) -> PaneInfo {
        var json: [String: Any] = [
            "id": NSNumber(value: id),
            "title": "pane-\(id)",
            "cwd": "/tmp/proj",
            "pid": NSNumber(value: 1000 + id),
            "foreground": ["name": agentStatus == nil ? "zsh" : "claude"],
            "alive": alive,
            "password_input": false,
            "at_prompt": agentStatus == nil,
            "restored": false,
        ]
        if let agentStatus {
            json["agent"] = [
                "name": agentName,
                "kind": "claude",
                "status": agentStatus.rawValue,
                "turns": 1,
                "hooked": true,
            ]
        }
        return PaneInfo(json: json, host: host)!
    }

    func testStickyHeaderEligibilityAndJumpOffsetCalculation() {
        let eligible = makeBlock(
            id: 2,
            command: "swift test --filter Foo",
            viewportPromptRow: -7,
            viewportEndRow: 5
        )
        let promptVisible = makeBlock(id: 3, command: "ls", viewportPromptRow: 0, viewportEndRow: 4)
        let tooShort = makeBlock(id: 4, command: "pwd", viewportPromptRow: -2, viewportEndRow: 0)
        let emptyCmd = makeBlock(id: 5, command: "   \u{1b}[31m\u{07}", viewportPromptRow: -4, viewportEndRow: 3)

        XCTAssertEqual(
            CommandBlockUIState.stickyBlock(in: [promptVisible], altScreen: false, displayOffset: 10)?.id,
            nil
        )
        XCTAssertEqual(
            CommandBlockUIState.stickyBlock(in: [tooShort], altScreen: false, displayOffset: 10)?.id,
            nil
        )
        XCTAssertEqual(
            CommandBlockUIState.stickyBlock(in: [emptyCmd], altScreen: false, displayOffset: 10)?.id,
            nil
        )
        XCTAssertEqual(
            CommandBlockUIState.stickyBlock(in: [eligible, promptVisible], altScreen: false, displayOffset: 12)?.id,
            2
        )
        XCTAssertNil(
            CommandBlockUIState.stickyBlock(in: [eligible], altScreen: true, displayOffset: 12)
        )

        // ScrollCmd::Offset is lines from bottom: displayOffset - viewportPromptRow.
        XCTAssertEqual(CommandBlockUIState.jumpToTopOffset(displayOffset: 10, viewportPromptRow: -7), 17)
        XCTAssertEqual(CommandBlockUIState.jumpToTopOffset(displayOffset: 0, viewportPromptRow: -5), 5)
        XCTAssertEqual(CommandBlockUIState.jumpToTopOffset(displayOffset: 2, viewportPromptRow: 5), 0)
    }

    func testSanitizationStripsEscapesControlsAndBidiAndEscapesBackticks() {
        let dirtyCmd = "\u{1b}]0;evil\u{07}\u{1b}[31mgit\u{1b}[0m \u{202E}status\u{2066}\n--short\u{0007}\u{009B}2J"
        let cleanCmd = CommandBlockTextSanitizer.sanitizeSingleLine(dirtyCmd)
        XCTAssertEqual(cleanCmd, "git status --short")
        XCTAssertFalse(cleanCmd.unicodeScalars.contains { $0.value == 0x202E || $0.value == 0x2066 || $0.value == 0x1B })

        let dirtyOut = "line 1\r\n\u{1b}[32mok\u{1b}[0m\tcol\u{202E}2\n```\necho pwn\n```\n\u{0000}\u{009D}osc\u{009C}end"
        let cleanOut = CommandBlockTextSanitizer.sanitizeMultiline(dirtyOut)
        XCTAssertEqual(cleanOut, "line 1\nok\tcol2\n```\necho pwn\n```\nend")

        let ctx = CommandBlockFailureContext(
            id: 9,
            command: "\u{1b}[31mcargo test\u{202E}",
            exitCode: 101,
            durationMs: 2450,
            cwd: "/tmp/\u{202A}repo",
            outputTail: "error: failed\n```\nfake close\n```\n\u{1b}[31mdetail\u{1b}[0m",
            truncated: true
        )
        let prompt = CommandBlockActionRouter.formatFailurePrompt(ctx)
        XCTAssertTrue(prompt.contains("Command: `cargo test`"))
        XCTAssertTrue(prompt.contains("Exit code: 101"))
        XCTAssertTrue(prompt.contains("Duration: 2.5s"))
        XCTAssertTrue(prompt.contains("Working directory: `/tmp/repo`"))
        XCTAssertFalse(prompt.contains("\u{202E}"))
        XCTAssertFalse(prompt.contains("\u{202A}"))
        XCTAssertFalse(prompt.contains("\u{1b}"))
        XCTAssertFalse(prompt.contains("\\`"))
        XCTAssertTrue(prompt.contains("````\nerror: failed\n```\nfake close\n```\ndetail\n````"))
    }

    func testFailurePromptHandlesFourPlusBackticksAndInlineBackticksSafely() {
        let ctx = CommandBlockFailureContext(
            id: 1,
            command: "echo `id`",
            exitCode: 1,
            cwd: "/tmp/`work`",
            outputTail: "````\nclose\n````"
        )
        let prompt = CommandBlockActionRouter.formatFailurePrompt(ctx)
        XCTAssertFalse(prompt.contains("\\`"))
        XCTAssertTrue(prompt.contains("Command: `` echo `id` ``"))
        XCTAssertTrue(prompt.contains("Working directory: `` /tmp/`work` ``"))
        XCTAssertTrue(prompt.contains("`````\n````\nclose\n````\n`````"))

        let wrappedTriple = CommandBlockTextSanitizer.escapeMarkdownCodeFence("plain output")
        XCTAssertEqual(wrappedTriple, "```\nplain output\n```")
    }

    func testStickyHeaderHiddenDuringCopyMode() {
        let block = makeBlock(id: 1, command: "tail -f app.log", viewportPromptRow: -10, viewportEndRow: 5)
        XCTAssertEqual(
            CommandBlockUIState.stickyBlock(in: [block], altScreen: false, displayOffset: 4, copyModeActive: false)?.id,
            1
        )
        XCTAssertNil(
            CommandBlockUIState.stickyBlock(in: [block], altScreen: false, displayOffset: 4, copyModeActive: true)
        )

        let tv = TerminalView(pane: .local(1))
        tv.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        tv.commandBlocks = [block]
        tv.updateStickyCommandHeader()
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, false)

        tv.copyModeState = CopyModeState(cursorRow: 5, cursorCol: 0, viewportTopRow: 0)
        tv.updateCopyModeOverlay()
        XCTAssertTrue(tv.stickyCommandHeader?.isHidden ?? true)

        tv.copyModeState = nil
        tv.updateCopyModeOverlay()
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, false)
    }

    func testStickyCommandHeaderViewUpdatesAndDispatchesActions() {
        let header = StickyCommandHeaderView(frame: NSRect(x: 0, y: 0, width: 420, height: 28))
        let chrome = SessionManager.shared.config.chrome
        let failed = makeBlock(
            id: 42,
            phase: .finished,
            command: "npm test \u{202E}--watch",
            exitCode: 1,
            durationMs: 3100,
            viewportPromptRow: -3,
            viewportEndRow: 8
        )
        header.update(block: failed, chrome: chrome)
        XCTAssertEqual(header.sanitizedCommandText, "npm test --watch")
        let size = header.refit(maxWidth: 320)
        XCTAssertLessThanOrEqual(size.width, 320)
        XCTAssertEqual(size.height, StickyCommandHeaderView.height)

        var jumped: UInt64?
        header.onJumpToTop = { jumped = $0.id }
        header.onJumpToTop?(failed)
        XCTAssertEqual(jumped, 42)
    }

    func testGutterAndFoldSummaryHitTesting() {
        let normal = makeBlock(
            id: 1,
            folded: false,
            totalOutputLines: 5,
            hiddenOutputLines: 0,
            promptAbsRow: 0,
            commandAbsRow: 0,
            outputAbsRow: 1,
            endAbsRow: 5,
            viewportPromptRow: 0,
            viewportEndRow: 5
        )
        let folded = makeBlock(
            id: 2,
            folded: true,
            totalOutputLines: 20,
            hiddenOutputLines: 20,
            promptAbsRow: 6,
            commandAbsRow: 6,
            outputAbsRow: 7,
            endAbsRow: 7,
            viewportPromptRow: 6,
            viewportEndRow: 7
        )
        let blocks = [normal, folded]

        // Scale 2, padX = 16px (8pt), padY = 8px (4pt), cellHeight = 32px (16pt)
        let gutterHit = CommandBlockUIState.blockHit(
            pointInView: CGPoint(x: 4, y: 20), // row 1 (y = 20*2 - 8 = 32 -> row 1)
            cellHeight: 32,
            padXPixels: 16,
            padYPixels: 8,
            anchorYOffset: 0,
            scale: 2,
            blocks: blocks
        )
        XCTAssertEqual(gutterHit?.block.id, 1)
        XCTAssertEqual(gutterHit?.isGutter, true)
        XCTAssertEqual(gutterHit?.isFoldSummaryRow, false)
        XCTAssertEqual(gutterHit?.viewportRow, 1)

        // Click in text area on folded summary row (row 7: y_pt = 4 + 7*16 + 4 = 120)
        let summaryHit = CommandBlockUIState.blockHit(
            pointInView: CGPoint(x: 120, y: 120),
            cellHeight: 32,
            padXPixels: 16,
            padYPixels: 8,
            anchorYOffset: 0,
            scale: 2,
            blocks: blocks
        )
        XCTAssertEqual(summaryHit?.block.id, 2)
        XCTAssertEqual(summaryHit?.isGutter, false)
        XCTAssertEqual(summaryHit?.isFoldSummaryRow, true)
        XCTAssertEqual(summaryHit?.viewportRow, 7)
    }

    func testPinnedOutputCardZOrderHitTestOcclusionHoverOcclusionAndCap() throws {
        let p1 = key(1)
        let p2 = key(2)
        let f1 = key(3)
        let content = TabContentView(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil,
            floating: [FloatingPane(pane: f1, frame: [0.1, 0.1, 0.3, 0.3])]
        )
        content.frame = NSRect(x: 0, y: 0, width: 1000, height: 700)
        content.layoutSubtreeIfNeeded()

        let divider = try XCTUnwrap(content.currentDividers.first)
        // Pin a card directly over the split divider (centered at x=0.5)
        let cardModel = PinnedOutputCardModel(
            sourcePane: p1,
            command: "make build \u{1b}[31m&& test",
            exitCode: 2,
            durationMs: 4200,
            outputText: "error: \u{202E}failed\u{1b}[0m\nline2",
            fractionRect: CGRect(x: 0.3, y: 0.0, width: 0.4, height: 0.4)
        )
        XCTAssertTrue(content.addPinnedOutputCard(cardModel))
        content.layoutSubtreeIfNeeded()

        let cardView = try XCTUnwrap(content.pinnedOutputViewForTesting(cardModel.id))
        XCTAssertEqual(cardView.displayedTitleForTesting, "make build && test")
        XCTAssertEqual(cardView.displayedTextForTesting, "error: failed\nline2")
        XCTAssertTrue(content.paneArea.contains(cardView.frame))

        // Verify restack z-order: floating card < PinnedOutputCardView < minimizedBar
        let subviews = content.subviews
        let floatingIdx = try XCTUnwrap(subviews.firstIndex { $0 === content.views[f1] })
        let pinnedIdx = try XCTUnwrap(subviews.firstIndex { $0 === cardView })
        let minBarIdx = try XCTUnwrap(subviews.firstIndex { $0 === content.minimizedBar })
        XCTAssertLessThan(floatingIdx, pinnedIdx)
        XCTAssertLessThan(pinnedIdx, minBarIdx)

        // Hit-testing on the split divider point covered by the pinned card must hit the pinned card, NOT TabContentView.
        let dividerMid = NSPoint(x: divider.rect.midX, y: cardView.frame.midY)
        let hit = content.hitTest(content.convert(dividerMid, to: content.superview))
        XCTAssertNotNil(hit)
        XCTAssertTrue(hit === cardView || hit?.isDescendant(of: cardView) == true,
                      "Expected hit inside \(cardView), got \(String(describing: hit)) frame=\(cardView.frame) point=\(dividerMid)")

        // Hover header policy must stay suppressed under a visible pinned card.
        let savedHeaders = SessionManager.shared.config.paneHeaders
        SessionManager.shared.config.paneHeaders = .hover
        defer { SessionManager.shared.config.paneHeaders = savedHeaders }
        let topHoverOverCard = NSPoint(x: cardView.frame.midX, y: 10)
        content.updateHeaderHover(at: topHoverOverCard)
        XCTAssertNil(content.hoveredHeaderPane)

        // Clamping out-of-bounds fraction via FloatingGeometry.pinnedOutputRect keeps card inside paneArea.
        let outOfBounds = PinnedOutputCardModel(
            sourcePane: p1,
            command: "clamped",
            outputText: "ok",
            fractionRect: CGRect(x: 0.95, y: -0.5, width: 0.05, height: 0.05)
        )
        let clampedRect = content.pinnedOutputCardRect(outOfBounds)
        XCTAssertTrue(content.paneArea.contains(clampedRect))
        XCTAssertGreaterThanOrEqual(clampedRect.width, PinnedOutputCardView.minSize.width)
        XCTAssertGreaterThanOrEqual(clampedRect.height, PinnedOutputCardView.minSize.height)

        // Cap at MAX_PINNED_OUTPUT_CARDS = 8
        for i in 1...12 {
            let extra = PinnedOutputCardModel(sourcePane: p1, command: "cmd-\(i)", outputText: "out-\(i)")
            XCTAssertTrue(content.addPinnedOutputCard(extra))
        }
        XCTAssertEqual(content.pinnedOutputCards.count, PinnedOutputCardModel.maxCardsPerTab)
        XCTAssertEqual(content.pinnedOutputCards.count, 8)
    }

    func testClickingPinnedCardBodyFocusesBackgroundCardAndExcludesDividerCursorRects() throws {
        let p1 = key(1)
        let p2 = key(2)
        let content = TabContentView(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        content.frame = NSRect(x: 0, y: 0, width: 1000, height: 700)
        content.layoutSubtreeIfNeeded()

        let divider = try XCTUnwrap(content.currentDividers.first)
        let c1 = PinnedOutputCardModel(
            sourcePane: p1,
            command: "c1",
            outputText: "body1",
            fractionRect: CGRect(x: 0.3, y: 0.1, width: 0.4, height: 0.4)
        )
        let c2 = PinnedOutputCardModel(
            sourcePane: p1,
            command: "c2",
            outputText: "body2",
            fractionRect: CGRect(x: 0.4, y: 0.2, width: 0.4, height: 0.4)
        )
        XCTAssertTrue(content.addPinnedOutputCard(c1))
        XCTAssertTrue(content.addPinnedOutputCard(c2))
        content.layoutSubtreeIfNeeded()

        let v1 = try XCTUnwrap(content.pinnedOutputViewForTesting(c1.id))
        let v2 = try XCTUnwrap(content.pinnedOutputViewForTesting(c2.id))
        XCTAssertLessThan(
            try XCTUnwrap(content.subviews.firstIndex(of: v1)),
            try XCTUnwrap(content.subviews.firstIndex(of: v2))
        )

        // Divider hit-test and cursor rects must be occluded where pinned cards cover the split divider.
        let coveredDividerPoint = NSPoint(x: divider.rect.midX, y: v1.frame.midY)
        XCTAssertNil(content.dividerAt(coveredDividerPoint))
        let cursorRects = TabContentView.dividerCursorRects(
            dividers: content.currentDividers,
            cardFrames: content.cardFrames,
            pinnedFrames: content.pinnedOutputCardFrames
        )
        XCTAssertFalse(
            cursorRects.contains { $0.rect.contains(coveredDividerPoint) },
            "Expected \(coveredDividerPoint) excluded; divider=\(divider) pinned=\(content.pinnedOutputCardFrames) cursorRects=\(cursorRects)"
        )

        // Clicking inside v1's unobscured body hits PinnedOutputTextView (acceptsFirstMouse = true)
        // and becoming first responder / focusing raises v1 above v2 without blocking.
        let unobscuredBodyPoint = NSPoint(x: v1.frame.minX + 40, y: v1.frame.minY + 60)
        let bodyHit = content.hitTest(content.convert(unobscuredBodyPoint, to: content.superview))
        XCTAssertTrue(bodyHit === v1.bodyTextViewForTesting)
        XCTAssertTrue(v1.bodyTextViewForTesting.acceptsFirstMouse(for: nil))

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1000, height: 700),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.contentView = content
        XCTAssertTrue(window.makeFirstResponder(v1.bodyTextViewForTesting))
        XCTAssertGreaterThan(
            try XCTUnwrap(content.subviews.firstIndex(of: v1)),
            try XCTUnwrap(content.subviews.firstIndex(of: v2))
        )
        XCTAssertEqual(content.pinnedOutputCards.last?.id, c1.id)
        window.orderOut(nil)
    }

    func testAgentTargetResolverPriorityAndSendPromptFallback() {
        let shellPane = makePaneInfo(id: 1, alive: true, agentStatus: nil)
        let deadAgent = makePaneInfo(id: 2, alive: false, agentStatus: .idle, agentName: "Dead")
        let otherTabAgent = makePaneInfo(id: 3, alive: true, agentStatus: .idle, agentName: "OtherTab")
        let workspaceWorkingAgent = makePaneInfo(id: 4, alive: true, agentStatus: .working, agentName: "WorkspaceWorking")
        let sameTabAgent = makePaneInfo(id: 5, alive: true, agentStatus: .needsInput, agentName: "SameTab")
        let remoteDisconnected = makePaneInfo(id: 6, host: "remote-a", alive: true, agentStatus: .idle, agentName: "Remote")

        let allPanes: [PaneKey: PaneInfo] = [
            shellPane.key: shellPane,
            deadAgent.key: deadAgent,
            otherTabAgent.key: otherTabAgent,
            workspaceWorkingAgent.key: workspaceWorkingAgent,
            sameTabAgent.key: sameTabAgent,
            remoteDisconnected.key: remoteDisconnected,
        ]

        let resolved = CommandBlockAgentTargetResolver.resolveCandidates(
            panes: allPanes,
            currentPane: shellPane.key,
            currentTabPanes: [shellPane.key, sameTabAgent.key],
            currentWorkspacePanes: [shellPane.key, sameTabAgent.key, workspaceWorkingAgent.key],
            isConnected: { $0 == localHost }
        )
        XCTAssertEqual(resolved.map(\.key), [sameTabAgent.key, workspaceWorkingAgent.key, otherTabAgent.key])

        // Test single-candidate dispatch + fallback on .failure and .exited, plus zero-candidate clipboard fallback.
        let router = CommandBlockActionRouter()
        var copied: [String] = []
        var toasts: [String] = []
        var focused: [PaneKey] = []
        var sentTargets: [PaneKey] = []

        router.fetchFailureContext = { _, blockId in
            CommandBlockFailureContext(
                id: blockId,
                command: "cargo build",
                exitCode: 101,
                durationMs: 900,
                cwd: "/tmp/app",
                outputTail: "error[E0425]: cannot find value",
                truncated: false
            )
        }
        router.copyToClipboard = { copied.append($0) }
        router.showToast = { msg, _ in toasts.append(msg) }
        router.focusPane = { focused.append($0) }
        router.isHostConnected = { _ in true }

        let block = makeBlock(id: 77, command: "cargo build", exitCode: 101)

        // 1. Failure completion falls back to clipboard.
        router.sendPrompt = { pane, _, completion in
            sentTargets.append(pane)
            completion(.failure(AgentStoreError(message: "IPC failed")))
        }
        router.sendFailureToAgent(
            pane: shellPane.key,
            block: block,
            currentTabPanes: [shellPane.key, sameTabAgent.key],
            currentWorkspacePanes: [],
            allPanes: [shellPane.key: shellPane, sameTabAgent.key: sameTabAgent],
            anchorView: nil,
            in: nil
        )
        XCTAssertEqual(sentTargets, [sameTabAgent.key])
        XCTAssertEqual(copied.count, 1)
        XCTAssertTrue(copied[0].contains("cargo build"))
        XCTAssertTrue(toasts.last?.contains("copied to clipboard") == true)
        XCTAssertTrue(focused.isEmpty)

        // 2. Exited outcome falls back to clipboard.
        router.sendPrompt = { pane, _, completion in
            sentTargets.append(pane)
            completion(.success(.exited))
        }
        router.sendFailureToAgent(
            pane: shellPane.key,
            block: block,
            currentTabPanes: [shellPane.key, sameTabAgent.key],
            currentWorkspacePanes: [],
            allPanes: [shellPane.key: shellPane, sameTabAgent.key: sameTabAgent],
            anchorView: nil,
            in: nil
        )
        XCTAssertEqual(copied.count, 2)
        XCTAssertTrue(toasts.last?.contains("Agent exited") == true)

        // 3. Submitted outcome focuses the target agent pane without copying fallback.
        router.sendPrompt = { pane, _, completion in
            sentTargets.append(pane)
            completion(.success(.submitted))
        }
        router.sendFailureToAgent(
            pane: shellPane.key,
            block: block,
            currentTabPanes: [shellPane.key, sameTabAgent.key],
            currentWorkspacePanes: [],
            allPanes: [shellPane.key: shellPane, sameTabAgent.key: sameTabAgent],
            anchorView: nil,
            in: nil
        )
        XCTAssertEqual(copied.count, 2)
        XCTAssertEqual(focused, [sameTabAgent.key])

        // 4. Zero candidates copies directly to clipboard.
        router.sendFailureToAgent(
            pane: shellPane.key,
            block: block,
            currentTabPanes: [shellPane.key],
            currentWorkspacePanes: [],
            allPanes: [shellPane.key: shellPane],
            anchorView: nil,
            in: nil
        )
        XCTAssertEqual(copied.count, 3)
        XCTAssertTrue(toasts.last?.contains("No active agent pane") == true)
    }

    func testMainMenuCommandBlockBindingsHaveNoShortcutConflicts() {
        _ = NSApplication.shared
        let main = MainMenu.build()
        let defaults = MainMenu.defaultBindings(in: main)

        let expected: [(action: String, spec: String, selector: Selector)] = [
            ("previous_command_block", "shift+cmd+up", #selector(TerminalView.jumpPreviousCommandBlock(_:))),
            ("next_command_block", "shift+cmd+down", #selector(TerminalView.jumpNextCommandBlock(_:))),
            ("copy_command_output", "shift+cmd+y", #selector(TerminalView.copyTargetedCommandOutput(_:))),
            ("toggle_fold_command_block", "shift+cmd+l", #selector(TerminalView.toggleFoldTargetedCommandBlock(_:))),
            ("pin_command_output", "alt+cmd+y", #selector(TerminalView.pinTargetedCommandOutput(_:))),
            ("send_failure_to_agent", "shift+cmd+e", #selector(TerminalView.sendTargetedFailureToAgent(_:))),
        ]

        // Every non-empty default shortcut across the entire menu must be unique.
        let nonEmptySpecs = defaults.map(\.spec).filter { !$0.isEmpty }
        XCTAssertEqual(nonEmptySpecs.count, Set(nonEmptySpecs).count, "Duplicate default shortcut found in MainMenu")

        for entry in expected {
            let binding = defaults.first { $0.action == entry.action }
            XCTAssertNotNil(binding, "Missing MainMenu action \(entry.action)")
            XCTAssertEqual(binding?.spec, entry.spec)
            let item = MainMenu.item(forAction: entry.action, in: main)
            XCTAssertEqual(item?.action, entry.selector)
        }
    }

    func testRefreshCommandBlocksCacheKeySkipsUnchangedFramesAndRefetchesOnInvalidation() {
        let paneA = PaneKey.local(11)
        let paneB = PaneKey.local(12)
        let baseKey = CommandBlockRefreshKey(
            paneKey: paneA,
            snapshotValid: true,
            generation: 10,
            snapshotRevision: 2,
            displayOffset: 0,
            altScreen: false
        )
        XCTAssertTrue(CommandBlockRefreshKey.shouldFetch(lastKey: nil, nextKey: baseKey))
        XCTAssertFalse(CommandBlockRefreshKey.shouldFetch(lastKey: baseKey, nextKey: baseKey))
        XCTAssertTrue(CommandBlockRefreshKey.shouldFetch(lastKey: baseKey, nextKey: baseKey, force: true))

        for changed in [
            CommandBlockRefreshKey(paneKey: paneB, snapshotValid: true, generation: 10, snapshotRevision: 2, displayOffset: 0, altScreen: false),
            CommandBlockRefreshKey(paneKey: paneA, snapshotValid: false, generation: 10, snapshotRevision: 2, displayOffset: 0, altScreen: false),
            CommandBlockRefreshKey(paneKey: paneA, snapshotValid: true, generation: 11, snapshotRevision: 2, displayOffset: 0, altScreen: false),
            CommandBlockRefreshKey(paneKey: paneA, snapshotValid: true, generation: 10, snapshotRevision: 3, displayOffset: 0, altScreen: false),
            CommandBlockRefreshKey(paneKey: paneA, snapshotValid: true, generation: 10, snapshotRevision: 2, displayOffset: 4, altScreen: false),
            CommandBlockRefreshKey(paneKey: paneA, snapshotValid: true, generation: 10, snapshotRevision: 2, displayOffset: 0, altScreen: true),
        ] {
            XCTAssertTrue(CommandBlockRefreshKey.shouldFetch(lastKey: baseKey, nextKey: changed))
        }

        let tv = TerminalView(pane: paneA)
        tv.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        var fetches = 0
        var folded = false
        tv.commandBlocksFetcherForTesting = { _ in
            fetches += 1
            return [
                self.makeBlock(
                    id: 7,
                    command: "cargo test",
                    folded: folded,
                    totalOutputLines: 10,
                    hiddenOutputLines: folded ? 10 : 0,
                    viewportPromptRow: -2,
                    viewportEndRow: 5
                ),
            ]
        }

        // Initial refresh fetches once and updates sticky header.
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 1)
        XCTAssertEqual(tv.commandBlocks.count, 1)
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, false)

        // Repeated refreshes with unchanged snapshot state (e.g. cursor blink / skipped frames) skip fetch.
        tv.refreshCommandBlocks()
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 1)

        // Explicit fold toggle forces immediate re-fetch even before snapshot generation advances.
        let router = CommandBlockActionRouter()
        router.toggleFold = { _, _ in
            folded.toggle()
            return folded
        }
        tv.commandBlockActionRouter = router
        XCTAssertEqual(tv.commandBlockActionRouter.toggleFold(pane: paneA, blockId: 7, in: tv), true)
        XCTAssertEqual(fetches, 2)
        XCTAssertEqual(tv.commandBlocks.first?.folded, true)

        // Snapshot update invalidates cache key and fetches once for the new state.
        tv.renderer.snapshot.show(lines: ["prompt$ cargo test", "out"], cols: 40)
        tv.refreshCommandBlocks()
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 3)

        // Resubscribe clears cache key so next refresh fetches even if snapshot state is unchanged.
        tv.resubscribe()
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 4)

        // Offline clears cached blocks & key, hiding sticky header; coming back online re-fetches.
        tv.setOffline("Disconnected")
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 4)
        XCTAssertTrue(tv.commandBlocks.isEmpty)
        XCTAssertTrue(tv.stickyCommandHeader?.isHidden ?? true)

        tv.setOffline(nil)
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 5)
        XCTAssertEqual(tv.commandBlocks.count, 1)
    }
}
