import AppKit
import Metal
import XCTest
@testable import Thurm

@MainActor
final class PaneDragTests: XCTestCase {
    private let first = PaneKey.local(1)
    private let second = PaneKey.local(2)
    private let card = PaneKey.local(3)
    private let moveModifiers: NSEvent.ModifierFlags = [.command, .option]
    private var savedFont: (@MainActor () -> (any FontSettings, CGFloat))?
    private var didOverrideFont = false
    private var tempDirectories: [URL] = []

    override func tearDown() async throws {
        if didOverrideFont {
            FontShaper.settings = savedFont
            FontShaper.invalidateAll()
            savedFont = nil
            didOverrideFont = false
        }
        for dir in tempDirectories {
            try? FileManager.default.removeItem(at: dir)
        }
        tempDirectories.removeAll()
        try await super.tearDown()
    }

    private func withContent(headers: Bool = true, floating: Bool = false, single: Bool = false,
                             _ body: (TabContentView, NSWindow) throws -> Void) throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "Metal is unavailable")
        _ = NSApplication.shared
        let savedConfig = SessionManager.shared.config
        SessionManager.shared.config.paneHeaders = headers ? .always : .hidden
        defer { SessionManager.shared.config = savedConfig }
        let root: SplitNode = single ? .leaf(first) :
            .split(axis: .horizontal, ratio: 0.5, first: .leaf(first), second: .leaf(second))
        let content = TabContentView(root: root, focused: second, zoomed: nil,
                                     floating: floating ? [FloatingPane(pane: card, frame: [0.2, 0.2, 0.4, 0.4])] : [])
        let window = NSWindow(contentRect: CGRect(x: 100, y: 100, width: 800, height: 600),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = content
        content.layoutPanes()
        defer { content.detachAll(); window.close() }
        try body(content, window)
    }

    private func drag(_ pane: PaneKey, in content: TabContentView, window: NSWindow,
                      modifiers: NSEvent.ModifierFlags, start: NSPoint? = nil, end: NSPoint? = nil,
                      cancel: Bool = false, clickOnly: Bool = false, header: Bool = false) throws {
        let view = try XCTUnwrap(content.views[pane])
        let start = start ?? NSPoint(x: view.frame.midX, y: view.frame.midY)
        let destination = end ?? NSPoint(x: content.paneArea.maxX - 20, y: content.paneArea.midY)
        func mouse(_ type: NSEvent.EventType, at point: NSPoint) -> NSEvent {
            NSEvent.mouseEvent(with: type, location: content.convert(point, to: nil), modifierFlags: modifiers,
                               timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
                               context: nil, eventNumber: 1, clickCount: 1, pressure: 1)!
        }
        if !clickOnly { NSApp.postEvent(mouse(.leftMouseDragged, at: destination), atStart: false) }
        if cancel {
            NSApp.postEvent(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [],
                                            timestamp: ProcessInfo.processInfo.systemUptime,
                                            windowNumber: window.windowNumber, context: nil,
                                            characters: "\u{1b}", charactersIgnoringModifiers: "\u{1b}",
                                            isARepeat: false, keyCode: 53)!, atStart: false)
        }
        NSApp.postEvent(mouse(.leftMouseUp, at: clickOnly ? start : destination), atStart: false)
        if header {
            let title = try XCTUnwrap(content.subviews.compactMap { $0 as? PaneHeader }.first { $0.pane == pane })
            title.mouseDown(with: mouse(.leftMouseDown, at: start))
        } else {
            view.mouseDown(with: mouse(.leftMouseDown, at: start))
        }
        // Send events that the drag did not consume through the normal terminal input path.
        while let event = NSApp.nextEvent(matching: [.leftMouseDragged, .leftMouseUp], until: .distantPast,
                                         inMode: .eventTracking, dequeue: true) {
            if event.type == .leftMouseUp { view.mouseUp(with: event) }
            else { view.mouseDragged(with: event) }
        }
    }

    func testCommandOptionDragMovesASplitWithOrWithoutHeaders() throws {
        for headers in [true, false] {
            try withContent(headers: headers) { content, window in
                let frame = window.frame
                try drag(first, in: content, window: window, modifiers: moveModifiers)
                XCTAssertEqual(content.root.panes, [second, first])
                XCTAssertEqual(content.focusedPane, first)
                XCTAssertEqual(window.frame, frame)
                XCTAssertTrue(window.isMovable)
            }
        }
    }

    func testCommandOptionDragDropsBesideAnotherPane() throws {
        try withContent { content, window in
            let target = try XCTUnwrap(content.views[second]).frame
            try drag(first, in: content, window: window, modifiers: moveModifiers,
                     end: NSPoint(x: target.midX, y: target.maxY - target.height / 4))
            XCTAssertEqual(content.root.panes, [second, first])
            XCTAssertEqual(content.root.side(of: first)?.axis, .vertical)
            XCTAssertEqual(content.root.side(of: first)?.second, true)
        }
    }

    func testOtherModifiersDoNotMoveThePane() throws {
        let modifiers: [NSEvent.ModifierFlags] = [[], .command, .option, [.control, .option],
                                                 [.command, .option, .shift], [.command, .option, .control]]
        for flags in modifiers {
            try withContent { content, window in
                try drag(first, in: content, window: window, modifiers: flags)
                XCTAssertEqual(content.root.panes, [first, second], "Modifiers: \(flags.rawValue)")
            }
        }
    }

    func testClickWithoutDraggingKeepsTheLayout() throws {
        try withContent(floating: true) { content, window in
            let cards = content.floating
            for pane in [first, card] {
                try drag(pane, in: content, window: window, modifiers: moveModifiers, clickOnly: true)
                XCTAssertEqual(content.root.panes, [first, second])
                XCTAssertEqual(content.floating, cards)
            }
        }
    }

    /// Shows `path` on the third row of `pane` and records the files it asks Quick Look to open.
    /// Returns a point on the path and one on the blank row below it, in `content`'s coordinates.
    private func show(_ path: String, in content: TabContentView, pane: PaneKey,
                      previews: @escaping (URL) -> Void) throws -> (onPath: NSPoint, blank: NSPoint) {
        let view = try XCTUnwrap(content.views[pane])
        view.accessibilitySnapshot.show(lines: ["", "", "  " + path, ""], cols: path.count + 4)
        view.openPreview = previews
        let cell = view.accessibilityCellSize
        let padding = view.accessibilityPadding
        func point(col: Int, row: Int) -> NSPoint {
            view.convert(NSPoint(x: padding.x + (CGFloat(col) + 0.5) * cell.width,
                                 y: padding.y + (CGFloat(row) + 0.5) * cell.height), to: content)
        }
        let points = (onPath: point(col: 4, row: 2), blank: point(col: 4, row: 3))
        // The negative cases mean nothing unless the pointer finds the path.
        XCTAssertEqual(view.fileReference(at: view.convert(points.onPath, from: content)), .path(path))
        XCTAssertNil(view.fileReference(at: view.convert(points.blank, from: content)))
        return points
    }

    /// A local file to show, and a font, so that terminals have cells to click.
    private func temporaryFile() throws -> URL {
        if !didOverrideFont {
            savedFont = FontShaper.settings
            didOverrideFont = true
        }
        FontShaper.settings = { (SessionManager.shared.config, 14) }
        FontShaper.invalidateAll()
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        tempDirectories.append(directory)
        let file = directory.appendingPathComponent("report.txt")
        try Data("report".utf8).write(to: file)
        return file
    }

    func testCommandOptionClickPreviewsTheFileUnderThePointer() throws {
        let file = try temporaryFile()
        try withContent(floating: true) { content, window in
            let cards = content.floating
            for pane in [first, card] {
                var previewed: [String] = []
                let points = try show(file.path, in: content, pane: pane) { previewed.append($0.path) }
                try drag(pane, in: content, window: window, modifiers: moveModifiers, start: points.onPath,
                         clickOnly: true)
                XCTAssertEqual(previewed, [file.path], "Pane: \(pane)")
                XCTAssertEqual(content.root.panes, [first, second])
                XCTAssertEqual(content.floating, cards)
                try drag(pane, in: content, window: window, modifiers: moveModifiers, start: points.blank,
                         clickOnly: true)
                XCTAssertEqual(previewed, [file.path], "A click off the path previewed it")
            }
        }
    }

    func testOtherClicksOnAPathDoNotPreviewIt() throws {
        let file = try temporaryFile()
        for flags in [[], .command, .option, [.command, .option, .shift]] as [NSEvent.ModifierFlags] {
            try withContent { content, window in
                var previewed: [String] = []
                let points = try show(file.path, in: content, pane: first) { previewed.append($0.path) }
                try drag(first, in: content, window: window, modifiers: flags, start: points.onPath, clickOnly: true)
                XCTAssertEqual(previewed, [], "Modifiers: \(flags.rawValue)")
            }
        }
    }

    func testDraggingOrEscapeFromAPathDoesNotPreviewIt() throws {
        let file = try temporaryFile()
        for floating in [false, true] {
            for (cancel, clickOnly) in [(false, false), (true, false), (true, true)] {
                try withContent(floating: floating) { content, window in
                    let pane = floating ? card : first
                    var previewed: [String] = []
                    let points = try show(file.path, in: content, pane: pane) { previewed.append($0.path) }
                    try drag(pane, in: content, window: window, modifiers: moveModifiers, start: points.onPath,
                             cancel: cancel, clickOnly: clickOnly)
                    XCTAssertEqual(previewed, [], "Floating: \(floating), Esc: \(cancel), moved: \(!clickOnly)")
                }
            }
        }
    }

    func testTheOnlySplitPaneStaysPut() throws {
        try withContent(single: true) { content, window in
            try drag(first, in: content, window: window, modifiers: moveModifiers)
            XCTAssertEqual(content.root.panes, [first])
        }
    }

    func testEscapeCancelsSplitAndFloatingDrags() throws {
        for floating in [false, true] {
            try withContent(floating: floating) { content, window in
                let pane = floating ? card : first
                let cards = content.floating
                try drag(pane, in: content, window: window, modifiers: moveModifiers, cancel: true)
                XCTAssertEqual(content.root.panes, [first, second])
                XCTAssertEqual(content.floating, cards)
                try drag(pane, in: content, window: window, modifiers: moveModifiers)
                XCTAssertEqual(content.root.panes, floating ? [first, second, card] : [second, first])
                XCTAssertFalse(content.isFloating(pane))
            }
        }
    }

    func testFloatingBodyDragUsesTheWholeTabEdge() throws {
        try withContent(floating: true) { content, window in
            try drag(card, in: content, window: window, modifiers: moveModifiers)
            guard case .split(.horizontal, let ratio, let left, let right) = content.root else {
                return XCTFail("The card did not dock at the right edge")
            }
            XCTAssertEqual(ratio, 0.5)
            XCTAssertEqual(left.panes, [first, second])
            XCTAssertEqual(right.panes, [card])
        }
    }

    func testSplitHeaderDoesNotStartAPaneDrag() throws {
        try withContent { content, window in
            try drag(first, in: content, window: window, modifiers: [], header: true)
            XCTAssertEqual(content.root.panes, [first, second])
            XCTAssertTrue(window.isMovable)
        }
    }

    func testFloatingHeaderStillDragsWithoutModifiers() throws {
        try withContent(floating: true) { content, window in
            try drag(card, in: content, window: window, modifiers: [], header: true)
            XCTAssertFalse(content.isFloating(card))
            XCTAssertEqual(content.root.panes, [first, second, card])
        }
    }

    func testDockIndicatorStylesSwapBadgeAndPassThroughHitTest() {
        _ = NSApplication.shared
        let indicator = DockIndicator()
        XCTAssertTrue(indicator.isHidden)
        XCTAssertNil(indicator.styleForTesting)
        XCTAssertFalse(indicator.isSwapBadgeVisibleForTesting)

        let normalRect = CGRect(x: 10, y: 10, width: 200, height: 120)
        indicator.show(normalRect)
        XCTAssertFalse(indicator.isHidden)
        XCTAssertEqual(indicator.frame, normalRect)
        XCTAssertEqual(indicator.styleForTesting, .split)
        XCTAssertFalse(indicator.isSwapBadgeVisibleForTesting)

        indicator.show(normalRect, style: .swap)
        XCTAssertFalse(indicator.isHidden)
        XCTAssertEqual(indicator.styleForTesting, .swap)
        XCTAssertTrue(indicator.isSwapBadgeVisibleForTesting)
        XCTAssertNil(indicator.hitTest(NSPoint(x: 100, y: 60)))

        indicator.show(CGRect(x: 10, y: 10, width: 80, height: 120), style: .swap)
        XCTAssertEqual(indicator.styleForTesting, .swap)
        XCTAssertFalse(indicator.isSwapBadgeVisibleForTesting)

        indicator.show(CGRect(x: 10, y: 10, width: 200, height: 40), style: .swap)
        XCTAssertEqual(indicator.styleForTesting, .swap)
        XCTAssertFalse(indicator.isSwapBadgeVisibleForTesting)

        indicator.show(nil)
        XCTAssertTrue(indicator.isHidden)
        XCTAssertNil(indicator.styleForTesting)
        XCTAssertFalse(indicator.isSwapBadgeVisibleForTesting)
    }

    private func dragHandle(
        for surface: SurfaceKey,
        in content: TabContentView,
        window: NSWindow,
        moves: [NSPoint],
        releaseAt: NSPoint? = nil,
        cancelWithEscape: Bool = false,
        cancelWithRightClick: Bool = false
    ) throws {
        let header = try XCTUnwrap(content.headerForTesting(surface: surface))
        header.setHeaderHoveringForTesting(true)
        header.layoutSubtreeIfNeeded()
        XCTAssertTrue(header.isDragHandleVisibleForTesting)

        let handle = header.dragHandleViewForTesting
        let start = handle.convert(NSPoint(x: handle.bounds.midX, y: handle.bounds.midY), to: content)

        func mouse(_ type: NSEvent.EventType, at point: NSPoint) -> NSEvent {
            NSEvent.mouseEvent(
                with: type,
                location: content.convert(point, to: nil),
                modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber,
                context: nil,
                eventNumber: 1,
                clickCount: 1,
                pressure: 1
            )!
        }

        for pt in moves {
            NSApp.postEvent(mouse(.leftMouseDragged, at: pt), atStart: false)
        }
        if cancelWithEscape {
            NSApp.postEvent(
                NSEvent.keyEvent(
                    with: .keyDown,
                    location: .zero,
                    modifierFlags: [],
                    timestamp: ProcessInfo.processInfo.systemUptime,
                    windowNumber: window.windowNumber,
                    context: nil,
                    characters: "\u{1b}",
                    charactersIgnoringModifiers: "\u{1b}",
                    isARepeat: false,
                    keyCode: 53
                )!,
                atStart: false
            )
        } else if cancelWithRightClick {
            let cancelPoint = moves.last ?? start
            NSApp.postEvent(mouse(.rightMouseDown, at: cancelPoint), atStart: false)
        }
        NSApp.postEvent(mouse(.leftMouseUp, at: releaseAt ?? moves.last ?? start), atStart: false)

        handle.mouseDown(with: mouse(.leftMouseDown, at: start))

        while NSApp.nextEvent(
            matching: [.leftMouseDragged, .leftMouseUp, .rightMouseDown, .keyDown],
            until: .distantPast,
            inMode: .eventTracking,
            dequeue: true
        ) != nil {}
    }

    private func surfaceFrame(_ surface: SurfaceKey, in content: TabContentView) throws -> CGRect {
        try XCTUnwrap(content.visibleSurfaceFrames.first { $0.0 == surface }?.1)
    }

    func testDragHandleVisibilityAcrossSplitSingleZoomedFloatingAndHoverOverlay() throws {
        try withContent(floating: true) { content, _ in
            let splitHeader = try XCTUnwrap(content.headerForTesting(first))
            splitHeader.layoutSubtreeIfNeeded()
            XCTAssertFalse(splitHeader.isDragHandleVisibleForTesting)
            let restIconMinX = splitHeader.iconViewForTesting.frame.minX

            splitHeader.setHeaderHoveringForTesting(true)
            splitHeader.layoutSubtreeIfNeeded()
            XCTAssertTrue(splitHeader.isDragHandleVisibleForTesting)
            XCTAssertLessThan(splitHeader.dragHandleViewForTesting.frame.maxX, splitHeader.iconViewForTesting.frame.minX + 2.5)
            XCTAssertEqual(splitHeader.iconViewForTesting.frame.minX, restIconMinX + PaneHeader.dragHandleAdvance, accuracy: 0.5)

            splitHeader.setHeaderHoveringForTesting(false)
            splitHeader.layoutSubtreeIfNeeded()
            XCTAssertFalse(splitHeader.isDragHandleVisibleForTesting)
            XCTAssertEqual(splitHeader.iconViewForTesting.frame.minX, restIconMinX, accuracy: 0.5)

            let cardHeader = try XCTUnwrap(content.headerForTesting(card))
            cardHeader.setHeaderHoveringForTesting(true)
            cardHeader.layoutSubtreeIfNeeded()
            XCTAssertFalse(cardHeader.isDragHandleVisibleForTesting)

            content.zoom(first, true)
            content.finishLayoutMove()
            XCTAssertFalse(content.canDragSplitSurface(.pane(first)))
            let zoomedHeader = content.headerForTesting(first) ?? {
                let h = PaneHeader(pane: first)
                h.content = content
                return h
            }()
            zoomedHeader.update(focused: true)
            zoomedHeader.setHeaderHoveringForTesting(true)
            zoomedHeader.layoutSubtreeIfNeeded()
            XCTAssertFalse(zoomedHeader.isDragHandleVisibleForTesting)
        }

        try withContent(single: true) { content, _ in
            XCTAssertFalse(content.canDragSplitSurface(.pane(first)))
            let header = content.headerForTesting(first) ?? {
                let h = PaneHeader(pane: first)
                h.content = content
                return h
            }()
            header.update(focused: true)
            header.setHeaderHoveringForTesting(true)
            header.layoutSubtreeIfNeeded()
            XCTAssertFalse(header.isDragHandleVisibleForTesting)

            header.isHoverOverlay = true
            header.layoutSubtreeIfNeeded()
            XCTAssertFalse(header.isDragHandleVisibleForTesting)
        }

        try withContent { content, _ in
            let header = try XCTUnwrap(content.headerForTesting(first))
            XCTAssertFalse(header.isDragHandleVisibleForTesting)
            header.isHoverOverlay = true
            header.layoutSubtreeIfNeeded()
            XCTAssertTrue(header.isDragHandleVisibleForTesting)
        }
    }

    func testDragHandleWindowMovabilitySafetyAndLeadingInsetIdempotence() throws {
        try withContent { content, window in
            let header = try XCTUnwrap(content.headerForTesting(first))
            let handle = header.dragHandleViewForTesting
            XCTAssertFalse(handle.mouseDownCanMoveWindow)
            XCTAssertTrue(window.isMovable)

            header.setHeaderHoveringForTesting(true)
            header.layoutSubtreeIfNeeded()
            header.setDragHandleHoveringForTesting(true)
            XCTAssertFalse(window.isMovable)

            header.setDragHandleHoveringForTesting(false)
            XCTAssertTrue(window.isMovable)

            header.setDragHandleHoveringForTesting(true)
            XCTAssertFalse(window.isMovable)
            header.setHeaderHoveringForTesting(false)
            XCTAssertTrue(window.isMovable)

            window.isMovable = false
            header.setHeaderHoveringForTesting(true)
            header.setDragHandleHoveringForTesting(true)
            XCTAssertFalse(window.isMovable)
            header.setDragHandleHoveringForTesting(false)
            header.setHeaderHoveringForTesting(false)
            XCTAssertFalse(window.isMovable)
            window.isMovable = true

            header.leadingInset = 82
            header.layoutSubtreeIfNeeded()
            XCTAssertEqual(header.leadingInset, 82)
            let restIconX = header.iconViewForTesting.frame.minX
            XCTAssertEqual(restIconX, 82, accuracy: 0.5)

            header.setHeaderHoveringForTesting(true)
            header.layoutSubtreeIfNeeded()
            XCTAssertEqual(header.leadingInset, 82)
            XCTAssertGreaterThanOrEqual(handle.frame.minX, 80)
            XCTAssertEqual(header.iconViewForTesting.frame.minX, 82 + PaneHeader.dragHandleAdvance, accuracy: 0.5)

            header.leadingInset = 82
            header.layoutSubtreeIfNeeded()
            XCTAssertEqual(header.iconViewForTesting.frame.minX, 82 + PaneHeader.dragHandleAdvance, accuracy: 0.5)
        }
    }

    func testHandleDragSplitsTargetOnAllFourEdgesAndPreservesTerminalViews() throws {
        let cases: [(SplitDirName, SplitAxis, (CGRect) -> NSPoint, SplitAxis, Bool, [PaneKey])] = [
            (.left, .vertical, { NSPoint(x: $0.minX + 16, y: $0.midY) }, .horizontal, false, [first, second]),
            (.right, .horizontal, { NSPoint(x: $0.maxX - 16, y: $0.midY) }, .horizontal, true, [second, first]),
            (.up, .horizontal, { NSPoint(x: $0.midX, y: $0.minY + 16) }, .vertical, false, [first, second]),
            (.down, .horizontal, { NSPoint(x: $0.midX, y: $0.maxY - 16) }, .vertical, true, [second, first]),
        ]

        for (dir, initialAxis, pointForRect, expectedAxis, expectedSecond, expectedOrder) in cases {
            try withContent { content, window in
                if initialAxis != .horizontal {
                    content.root = .split(axis: initialAxis, ratio: 0.5, first: .leaf(first), second: .leaf(second))
                    content.layoutPanes()
                }
                let firstViewID = ObjectIdentifier(try XCTUnwrap(content.views[first]))
                let secondViewID = ObjectIdentifier(try XCTUnwrap(content.views[second]))
                let targetRect = try surfaceFrame(.pane(second), in: content)

                try dragHandle(for: .pane(first), in: content, window: window, moves: [pointForRect(targetRect)])

                XCTAssertEqual(content.root.panes, expectedOrder, "direction: \(dir)")
                XCTAssertEqual(content.root.side(of: first)?.axis, expectedAxis, "direction: \(dir)")
                XCTAssertEqual(content.root.side(of: first)?.second, expectedSecond, "direction: \(dir)")
                XCTAssertEqual(content.focusedPane, first, "direction: \(dir)")
                XCTAssertEqual(ObjectIdentifier(try XCTUnwrap(content.views[first])), firstViewID)
                XCTAssertEqual(ObjectIdentifier(try XCTUnwrap(content.views[second])), secondViewID)
                XCTAssertTrue(content.dockIndicator.isHidden)
                XCTAssertTrue(window.isMovable)
            }
        }
    }

    func testHandleDragToCenterSwapsTwoPanesPreservingRatiosAndTerminalViews() throws {
        try withContent { content, window in
            content.root = .split(axis: .horizontal, ratio: 0.35, first: .leaf(first), second: .leaf(second))
            content.layoutPanes()

            let firstViewID = ObjectIdentifier(try XCTUnwrap(content.views[first]))
            let secondViewID = ObjectIdentifier(try XCTUnwrap(content.views[second]))
            let targetRect = try surfaceFrame(.pane(second), in: content)

            try dragHandle(
                for: .pane(first),
                in: content,
                window: window,
                moves: [NSPoint(x: targetRect.midX, y: targetRect.midY)]
            )

            guard case .split(.horizontal, let ratio, .leaf(let leftPane), .leaf(let rightPane)) = content.root else {
                return XCTFail("Expected horizontal split to remain intact after swap")
            }
            XCTAssertEqual(ratio, 0.35, accuracy: 0.0001)
            XCTAssertEqual(leftPane, second)
            XCTAssertEqual(rightPane, first)
            XCTAssertEqual(content.focusedPane, first)
            XCTAssertEqual(ObjectIdentifier(try XCTUnwrap(content.views[first])), firstViewID)
            XCTAssertEqual(ObjectIdentifier(try XCTUnwrap(content.views[second])), secondViewID)
            XCTAssertTrue(content.dockIndicator.isHidden)
            XCTAssertTrue(window.isMovable)
        }
    }

    func testHandleDragInThreePaneLayoutSwapsNonSiblingsAndSplitsOnlyTarget() throws {
        let third = PaneKey.local(4)
        try withContent { content, window in
            content.root = .split(
                axis: .horizontal,
                ratio: 0.4,
                first: .leaf(first),
                second: .split(axis: .vertical, ratio: 0.6, first: .leaf(second), second: .leaf(third))
            )
            content.layoutPanes()

            let thirdRect = try surfaceFrame(.pane(third), in: content)
            try dragHandle(
                for: .pane(first),
                in: content,
                window: window,
                moves: [NSPoint(x: thirdRect.midX, y: thirdRect.midY)]
            )

            guard case .split(.horizontal, let outerRatio, .leaf(let left),
                              .split(.vertical, let innerRatio, .leaf(let topRight), .leaf(let bottomRight))) = content.root else {
                return XCTFail("Expected 3-pane tree structure to be preserved on swap")
            }
            XCTAssertEqual(outerRatio, 0.4, accuracy: 0.0001)
            XCTAssertEqual(innerRatio, 0.6, accuracy: 0.0001)
            XCTAssertEqual(left, third)
            XCTAssertEqual(topRight, second)
            XCTAssertEqual(bottomRight, first)

            content.finishLayoutMove()
            let secondRect = try surfaceFrame(.pane(second), in: content)
            try dragHandle(
                for: .pane(third),
                in: content,
                window: window,
                moves: [NSPoint(x: secondRect.midX, y: secondRect.maxY - 16)]
            )

            guard case .split(.vertical, _,
                              .split(.vertical, _, .leaf(let top), .leaf(let middle)),
                              .leaf(let bottom)) = content.root else {
                return XCTFail("Expected only target pane `second` to split")
            }
            XCTAssertEqual(top, second)
            XCTAssertEqual(middle, third)
            XCTAssertEqual(bottom, first)
        }
    }

    func testHandleDragWorksForBrowserSurfacesInSplits() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "Metal is unavailable")
        _ = NSApplication.shared
        let savedConfig = SessionManager.shared.config
        SessionManager.shared.config.paneHeaders = .always
        defer { SessionManager.shared.config = savedConfig }

        let browserID = "drag-test-browser-\(UUID().uuidString)"
        let spec = BrowserSurfaceSpec(id: browserID, url: "about:blank", title: "Preview")
        defer { BrowserManager.shared.closeSurface(id: browserID) }

        let root: SplitNode = .split(axis: .horizontal, ratio: 0.5, first: .leaf(first), second: .browser(spec))
        let content = TabContentView(root: root, focused: first, zoomed: nil)
        let window = NSWindow(
            contentRect: CGRect(x: 100, y: 100, width: 800, height: 600),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = content
        content.layoutPanes()
        defer { content.detachAll(); window.close() }

        let paneRect = try surfaceFrame(.pane(first), in: content)
        try dragHandle(
            for: .browser(browserID),
            in: content,
            window: window,
            moves: [NSPoint(x: paneRect.midX, y: paneRect.midY)]
        )

        XCTAssertEqual(content.root.surfaces, [.browser(browserID), .pane(first)])
        XCTAssertEqual(content.focusedSurface, .browser(browserID))
    }

    func testHandleDragCancellationAndNoOpDropsPreserveLayout() throws {
        try withContent { content, window in
            let targetRect = try surfaceFrame(.pane(second), in: content)
            try dragHandle(
                for: .pane(first),
                in: content,
                window: window,
                moves: [NSPoint(x: targetRect.midX, y: targetRect.midY)],
                cancelWithEscape: true
            )
            XCTAssertEqual(content.root.panes, [first, second])
            XCTAssertTrue(content.dockIndicator.isHidden)
            XCTAssertNil(content.dockIndicator.styleForTesting)
            XCTAssertTrue(window.isMovable)
        }

        try withContent { content, window in
            let targetRect = try surfaceFrame(.pane(second), in: content)
            try dragHandle(
                for: .pane(first),
                in: content,
                window: window,
                moves: [NSPoint(x: targetRect.midX, y: targetRect.midY)],
                cancelWithRightClick: true
            )
            XCTAssertEqual(content.root.panes, [first, second])
            XCTAssertTrue(content.dockIndicator.isHidden)
            XCTAssertTrue(window.isMovable)
        }

        try withContent { content, window in
            let sourceRect = try surfaceFrame(.pane(first), in: content)
            let targetRect = try surfaceFrame(.pane(second), in: content)
            try dragHandle(
                for: .pane(first),
                in: content,
                window: window,
                moves: [
                    NSPoint(x: targetRect.midX, y: targetRect.midY),
                    NSPoint(x: sourceRect.midX, y: sourceRect.midY),
                ]
            )
            XCTAssertEqual(content.root.panes, [first, second])
            XCTAssertTrue(content.dockIndicator.isHidden)
            XCTAssertTrue(window.isMovable)
        }

        try withContent { content, window in
            let targetRect = try surfaceFrame(.pane(second), in: content)
            try dragHandle(
                for: .pane(first),
                in: content,
                window: window,
                moves: [
                    NSPoint(x: targetRect.midX, y: targetRect.midY),
                    NSPoint(x: content.bounds.maxX + 40, y: targetRect.midY),
                ]
            )
            XCTAssertEqual(content.root.panes, [first, second])
            XCTAssertTrue(content.dockIndicator.isHidden)
            XCTAssertTrue(window.isMovable)
        }

        try withContent { content, window in
            let targetRect = try surfaceFrame(.pane(second), in: content)
            try dragHandle(
                for: .pane(first),
                in: content,
                window: window,
                moves: [NSPoint(x: targetRect.midX, y: targetRect.midY)],
                releaseAt: NSPoint(x: content.bounds.maxX + 40, y: targetRect.midY)
            )
            XCTAssertEqual(content.root.panes, [first, second])
            XCTAssertTrue(content.dockIndicator.isHidden)
            XCTAssertTrue(window.isMovable)
        }

        try withContent { content, window in
            XCTAssertEqual(content.focusedPane, second)
            try dragHandle(for: .pane(first), in: content, window: window, moves: [])
            XCTAssertEqual(content.focusedPane, first)
            XCTAssertEqual(content.root.panes, [first, second])
            XCTAssertTrue(content.dockIndicator.isHidden)
            XCTAssertTrue(window.isMovable)
        }
    }

    @MainActor
    private final class DockIndicatorObserver: NSObject {
        var observed: [(style: DockIndicatorStyle?, swapBadge: Bool, rect: CGRect)] = []

        @objc func handleFrameDidChange(_ notification: Notification) {
            guard let indicator = notification.object as? DockIndicator else { return }
            observed.append((
                style: indicator.styleForTesting,
                swapBadge: indicator.isSwapBadgeVisibleForTesting,
                rect: indicator.frame
            ))
        }
    }

    func testDockIndicatorShowsCommittedSplitPreviewThenSwapDuringLiveHandleDrag() throws {
        try withContent { content, window in
            let targetRect = try surfaceFrame(.pane(second), in: content)
            let expectedSplitRoot = try XCTUnwrap(
                content.root.movingSurface(.pane(first), nextTo: .pane(second), direction: .down, share: nil, autoBalance: SessionManager.shared.config.autoBalance)
            )
            let expectedSplitRect = try XCTUnwrap(
                expectedSplitRoot.surfaceFrames(in: content.splitArea, gap: content.splitGap).first { $0.0 == .pane(first) }?.1
            )
            content.dockIndicator.postsFrameChangedNotifications = true

            let observer = DockIndicatorObserver()
            NotificationCenter.default.addObserver(
                observer,
                selector: #selector(DockIndicatorObserver.handleFrameDidChange(_:)),
                name: NSView.frameDidChangeNotification,
                object: content.dockIndicator
            )
            defer { NotificationCenter.default.removeObserver(observer) }

            let edgePoint = NSPoint(x: targetRect.midX, y: targetRect.maxY - 16)
            let centerPoint = NSPoint(x: targetRect.midX, y: targetRect.midY)
            try dragHandle(for: .pane(first), in: content, window: window, moves: [edgePoint, centerPoint])

            let observed = observer.observed
            XCTAssertEqual(observed.count, 2)
            XCTAssertEqual(observed.first?.style, .split)
            XCTAssertEqual(observed.first?.swapBadge, false)
            XCTAssertEqual(observed.first?.rect, expectedSplitRect)
            XCTAssertEqual(observed.last?.style, .swap)
            XCTAssertEqual(observed.last?.swapBadge, true)
            XCTAssertEqual(observed.last?.rect, targetRect)

            XCTAssertTrue(content.dockIndicator.isHidden)
            XCTAssertNil(content.dockIndicator.styleForTesting)
            XCTAssertFalse(content.dockIndicator.isSwapBadgeVisibleForTesting)
            XCTAssertEqual(content.root.panes, [second, first])
        }

        try withContent { content, window in
            let targetRect = try surfaceFrame(.pane(second), in: content)
            content.dockIndicator.postsFrameChangedNotifications = true
            let observer = DockIndicatorObserver()
            NotificationCenter.default.addObserver(
                observer,
                selector: #selector(DockIndicatorObserver.handleFrameDidChange(_:)),
                name: NSView.frameDidChangeNotification,
                object: content.dockIndicator
            )
            defer { NotificationCenter.default.removeObserver(observer) }

            let downPoint = NSPoint(x: targetRect.midX, y: targetRect.maxY - 16)
            try dragHandle(for: .pane(first), in: content, window: window, moves: [downPoint])
            let finalFirstRect = try XCTUnwrap(
                content.root.surfaceFrames(in: content.splitArea, gap: content.splitGap).first { $0.0 == .pane(first) }?.1
            )
            XCTAssertEqual(observer.observed.last?.rect, finalFirstRect)
        }
    }

    func testZoomedSplitHidesDragTooltipAndSuppressesPreviewOnCommandOptionDrag() throws {
        let file = try temporaryFile()
        try withContent { content, window in
            content.zoom(first, true)
            content.finishLayoutMove()
            content.layoutPanes()

            let header = content.headerForTesting(first) ?? {
                let h = PaneHeader(pane: first)
                h.content = content
                return h
            }()
            header.update(focused: true)
            XCTAssertFalse(header.isDragHandleVisibleForTesting)
            XCTAssertFalse(header.toolTip?.contains("Command + Option") ?? false)

            var previewed: [String] = []
            let points = try show(file.path, in: content, pane: first) { previewed.append($0.path) }

            try drag(first, in: content, window: window, modifiers: moveModifiers, start: points.onPath,
                     end: NSPoint(x: points.onPath.x + 25, y: points.onPath.y))
            XCTAssertEqual(previewed, [])
            XCTAssertEqual(content.root.panes, [first, second])
            XCTAssertEqual(content.zoomedSurface, .pane(first))

            try drag(first, in: content, window: window, modifiers: moveModifiers, start: points.onPath,
                     clickOnly: true)
            XCTAssertEqual(previewed, [file.path])
            XCTAssertEqual(content.zoomedSurface, .pane(first))
        }
    }

    func testThreePaneModifierDragWrapsTabEdgeWhileHandleDragSplitsOnlyTarget() throws {
        let third = PaneKey.local(4)
        try withContent { content, window in
            content.root = .split(
                axis: .horizontal,
                ratio: 0.4,
                first: .leaf(first),
                second: .split(axis: .vertical, ratio: 0.5, first: .leaf(second), second: .leaf(third))
            )
            content.layoutPanes()

            let thirdRect = try surfaceFrame(.pane(third), in: content)
            let rightEdgePoint = NSPoint(x: content.splitArea.maxX - 10, y: thirdRect.midY)

            try drag(first, in: content, window: window, modifiers: moveModifiers, end: rightEdgePoint)
            guard case .split(.horizontal, _, let leftSubtree, .leaf(let rightPane)) = content.root else {
                return XCTFail("Expected Cmd+Option drag to wrap remaining tree on the tab right edge")
            }
            XCTAssertEqual(leftSubtree.panes, [second, third])
            XCTAssertEqual(rightPane, first)
        }

        try withContent { content, window in
            content.root = .split(
                axis: .horizontal,
                ratio: 0.4,
                first: .leaf(first),
                second: .split(axis: .vertical, ratio: 0.5, first: .leaf(second), second: .leaf(third))
            )
            content.layoutPanes()

            let thirdRect = try surfaceFrame(.pane(third), in: content)
            let rightEdgePoint = NSPoint(x: content.splitArea.maxX - 10, y: thirdRect.midY)

            try dragHandle(for: .pane(first), in: content, window: window, moves: [rightEdgePoint])
            guard case .split(.vertical, _, .leaf(let topPane), .split(.horizontal, _, .leaf(let bottomLeft), .leaf(let bottomRight))) = content.root else {
                return XCTFail("Expected handle drag to split only the target pane on its right edge")
            }
            XCTAssertEqual(topPane, second)
            XCTAssertEqual(bottomLeft, third)
            XCTAssertEqual(bottomRight, first)
        }
    }

    func testForegroundMinimizedChipOccludesDropTargetsBehindIt() throws {
        try withContent(floating: true) { content, window in
            XCTAssertTrue(content.minimize(card, true))
            content.layoutPanes()
            let chipRect = try XCTUnwrap(content.chipFrame(card))
            let chipCenter = NSPoint(x: chipRect.midX, y: chipRect.midY)

            try dragHandle(for: .pane(first), in: content, window: window, moves: [chipCenter])
            XCTAssertEqual(content.root.panes, [first, second])
            XCTAssertTrue(content.dockIndicator.isHidden)
        }
    }
}
