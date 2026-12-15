import AppKit
import CThurm
import Metal
import XCTest
@testable import Thurm

@MainActor
final class CommandBlockFrontendTests: XCTestCase {
    private var savedConfig: AppConfig?
    private var savedFontSettings: (@MainActor () -> (any FontSettings, CGFloat))?

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedConfig = SessionManager.shared.config
        let cfg = AppConfig()
        SessionManager.shared.config = cfg
        savedFontSettings = FontShaper.settings
        FontShaper.settings = { (cfg, 14) }
        FontShaper.invalidateAll()
    }

    override func tearDown() async throws {
        FontShaper.settings = savedFontSettings
        FontShaper.invalidateAll()
        if let savedConfig {
            SessionManager.shared.config = savedConfig
            self.savedConfig = nil
        }
        try await super.tearDown()
    }

    private func makeShaper() throws -> FontShaper {
        let device = try XCTUnwrap(MTLCreateSystemDefaultDevice(), "no Metal device")
        let fontURL = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("Resources/fonts/JetBrainsMono-Regular.ttf")
        CTFontManagerRegisterFontsForURL(fontURL as CFURL, .process, nil)
        let cfg = SessionManager.shared.config
        return try XCTUnwrap(FontShaper(config: cfg, fontSize: 14, scale: 2, device: device))
    }

    private func applySnapshot(
        to tv: TerminalView,
        displayOffset: UInt32,
        lines: [String] = Array(repeating: "output line", count: 24),
        cols: Int = 80,
        generation: UInt64 = 0,
        blocksGeneration: UInt64 = 0
    ) {
        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(lines.count)
        info.foreground = 0xCDD6F4
        info.background = 0x1E1E2E
        info.display_offset = displayOffset
        info.generation = generation
        info.blocks_generation = blocksGeneration
        var cells: [thurm_cell] = []
        cells.reserveCapacity(lines.count * cols)
        for line in lines {
            let scalars = Array(line.unicodeScalars.prefix(cols))
            for c in 0..<cols {
                var cell = thurm_cell()
                cell.ch = c < scalars.count ? scalars[c].value : 32
                cell.fg = info.foreground
                cell.bg = info.background
                cell.ul = kNoColor
                cell.flags = CellFlag.defaultBackground
                cells.append(cell)
            }
        }
        tv.renderer.snapshot.applyTestFrame(info: info, cells: cells)
    }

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
        applySnapshot(to: tv, displayOffset: 4)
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
        let testHost: HostId = "test-unconnected-blocks-host"
        let paneA = PaneKey(testHost, 11)
        let paneB = PaneKey(testHost, 12)
        let baseKey = CommandBlockRefreshKey(
            paneKey: paneA,
            snapshotValid: true,
            blocksGeneration: 10,
            displayOffset: 0,
            altScreen: false
        )
        XCTAssertTrue(CommandBlockRefreshKey.shouldFetch(lastKey: nil, nextKey: baseKey))
        XCTAssertFalse(CommandBlockRefreshKey.shouldFetch(lastKey: baseKey, nextKey: baseKey))
        XCTAssertTrue(CommandBlockRefreshKey.shouldFetch(lastKey: baseKey, nextKey: baseKey, force: true))

        for changed in [
            CommandBlockRefreshKey(paneKey: paneB, snapshotValid: true, blocksGeneration: 10, displayOffset: 0, altScreen: false),
            CommandBlockRefreshKey(paneKey: paneA, snapshotValid: false, blocksGeneration: 10, displayOffset: 0, altScreen: false),
            CommandBlockRefreshKey(paneKey: paneA, snapshotValid: true, blocksGeneration: 11, displayOffset: 0, altScreen: false),
            CommandBlockRefreshKey(paneKey: paneA, snapshotValid: true, blocksGeneration: 10, displayOffset: 4, altScreen: false),
            CommandBlockRefreshKey(paneKey: paneA, snapshotValid: true, blocksGeneration: 10, displayOffset: 0, altScreen: true),
        ] {
            XCTAssertTrue(CommandBlockRefreshKey.shouldFetch(lastKey: baseKey, nextKey: changed))
        }

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 600, height: 400),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        let tv = TerminalView(pane: paneA)
        tv.setOffline(nil)
        tv.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        tv.assumeVisibleForTesting = true
        window.contentView = tv
        defer {
            tv.assumeVisibleForTesting = false
            window.contentView = nil
            window.orderOut(nil)
        }
        applySnapshot(to: tv, displayOffset: 2, generation: 1, blocksGeneration: 5)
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

        // Same-line PTY output advances frame generation and snapshot revision, but keeps
        // blocks_generation unchanged: must NOT refetch command blocks.
        applySnapshot(
            to: tv,
            displayOffset: 2,
            lines: ["prompt$ cargo test", "spinner 50%"],
            cols: 40,
            generation: 2,
            blocksGeneration: 5
        )
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 1)

        // Explicit fold toggle forces immediate re-fetch even before blocks_generation advances.
        let router = CommandBlockActionRouter()
        router.toggleFold = { _, _ in
            folded.toggle()
            return folded
        }
        tv.commandBlockActionRouter = router
        XCTAssertEqual(tv.commandBlockActionRouter.toggleFold(pane: paneA, blockId: 7, in: tv), true)
        XCTAssertEqual(fetches, 2)
        XCTAssertEqual(tv.commandBlocks.first?.folded, true)

        // Block state transition advances blocks_generation and fetches once for the new state.
        applySnapshot(
            to: tv,
            displayOffset: 2,
            lines: ["prompt$ cargo test", "out"],
            cols: 40,
            generation: 3,
            blocksGeneration: 6
        )
        tv.refreshCommandBlocks()
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 3)

        // Scrollback offset change invalidates cache key and fetches once.
        applySnapshot(
            to: tv,
            displayOffset: 3,
            lines: ["prompt$ cargo test", "out"],
            cols: 40,
            generation: 4,
            blocksGeneration: 6
        )
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 4)

        // Resubscribe clears cache key so next refresh fetches even if snapshot state is unchanged.
        tv.resubscribe()
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 5)

        // Hiding and showing the hosted pane via visibilityChanged() clears cache key so next refresh fetches.
        XCTAssertNotNil(tv.lastCommandBlocksFetchKey)
        tv.isHidden = true
        tv.visibilityChanged()
        XCTAssertNil(tv.lastCommandBlocksFetchKey)

        tv.isHidden = false
        tv.visibilityChanged()
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 6)

        // Offline clears cached blocks & key, hiding sticky header; coming back online re-fetches.
        tv.setOffline("Disconnected")
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 6)
        XCTAssertTrue(tv.commandBlocks.isEmpty)
        XCTAssertTrue(tv.stickyCommandHeader?.isHidden ?? true)

        tv.setOffline(nil)
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 7)
        XCTAssertEqual(tv.commandBlocks.count, 1)
    }

    func testRunningStickyHeaderRefreshesAtOneHertzDuringSameLineUpdates() throws {
        let pane = PaneKey.local(13)
        let tv = TerminalView(pane: pane)
        tv.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        applySnapshot(to: tv, displayOffset: 2, lines: ["prompt$ long-build", "step 1"], cols: 40, generation: 1, blocksGeneration: 4)

        var now: CFTimeInterval = 100.0
        var phase: CommandBlockPhase = .running
        var durationMs: UInt64 = 2_000
        var fetches = 0
        tv.commandBlocksNowProviderForTesting = { now }
        tv.commandBlocksFetcherForTesting = { _ in
            fetches += 1
            return [
                self.makeBlock(
                    id: 19,
                    phase: phase,
                    command: "long-build",
                    exitCode: phase == .running ? nil : 0,
                    durationMs: durationMs,
                    totalOutputLines: 8,
                    viewportPromptRow: -2,
                    viewportEndRow: 5
                ),
            ]
        }

        // Initial refresh fetches once and displays the running sticky badge.
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 1)
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, false)
        let initialBlock = try XCTUnwrap(tv.stickyCommandHeader?.currentBlock)
        XCTAssertEqual(StickyCommandHeaderView.statusBadgeText(for: initialBlock), "running · 2.0s")

        // Sub-second same-line PTY updates keep blocks_generation unchanged and must NOT refetch.
        for step in 1...5 {
            now = 100.0 + Double(step) * 0.16
            durationMs = 2_000 + UInt64(step) * 160
            applySnapshot(
                to: tv,
                displayOffset: 2,
                lines: ["prompt$ long-build", "spinner \(step)"],
                cols: 40,
                generation: UInt64(1 + step),
                blocksGeneration: 4
            )
            tv.refreshCommandBlocks()
        }
        XCTAssertEqual(fetches, 1)

        // Once 1.0s elapses, the next refresh fetches once and updates the running elapsed badge.
        now = 101.0
        durationMs = 3_000
        applySnapshot(
            to: tv,
            displayOffset: 2,
            lines: ["prompt$ long-build", "spinner 6"],
            cols: 40,
            generation: 7,
            blocksGeneration: 4
        )
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 2)
        let tickedBlock = try XCTUnwrap(tv.stickyCommandHeader?.currentBlock)
        XCTAssertEqual(tickedBlock.durationMs, 3_000)
        XCTAssertEqual(StickyCommandHeaderView.statusBadgeText(for: tickedBlock), "running · 3.0s")

        // Immediately following sub-second frames stay throttled until the next 1.0s boundary.
        now = 101.5
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 2)

        // Completion advances blocks_generation before the 1.0s throttle expires: must fetch
        // immediately on a sub-second tick and transition to `.finished`, with no timer polls after.
        phase = .finished
        durationMs = 3_700
        now = 101.7
        applySnapshot(
            to: tv,
            displayOffset: 2,
            lines: ["prompt$ long-build", "done"],
            cols: 40,
            generation: 8,
            blocksGeneration: 5
        )
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 3)
        XCTAssertEqual(tv.stickyCommandHeader?.currentBlock?.phase, .finished)

        now = 110.0
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 3)
    }

    func testHiddenRunningStickyHeaderDoesNotPollAtOneHertz() {
        let prevMode = SessionManager.shared.config.commandBlocksStickyHeader
        defer { SessionManager.shared.config.commandBlocksStickyHeader = prevMode }

        let pane = PaneKey("test-unconnected-hidden-header", 14)
        let tv = TerminalView(pane: pane)
        tv.setOffline(nil)
        tv.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        applySnapshot(to: tv, displayOffset: 2, lines: ["prompt$ watch", "tick"], cols: 40, generation: 1, blocksGeneration: 4)

        var now: CFTimeInterval = 200.0
        var fetches = 0
        tv.commandBlocksNowProviderForTesting = { now }
        tv.commandBlocksFetcherForTesting = { _ in
            fetches += 1
            return [
                self.makeBlock(
                    id: 21,
                    phase: .running,
                    command: "watch",
                    exitCode: nil,
                    durationMs: 2_500,
                    totalOutputLines: 4,
                    viewportPromptRow: -2,
                    viewportEndRow: 5
                ),
            ]
        }

        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 1)
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, false)

        // Hide the sticky header through config `.off` and verify elapsed time without a key
        // change no longer triggers 1 Hz polling.
        SessionManager.shared.config.commandBlocksStickyHeader = .off
        tv.updateStickyCommandHeader()
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, true)

        now = 205.0
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 1)
    }

    func testPinOutputSamplesFreshDurationForRunningBlockWithoutBlocksGenerationBump() throws {
        let prevMode = SessionManager.shared.config.commandBlocksStickyHeader
        SessionManager.shared.config.commandBlocksStickyHeader = .off
        defer { SessionManager.shared.config.commandBlocksStickyHeader = prevMode }

        let pane = PaneKey("test-unconnected-pin-running", 15)
        let tv = TerminalView(pane: pane)
        tv.setOffline(nil)
        tv.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        applySnapshot(to: tv, displayOffset: 0, lines: ["prompt$ cargo bench", "10%"], cols: 40, generation: 1, blocksGeneration: 7)

        var currentDurationMs: UInt64 = 120
        var blockFetches = 0
        tv.commandBlocksFetcherForTesting = { _ in
            blockFetches += 1
            return [
                self.makeBlock(
                    id: 31,
                    phase: .running,
                    command: "cargo bench",
                    exitCode: nil,
                    durationMs: currentDurationMs,
                    totalOutputLines: 1,
                    viewportPromptRow: 0,
                    viewportEndRow: 1
                ),
            ]
        }

        tv.refreshCommandBlocks()
        XCTAssertEqual(blockFetches, 1)
        XCTAssertEqual(tv.commandBlocks.first?.durationMs, 120)

        // Same-line output advances time without advancing blocksGeneration; cached block stays stale.
        currentDurationMs = 8_400
        applySnapshot(to: tv, displayOffset: 0, lines: ["prompt$ cargo bench", "90%"], cols: 40, generation: 2, blocksGeneration: 7)
        tv.refreshCommandBlocks()
        XCTAssertEqual(blockFetches, 1)
        XCTAssertEqual(tv.commandBlocks.first?.durationMs, 120)

        // Pinning the running block samples fresh metadata by ID for durationMs.
        let router = CommandBlockActionRouter()
        var pinnedModels: [PinnedOutputCardModel] = []
        router.fetchOutputText = { _, _, _ in "90%" }
        router.pinCard = { model, _ in
            pinnedModels.append(model)
            return true
        }
        let cachedRunning = try XCTUnwrap(tv.commandBlocks.first)
        XCTAssertTrue(router.pinOutput(pane: pane, block: cachedRunning, in: tv))
        XCTAssertEqual(blockFetches, 2)
        XCTAssertEqual(pinnedModels.last?.durationMs, 8_400)

        // Pinning a running block during a synchronized update (when the overlay sync API
        // returns `.deferred`) must still sample fresh live duration matching live output,
        // rather than falling back to stale cached durationMs.
        currentDurationMs = 12_750
        var syncOverlayCalls = 0
        tv.commandBlocksResultFetcherForTesting = { _ in
            syncOverlayCalls += 1
            return .deferred
        }
        router.fetchOutputText = { _, _, _ in "99% live output" }
        XCTAssertTrue(router.pinOutput(pane: pane, block: cachedRunning, in: tv))
        XCTAssertEqual(syncOverlayCalls, 0, "pinOutput must use live metadata, not the sync-deferred overlay fetcher")
        XCTAssertEqual(blockFetches, 3)
        XCTAssertEqual(pinnedModels.last?.durationMs, 12_750)
        XCTAssertEqual(pinnedModels.last?.outputText, "99% live output")

        // Pinning a finished block preserves existing behavior without refetching blocks.
        let finished = makeBlock(
            id: 32,
            phase: .finished,
            command: "echo ok",
            exitCode: 0,
            durationMs: 420,
            totalOutputLines: 1,
            viewportPromptRow: 2,
            viewportEndRow: 3
        )
        XCTAssertTrue(router.pinOutput(pane: pane, block: finished, in: tv))
        XCTAssertEqual(blockFetches, 3)
        XCTAssertEqual(pinnedModels.last?.durationMs, 420)
    }

    func testCollapsedRunningStickyHeaderSkipsPollingAndResumesWhenWidened() throws {
        let prevBlink = SessionManager.shared.config.cursorBlink
        let prevMode = SessionManager.shared.config.commandBlocksStickyHeader
        SessionManager.shared.config.cursorBlink = false
        SessionManager.shared.config.commandBlocksStickyHeader = .scrollback
        defer {
            SessionManager.shared.config.cursorBlink = prevBlink
            SessionManager.shared.config.commandBlocksStickyHeader = prevMode
        }

        let pane = PaneKey("test-unconnected-collapsed-header", 18)
        let content = TabContentView(root: .leaf(pane), focused: pane, zoomed: nil)
        content.frame = NSRect(x: 0, y: 0, width: 340, height: 400)
        content.layoutSubtreeIfNeeded()
        let tv = try XCTUnwrap(content.views[pane])
        tv.setOffline(nil)

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 340, height: 400),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        tv.assumeVisibleForTesting = true
        window.contentView = content
        defer {
            content.hideFindBar()
            tv.detach()
            tv.assumeVisibleForTesting = false
            window.contentView = nil
            window.orderOut(nil)
        }

        applySnapshot(to: tv, displayOffset: 2, lines: ["prompt$ cargo build", "compiling..."], cols: 40, generation: 1, blocksGeneration: 3)
        var now: CFTimeInterval = 500.0
        var durationMs: UInt64 = 1_500
        var fetches = 0
        tv.commandBlocksNowProviderForTesting = { now }
        tv.commandBlocksFetcherForTesting = { _ in
            fetches += 1
            return [
                self.makeBlock(
                    id: 61,
                    phase: .running,
                    command: "cargo build",
                    exitCode: nil,
                    durationMs: durationMs,
                    totalOutputLines: 6,
                    viewportPromptRow: -2,
                    viewportEndRow: 5
                ),
            ]
        }

        tv.needsRender = false
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 1)
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, false)
        XCTAssertFalse(tv.stickyCommandHeader?.frame.isEmpty ?? true)
        XCTAssertTrue(tv.isStickyCommandHeaderEffectivelyVisible)
        XCTAssertTrue(tv.isFrameLinkPaused)
        XCTAssertNotNil(tv.runningStickyHeaderNextRefreshDelay)
        XCTAssertNotNil(tv.linkWakeAtForTesting)

        // Prepare the container's Find bar once, then hide it and settle the frame link so both
        // Find-bar collapse and restore transitions run with `isFrameLinkPaused == true`.
        tv.holdGridSize = true
        content.showFindBar()
        let findBar = try XCTUnwrap(content.findBar)
        findBar.isHidden = true
        tv.layoutOverlays()
        tv.holdGridSize = false
        tv.needsRender = false
        tv.updateLinkState()
        XCTAssertTrue(tv.isFrameLinkPaused)
        XCTAssertTrue(tv.isStickyCommandHeaderEffectivelyVisible)
        XCTAssertNotNil(tv.linkWakeAtForTesting)

        // 1. Showing the Find bar on a 340pt pane collapses stickyCommandHeader.frame to .zero
        // without setting isHidden = true. layoutOverlays() must cancel the wake timer and
        // elapsed-time polling must skip unchanged frames.
        findBar.isHidden = false
        tv.layoutOverlays()
        XCTAssertTrue(tv.isFrameLinkPaused)
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, false)
        XCTAssertEqual(tv.stickyCommandHeader?.frame, .zero)
        XCTAssertFalse(tv.isStickyCommandHeaderEffectivelyVisible)
        XCTAssertNil(tv.runningStickyHeaderNextRefreshDelay)
        XCTAssertNil(tv.linkWakeAtForTesting)

        now = 505.0
        durationMs = 6_500
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 1, "collapsed sticky header must skip 1 Hz elapsed-time polling")

        // Generation-driven refreshes must still work while the sticky header is collapsed.
        applySnapshot(to: tv, displayOffset: 2, lines: ["prompt$ cargo build", "linking..."], cols: 40, generation: 2, blocksGeneration: 4)
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 2)
        XCTAssertTrue(tv.isFrameLinkPaused)
        XCTAssertNil(tv.linkWakeAtForTesting)

        // Closing the Find bar restores a nonempty frame; layoutOverlays() must automatically
        // re-arm the wake timer even on a pane that does not receive first-responder focus.
        findBar.isHidden = true
        tv.layoutOverlays()
        XCTAssertTrue(tv.isFrameLinkPaused)
        XCTAssertFalse(tv.stickyCommandHeader?.frame.isEmpty ?? true)
        XCTAssertTrue(tv.isStickyCommandHeaderEffectivelyVisible)
        XCTAssertNotNil(tv.runningStickyHeaderNextRefreshDelay)
        XCTAssertNotNil(tv.linkWakeAtForTesting)

        now = 506.5
        durationMs = 8_000
        tv.handleWakeTimerFired()
        XCTAssertEqual(fetches, 3)
        XCTAssertEqual(tv.stickyCommandHeader?.currentBlock?.durationMs, 8_000)

        // 2. Narrowing the pane below 180pt also collapses the header frame to .zero and stops
        // polling; widening back restores the nonempty frame and automatically re-arms the timer.
        tv.holdGridSize = true
        tv.frame = NSRect(x: 0, y: 0, width: 140, height: 400)
        XCTAssertTrue(tv.isFrameLinkPaused)
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, false)
        XCTAssertEqual(tv.stickyCommandHeader?.frame, .zero)
        XCTAssertFalse(tv.isStickyCommandHeaderEffectivelyVisible)
        XCTAssertNil(tv.runningStickyHeaderNextRefreshDelay)
        XCTAssertNil(tv.linkWakeAtForTesting)

        now = 510.0
        durationMs = 11_500
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 3)

        tv.frame = NSRect(x: 0, y: 0, width: 340, height: 400)
        XCTAssertTrue(tv.isFrameLinkPaused)
        XCTAssertFalse(tv.stickyCommandHeader?.frame.isEmpty ?? true)
        XCTAssertTrue(tv.isStickyCommandHeaderEffectivelyVisible)
        XCTAssertNotNil(tv.runningStickyHeaderNextRefreshDelay)
        XCTAssertNotNil(tv.linkWakeAtForTesting)

        tv.handleWakeTimerFired()
        XCTAssertEqual(fetches, 4)
        XCTAssertEqual(tv.stickyCommandHeader?.currentBlock?.durationMs, 11_500)
        tv.holdGridSize = false
    }

    func testQuietRunningStickyHeaderSchedulesAndCancelsOneShotWakeWithoutNewFrames() throws {
        let prevBlink = SessionManager.shared.config.cursorBlink
        let prevMode = SessionManager.shared.config.commandBlocksStickyHeader
        SessionManager.shared.config.cursorBlink = false
        SessionManager.shared.config.commandBlocksStickyHeader = .scrollback
        defer {
            SessionManager.shared.config.cursorBlink = prevBlink
            SessionManager.shared.config.commandBlocksStickyHeader = prevMode
        }

        let pane = PaneKey("test-unconnected-quiet-wake", 16)
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 600, height: 400),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        let tv = TerminalView(pane: pane)
        tv.setOffline(nil)
        tv.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        tv.assumeVisibleForTesting = true
        window.contentView = tv
        defer {
            tv.detach()
            tv.assumeVisibleForTesting = false
            window.contentView = nil
            window.orderOut(nil)
        }

        applySnapshot(to: tv, displayOffset: 2, lines: ["prompt$ sleep 60", "waiting..."], cols: 40, generation: 1, blocksGeneration: 3)
        tv.needsRender = false
        tv.updateLinkState()
        XCTAssertTrue(tv.isFrameLinkPaused)
        XCTAssertNil(tv.linkWakeAtForTesting)

        var now: CFTimeInterval = 300.0
        var phase: CommandBlockPhase = .running
        var durationMs: UInt64 = 1_000
        var fetches = 0
        tv.commandBlocksNowProviderForTesting = { now }
        tv.commandBlocksFetcherForTesting = { _ in
            fetches += 1
            return [
                self.makeBlock(
                    id: 41,
                    phase: phase,
                    command: "sleep 60",
                    exitCode: phase == .running ? nil : 0,
                    durationMs: durationMs,
                    totalOutputLines: 4,
                    viewportPromptRow: -2,
                    viewportEndRow: 5
                ),
            ]
        }

        // Initial fetch displays the running header and schedules a one-shot wake while link stays paused.
        tv.refreshCommandBlocks()
        XCTAssertEqual(fetches, 1)
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, false)
        XCTAssertTrue(tv.isFrameLinkPaused)
        XCTAssertNotNil(tv.linkWakeAtForTesting)

        // Advance time with NO new terminal frames (`needsRender == false`) and fire the wake timer.
        now = 301.0
        durationMs = 2_000
        XCTAssertFalse(tv.needsRender)
        tv.handleWakeTimerFired()
        XCTAssertEqual(fetches, 2)
        let updated = try XCTUnwrap(tv.stickyCommandHeader?.currentBlock)
        XCTAssertEqual(updated.durationMs, 2_000)
        XCTAssertEqual(StickyCommandHeaderView.statusBadgeText(for: updated), "running · 2.0s")
        XCTAssertNotNil(tv.linkWakeAtForTesting, "running header must re-arm its next 1s wake")

        // Hiding cancels the wake timer; unhiding (once its repaint settles) re-arms it.
        tv.isHidden = true
        tv.visibilityChanged()
        XCTAssertNil(tv.linkWakeAtForTesting)

        tv.isHidden = false
        tv.visibilityChanged()
        tv.needsRender = false
        tv.updateLinkState()
        XCTAssertTrue(tv.isFrameLinkPaused)
        XCTAssertNotNil(tv.linkWakeAtForTesting)

        // Transitioning to finished cancels the wake timer.
        now = 302.0
        phase = .finished
        durationMs = 3_000
        tv.handleWakeTimerFired()
        XCTAssertEqual(fetches, 3)
        XCTAssertEqual(tv.stickyCommandHeader?.currentBlock?.phase, .finished)
        XCTAssertNil(tv.linkWakeAtForTesting)

        // Detaching cancels any active running-header wake timer.
        phase = .running
        durationMs = 4_000
        now = 303.0
        tv.refreshCommandBlocks(force: true)
        XCTAssertNotNil(tv.linkWakeAtForTesting)
        tv.detach()
        XCTAssertNil(tv.linkWakeAtForTesting)
    }

    func testDeferredBlockRefreshDuringSynchronizedUpdatePreservesCachedBlocksAndKey() throws {
        let pane = PaneKey("test-unconnected-sync-defer", 17)
        let tv = TerminalView(pane: pane)
        tv.setOffline(nil)
        tv.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        applySnapshot(to: tv, displayOffset: 2, lines: ["prompt$ make", "building"], cols: 40, generation: 1, blocksGeneration: 4)

        var now: CFTimeInterval = 400.0
        var deferred = true
        var phase: CommandBlockPhase = .running
        var durationMs: UInt64 = 2_000
        var calls = 0
        tv.commandBlocksNowProviderForTesting = { now }
        tv.commandBlocksResultFetcherForTesting = { _ in
            calls += 1
            if deferred { return .deferred }
            return .blocks([
                self.makeBlock(
                    id: 51,
                    phase: phase,
                    command: "make",
                    exitCode: phase == .running ? nil : 0,
                    durationMs: durationMs,
                    totalOutputLines: 6,
                    viewportPromptRow: -2,
                    viewportEndRow: 5
                ),
            ])
        }

        // Initial refresh while in_sync() must defer without caching an empty key.
        tv.refreshCommandBlocks()
        XCTAssertEqual(calls, 1)
        XCTAssertTrue(tv.commandBlocks.isEmpty)
        XCTAssertNil(tv.lastCommandBlocksFetchKey)

        // Sync ends: refresh fetches and caches the running block.
        deferred = false
        tv.refreshCommandBlocks()
        XCTAssertEqual(calls, 2)
        XCTAssertEqual(tv.stickyCommandHeader?.currentBlock?.phase, .running)
        let cachedKey = try XCTUnwrap(tv.lastCommandBlocksFetchKey)

        // Synchronized update starts and holds an OSC finish marker; timer deadline arrives
        // before DECRST ends the sync block. Existing blocks & key must stay intact.
        deferred = true
        phase = .finished
        durationMs = 3_000
        now = 401.0
        tv.refreshCommandBlocks()
        XCTAssertEqual(calls, 3)
        XCTAssertEqual(tv.lastCommandBlocksFetchKey, cachedKey)
        XCTAssertEqual(tv.stickyCommandHeader?.currentBlock?.phase, .running)
        XCTAssertEqual(tv.commandBlocks.first?.phase, .running)

        // Forced refresh during sync must also defer without replacing published blocks.
        tv.refreshCommandBlocks(force: true)
        XCTAssertEqual(calls, 4)
        XCTAssertEqual(tv.lastCommandBlocksFetchKey, cachedKey)
        XCTAssertEqual(tv.stickyCommandHeader?.currentBlock?.phase, .running)

        // Sync ends and grid publishes the new blocksGeneration: refresh updates to `.finished`.
        deferred = false
        applySnapshot(to: tv, displayOffset: 2, lines: ["prompt$ make", "done"], cols: 40, generation: 2, blocksGeneration: 5)
        tv.refreshCommandBlocks()
        XCTAssertEqual(calls, 5)
        XCTAssertEqual(tv.stickyCommandHeader?.currentBlock?.phase, .finished)
        XCTAssertEqual(tv.commandBlocks.first?.phase, .finished)
    }

    func testStickyHeaderModesScrollbackAlwaysAndOff() {
        let block = makeBlock(id: 9, command: "npm run build", viewportPromptRow: -4, viewportEndRow: 6)

        // Default `.scrollback`: hidden at live bottom (displayOffset == 0), shown when scrolled up.
        XCTAssertNil(CommandBlockUIState.stickyBlock(in: [block], altScreen: false, displayOffset: 0, mode: .scrollback))
        XCTAssertEqual(CommandBlockUIState.stickyBlock(in: [block], altScreen: false, displayOffset: 1, mode: .scrollback)?.id, 9)

        // `.always`: shown at live bottom and in scrollback.
        XCTAssertEqual(CommandBlockUIState.stickyBlock(in: [block], altScreen: false, displayOffset: 0, mode: .always)?.id, 9)
        XCTAssertEqual(CommandBlockUIState.stickyBlock(in: [block], altScreen: false, displayOffset: 3, mode: .always)?.id, 9)

        // `.off`: never shown.
        XCTAssertNil(CommandBlockUIState.stickyBlock(in: [block], altScreen: false, displayOffset: 0, mode: .off))
        XCTAssertNil(CommandBlockUIState.stickyBlock(in: [block], altScreen: false, displayOffset: 5, mode: .off))

        let tv = TerminalView(pane: key(20))
        tv.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        tv.commandBlocks = [block]

        SessionManager.shared.config.commandBlocksStickyHeader = .scrollback
        applySnapshot(to: tv, displayOffset: 0)
        tv.updateStickyCommandHeader()
        XCTAssertTrue(tv.stickyCommandHeader?.isHidden ?? true)

        applySnapshot(to: tv, displayOffset: 3)
        tv.updateStickyCommandHeader()
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, false)

        SessionManager.shared.config.commandBlocksStickyHeader = .always
        applySnapshot(to: tv, displayOffset: 0)
        tv.updateStickyCommandHeader()
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, false)

        SessionManager.shared.config.commandBlocksStickyHeader = .off
        applySnapshot(to: tv, displayOffset: 3)
        tv.updateStickyCommandHeader()
        XCTAssertTrue(tv.stickyCommandHeader?.isHidden ?? true)
    }

    func testStickyHeaderFlushDockLayoutLockBadgeProgressFindBarAndSync() throws {
        let p1 = key(31)
        let content = TabContentView(root: .leaf(p1), focused: p1, zoomed: nil)
        content.frame = NSRect(x: 0, y: 0, width: 640, height: 400)
        content.layoutSubtreeIfNeeded()

        let tv = try XCTUnwrap(content.views[p1])
        let block = makeBlock(id: 1, command: "cargo test --workspace", viewportPromptRow: -3, viewportEndRow: 8)
        applySnapshot(to: tv, displayOffset: 4)
        tv.commandBlocks = [block]
        tv.setLockBadgeVisible(true)
        tv.updateStickyCommandHeader()
        tv.layoutSubtreeIfNeeded()

        let sticky = try XCTUnwrap(tv.stickyCommandHeader)
        let lockBadge = try XCTUnwrap(tv.lockBadge)
        XCTAssertFalse(sticky.isHidden)
        XCTAssertEqual(sticky.frame.origin.x, 0)
        XCTAssertEqual(sticky.frame.origin.y, 0)
        XCTAssertEqual(sticky.frame.width, tv.bounds.width)
        XCTAssertEqual(sticky.frame.height, StickyCommandHeaderView.height)
        XCTAssertEqual(sticky.layer?.cornerRadius ?? -1, 0)
        XCTAssertEqual(sticky.layer?.borderWidth ?? -1, 0)
        XCTAssertEqual(lockBadge.frame.minY, sticky.frame.maxY + 6)

        // Progress bar pushes dock down to ProgressBarView.height, and lockBadge shifts below dock.
        tv.setProgress(ProgressReport(state: .normal, percent: 50))
        XCTAssertEqual(sticky.frame.origin.y, ProgressBarView.height)
        XCTAssertEqual(lockBadge.frame.minY, sticky.frame.maxY + 6)

        // FindBar open immediately updates layoutOverlays() and increases trailingInset.
        content.showFindBar()
        let findBar = try XCTUnwrap(content.findBar)
        XCTAssertFalse(findBar.isHidden)
        XCTAssertGreaterThan(sticky.trailingInset, 8)
        XCTAssertEqual(sticky.frame.width, tv.bounds.width)

        // Closing FindBar immediately restores trailingInset to 8.
        content.hideFindBar()
        XCTAssertTrue(findBar.isHidden)
        XCTAssertEqual(sticky.trailingInset, 8)

        // Narrow pane with FindBar overlapping collapses sticky.frame to .zero without constraint conflicts.
        content.showFindBar()
        content.frame = NSRect(x: 0, y: 0, width: 340, height: 400)
        content.layoutSubtreeIfNeeded()
        XCTAssertEqual(sticky.frame, .zero)
        XCTAssertEqual(lockBadge.frame.minY, ProgressBarView.height + 6)
        content.hideFindBar()

        // Restoring pane width and hiding sticky header via scrollback returns lockBadge to ProgressBarView.height + 6.
        content.frame = NSRect(x: 0, y: 0, width: 640, height: 400)
        content.layoutSubtreeIfNeeded()
        XCTAssertEqual(sticky.frame.width, tv.bounds.width)
        applySnapshot(to: tv, displayOffset: 0)
        tv.updateStickyCommandHeader()
        XCTAssertTrue(sticky.isHidden)
        XCTAssertEqual(lockBadge.frame.minY, ProgressBarView.height + 6)
    }

    func testShortcutsAndContextMenuStayActiveWhenVisualsAreOff() {
        SessionManager.shared.config.commandBlocksGutter = .off
        SessionManager.shared.config.commandBlocksStickyHeader = .off
        SessionManager.shared.config.commandBlocksBadges = false

        let tv = TerminalView(pane: key(40))
        tv.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        let failed = makeBlock(
            id: 77,
            phase: .finished,
            command: "cargo build",
            exitCode: 101,
            durationMs: 1400,
            totalOutputLines: 8,
            viewportPromptRow: 0,
            viewportEndRow: 8
        )
        tv.commandBlocks = [failed]
        applySnapshot(to: tv, displayOffset: 2)
        tv.updateStickyCommandHeader()
        XCTAssertTrue(tv.stickyCommandHeader?.isHidden ?? true)

        XCTAssertEqual(tv.targetedCommandBlock(preferFailure: false)?.id, 77)
        XCTAssertEqual(tv.targetedCommandBlock(preferFailure: true)?.id, 77)

        let menu = tv.contextMenu(link: nil, file: nil, commandBlock: failed)
        let titles = menu.items.map(\.title)
        XCTAssertTrue(titles.contains("Copy Command Output"))
        XCTAssertTrue(titles.contains("Fold Command Output"))
        XCTAssertTrue(titles.contains("Pin Output to Floating Card"))
        XCTAssertTrue(titles.contains("Send Failure to Agent…"))
    }

    func testGutterOffSkipsUnfoldedHoverAndClickKeepsFoldSummaryAndGuardsStickyDockHover() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        let shaper = try makeShaper()

        let p1 = key(51)
        let content = TabContentView(root: .leaf(p1), focused: p1, zoomed: nil)
        content.frame = NSRect(x: 0, y: 0, width: 640, height: 400)
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 640, height: 400),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.contentView = content
        content.layoutSubtreeIfNeeded()
        defer { window.orderOut(nil) }

        let tv = try XCTUnwrap(content.views[p1])
        tv.shaper = shaper
        let scale = tv.backingScale
        let cellH = CGFloat(shaper.cellHeight) / scale
        let padY = CGFloat(tv.padYPixels) / scale

        let unfolded = makeBlock(
            id: 10,
            phase: .finished,
            command: "ls -la",
            exitCode: 0,
            durationMs: 250,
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
        let folded = makeBlock(
            id: 11,
            phase: .finished,
            command: "seq 30",
            exitCode: 0,
            durationMs: 300,
            folded: true,
            totalOutputLines: 30,
            hiddenOutputLines: 30,
            promptAbsRow: 5,
            commandAbsRow: 5,
            outputAbsRow: 6,
            endAbsRow: 6,
            viewportPromptRow: 5,
            viewportEndRow: 6
        )
        tv.commandBlocks = [unfolded, folded]
        applySnapshot(to: tv, displayOffset: 0)

        var toggledBlockIds: [UInt64] = []
        let router = CommandBlockActionRouter()
        router.toggleFold = { _, id in
            toggledBlockIds.append(id)
            return true
        }
        tv.commandBlockActionRouter = router

        let unfoldedGutterPoint = NSPoint(x: 2, y: padY + cellH * 1.5)
        let foldSummaryPoint = NSPoint(x: 60, y: padY + cellH * 6.5)

        // 1. In `.quiet`, hovering unfolded gutter sets hoveredBlockId; switching to `.off` via applyConfig clears it.
        SessionManager.shared.config.commandBlocksGutter = .quiet
        tv.lastMouseLocation = unfoldedGutterPoint
        tv.updateHover(modifiers: [])
        XCTAssertEqual(tv.hoveredBlockId, 10)

        SessionManager.shared.config.commandBlocksGutter = .off
        content.applyConfig()
        XCTAssertNil(tv.hoveredBlockId)

        // 2. In `.off`, unfolded gutter hover does NOT set hoveredBlockId, and mouseDown passes through to terminal.
        tv.updateHover(modifiers: [])
        XCTAssertNil(tv.hoveredBlockId)

        let windowPointUnfolded = tv.convert(unfoldedGutterPoint, to: nil)
        let downUnfolded = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: windowPointUnfolded,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: 0,
            clickCount: 1,
            pressure: 1
        ))
        tv.mouseDown(with: downUnfolded)
        XCTAssertTrue(toggledBlockIds.isEmpty)
        XCTAssertEqual(tv.pressedButton, MouseButtonCode.left)

        // 3. In `.off`, fold-summary row hover and left-click fold toggle STILL work.
        tv.lastMouseLocation = foldSummaryPoint
        tv.updateHover(modifiers: [])
        XCTAssertEqual(tv.hoveredBlockId, 11)

        let windowPointFold = tv.convert(foldSummaryPoint, to: nil)
        let downFold = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: windowPointFold,
            modifierFlags: [],
            timestamp: 0,
            windowNumber: window.windowNumber,
            context: nil,
            eventNumber: 1,
            clickCount: 1,
            pressure: 1
        ))
        tv.mouseDown(with: downFold)
        XCTAssertEqual(toggledBlockIds, [11])
        XCTAssertNil(tv.pressedButton)

        // 4. Visible stickyCommandHeader suppresses updateHover on row 0 underneath the dock.
        SessionManager.shared.config.commandBlocksGutter = .quiet
        SessionManager.shared.config.commandBlocksStickyHeader = .scrollback
        let scrolledBlock = makeBlock(
            id: 12,
            phase: .running,
            command: "tail -f app.log",
            viewportPromptRow: -3,
            viewportEndRow: 5
        )
        tv.commandBlocks = [scrolledBlock]
        applySnapshot(to: tv, displayOffset: 4)
        tv.updateStickyCommandHeader()
        let sticky = try XCTUnwrap(tv.stickyCommandHeader)
        XCTAssertFalse(sticky.isHidden)
        XCTAssertFalse(sticky.frame.isEmpty)

        let underDockRow0 = NSPoint(x: 2, y: min(sticky.frame.midY, padY + cellH * 0.5))
        tv.lastMouseLocation = underDockRow0
        tv.updateHover(modifiers: [.command])
        XCTAssertNil(tv.hoveredBlockId)
        XCTAssertEqual(tv.hoverLink, 0)
        XCTAssertNil(tv.hoverSpan)
    }

    func testFindBarOpenAcrossResize640To340To640AndOutsideHorizontalSpan() throws {
        let p1 = key(61)
        let content = TabContentView(root: .leaf(p1), focused: p1, zoomed: nil)
        content.frame = NSRect(x: 0, y: 0, width: 640, height: 400)
        content.layoutSubtreeIfNeeded()

        let tv = try XCTUnwrap(content.views[p1])
        let block = makeBlock(id: 1, command: "cargo test --workspace", viewportPromptRow: -3, viewportEndRow: 8)
        applySnapshot(to: tv, displayOffset: 4)
        tv.commandBlocks = [block]
        tv.setLockBadgeVisible(true)
        tv.updateStickyCommandHeader()
        content.showFindBar()
        content.layoutSubtreeIfNeeded()

        let sticky = try XCTUnwrap(tv.stickyCommandHeader)
        let findBar = try XCTUnwrap(content.findBar)
        let lockBadge = try XCTUnwrap(tv.lockBadge)
        XCTAssertFalse(findBar.isHidden)
        XCTAssertEqual(sticky.frame.width, 640)
        XCTAssertGreaterThan(sticky.trailingInset, 8)
        let findBarInTv640 = tv.convert(findBar.frame, from: content)
        XCTAssertLessThanOrEqual(sticky.frame.width - sticky.trailingInset, findBarInTv640.minX)
        XCTAssertEqual(lockBadge.frame.minY, sticky.frame.maxY + 6)

        // Resize 640 -> 340 with findBar open: layoutPanes updates findBar.frame BEFORE layoutOverlays,
        // so stickyCommandHeader collapses to .zero cleanly.
        content.frame = NSRect(x: 0, y: 0, width: 340, height: 400)
        content.layoutSubtreeIfNeeded()
        XCTAssertEqual(sticky.frame, .zero)
        XCTAssertEqual(lockBadge.frame.minY, 6)

        // Resize 340 -> 640 with findBar still open: stickyCommandHeader restores full-width without overlapping findBar.
        content.frame = NSRect(x: 0, y: 0, width: 640, height: 400)
        content.layoutSubtreeIfNeeded()
        XCTAssertEqual(sticky.frame.width, 640)
        XCTAssertEqual(sticky.frame.height, StickyCommandHeaderView.height)
        XCTAssertGreaterThan(sticky.trailingInset, 8)
        let restoredBarInTv = tv.convert(findBar.frame, from: content)
        XCTAssertLessThanOrEqual(sticky.frame.width - sticky.trailingInset, restoredBarInTv.minX)
        XCTAssertEqual(lockBadge.frame.minY, sticky.frame.maxY + 6)
        content.hideFindBar()

        // Split pane outside findBar's horizontal span (left pane) keeps default trailingInset = 8.
        let pLeft = key(62)
        let pRight = key(63)
        let splitContent = TabContentView(
            root: .split(axis: .horizontal, ratio: 0.35, first: .leaf(pLeft), second: .leaf(pRight)),
            focused: pLeft,
            zoomed: nil
        )
        splitContent.frame = NSRect(x: 0, y: 0, width: 900, height: 400)
        splitContent.layoutSubtreeIfNeeded()
        let leftTv = try XCTUnwrap(splitContent.views[pLeft])
        applySnapshot(to: leftTv, displayOffset: 4)
        leftTv.commandBlocks = [block]
        leftTv.updateStickyCommandHeader()
        splitContent.showFindBar()
        splitContent.layoutSubtreeIfNeeded()
        let leftSticky = try XCTUnwrap(leftTv.stickyCommandHeader)
        XCTAssertEqual(leftSticky.frame.width, leftTv.bounds.width)
        XCTAssertEqual(leftSticky.trailingInset, 8)
    }

    func testApplyConfigTurningStickyHeaderOnClearsRow0HoveredBlockId() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        let shaper = try makeShaper()

        let p1 = key(71)
        let content = TabContentView(root: .leaf(p1), focused: p1, zoomed: nil)
        content.frame = NSRect(x: 0, y: 0, width: 640, height: 400)
        content.layoutSubtreeIfNeeded()

        let tv = try XCTUnwrap(content.views[p1])
        tv.shaper = shaper
        let scale = tv.backingScale
        let cellH = CGFloat(shaper.cellHeight) / scale
        let padY = CGFloat(tv.padYPixels) / scale

        let block = makeBlock(
            id: 99,
            phase: .finished,
            command: "cargo test",
            exitCode: 1,
            viewportPromptRow: -3,
            viewportEndRow: 6
        )
        tv.commandBlocks = [block]
        applySnapshot(to: tv, displayOffset: 0)

        SessionManager.shared.config.commandBlocksGutter = .quiet
        SessionManager.shared.config.commandBlocksStickyHeader = .off
        content.applyConfig()
        XCTAssertTrue(tv.stickyCommandHeader?.isHidden ?? true)

        let row0GutterPoint = NSPoint(x: 2, y: padY + cellH * 0.5)
        tv.lastMouseLocation = row0GutterPoint
        tv.updateHover(modifiers: [])
        XCTAssertEqual(tv.hoveredBlockId, 99)

        // Enabling sticky header (`always` at displayOffset == 0) via applyConfig must show the dock
        // and immediately clear row-0 hoveredBlockId beneath it.
        SessionManager.shared.config.commandBlocksStickyHeader = .always
        content.applyConfig()
        XCTAssertEqual(tv.stickyCommandHeader?.isHidden, false)
        XCTAssertNil(tv.hoveredBlockId)
    }

    func testChangedGridUsesPairedSnapshotBlocksForOverlaysAndHitTestingWhenLiveStateAdvances() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        let prevGutter = SessionManager.shared.config.commandBlocksGutter
        let prevSticky = SessionManager.shared.config.commandBlocksStickyHeader
        SessionManager.shared.config.commandBlocksGutter = .quiet
        SessionManager.shared.config.commandBlocksStickyHeader = .always
        defer {
            SessionManager.shared.config.commandBlocksGutter = prevGutter
            SessionManager.shared.config.commandBlocksStickyHeader = prevSticky
        }

        let shaper = try makeShaper()
        let pane = PaneKey("test-unconnected-paired-blocks", 72)
        let content = TabContentView(root: .leaf(pane), focused: pane, zoomed: nil)
        content.frame = NSRect(x: 0, y: 0, width: 640, height: 400)
        content.layoutSubtreeIfNeeded()

        let tv = try XCTUnwrap(content.views[pane])
        tv.shaper = shaper
        tv.setOffline(nil)
        let scale = tv.backingScale
        let cellH = CGFloat(shaper.cellHeight) / scale
        let padY = CGFloat(tv.padYPixels) / scale

        // Frame 1 (blocksGeneration 1): block 10 occupies rows 0...2.
        let frame1Blocks = [
            makeBlock(
                id: 10,
                phase: .finished,
                command: "echo one",
                exitCode: 0,
                viewportPromptRow: 0,
                viewportEndRow: 2
            )
        ]
        // Frame 2 (blocksGeneration 2): block 10 scrolled above the viewport (-4...-2) and running
        // block 20 spans viewport rows -1...5 (prompt scrolled off-top so the sticky header shows
        // it while rows 0...5 belong to block 20 in the gutter), while live terminal state has
        // already moved ahead to blocksGeneration 3.
        let frame2PairedBlocks = [
            makeBlock(
                id: 10,
                phase: .finished,
                command: "echo one",
                exitCode: 0,
                viewportPromptRow: -4,
                viewportEndRow: -2
            ),
            makeBlock(
                id: 20,
                phase: .running,
                command: "cargo test",
                exitCode: nil,
                durationMs: 1_500,
                viewportPromptRow: -1,
                viewportEndRow: 5
            ),
        ]

        var now: CFTimeInterval = 100.0
        var calls: [(expectedGen: UInt64, allowCachedSnapshot: Bool)] = []
        var liveGen: UInt64 = 1
        tv.commandBlocksNowProviderForTesting = { now }
        tv.commandBlocksSyncFetcherForTesting = { _, expectedGen, allowCachedSnapshot in
            calls.append((expectedGen, allowCachedSnapshot))
            if expectedGen == 1 {
                return .blocks(frame1Blocks)
            }
            // Simulate background PTY advancing live state past frame 2 (`liveGen == 3`) before
            // `refreshCommandBlocks()` consumes frame 2's blocks: paired snapshot fetch succeeds
            // for `allowCachedSnapshot == true`, whereas elapsed-only refresh (`false`) defers.
            if expectedGen == 2 {
                if allowCachedSnapshot {
                    return .blocks(frame2PairedBlocks)
                }
                return liveGen == expectedGen ? .blocks(frame2PairedBlocks) : .deferred
            }
            return .deferred
        }

        applySnapshot(to: tv, displayOffset: 0, lines: ["$ echo one", "one", "$ "], cols: 40, generation: 1, blocksGeneration: 1)
        tv.refreshCommandBlocks()
        XCTAssertEqual(tv.commandBlocks.map(\.id), [10])
        XCTAssertEqual(calls.count, 1)
        XCTAssertEqual(calls[0].expectedGen, 1)
        XCTAssertTrue(calls[0].allowCachedSnapshot)

        // Frame 2 copied at blocksGeneration 2, then background PTY advances live state to 3
        // before refreshCommandBlocks runs. Overlays and gutter hit-testing must reflect frame 2
        // (block 20 on row 3), NOT stale frame 1 (block 10).
        liveGen = 3
        applySnapshot(
            to: tv,
            displayOffset: 2,
            lines: ["$ echo one", "one", "$ cargo test", "running...", "ok", ""],
            cols: 40,
            generation: 2,
            blocksGeneration: 2
        )
        tv.refreshCommandBlocks()
        XCTAssertEqual(calls.count, 2)
        XCTAssertEqual(calls[1].expectedGen, 2)
        XCTAssertTrue(calls[1].allowCachedSnapshot)
        XCTAssertEqual(tv.commandBlocks.map(\.id), [10, 20])
        XCTAssertEqual(tv.commandBlocks.last?.viewportPromptRow, -1)
        XCTAssertEqual(tv.commandBlocks.last?.viewportEndRow, 5)

        let row3GutterPoint = NSPoint(x: 2, y: padY + cellH * 3.5)
        tv.lastMouseLocation = row3GutterPoint
        tv.updateHover(modifiers: [])
        XCTAssertEqual(
            tv.hoveredBlockId,
            20,
            "gutter hit-testing must target frame 2's moved block rows instead of stale frame 1 rows"
        )

        // An elapsed-time-only refresh on unchanged frame 2 while liveGen is ahead must pass
        // `allowCachedSnapshot == false`, defer cleanly, and keep frame 2's overlays intact.
        tv.layoutOverlays()
        now = 102.0
        tv.refreshCommandBlocks()
        XCTAssertEqual(calls.count, 3)
        XCTAssertEqual(calls[2].expectedGen, 2)
        XCTAssertFalse(calls[2].allowCachedSnapshot)
        XCTAssertEqual(tv.commandBlocks.map(\.id), [10, 20])
    }
}
