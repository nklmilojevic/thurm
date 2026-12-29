import XCTest
import Foundation
import CoreGraphics
import os
import CThurm
@testable import Thurm

final class MacOSStateModelsTests: XCTestCase {
    private func makePane(
        _ id: UInt64,
        host: HostId = localHost,
        title: String = "",
        cwd: String? = nil,
        foreground: String? = nil,
        alive: Bool = true,
        passwordInput: Bool = false,
        restored: Bool = false,
        progress: (state: String, percent: Int?)? = nil,
        agent: (name: String, status: String, message: String?, permission: UInt64?)? = nil,
        git: (root: String, branch: String, added: UInt32, removed: UInt32)? = nil
    ) -> PaneInfo {
        var json: [String: Any] = [
            "id": id,
            "title": title,
            "alive": alive,
            "password_input": passwordInput,
            "restored": restored,
        ]
        if let cwd { json["cwd"] = cwd }
        if let foreground { json["foreground"] = ["name": foreground] }
        if let progress {
            var p: [String: Any] = ["state": progress.state]
            if let pct = progress.percent { p["percent"] = pct }
            json["progress"] = p
        }
        if let agent {
            var a: [String: Any] = ["name": agent.name, "kind": "claude", "status": agent.status]
            if let message = agent.message { a["message"] = message }
            if let permission = agent.permission { a["permission"] = permission }
            json["agent"] = a
        }
        if let git {
            json["git"] = [
                "root": git.root,
                "branch": git.branch,
                "added": Int(git.added),
                "removed": Int(git.removed),
            ]
        }
        return PaneInfo(json: json, host: host)!
    }

    // MARK: - TerminalInputLogic

    func testTerminalGridSizeCompute() {
        let normal = TerminalGridSize.compute(
            boundsSize: CGSize(width: 800, height: 480),
            scale: 1,
            padXPixels: 8,
            padYPixels: 6,
            cellWidth: 8,
            cellHeight: 16
        )
        XCTAssertEqual(normal, TerminalGridSize(cols: 98, rows: 29, cellWidth: 8, cellHeight: 16))

        let retina = TerminalGridSize.compute(
            boundsSize: CGSize(width: 400, height: 240),
            scale: 2,
            padXPixels: 16,
            padYPixels: 12,
            cellWidth: 16,
            cellHeight: 32
        )
        XCTAssertEqual(retina, TerminalGridSize(cols: 48, rows: 14, cellWidth: 16, cellHeight: 32))

        let clamped = TerminalGridSize.compute(
            boundsSize: CGSize(width: 10, height: 10),
            scale: 1,
            padXPixels: 20,
            padYPixels: 20,
            cellWidth: 10,
            cellHeight: 20
        )
        XCTAssertEqual(clamped.cols, 2)
        XCTAssertEqual(clamped.rows, 1)

        let zeroCell = TerminalGridSize.compute(
            boundsSize: CGSize(width: 100, height: 50),
            scale: 1,
            padXPixels: 0,
            padYPixels: 0,
            cellWidth: 0,
            cellHeight: 0
        )
        XCTAssertEqual(zeroCell.cols, 100)
        XCTAssertEqual(zeroCell.rows, 50)
    }

    func testTerminalCellPositionAndInGrid() {
        XCTAssertTrue(TerminalInputLogic.isInGrid(col: 0, row: 0, cols: 10, rows: 5))
        XCTAssertTrue(TerminalInputLogic.isInGrid(col: 9.9, row: 4.9, cols: 10, rows: 5))
        XCTAssertFalse(TerminalInputLogic.isInGrid(col: -0.1, row: 0, cols: 10, rows: 5))
        XCTAssertFalse(TerminalInputLogic.isInGrid(col: 10, row: 0, cols: 10, rows: 5))
        XCTAssertFalse(TerminalInputLogic.isInGrid(col: 0, row: 5, cols: 10, rows: 5))

        let leftHalf = TerminalInputLogic.cellPosition(
            point: CGPoint(x: 12, y: 20),
            scale: 2,
            padXPixels: 8,
            padYPixels: 8,
            smoothScrollY: 0,
            cellWidth: 16,
            cellHeight: 32,
            gridCols: 10,
            gridRows: 5
        )
        // x = 24 - 8 = 16 -> col 1.0 (left half); y = 40 - 8 = 32 -> row 1.0
        XCTAssertEqual(leftHalf, TerminalCellPosition(col: 1, row: 1, rightHalf: false, x: 16, y: 32, inGrid: true))

        let rightHalfWithScroll = TerminalInputLogic.cellPosition(
            point: CGPoint(x: 16, y: 24),
            scale: 2,
            padXPixels: 8,
            padYPixels: 8,
            smoothScrollY: 8,
            cellWidth: 16,
            cellHeight: 32,
            gridCols: 10,
            gridRows: 5
        )
        // x = 32 - 8 = 24 -> fcol 1.5 (rightHalf = true); y = 48 - 8 - 8 = 32 -> row 1
        XCTAssertEqual(rightHalfWithScroll,
                       TerminalCellPosition(col: 1, row: 1, rightHalf: true, x: 24, y: 32, inGrid: true))

        let outOfBounds = TerminalInputLogic.cellPosition(
            point: CGPoint(x: 500, y: 500),
            scale: 1,
            padXPixels: 8,
            padYPixels: 8,
            smoothScrollY: 0,
            cellWidth: 10,
            cellHeight: 20,
            gridCols: 10,
            gridRows: 5
        )
        XCTAssertEqual(outOfBounds.col, 9)
        XCTAssertEqual(outOfBounds.row, 4)
        XCTAssertFalse(outOfBounds.inGrid)

        let inPadding = TerminalInputLogic.cellPosition(
            point: CGPoint(x: 2, y: 2),
            scale: 1,
            padXPixels: 8,
            padYPixels: 8,
            smoothScrollY: 0,
            cellWidth: 10,
            cellHeight: 20,
            gridCols: 10,
            gridRows: 5
        )
        XCTAssertEqual(inPadding.col, 0)
        XCTAssertEqual(inPadding.row, 0)
        XCTAssertEqual(inPadding.x, 0)
        XCTAssertEqual(inPadding.y, 0)
        XCTAssertFalse(inPadding.inGrid)

        let zeroCell = TerminalInputLogic.cellPosition(
            point: CGPoint(x: 50, y: 50),
            scale: 1,
            padXPixels: 0,
            padYPixels: 0,
            smoothScrollY: 0,
            cellWidth: 0,
            cellHeight: 16,
            gridCols: 10,
            gridRows: 5
        )
        XCTAssertEqual(zeroCell, TerminalCellPosition(col: 0, row: 0, rightHalf: false, x: 0, y: 0, inGrid: false))
    }

    func testTerminalSmoothScrollState() {
        var state = TerminalSmoothScrollState()
        XCTAssertEqual(state.pixelOffset(displayOffset: 0, hasPeek: true, cellHeight: 20), 0)

        state.applyTrackpadDelta(1.5, multiplier: 2, displayOffset: 3, historySize: 10, now: 10.0)
        XCTAssertTrue(state.active)
        XCTAssertEqual(state.position, 6.0, accuracy: 0.0001)
        XCTAssertEqual(state.sentOffset, 3)

        // Clamp upper & lower bounds.
        state.applyTrackpadDelta(50, multiplier: 1, displayOffset: 3, historySize: 10, now: 10.01)
        XCTAssertEqual(state.position, 10.0, accuracy: 0.0001)
        state.applyTrackpadDelta(-20, multiplier: 1, displayOffset: 3, historySize: 10, now: 10.02)
        XCTAssertEqual(state.position, 0.0, accuracy: 0.0001)

        // Fractional pixel offset with and without peek.
        state.applyTrackpadDelta(2.4, multiplier: 1, displayOffset: 2, historySize: 10, now: 10.03)
        XCTAssertEqual(state.pixelOffset(displayOffset: 2, hasPeek: true, cellHeight: 20), 8)
        XCTAssertEqual(state.pixelOffset(displayOffset: 2, hasPeek: false, cellHeight: 20), 0)
        XCTAssertEqual(state.pixelOffset(displayOffset: 2, hasPeek: true, cellHeight: 0), 0)

        // Step before idle threshold does not ease; emits new integer offset once.
        let firstSend = state.step(now: 10.05, displayOffset: 2)
        XCTAssertEqual(firstSend, 2)
        XCTAssertNil(state.step(now: 10.06, displayOffset: 2))

        // Easing & settling after idle > 0.08s.
        var t = 10.2
        for _ in 0..<20 where state.active {
            _ = state.step(now: t, displayOffset: state.sentOffset)
            t += 0.02
        }
        XCTAssertFalse(state.active)
        XCTAssertEqual(state.position, 2.0, accuracy: 0.001)

        // Overridden when displayOffset diverges after idle > 0.3s.
        state.applyTrackpadDelta(1.2, multiplier: 1, displayOffset: 5, historySize: 20, now: 20.0)
        _ = state.step(now: 20.01, displayOffset: 5)
        _ = state.step(now: 20.5, displayOffset: 0)
        XCTAssertFalse(state.active)

        state.applyTrackpadDelta(1, multiplier: 1, displayOffset: 0, historySize: 10, now: 30.0)
        state.reset()
        XCTAssertEqual(state, TerminalSmoothScrollState())
    }

    func testTerminalWheelState() {
        XCTAssertEqual(TerminalWheelState.normalizedDelta(scrollingDeltaY: 16, hasPreciseDeltas: true, cellHeightPoints: 16), 1)
        XCTAssertEqual(TerminalWheelState.normalizedDelta(scrollingDeltaY: 10, hasPreciseDeltas: true, cellHeightPoints: 0), 10)
        XCTAssertEqual(TerminalWheelState.normalizedDelta(scrollingDeltaY: 0.2, hasPreciseDeltas: false, cellHeightPoints: 16), 1)
        XCTAssertEqual(TerminalWheelState.normalizedDelta(scrollingDeltaY: -0.2, hasPreciseDeltas: false, cellHeightPoints: 16), -1)
        XCTAssertEqual(TerminalWheelState.normalizedDelta(scrollingDeltaY: 0, hasPreciseDeltas: false, cellHeightPoints: 16), 0)

        var wheel = TerminalWheelState()
        // Sub-line accumulation.
        let sub = wheel.consume(delta: 0.2, multiplier: 3, rawMouseMode: false, col: 4, row: 5, mods: 0)
        XCTAssertEqual(sub.lines, 0)
        XCTAssertNil(sub.flushed)

        let hit = wheel.consume(delta: 0.2, multiplier: 3, rawMouseMode: false, col: 4, row: 5, mods: 0)
        XCTAssertEqual(hit.lines, 1)
        XCTAssertNil(hit.flushed)

        // Coalesces same direction and same modifiers (accumulator carries 0.2 remainder).
        let sameDir = wheel.consume(delta: 1.0, multiplier: 3, rawMouseMode: false, col: 6, row: 7, mods: 0)
        XCTAssertEqual(sameDir.lines, 3)
        XCTAssertNil(sameDir.flushed)
        XCTAssertEqual(wheel.pending, TerminalPendingScroll(lines: 4, col: 6, row: 7, mods: 0))

        // Direction flip flushes previous pending scroll; 0.2 + (-1.0 * 2) = -1.8 -> -1 line, -0.8 left.
        let flipped = wheel.consume(delta: -1.0, multiplier: 2, rawMouseMode: false, col: 1, row: 2, mods: 0)
        XCTAssertEqual(flipped.lines, -1)
        XCTAssertEqual(flipped.flushed, TerminalPendingScroll(lines: 4, col: 6, row: 7, mods: 0))

        // Modifier flip flushes previous pending scroll; -0.8 + (-1.0 * 2) = -2.8 -> -2 lines.
        let modFlip = wheel.consume(delta: -1.0, multiplier: 2, rawMouseMode: false, col: 1, row: 2, mods: KeyMods.shift)
        XCTAssertEqual(modFlip.lines, -2)
        XCTAssertEqual(modFlip.flushed, TerminalPendingScroll(lines: -1, col: 1, row: 2, mods: 0))

        // Raw mouse mode ignores multiplier.
        wheel.beginGesture()
        let raw = wheel.consume(delta: 1.0, multiplier: 5, rawMouseMode: true, col: 0, row: 0, mods: 0)
        XCTAssertEqual(raw.lines, 1)
        XCTAssertNotNil(wheel.takePending())
        XCTAssertNil(wheel.takePending())
    }

    func testTerminalRenderPolicy() {
        // holdGridSize never suppresses
        XCTAssertFalse(TerminalRenderPolicy.shouldSuppressRender(
            hasDrawn: true, snapshotValid: false, sized: false,
            waitingForResizeFrame: true, resizeTimedOut: false, holdGridSize: true
        ))
        // not waiting / already sized / timed out never suppresses
        XCTAssertFalse(TerminalRenderPolicy.shouldSuppressRender(
            hasDrawn: true, snapshotValid: true, sized: false,
            waitingForResizeFrame: false, resizeTimedOut: false, holdGridSize: false
        ))
        XCTAssertFalse(TerminalRenderPolicy.shouldSuppressRender(
            hasDrawn: true, snapshotValid: true, sized: true,
            waitingForResizeFrame: true, resizeTimedOut: false, holdGridSize: false
        ))
        XCTAssertFalse(TerminalRenderPolicy.shouldSuppressRender(
            hasDrawn: true, snapshotValid: true, sized: false,
            waitingForResizeFrame: true, resizeTimedOut: true, holdGridSize: false
        ))
        // Before first paint: valid snapshot paints immediately; invalid waits
        XCTAssertFalse(TerminalRenderPolicy.shouldSuppressRender(
            hasDrawn: false, snapshotValid: true, sized: false,
            waitingForResizeFrame: true, resizeTimedOut: false, holdGridSize: false
        ))
        XCTAssertTrue(TerminalRenderPolicy.shouldSuppressRender(
            hasDrawn: false, snapshotValid: false, sized: false,
            waitingForResizeFrame: true, resizeTimedOut: false, holdGridSize: false
        ))
        // After first paint: mismatched resize frame is suppressed
        XCTAssertTrue(TerminalRenderPolicy.shouldSuppressRender(
            hasDrawn: true, snapshotValid: true, sized: false,
            waitingForResizeFrame: true, resizeTimedOut: false, holdGridSize: false
        ))

        // shownProgress
        let workingBusy = makePane(1, progress: ("indeterminate", nil), agent: ("Claude", "Working", nil, nil))
        XCTAssertNil(TerminalRenderPolicy.shownProgress(workingBusy))
        let workingPct = makePane(2, progress: ("normal", 42), agent: ("Claude", "Working", nil, nil))
        XCTAssertEqual(TerminalRenderPolicy.shownProgress(workingPct), ProgressReport(state: .normal, percent: 42))
        let idleBusy = makePane(3, progress: ("indeterminate", nil), agent: ("Claude", "Idle", nil, nil))
        XCTAssertEqual(TerminalRenderPolicy.shownProgress(idleBusy), ProgressReport(state: .indeterminate, percent: nil))
        XCTAssertNil(TerminalRenderPolicy.shownProgress(nil))

        // Cursor blink
        XCTAssertTrue(TerminalRenderPolicy.isCursorBlinkOn(elapsed: 0, period: 0.5))
        XCTAssertFalse(TerminalRenderPolicy.isCursorBlinkOn(elapsed: 0.6, period: 0.5))
        XCTAssertTrue(TerminalRenderPolicy.isCursorBlinkOn(elapsed: 1.1, period: 0.5))
        XCTAssertTrue(TerminalRenderPolicy.isCursorBlinkOn(elapsed: 0.8, period: 0))
        XCTAssertEqual(TerminalRenderPolicy.nextBlinkDelay(elapsed: 0.2, period: 0.5), 0.3, accuracy: 0.0001)
        XCTAssertEqual(TerminalRenderPolicy.nextBlinkDelay(elapsed: -1.0, period: 0.5), 0.5, accuracy: 0.0001)
        XCTAssertEqual(TerminalRenderPolicy.nextBlinkDelay(elapsed: 0.2, period: 0), 0)
    }

    func testTerminalTextInputLogic() {
        // shellEscape
        XCTAssertEqual(TerminalTextInputLogic.shellEscape("src/main-1.swift"), "src/main-1.swift")
        XCTAssertEqual(TerminalTextInputLogic.shellEscape("a b;c"), "a\\ b\\;c")
        XCTAssertNil(TerminalTextInputLogic.shellEscape("a\nb"))
        XCTAssertNil(TerminalTextInputLogic.shellEscape("foo\u{0600};id"))
        XCTAssertNil(TerminalTextInputLogic.shellEscape("a\u{2028}b"))
        XCTAssertEqual(TerminalTextInputLogic.shellEscape("foo;\u{0301}id"), "foo\\;\\\u{0301}id")

        // completionInput
        XCTAssertEqual(TerminalTextInputLogic.completionInput(text: "Sources/Thurm", replacing: "Sources/", final: false),
                       "Thurm")
        XCTAssertEqual(TerminalTextInputLogic.completionInput(text: "README.md", replacing: "read", final: true),
                       "\u{7f}\u{7f}\u{7f}\u{7f}README.md ")
        XCTAssertNil(TerminalTextInputLogic.completionInput(text: "bad\nline", replacing: "bad", final: false))

        // commonCompletionPrefix
        XCTAssertEqual(TerminalTextInputLogic.commonCompletionPrefix([]), "")
        XCTAssertEqual(TerminalTextInputLogic.commonCompletionPrefix(["alpha"]), "alpha")
        XCTAssertEqual(TerminalTextInputLogic.commonCompletionPrefix(["TabSidebar", "TabStrip", "TabBox"]), "Tab")
        XCTAssertEqual(TerminalTextInputLogic.commonCompletionPrefix(["abc", "xyz"]), "")

        // multilinePasteLineCount
        XCTAssertNil(TerminalTextInputLogic.multilinePasteLineCount("one line", confirmEnabled: true, bracketedPaste: false))
        XCTAssertNil(TerminalTextInputLogic.multilinePasteLineCount("a\nb", confirmEnabled: false, bracketedPaste: false))
        XCTAssertNil(TerminalTextInputLogic.multilinePasteLineCount("a\nb", confirmEnabled: true, bracketedPaste: true))
        XCTAssertEqual(TerminalTextInputLogic.multilinePasteLineCount("a\n\nb\rc\n", confirmEnabled: true, bracketedPaste: false), 3)
        XCTAssertEqual(TerminalTextInputLogic.multilinePasteLineCount("\n", confirmEnabled: true, bracketedPaste: false), 1)
        XCTAssertEqual(TerminalTextInputLogic.multilinePasteLineCount("\r\n", confirmEnabled: true, bracketedPaste: false), 1)
        XCTAssertEqual(TerminalTextInputLogic.multilinePasteLineCount("\n\n", confirmEnabled: true, bracketedPaste: false), 1)

        // pasteConfirmation + thurm_paste_is_safe
        XCTAssertNil(TerminalTextInputLogic.pasteConfirmation("hello", confirmEnabled: true, bracketedPaste: false))
        XCTAssertNil(TerminalTextInputLogic.pasteConfirmation("a\nb", confirmEnabled: true, bracketedPaste: true))
        XCTAssertEqual(
            TerminalTextInputLogic.pasteConfirmation("a\nb", confirmEnabled: true, bracketedPaste: false),
            .multiline(lines: 2)
        )
        XCTAssertEqual(
            TerminalTextInputLogic.pasteConfirmation("\n", confirmEnabled: true, bracketedPaste: false),
            .multiline(lines: 1)
        )
        XCTAssertEqual(
            TerminalTextInputLogic.pasteConfirmation("a\u{1b}[201~b", confirmEnabled: true, bracketedPaste: false),
            .unsafeSequence
        )
        XCTAssertEqual(
            TerminalTextInputLogic.pasteConfirmation("a\u{1b}[201~b", confirmEnabled: true, bracketedPaste: true),
            .unsafeSequence
        )
        XCTAssertEqual(
            TerminalTextInputLogic.pasteConfirmation("a\u{1b}[201~b", confirmEnabled: false, bracketedPaste: false),
            .unsafeSequence
        )
        XCTAssertEqual(
            TerminalTextInputLogic.pasteConfirmation("a\u{1b}[201~b", confirmEnabled: false, bracketedPaste: true),
            .unsafeSequence
        )
        XCTAssertEqual(
            TerminalTextInputLogic.pasteConfirmation("a\n\u{1b}[201~b", confirmEnabled: false, bracketedPaste: false),
            .unsafeSequence
        )
        XCTAssertNil(TerminalTextInputLogic.pasteConfirmation("a\nb", confirmEnabled: false, bracketedPaste: false))
        XCTAssertTrue(TerminalTextInputLogic.pasteIsSafe(""))
        XCTAssertTrue(TerminalTextInputLogic.pasteIsSafe("ls -la"))
        XCTAssertFalse(TerminalTextInputLogic.pasteIsSafe("ok\0\nb"))
        XCTAssertFalse(TerminalTextInputLogic.pasteIsSafe("ok\0\u{1b}[201~"))
        XCTAssertTrue(thurm_paste_is_safe(nil, 0))
        var badByte: UInt8 = 0xff
        XCTAssertFalse(thurm_paste_is_safe(&badByte, 1))

        // commandLineEditSequence
        XCTAssertEqual(TerminalTextInputLogic.commandLineEditSequence(keyCode: 0x33, hasShift: false, hasControl: false, hasOption: false), "\u{15}")
        XCTAssertEqual(TerminalTextInputLogic.commandLineEditSequence(keyCode: 0x7B, hasShift: false, hasControl: false, hasOption: false), "\u{01}")
        XCTAssertEqual(TerminalTextInputLogic.commandLineEditSequence(keyCode: 0x7C, hasShift: false, hasControl: false, hasOption: false), "\u{05}")
        XCTAssertNil(TerminalTextInputLogic.commandLineEditSequence(keyCode: 0x7C, hasShift: true, hasControl: false, hasOption: false))
        XCTAssertNil(TerminalTextInputLogic.commandLineEditSequence(keyCode: 0x00, hasShift: false, hasControl: false, hasOption: false))

        // plainURLMatch
        let line = "see (https://example.com/a?x=1). and mailto:hi@example.com!"
        let cols = Array(0..<line.utf16.count)
        let web = TerminalTextInputLogic.plainURLMatch(in: line, columnMap: cols, at: 10)
        XCTAssertEqual(web?.url.absoluteString, "https://example.com/a?x=1")
        XCTAssertEqual(web?.start, 5)
        XCTAssertEqual(web?.end, 29)
        let mail = TerminalTextInputLogic.plainURLMatch(in: line, columnMap: cols, at: 38)
        XCTAssertEqual(mail?.url.absoluteString, "mailto:hi@example.com")
        XCTAssertNil(TerminalTextInputLogic.plainURLMatch(in: line, columnMap: cols, at: 1))
        XCTAssertNil(TerminalTextInputLogic.plainURLMatch(in: "", columnMap: [], at: 0))

        // uploadPlan + Finder filename detection + uploadToastTitle
        let fileA = URL(fileURLWithPath: "/tmp/a.txt")
        let fileB = URL(fileURLWithPath: "/tmp/b.txt")
        let dirB = URL(fileURLWithPath: "/tmp/folder")
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [fileA], hasImage: true, stringValue: "hello", pasting: true, isUploadableItem: { _ in true }), .none)
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [fileA], hasImage: false, stringValue: "a.txt", pasting: true, isUploadableItem: { _ in true }), .files([fileA]))
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [fileA, fileB], hasImage: false, stringValue: "a.txt\rb.txt", pasting: true, isUploadableItem: { _ in true }), .files([fileA, fileB]))
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [fileA, fileB], hasImage: false, stringValue: "/tmp/a.txt\n/tmp/b.txt", pasting: true, isUploadableItem: { _ in true }), .files([fileA, fileB]))
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [fileA], hasImage: false, stringValue: "hello", pasting: false, isUploadableItem: { _ in true }), .files([fileA]))
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [fileA, dirB], hasImage: false, stringValue: nil, pasting: true, isUploadableItem: { $0 != dirB }), .invalidFile("folder"))
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [], hasImage: true, stringValue: nil, pasting: true, isUploadableItem: { _ in true }), .image)
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [], hasImage: true, stringValue: "   ", pasting: false, isUploadableItem: { _ in true }), .image)
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [], hasImage: true, stringValue: "   ", pasting: true, isUploadableItem: { _ in true }), .none)

        XCTAssertTrue(TerminalTextInputLogic.isFinderFilenameText("", fileURLs: [fileA]))
        XCTAssertTrue(TerminalTextInputLogic.isFinderFilenameText("a.txt\nb.txt", fileURLs: [fileA, fileB]))
        XCTAssertFalse(TerminalTextInputLogic.isFinderFilenameText("make test", fileURLs: [fileA]))

        let leadSpace = URL(fileURLWithPath: "/tmp/ leading.txt")
        let trailSpace = URL(fileURLWithPath: "/tmp/trailing.txt ")
        XCTAssertTrue(TerminalTextInputLogic.isFinderFilenameText(" leading.txt", fileURLs: [leadSpace]))
        XCTAssertTrue(TerminalTextInputLogic.isFinderFilenameText("trailing.txt ", fileURLs: [trailSpace]))
        XCTAssertTrue(TerminalTextInputLogic.isFinderFilenameText(" leading.txt\r\ntrailing.txt \r\n", fileURLs: [leadSpace, trailSpace]))
        XCTAssertTrue(TerminalTextInputLogic.isFinderFilenameText("/tmp/ leading.txt\r\n/tmp/trailing.txt ", fileURLs: [leadSpace, trailSpace]))
        XCTAssertFalse(TerminalTextInputLogic.isFinderFilenameText(" make test ", fileURLs: [leadSpace]))
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [leadSpace], hasImage: false, stringValue: " leading.txt", pasting: true, isUploadableItem: { _ in true }), .files([leadSpace]))
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [trailSpace], hasImage: false, stringValue: "trailing.txt ", pasting: true, isUploadableItem: { _ in true }), .files([trailSpace]))
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [leadSpace, trailSpace], hasImage: false, stringValue: " leading.txt\r\ntrailing.txt ", pasting: true, isUploadableItem: { _ in true }), .files([leadSpace, trailSpace]))
        XCTAssertEqual(TerminalTextInputLogic.uploadPlan(fileURLs: [leadSpace], hasImage: false, stringValue: " make test ", pasting: true, isUploadableItem: { _ in true }), .none)

        let oneSize = ByteCountFormatter.string(fromByteCount: 1500, countStyle: .file)
        XCTAssertEqual(TerminalTextInputLogic.uploadToastTitle(fileCount: 1, totalBytes: 1500), "Uploading \(oneSize)")
        XCTAssertEqual(TerminalTextInputLogic.uploadToastTitle(fileCount: 1, totalBytes: 1500, fraction: 0.4), "Uploading \(oneSize) · 40%")
        XCTAssertEqual(TerminalTextInputLogic.uploadToastTitle(fileCount: 3, totalBytes: 1500), "Uploading 3 files, \(oneSize)")
    }

    // MARK: - SplitLayoutModel

    func testSplitNodeTreeOperationsAndLayoutConversion() {
        let p1 = PaneKey.local(1), p2 = PaneKey.local(2), p3 = PaneKey.local(3), p4 = PaneKey.local(4)
        let base = SplitNode.leaf(p1)
        let right = base.inserting(p2, at: p1, direction: .right, share: 0.4)
        XCTAssertEqual(right.panes, [p1, p2])
        XCTAssertTrue(right.contains(p2))
        XCTAssertFalse(right.contains(p3))
        XCTAssertEqual(right.side(of: p1)?.axis, .horizontal)
        XCTAssertEqual(right.side(of: p1)?.second, false)
        XCTAssertEqual(right.side(of: p2)?.second, true)
        XCTAssertNil(base.side(of: p1))

        let left = base.inserting(p2, at: p1, direction: .left, share: 0.25)
        XCTAssertEqual(left.panes, [p2, p1])

        let down = base.inserting(p2, at: p1, direction: .down, share: 0.3)
        XCTAssertEqual(down.panes, [p1, p2])
        XCTAssertEqual(down.side(of: p2)?.axis, .vertical)

        let wrapped = right.wrapping(p3, edge: .up, share: 0.25)
        XCTAssertEqual(wrapped.panes, [p3, p1, p2])

        let swapped = wrapped.swapping(p1, p3)
        XCTAssertEqual(swapped.panes, [p1, p3, p2])

        XCTAssertEqual(swapped.removing(p3)?.panes, [p1, p2])
        XCTAssertNil(base.removing(p1))

        // Collapsed edges
        let rect = CGRect(x: 10, y: 20, width: 100, height: 80)
        XCTAssertEqual(SplitNode.collapsed(rect, axis: .horizontal, second: false), CGRect(x: 10, y: 20, width: 0, height: 80))
        XCTAssertEqual(SplitNode.collapsed(rect, axis: .horizontal, second: true), CGRect(x: 110, y: 20, width: 0, height: 80))
        XCTAssertEqual(SplitNode.collapsed(rect, axis: .vertical, second: false), CGRect(x: 10, y: 20, width: 100, height: 0))
        XCTAssertEqual(SplitNode.collapsed(rect, axis: .vertical, second: true), CGRect(x: 10, y: 100, width: 100, height: 0))

        // Frames, dividers, settingRatio clamping
        let clampedTree = right.settingRatio(at: [], to: 0.99)
        let frames = clampedTree.frames(in: CGRect(x: 0, y: 0, width: 104, height: 50), gap: 4)
        XCTAssertEqual(frames[0].1.width, 95, accuracy: 0.001)
        XCTAssertEqual(frames[1].1.width, 5, accuracy: 0.001)
        let divs = clampedTree.dividers(in: CGRect(x: 0, y: 0, width: 104, height: 50), gap: 4)
        XCTAssertEqual(divs.count, 1)
        XCTAssertEqual(divs[0].rect, CGRect(x: 95, y: 0, width: 4, height: 50))
        XCTAssertEqual(divs[0].hitRect, CGRect(x: 92, y: 0, width: 10, height: 50))

        // Weight & equalized
        let chain = SplitNode.split(
            axis: .horizontal,
            ratio: 0.5,
            first: .leaf(p1),
            second: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p2), second: .split(axis: .vertical, ratio: 0.5, first: .leaf(p3), second: .leaf(p4)))
        )
        XCTAssertEqual(chain.weight(along: .horizontal), 3)
        XCTAssertEqual(chain.weight(along: .vertical), 2)
        let eq = chain.equalized()
        let eqFrames = eq.frames(in: CGRect(x: 0, y: 0, width: 300, height: 100), gap: 0)
        XCTAssertEqual(eqFrames[0].1.width, 100, accuracy: 1)
        XCTAssertEqual(eqFrames[1].1.width, 100, accuracy: 1)
        XCTAssertEqual(eqFrames[2].1.width, 100, accuracy: 1)

        // Resizing nearest matching-axis ancestor
        let nested = SplitNode.split(
            axis: .horizontal,
            ratio: 0.5,
            first: .split(axis: .vertical, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            second: .leaf(p3)
        )
        let (resizedH, didH) = nested.resizing(p1, axis: .horizontal, delta: 0.1)
        XCTAssertTrue(didH)
        if case .split(.horizontal, let r, _, _) = resizedH {
            XCTAssertEqual(r, 0.6, accuracy: 0.0001)
        } else {
            XCTFail("expected outer horizontal split")
        }
        let (_, didMissing) = nested.resizing(p4, axis: .horizontal, delta: 0.1)
        XCTAssertFalse(didMissing)

        // LayoutNode conversion including .left and .up inversion
        let layout = LayoutNode.split(
            dir: .left,
            ratio: 0.3,
            first: .pane(p1),
            second: .split(dir: .up, ratio: 0.25, first: .pane(p2), second: .pane(p3))
        )
        let converted = SplitNode(layout: layout)
        XCTAssertEqual(converted.panes, [p3, p2, p1])
        let roundTripped = converted.layoutNode
        if case .split(.right, let r1, .split(.down, let r2, .pane(let a), .pane(let b)), .pane(let c)) = roundTripped {
            XCTAssertEqual(r1, 0.7, accuracy: 0.0001)
            XCTAssertEqual(r2, 0.75, accuracy: 0.0001)
            XCTAssertEqual([a, b, c], [p3, p2, p1])
        } else {
            XCTFail("unexpected round-trip structure: \(roundTripped)")
        }
    }

    func testSplitLayoutGeometryAndCardPath() {
        let blended = SplitLayoutGeometry.blend(CGRect(x: 0, y: 10, width: 100, height: 50),
                                                CGRect(x: 20, y: 30, width: 200, height: 90), 0.25)
        XCTAssertEqual(blended, CGRect(x: 5, y: 15, width: 125, height: 60))

        let hDiv = SplitDivider(rect: CGRect(x: 50, y: 0, width: 1, height: 100),
                                hitRect: CGRect(x: 47, y: 0, width: 7, height: 100),
                                axis: .horizontal, path: [], container: CGRect(x: 0, y: 0, width: 200, height: 100))
        let vDiv = SplitDivider(rect: CGRect(x: 0, y: 50, width: 200, height: 1),
                                hitRect: CGRect(x: 0, y: 47, width: 200, height: 7),
                                axis: .vertical, path: [false], container: CGRect(x: 0, y: 0, width: 200, height: 100))
        XCTAssertEqual(SplitLayoutGeometry.dividerRatio(for: CGPoint(x: 100, y: 25), divider: hDiv), 0.5, accuracy: 0.0001)
        XCTAssertEqual(SplitLayoutGeometry.dividerRatio(for: CGPoint(x: 100, y: 25), divider: vDiv), 0.25, accuracy: 0.0001)

        let p1 = PaneKey.local(1), p2 = PaneKey.local(2), p3 = PaneKey.local(3), p4 = PaneKey.local(4)
        let cardFrame = CGRect(x: 40, y: 40, width: 40, height: 40)
        XCTAssertNil(SplitLayoutGeometry.dividerAt(CGPoint(x: 50, y: 37), dividers: [hDiv],
                                                   cardFrames: [(p3, cardFrame)], band: 5))
        XCTAssertEqual(SplitLayoutGeometry.dividerAt(CGPoint(x: 50, y: 10), dividers: [hDiv],
                                                     cardFrames: [(p3, cardFrame)], band: 5), hDiv)

        // Neighbor navigation in all 4 directions + overlapping card
        let frames: [(PaneKey, CGRect)] = [
            (p1, CGRect(x: 0, y: 0, width: 100, height: 100)),
            (p2, CGRect(x: 106, y: 0, width: 100, height: 100)),
            (p3, CGRect(x: 0, y: 106, width: 100, height: 100)),
            (p4, CGRect(x: 60, y: 20, width: 80, height: 60)), // overlaps p1 and p2
        ]
        XCTAssertEqual(SplitLayoutGeometry.neighbor(of: frames[0].1, among: frames, .right), p4)
        XCTAssertEqual(SplitLayoutGeometry.neighbor(of: frames[1].1, among: frames, .left), p4)
        XCTAssertEqual(SplitLayoutGeometry.neighbor(of: frames[0].1, among: frames, .down), p3)
        XCTAssertEqual(SplitLayoutGeometry.neighbor(of: frames[2].1, among: frames, .up), p1)
        XCTAssertEqual(SplitLayoutGeometry.nearestPane(to: CGPoint(x: 160, y: 50), among: frames), p2)

        // Dock target and anchor
        let tiled: [(PaneKey, CGRect)] = [
            (p1, CGRect(x: 0, y: 0, width: 200, height: 200)),
            (p2, CGRect(x: 206, y: 0, width: 200, height: 200)),
        ]
        let dock = SplitLayoutGeometry.dockTarget(at: CGPoint(x: 380, y: 100), excluding: p1, tiledFrames: tiled, gap: 6)
        XCTAssertEqual(dock?.pane, p2)
        XCTAssertEqual(dock?.side, .right)
        XCTAssertNil(SplitLayoutGeometry.dockTarget(at: CGPoint(x: 10, y: 100), excluding: p1, tiledFrames: tiled, gap: 6))

        let anchor = SplitLayoutGeometry.dockAnchor(for: CGRect(x: 20, y: 20, width: 80, height: 40),
                                                    tiledFocus: p2, tiles: tiled, fallbackPane: p3)
        XCTAssertEqual(anchor.pane, p2)
        XCTAssertEqual(anchor.side, .left)
        let fallback = SplitLayoutGeometry.dockAnchor(for: .zero, tiledFocus: p1, tiles: [], fallbackPane: p3)
        XCTAssertEqual(fallback.pane, p3)
        XCTAssertEqual(fallback.side, .right)

        // resolveCardDrop priority matrix
        let area = CGRect(x: 0, y: 0, width: 406, height: 200)
        XCTAssertEqual(SplitLayoutGeometry.resolveCardDrop(
            point: CGPoint(x: 5, y: 100), tiledArea: area, hasSidebarDrop: true,
            commandPressed: true, preferEdges: false, excluding: p3, tiledFrames: tiled, gap: 6
        ), .sidebarGap)
        if case .dock(let target) = SplitLayoutGeometry.resolveCardDrop(
            point: CGPoint(x: 5, y: 100), tiledArea: area, hasSidebarDrop: false,
            commandPressed: true, preferEdges: false, excluding: p3, tiledFrames: tiled, gap: 6
        ) {
            XCTAssertEqual(target.pane, p1)
        } else {
            XCTFail("expected dock when commandPressed and !preferEdges")
        }
        XCTAssertEqual(SplitLayoutGeometry.resolveCardDrop(
            point: CGPoint(x: 5, y: 100), tiledArea: area, hasSidebarDrop: false,
            commandPressed: true, preferEdges: true, excluding: p3, tiledFrames: tiled, gap: 6
        ), .edge(.left))
        XCTAssertEqual(SplitLayoutGeometry.resolveCardDrop(
            point: CGPoint(x: 100, y: 100), tiledArea: area, hasSidebarDrop: false,
            commandPressed: false, preferEdges: false, excluding: p3, tiledFrames: tiled, gap: 6
        ), .freeMove)

        // terminalFrame, headerInset, cornerRadii
        let cell = CGRect(x: 10, y: 20, width: 200, height: 100)
        XCTAssertEqual(SplitLayoutGeometry.terminalFrame(in: cell, cards: false, headerHeight: 24), cell)
        XCTAssertEqual(SplitLayoutGeometry.terminalFrame(in: cell, cards: true, headerHeight: 24),
                       CGRect(x: 11, y: 45, width: 198, height: 74))
        XCTAssertEqual(SplitLayoutGeometry.headerInset(inner: CGRect(x: 11, y: 1, width: 100, height: 24),
                                                       rect: CGRect(x: 10, y: 0, width: 102, height: 100),
                                                       splitAreaMinY: 0, controlsMaxX: 70, defaultLeading: 8), 69)
        XCTAssertEqual(SplitLayoutGeometry.headerInset(inner: CGRect(x: 80, y: 1, width: 100, height: 24),
                                                       rect: CGRect(x: 79, y: 0, width: 102, height: 100),
                                                       splitAreaMinY: 0, controlsMaxX: 70, defaultLeading: 8), 8)

        let radii = SplitLayoutGeometry.cornerRadii(
            of: CGRect(x: 4, y: 4, width: 100, height: 100),
            baseRadius: 6,
            windowRadius: 16,
            windowCorners: [CGPoint(x: 0, y: 0), CGPoint(x: 500, y: 0), CGPoint(x: 500, y: 500), CGPoint(x: 0, y: 500)]
        )
        XCTAssertEqual(radii, [12, 6, 6, 6])

        // CardPath geometry
        let gutter = CardPath.gutter(
            CGRect(x: 0, y: 0, width: 200, height: 200),
            cards: [
                (CGRect(x: 20, y: 20, width: 80, height: 80), [8, 8, 8, 8]),
                (CGRect(x: 60, y: 60, width: 80, height: 80), [8, 8, 8, 8]),
            ]
        )
        XCTAssertTrue(gutter.contains(CGPoint(x: 5, y: 5)))
        XCTAssertFalse(gutter.contains(CGPoint(x: 75, y: 75))) // overlapping card interior stays cut out
    }

    // MARK: - TabSidebarModel

    func testSidebarHostsDropShortcutsAndPaths() {
        XCTAssertEqual(SidebarHosts.title(localHost), "This Mac")
        XCTAssertEqual(SidebarHosts.title("devbox"), "devbox")
        let hosts = SidebarHosts.hosts(remotes: ["devbox", "buildbox"], workspaceHosts: ["buildbox", localHost, "old"])
        XCTAssertEqual(hosts, [localHost, "devbox", "buildbox", "old"])
        XCTAssertEqual(SidebarHosts.effectiveFilter("devbox", hosts: hosts), "devbox")
        XCTAssertNil(SidebarHosts.effectiveFilter("missing", hosts: hosts))

        let sections = SidebarHosts.sections(
            remotes: ["devbox", "staging"],
            workspaces: [(1, localHost), (2, "devbox"), (3, "devbox")],
            shown: 2,
            filter: nil,
            state: { $0 == "devbox" ? "reconnecting" : nil }
        )
        XCTAssertEqual(sections, [
            SidebarHosts.Section(host: localHost, state: nil, workspaces: [1], offersNewWorkspace: false),
            SidebarHosts.Section(host: "devbox", state: "reconnecting", workspaces: [2], offersNewWorkspace: false),
            SidebarHosts.Section(host: "staging", state: nil, workspaces: [], offersNewWorkspace: true),
        ])

        // SidebarDrop
        let rows = [CGRect(x: 0, y: 0, width: 200, height: 40), CGRect(x: 0, y: 40, width: 200, height: 40)]
        XCTAssertEqual(SidebarDrop.gap(rows: rows, keys: ["r1", "r2"], key: "r2", at: 10)?.index, 1)
        XCTAssertEqual(SidebarDrop.gap(rows: rows, keys: ["r1", "r2"], key: "r2", at: 70)?.after, true)
        XCTAssertEqual(SidebarDrop.newGroupEdge(keys: ["r1", nil], key: "r2")?.index, 0)
        XCTAssertEqual(SidebarDrop.dropLine(rows[0], after: false), CGRect(x: 8, y: -1, width: 184, height: 2))
        XCTAssertEqual(SidebarDrop.dropLine(rows[0], after: true), CGRect(x: 8, y: 39, width: 184, height: 2))

        // tabShortcut & abbreviatePath
        XCTAssertEqual(tabShortcut(index: 0, count: 12), 1)
        XCTAssertEqual(tabShortcut(index: 7, count: 12), 8)
        XCTAssertNil(tabShortcut(index: 8, count: 12))
        XCTAssertEqual(tabShortcut(index: 11, count: 12), 9)
        XCTAssertEqual(abbreviatePath("/Users/alice", home: "/Users/alice"), "~")
        XCTAssertEqual(abbreviatePath("/Users/alice/dev/personal/thurm", home: "/Users/alice"), "~/d/p/thurm")
        XCTAssertEqual(abbreviatePath("/Users/alice/.config/nvim/init.lua", home: "/Users/alice"), "~/.c/n/init.lua")
        XCTAssertEqual(abbreviatePath("/tmp", home: "/Users/alice"), "/tmp")
    }

    func testTabSidebarModelPolicies() {
        let p1 = PaneKey.local(1), p2 = PaneKey.local(2), p3 = PaneKey.local(3)
        XCTAssertEqual(TabSidebarModel.pinnedFirst([1, 2, 3, 4], isPinned: { $0 % 2 == 0 }).pinned, [2, 4])
        XCTAssertEqual(TabSidebarModel.listingOrder(["a1", "x", "b1", "a2"], key: { $0 == "x" ? nil : String($0.prefix(1)) }),
                       ["a1", "a2", "b1", "x"])
        XCTAssertTrue(TabSidebarModel.groupsByRepo(groupByRepo: true, allWorkspaces: false, byHost: false))
        XCTAssertFalse(TabSidebarModel.groupsByRepo(groupByRepo: true, allWorkspaces: true, byHost: false))
        XCTAssertFalse(TabSidebarModel.groupsByRepo(groupByRepo: true, allWorkspaces: false, byHost: true))

        let info: [PaneKey: PaneInfo] = [
            p1: makePane(1, progress: ("indeterminate", nil), agent: ("Claude", "Working", nil, nil)),
            p2: makePane(2, progress: ("normal", 55), agent: ("Claude", "Done", nil, nil)),
            p3: makePane(3, agent: ("Claude", "NeedsInput", nil, nil)),
        ]
        XCTAssertTrue(TabSidebarModel.isActive([p1], info: info, progress: nil))
        XCTAssertFalse(TabSidebarModel.isActive([PaneKey.local(99)], info: info, progress: nil))
        XCTAssertTrue(TabSidebarModel.isActive([PaneKey.local(99)], info: info, progress: ProgressReport(state: .normal, percent: 1)))

        XCTAssertEqual(TabSidebarModel.progress(focused: p1, panes: [p1, p2], info: info),
                       ProgressReport(state: .normal, percent: 55))
        XCTAssertNil(TabSidebarModel.activityTabProgress(focused: p2, panes: [p1, p2], listedAgentPanes: [p1, p2], info: info))
        XCTAssertEqual(TabSidebarModel.activityTabProgress(focused: p2, panes: [p1, p2], listedAgentPanes: [p1], info: info),
                       ProgressReport(state: .normal, percent: 55))

        XCTAssertEqual(TabSidebarModel.status([p1, p2, p3], info: info, showsIndicator: { _ in true }), .needsInput)
        XCTAssertEqual(TabSidebarModel.status([p1, p2, p3], info: info, showsIndicator: { $0.status != .needsInput }), .working)

        XCTAssertTrue(TabSidebarModel.sameRows([[1, 2], [3]], [[1, 2], [3]]))
        XCTAssertFalse(TabSidebarModel.sameRows([[1, 2], [3]], [[1], [2, 3]]))

        XCTAssertEqual(TabSidebarModel.reloadPlan(
            previousNames: [["a"]], newNames: [["a"]], sameTheme: true, sameCompact: true,
            previousIDs: [[1]], newIDs: [[1]], previousTabs: [["t1"]], newTabs: [["t1"]]
        ), .noChange)
        XCTAssertEqual(TabSidebarModel.reloadPlan(
            previousNames: [["a"]], newNames: [["a"]], sameTheme: true, sameCompact: true,
            previousIDs: [[1]], newIDs: [[1]], previousTabs: [["t1"]], newTabs: [["t2"]]
        ), .inPlaceUpdate)
        XCTAssertEqual(TabSidebarModel.reloadPlan(
            previousNames: [["a"]], newNames: [["a"]], sameTheme: false, sameCompact: true,
            previousIDs: [[1]], newIDs: [[1]], previousTabs: [["t1"]], newTabs: [["t1"]]
        ), .fullReload)
        XCTAssertEqual(TabSidebarModel.reloadPlan(
            previousNames: [["a"]], newNames: [["a"]], sameTheme: true, sameCompact: false,
            previousIDs: [[1]], newIDs: [[1]], previousTabs: [["t1"]], newTabs: [["t1"]]
        ), .fullReload)
        XCTAssertEqual(TabSidebarModel.reloadPlan(
            previousNames: nil, newNames: [["a"]], sameTheme: true, sameCompact: true,
            previousIDs: [[1]], newIDs: [[1]], previousTabs: [["t1"]], newTabs: [["t1"]]
        ), .fullReload)
        XCTAssertEqual(TabSidebarModel.reloadPlan(
            previousNames: [["a"]], newNames: [["a"]], sameTheme: true, sameCompact: true,
            previousIDs: [[1]], newIDs: [[2]], previousTabs: [["t1"]], newTabs: [["t1"]]
        ), .fullReload)

        XCTAssertEqual(TabSidebarModel.workspaceHeading(name: "api", host: localHost, isRemote: false), "api")
        XCTAssertEqual(TabSidebarModel.workspaceHeading(name: "api", host: "devbox", isRemote: true), "api (devbox)")
        XCTAssertEqual(TabSidebarModel.workspaceNameUnderHost(name: "devbox-otter", host: "devbox", isRemote: true), "otter")
        XCTAssertEqual(TabSidebarModel.workspaceNameUnderHost(name: "devbox", host: "devbox", isRemote: true), "devbox")
        XCTAssertEqual(TabSidebarModel.repoGroup(for: p1, gitRoot: "/tmp/thurm")?.name, "thurm")
        XCTAssertEqual(TabSidebarModel.repoGroup(for: PaneKey("devbox", 1), gitRoot: "/srv/app")?.key, "devbox:/srv/app")

        // allowsDrop & reorderDestinationIndex
        XCTAssertTrue(TabSidebarModel.allowsDrop(groupKey: TabSidebarModel.pinnedKey, groupElsewhere: false, at: 1, dropOnItemIndex: -1, pinned: true, ownPinnedRows: 2))
        XCTAssertFalse(TabSidebarModel.allowsDrop(groupKey: TabSidebarModel.pinnedKey, groupElsewhere: false, at: 3, dropOnItemIndex: -1, pinned: true, ownPinnedRows: 2))
        XCTAssertFalse(TabSidebarModel.allowsDrop(groupKey: "Terminals", groupElsewhere: true, at: 0, dropOnItemIndex: -1, pinned: false, ownPinnedRows: 0))
        XCTAssertFalse(TabSidebarModel.allowsDrop(groupKey: "Terminals", groupElsewhere: false, at: -1, dropOnItemIndex: -1, pinned: false, ownPinnedRows: 0))

        // Dragging down within a repo group interleaved in allTabs: [A1, B1, A2, A3]
        XCTAssertEqual(TabSidebarModel.reorderDestinationIndex(
            moving: "A1", groupRows: ["A1", "A2", "A3"], dropIndex: 2, allTabs: ["A1", "B1", "A2", "A3"]
        ), 2) // remaining = [B1, A2, A3]; A1 lands before A3 (index 2)
        // Dragging up to top of group
        XCTAssertEqual(TabSidebarModel.reorderDestinationIndex(
            moving: "A3", groupRows: ["A1", "A2", "A3"], dropIndex: 0, allTabs: ["A1", "B1", "A2", "A3"]
        ), 0)
        // Dropping at end of group
        XCTAssertEqual(TabSidebarModel.reorderDestinationIndex(
            moving: "A1", groupRows: ["A1", "A2"], dropIndex: 2, allTabs: ["A1", "B1", "A2"]
        ), 2)
        XCTAssertNil(TabSidebarModel.reorderDestinationIndex(
            moving: "A1", groupRows: ["A1"], dropIndex: 0, allTabs: ["A1"]
        ))

        // Timers, headers, progress rebuilds, sorting
        XCTAssertTrue(TabSidebarModel.shouldRunAgeTimer(viewLoaded: true, windowClosing: false, activeOnly: true, windowVisible: true, viewHidden: false, sidebarCollapsed: false))
        XCTAssertFalse(TabSidebarModel.shouldRunAgeTimer(viewLoaded: false, windowClosing: false, activeOnly: true, windowVisible: true, viewHidden: false, sidebarCollapsed: false))
        XCTAssertFalse(TabSidebarModel.shouldRunAgeTimer(viewLoaded: true, windowClosing: true, activeOnly: true, windowVisible: true, viewHidden: false, sidebarCollapsed: false))
        XCTAssertFalse(TabSidebarModel.shouldRunAgeTimer(viewLoaded: true, windowClosing: false, activeOnly: false, windowVisible: true, viewHidden: false, sidebarCollapsed: false))
        XCTAssertFalse(TabSidebarModel.shouldRunAgeTimer(viewLoaded: true, windowClosing: false, activeOnly: true, windowVisible: false, viewHidden: false, sidebarCollapsed: false))
        XCTAssertFalse(TabSidebarModel.shouldRunAgeTimer(viewLoaded: true, windowClosing: false, activeOnly: true, windowVisible: true, viewHidden: true, sidebarCollapsed: false))
        XCTAssertFalse(TabSidebarModel.shouldRunAgeTimer(viewLoaded: true, windowClosing: false, activeOnly: true, windowVisible: true, viewHidden: false, sidebarCollapsed: true))

        XCTAssertFalse(TabSidebarModel.shouldShowHeaders(activeOnly: false, allWorkspaces: false, byHost: false, groupCount: 1, firstGroupKey: "Terminals"))
        XCTAssertTrue(TabSidebarModel.shouldShowHeaders(activeOnly: false, allWorkspaces: false, byHost: false, groupCount: 1, firstGroupKey: TabSidebarModel.pinnedKey))
        XCTAssertTrue(TabSidebarModel.shouldShowHeaders(activeOnly: true, allWorkspaces: false, byHost: false, groupCount: 1, firstGroupKey: nil))

        let progA = ProgressReport(state: .normal, percent: 10), progB = ProgressReport(state: .normal, percent: 50)
        XCTAssertFalse(TabSidebarModel.shouldRebuildForProgressUpdate(activeOnly: false, oldProgress: nil, newProgress: progA, oldActive: false, newActive: true))
        XCTAssertTrue(TabSidebarModel.shouldRebuildForProgressUpdate(activeOnly: true, oldProgress: nil, newProgress: progA, oldActive: true, newActive: true))
        XCTAssertFalse(TabSidebarModel.shouldRebuildForProgressUpdate(activeOnly: true, oldProgress: progA, newProgress: progB, oldActive: true, newActive: true))
        XCTAssertTrue(TabSidebarModel.shouldRebuildForProgressUpdate(activeOnly: true, oldProgress: progA, newProgress: progB, oldActive: false, newActive: true))

        let items: [(id: Int, host: HostId, ws: UInt64?)] = [
            (1, "devbox", 20), (2, localHost, 10), (3, localHost, 10), (4, "devbox", 30),
        ]
        let sortedByHost = TabSidebarModel.sortActivityAgents(
            items, byHost: true, hostOrder: [localHost, "devbox"], workspaceOrder: [30, 10, 20],
            hostOf: \.host, workspaceOf: \.ws
        )
        XCTAssertEqual(sortedByHost.map(\.id), [2, 3, 4, 1])
        let sortedByWorkspace = TabSidebarModel.sortActivityAgents(
            items, byHost: false, hostOrder: [localHost, "devbox"], workspaceOrder: [30, 10, 20],
            hostOf: \.host, workspaceOf: \.ws
        )
        XCTAssertEqual(sortedByWorkspace.map(\.id), [4, 2, 3, 1])
    }

    // MARK: - SessionStateLogic

    func testSessionReconnectPolicy() {
        XCTAssertEqual(SessionReconnectPolicy.reconnectDelay(attempt: 0), 0.25, accuracy: 0.0001)
        XCTAssertEqual(SessionReconnectPolicy.reconnectDelay(attempt: 1), 0.5, accuracy: 0.0001)
        XCTAssertEqual(SessionReconnectPolicy.reconnectDelay(attempt: 4), 4.0, accuracy: 0.0001)
        XCTAssertEqual(SessionReconnectPolicy.reconnectDelay(attempt: 5), 5.0, accuracy: 0.0001)
        XCTAssertEqual(SessionReconnectPolicy.reconnectDelay(attempt: 30), 5.0, accuracy: 0.0001)

        XCTAssertEqual(SessionReconnectPolicy.restoreRetryDelay(failureCount: 1), 0.5)
        XCTAssertEqual(SessionReconnectPolicy.restoreRetryDelay(failureCount: 4), 4.0)
        XCTAssertNil(SessionReconnectPolicy.restoreRetryDelay(failureCount: 5))
        XCTAssertNil(SessionReconnectPolicy.restoreRetryDelay(failureCount: -1))

        XCTAssertEqual(SessionReconnectPolicy.nextFontSize(current: 14, delta: 2), 16)
        XCTAssertEqual(SessionReconnectPolicy.nextFontSize(current: 7, delta: -5), 6)
        XCTAssertEqual(SessionReconnectPolicy.nextFontSize(current: 70, delta: 10), 72)

        XCTAssertEqual(SessionReconnectPolicy.clampedPaneSize(cols: 1, rows: 0).cols, 2)
        XCTAssertEqual(SessionReconnectPolicy.clampedPaneSize(cols: 1, rows: 0).rows, 1)
        XCTAssertEqual(SessionReconnectPolicy.clampedPaneSize(cols: 1200, rows: 1500).cols, 1000)
        XCTAssertEqual(SessionReconnectPolicy.clampedPaneSize(cols: 1200, rows: 1500).rows, 1000)

        let grid = SessionReconnectPolicy.clampedGridSize(
            points: CGSize(width: 400, height: 240), scale: 2,
            paddingX: 8, paddingY: 6, cellWidth: 16, cellHeight: 32,
            fallbackCols: 110, fallbackRows: 32
        )
        XCTAssertEqual(grid.cols, 48)
        XCTAssertEqual(grid.rows, 14)
        let fallback = SessionReconnectPolicy.clampedGridSize(
            points: .zero, scale: 2, paddingX: 8, paddingY: 6,
            cellWidth: 16, cellHeight: 32, fallbackCols: 110, fallbackRows: 32
        )
        XCTAssertEqual(fallback.cols, 110)
        XCTAssertEqual(fallback.rows, 32)

        XCTAssertEqual(SessionReconnectPolicy.splitChildGridSize(cols: 81, rows: 25, direction: .right).cols, 40)
        XCTAssertEqual(SessionReconnectPolicy.splitChildGridSize(cols: 81, rows: 25, direction: .right).rows, 25)
        XCTAssertEqual(SessionReconnectPolicy.splitChildGridSize(cols: 3, rows: 1, direction: .up).rows, 1)

        let screen = CGRect(x: 0, y: 0, width: 1440, height: 900)
        let visible = CGRect(x: 50, y: 50, width: 800, height: 600)
        XCTAssertEqual(SessionReconnectPolicy.clampWindowFrame(visible, to: [screen], preferredScreen: screen), visible)
        let offscreen = CGRect(x: 3000, y: 3000, width: 2000, height: 1200)
        XCTAssertEqual(SessionReconnectPolicy.clampWindowFrame(offscreen, to: [screen], preferredScreen: screen),
                       CGRect(x: 0, y: 0, width: 1440, height: 900))
    }

    func testSessionHelloCoordinator() {
        // Connect failure with protocol mismatch invokes helloRefused
        var refused = ""
        let mismatch = SessionHelloCoordinator.performConnectAndHello(
            buildId: "1.0+10", protocolVersion: 1,
            connect: { false }, lastError: { "protocol mismatch (daemon 0)" },
            sendHello: { _ in nil }, disconnect: {}, upgradeInPlace: { false },
            helloRefused: { refused = $0; return false },
            setLocalDaemonBuild: { _ in }, isNewerBuild: { _, _ in false }, onConnected: {}
        )
        XCTAssertFalse(mismatch)
        XCTAssertEqual(refused, "protocol mismatch (daemon 0)")

        // Upgrade succeeds -> recursive reconnect succeeds
        var calls = 0, disconnects = 0, connected = 0
        var daemonBuild: String? = "stale"
        let upgraded = SessionHelloCoordinator.performConnectAndHello(
            buildId: "1.0+20", protocolVersion: 1,
            connect: { true }, lastError: { nil },
            sendHello: { _ in calls += 1; return calls == 1 ? ["Hello": ["build": "1.0+10"]] : ["Hello": ["build": "1.0+20"]] },
            disconnect: { disconnects += 1 }, upgradeInPlace: { true },
            helloRefused: { _ in false }, setLocalDaemonBuild: { daemonBuild = $0 },
            isNewerBuild: { _, _ in true }, onConnected: { connected += 1 }
        )
        XCTAssertTrue(upgraded)
        XCTAssertEqual(disconnects, 1)
        XCTAssertNil(daemonBuild)
        XCTAssertEqual(connected, 1)

        // Upgrade fails -> fallback succeeds and marks older daemon build
        calls = 0; disconnects = 0; connected = 0
        let fallbackOk = SessionHelloCoordinator.performConnectAndHello(
            buildId: "1.0+20", protocolVersion: 1,
            connect: { true }, lastError: { nil },
            sendHello: { _ in calls += 1; return ["Hello": ["build": "1.0+10"]] },
            disconnect: { disconnects += 1 }, upgradeInPlace: { false },
            helloRefused: { _ in false }, setLocalDaemonBuild: { daemonBuild = $0 },
            isNewerBuild: { a, b in a == "1.0+20" && b == "1.0+10" }, onConnected: { connected += 1 }
        )
        XCTAssertTrue(fallbackOk)
        XCTAssertEqual(disconnects, 1)
        XCTAssertEqual(daemonBuild, "1.0+10")
        XCTAssertEqual(connected, 1)

        // Upgrade fails -> fallback nil disconnects cleanly
        calls = 0; disconnects = 0; connected = 0
        let fallbackNil = SessionHelloCoordinator.performConnectAndHello(
            buildId: "1.0+20", protocolVersion: 1,
            connect: { true }, lastError: { nil },
            sendHello: { _ in calls += 1; return calls == 1 ? ["Hello": ["build": "1.0+10"]] : nil },
            disconnect: { disconnects += 1 }, upgradeInPlace: { false },
            helloRefused: { _ in false }, setLocalDaemonBuild: { _ in },
            isNewerBuild: { _, _ in true }, onConnected: { connected += 1 }
        )
        XCTAssertFalse(fallbackNil)
        XCTAssertEqual(disconnects, 2)
        XCTAssertEqual(connected, 0)
    }

    func testSessionPaneUpdatePlan() {
        let deadNew = makePane(1, alive: false)
        let ignored = SessionPaneUpdatePlan.plan(
            old: nil, new: deadNew, hasLiveTab: false, isSelectedTab: false,
            sidebarAllWorkspaces: true, sidebarByHost: true, sidebarActiveOnly: true,
            isFocused: false, iconChanged: false
        )
        XCTAssertTrue(ignored.shouldIgnore)
        XCTAssertFalse(ignored.needsFullSidebarRefresh)

        let base = makePane(2, title: "cargo", cwd: "/tmp", progress: ("normal", 20))
        let tick = makePane(2, title: "cargo", cwd: "/tmp", progress: ("normal", 80))
        let progressOnlyParked = SessionPaneUpdatePlan.plan(
            old: base, new: tick, hasLiveTab: false, isSelectedTab: false,
            sidebarAllWorkspaces: true, sidebarByHost: false, sidebarActiveOnly: false,
            isFocused: false, iconChanged: false
        )
        XCTAssertFalse(progressOnlyParked.shouldIgnore)
        XCTAssertTrue(progressOnlyParked.isProgressOnly)
        XCTAssertTrue(progressOnlyParked.shownProgressChanged)
        XCTAssertTrue(progressOnlyParked.shouldAttemptInPlaceSidebarProgress)
        XCTAssertFalse(progressOnlyParked.needsFullSidebarRefresh)
        XCTAssertFalse(progressOnlyParked.shouldRefreshHeadersAndToast)

        // Non-progress update on a parked tab refreshes sidebar only when allWorkspaces or byHost
        let retitled = makePane(2, title: "cargo test", cwd: "/tmp", progress: ("normal", 20))
        let parkedSingle = SessionPaneUpdatePlan.plan(
            old: base, new: retitled, hasLiveTab: false, isSelectedTab: false,
            sidebarAllWorkspaces: false, sidebarByHost: false, sidebarActiveOnly: false,
            isFocused: false, iconChanged: false
        )
        XCTAssertFalse(parkedSingle.needsFullSidebarRefresh)

        let parkedAll = SessionPaneUpdatePlan.plan(
            old: base, new: retitled, hasLiveTab: false, isSelectedTab: false,
            sidebarAllWorkspaces: true, sidebarByHost: false, sidebarActiveOnly: false,
            isFocused: false, iconChanged: false
        )
        XCTAssertTrue(parkedAll.needsFullSidebarRefresh)

        // Agent permission -> done transition + passwordInput + agentJustStarted
        let workingPerm = makePane(3, passwordInput: false, agent: ("Claude", "NeedsInput", "Allow Bash?", 42))
        let started = SessionPaneUpdatePlan.plan(
            old: base, new: workingPerm, hasLiveTab: true, isSelectedTab: true,
            sidebarAllWorkspaces: false, sidebarByHost: false, sidebarActiveOnly: false,
            isFocused: false, iconChanged: true
        )
        XCTAssertTrue(started.agentJustStarted)
        XCTAssertTrue(started.agentSettled)
        XCTAssertTrue(started.shouldRequestUserAttention)
        XCTAssertTrue(started.shouldClearSeenAlert)
        XCTAssertTrue(started.shouldUpdateSelectedTitle)
        XCTAssertTrue(started.shouldRefreshHeadersAndToast)

        let doneSecure = makePane(3, passwordInput: true, agent: ("Claude", "Done", "Finished", nil))
        let finished = SessionPaneUpdatePlan.plan(
            old: workingPerm, new: doneSecure, hasLiveTab: true, isSelectedTab: false,
            sidebarAllWorkspaces: false, sidebarByHost: false, sidebarActiveOnly: false,
            isFocused: false, iconChanged: false
        )
        XCTAssertTrue(finished.agentSettled)
        XCTAssertTrue(finished.shouldPostDoneAttention)
        XCTAssertTrue(finished.shouldWithdrawPermission)
        XCTAssertTrue(finished.shouldClearSeenAlert)
        XCTAssertTrue(finished.shouldUpdateSecureInput)
        XCTAssertTrue(finished.needsFullSidebarRefresh)
        XCTAssertFalse(finished.agentJustStarted)
    }

    func testSessionStringLogic() {
        XCTAssertEqual(SessionStringLogic.tomlString(#"dev"box\x"# + "\n\r\t\u{01}\u{7F}"),
                       #""dev\"box\\x\n\r\t\u0001\u007F""#)

        XCTAssertEqual(SessionStringLogic.themePartner("thurm", wantDark: false), "thurm-light")
        XCTAssertEqual(SessionStringLogic.themePartner("thurm-light", wantDark: true), "thurm")
        XCTAssertEqual(SessionStringLogic.themePartner("catppuccin-latte", wantDark: true), "catppuccin-mocha")
        XCTAssertEqual(SessionStringLogic.themePartner("custom", wantDark: true), "thurm")
        XCTAssertEqual(SessionStringLogic.themePartner("custom", wantDark: false), "thurm-light")

        // createPanePayload strips cross-host inherit/fork
        let crossHost = SessionStringLogic.createPanePayload(
            cols: 1, rows: 2000, cellWidth: 9, cellHeight: 18,
            inheritFrom: PaneKey("devbox", 5), preset: "claude",
            forkFrom: PaneKey("devbox", 6), host: localHost, cwd: "/tmp", command: ["zsh"], hold: true
        )
        let bodyCross = crossHost["CreatePane"] as? [String: Any]
        XCTAssertTrue(bodyCross?["inherit_cwd_from"] is NSNull)
        XCTAssertTrue(bodyCross?["fork_from"] is NSNull)
        let size = bodyCross?["size"] as? [String: Any]
        XCTAssertEqual(size?["cols"] as? Int, 2)
        XCTAssertEqual(size?["rows"] as? Int, 1000)
        XCTAssertEqual(size?["cell_width"] as? Int, 9)
        XCTAssertEqual(size?["cell_height"] as? Int, 18)

        let sameHost = SessionStringLogic.createPanePayload(
            cols: 80, rows: 24, cellWidth: 8, cellHeight: 16,
            inheritFrom: PaneKey("devbox", 5), forkFrom: PaneKey("devbox", 6), host: "devbox"
        )
        let bodySame = sameHost["CreatePane"] as? [String: Any]
        XCTAssertEqual(bodySame?["inherit_cwd_from"] as? UInt64, 5)
        XCTAssertEqual(bodySame?["fork_from"] as? UInt64, 6)

        // prewarmPlan two-pass ordering + per-host budget + filterHost + connected gates
        let workspaces: [(host: HostId, selectedIndex: Int, tabPanes: [[PaneKey]])] = [
            (localHost, 1, [[.local(1)], [.local(2)], [.local(3)]]),
            (localHost, 0, [[.local(4)], [.local(5)]]),
            ("devbox", 0, [[PaneKey("devbox", 10)], [PaneKey("devbox", 11)]]),
            ("offline", 0, [[PaneKey("offline", 20)]]),
        ]
        let planned = SessionStringLogic.prewarmPlan(
            hiddenWorkspaces: workspaces,
            filterHost: nil,
            limitPerHost: 3,
            isConnected: { $0 != "offline" }
        )
        XCTAssertEqual(planned, [
            .local(2), .local(4), PaneKey("devbox", 10), // Pass 1: selected tabs first
            .local(1), PaneKey("devbox", 11),            // Pass 2: remaining tabs within per-host budget 3
        ])

        let filtered = SessionStringLogic.prewarmPlan(
            hiddenWorkspaces: workspaces,
            filterHost: "devbox",
            limitPerHost: 2,
            isConnected: { _ in true }
        )
        XCTAssertEqual(filtered, [PaneKey("devbox", 10), PaneKey("devbox", 11)])
        XCTAssertTrue(SessionStringLogic.prewarmPlan(
            hiddenWorkspaces: workspaces, filterHost: nil, limitPerHost: 0, isConnected: { _ in true }
        ).isEmpty)
    }

    @MainActor
    func testRemotePrewarmGateWaitsForVisiblePanesThenStaggers() {
        var currentEpoch = 1
        var prewarmed: [PaneKey] = []
        let planned = [
            PaneKey("box", 10),
            PaneKey("box", 11),
            PaneKey("box", 12),
            PaneKey("box", 13),
        ]
        let gate = RemotePrewarmGate(
            isConnectionValid: { host, epoch in host == "box" && epoch == currentEpoch },
            planForHost: { _ in planned },
            prewarmPane: { prewarmed.append($0) },
            fallbackDelayMs: 600,
            batchSize: 2,
            batchIntervalMs: 10
        )

        gate.schedule(for: "box", epoch: 1, waitingFor: [PaneKey("box", 1), PaneKey("box", 2)])
        XCTAssertTrue(gate.hasPendingVisible)
        XCTAssertTrue(prewarmed.isEmpty)

        // Wrong epoch or unknown pane does not advance gate.
        gate.notePaneFrameArrived(PaneKey("box", 1), epoch: 99)
        gate.notePaneFrameArrived(PaneKey("box", 999), epoch: 1)
        XCTAssertTrue(prewarmed.isEmpty)

        // First visible pane arrives: still waiting for pane 2.
        gate.notePaneFrameArrived(PaneKey("box", 1), epoch: 1)
        XCTAssertTrue(gate.hasPendingVisible)
        XCTAssertTrue(prewarmed.isEmpty)

        // Second visible pane arrives: first batch (2 panes) fires immediately, remaining staggered.
        gate.notePaneFrameArrived(PaneKey("box", 2), epoch: 1)
        XCTAssertFalse(gate.hasPendingVisible)
        XCTAssertEqual(prewarmed, [PaneKey("box", 10), PaneKey("box", 11)])

        let exp = expectation(description: "remaining staggered batch completes")
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(80)) {
            exp.fulfill()
        }
        wait(for: [exp], timeout: 2)
        XCTAssertEqual(prewarmed, planned)
        XCTAssertFalse(gate.isStaggering)
        _ = currentEpoch
    }

    @MainActor
    func testRemotePrewarmGateFallbackAndEpochCancellation() {
        var currentEpoch = 1
        var prewarmed: [PaneKey] = []
        let gate = RemotePrewarmGate(
            isConnectionValid: { host, epoch in host == "box" && epoch == currentEpoch },
            planForHost: { _ in [PaneKey("box", 20), PaneKey("box", 21), PaneKey("box", 22)] },
            prewarmPane: { prewarmed.append($0) },
            fallbackDelayMs: 40,
            batchSize: 1,
            batchIntervalMs: 30
        )

        // 1. Silent visible pane triggers fallback timer.
        gate.schedule(for: "box", epoch: 1, waitingFor: [PaneKey("box", 1)])
        let fallbackExp = expectation(description: "fallback triggers prewarm")
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(75)) {
            fallbackExp.fulfill()
        }
        wait(for: [fallbackExp], timeout: 2)
        XCTAssertFalse(prewarmed.isEmpty)

        // 2. Cancelling / bumping epoch stops remaining batches immediately.
        currentEpoch = 2
        let countBeforeCancel = prewarmed.count
        gate.cancel(for: "box")
        let cancelExp = expectation(description: "cancelled stagger does not emit more")
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(90)) {
            cancelExp.fulfill()
        }
        wait(for: [cancelExp], timeout: 2)
        XCTAssertEqual(prewarmed.count, countBeforeCancel)
    }

    @MainActor
    func testMarkDirtyDoesNotQueueExtraMainHopsWhenNoPrewarmGateIsWaiting() {
        let pane = PaneKey("steady", 501)
        Core.shared.removeDirtyState(pane)
        Core.shared.prewarmWaiters.clearAll()
        defer {
            Core.shared.removeDirtyState(pane)
            Core.shared.prewarmWaiters.clearAll()
        }

        let hops = OSAllocatedUnfairLock<[@Sendable () -> Void]>(initialState: [])
        var frameCallbacks = 0
        var prewarmCallbacks = 0

        for _ in 0..<10 {
            Core.shared.markDirty(
                pane,
                epoch: 1,
                enqueueMain: { work in hops.withLock { $0.append(work) } },
                onFrameArrived: { _ in frameCallbacks += 1 },
                onPrewarmFrameArrived: { _, _ in prewarmCallbacks += 1 }
            )
        }

        let captured = hops.withLock { $0 }
        XCTAssertEqual(captured.count, 1, "steady-state burst must coalesce to a single main-queue hop")
        captured[0]()
        XCTAssertEqual(frameCallbacks, 1)
        XCTAssertEqual(prewarmCallbacks, 1)
    }

    @MainActor
    func testMarkDirtyNotifiesPrewarmGatePromptlyWhenWaitingEvenIfAlreadyScheduled() {
        let pane1 = PaneKey("reconnect", 502)
        let pane2 = PaneKey("reconnect", 503)
        Core.shared.removeDirtyState(pane1)
        Core.shared.removeDirtyState(pane2)
        Core.shared.prewarmWaiters.clearAll()
        defer {
            Core.shared.removeDirtyState(pane1)
            Core.shared.removeDirtyState(pane2)
            Core.shared.prewarmWaiters.clearAll()
        }

        var prewarmed: [PaneKey] = []
        let planned = [PaneKey("reconnect", 600)]
        let gate = RemotePrewarmGate(
            waiters: Core.shared.prewarmWaiters,
            isConnectionValid: { host, epoch in host == "reconnect" && (epoch == 1 || epoch == 2) },
            planForHost: { _ in planned },
            prewarmPane: { prewarmed.append($0) },
            fallbackDelayMs: 30,
            batchSize: 1,
            batchIntervalMs: 0
        )

        let hops = OSAllocatedUnfairLock<[@Sendable () -> Void]>(initialState: [])
        var frameCallbacks = 0

        // Simulate an already-scheduled dirty hop before the prewarm gate registers.
        Core.shared.markDirty(
            pane1,
            epoch: 1,
            enqueueMain: { work in hops.withLock { $0.append(work) } },
            onFrameArrived: { _ in frameCallbacks += 1 },
            onPrewarmFrameArrived: { p, e in gate.notePaneFrameArrived(p, epoch: e) }
        )
        XCTAssertEqual(hops.withLock { $0.count }, 1)

        gate.schedule(for: "reconnect", epoch: 1, waitingFor: [pane1])
        XCTAssertTrue(gate.hasPendingVisible)
        XCTAssertTrue(Core.shared.prewarmWaiters.isWaiting(for: pane1, epoch: 1))

        // While the earlier hop is still pending (`entry.mark` returns false), the first arrival
        // must still dispatch `notePaneFrameArrived`, while subsequent burst frames queue nothing.
        for _ in 0..<5 {
            Core.shared.markDirty(
                pane1,
                epoch: 1,
                enqueueMain: { work in hops.withLock { $0.append(work) } },
                onFrameArrived: { _ in frameCallbacks += 1 },
                onPrewarmFrameArrived: { p, e in gate.notePaneFrameArrived(p, epoch: e) }
            )
        }
        let captured = hops.withLock { $0 }
        XCTAssertEqual(captured.count, 2)

        captured[1]()
        XCTAssertFalse(gate.hasPendingVisible)
        XCTAssertEqual(prewarmed, planned)
        XCTAssertFalse(Core.shared.prewarmWaiters.isWaiting(for: pane1, epoch: 1))

        // Once the fallback timer expires for another pane, prewarmWaiters clears and repeated
        // `markDirty` calls while already scheduled queue zero extra hops.
        gate.schedule(for: "reconnect", epoch: 2, waitingFor: [pane2])
        XCTAssertTrue(Core.shared.prewarmWaiters.isWaiting(for: pane2, epoch: 2))
        let fallbackExp = expectation(description: "fallback clears active prewarm waiter")
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(70)) {
            fallbackExp.fulfill()
        }
        wait(for: [fallbackExp], timeout: 2)
        XCTAssertFalse(Core.shared.prewarmWaiters.isWaiting(for: pane2, epoch: 2))

        hops.withLock { $0.removeAll() }
        for _ in 0..<5 {
            Core.shared.markDirty(
                pane2,
                epoch: 2,
                enqueueMain: { work in hops.withLock { $0.append(work) } },
                onFrameArrived: { _ in frameCallbacks += 1 },
                onPrewarmFrameArrived: { p, e in gate.notePaneFrameArrived(p, epoch: e) }
            )
        }
        XCTAssertEqual(hops.withLock { $0.count }, 1)
    }

    func testPaneDropZoneClassifiesCenterSwapAndFourSplitEdges() {
        let rect = CGRect(x: 100, y: 50, width: 400, height: 200)

        XCTAssertEqual(SplitLayoutGeometry.paneDropZone(at: CGPoint(x: 300, y: 150), in: rect), .swap)
        XCTAssertEqual(SplitLayoutGeometry.paneDropZone(at: CGPoint(x: 213, y: 107), in: rect), .swap)
        XCTAssertEqual(SplitLayoutGeometry.paneDropZone(at: CGPoint(x: 387, y: 193), in: rect), .swap)

        XCTAssertEqual(SplitLayoutGeometry.paneDropZone(at: CGPoint(x: 120, y: 150), in: rect), .split(.left))
        XCTAssertEqual(SplitLayoutGeometry.paneDropZone(at: CGPoint(x: 200, y: 150), in: rect), .split(.left))
        XCTAssertEqual(SplitLayoutGeometry.paneDropZone(at: CGPoint(x: 480, y: 150), in: rect), .split(.right))
        XCTAssertEqual(SplitLayoutGeometry.paneDropZone(at: CGPoint(x: 400, y: 150), in: rect), .split(.right))
        XCTAssertEqual(SplitLayoutGeometry.paneDropZone(at: CGPoint(x: 300, y: 70), in: rect), .split(.up))
        XCTAssertEqual(SplitLayoutGeometry.paneDropZone(at: CGPoint(x: 300, y: 100), in: rect), .split(.up))
        XCTAssertEqual(SplitLayoutGeometry.paneDropZone(at: CGPoint(x: 300, y: 230), in: rect), .split(.down))
        XCTAssertEqual(SplitLayoutGeometry.paneDropZone(at: CGPoint(x: 300, y: 200), in: rect), .split(.down))

        let empty = CGRect(x: 10, y: 10, width: 0, height: 0)
        if case .swap = SplitLayoutGeometry.paneDropZone(at: CGPoint(x: 10, y: 10), in: empty) {
            XCTFail("Zero-size rect must not resolve to swap")
        }
    }

    func testPaneDropTargetHandlesPreviewRectsAndInvalidRegions() {
        let first = SurfaceKey.pane(.local(1))
        let second = SurfaceKey.pane(.local(2))
        let third = SurfaceKey.pane(.local(3))
        let root = SplitNode.split(axis: .horizontal, ratio: 0.5, first: .leaf(.local(1)), second: .leaf(.local(2)))
        let tiledArea = CGRect(x: 8, y: 8, width: 784, height: 584)
        let gap: CGFloat = 8
        let tiledFrames = root.surfaceFrames(in: tiledArea, gap: gap)
        let leftFrame = tiledFrames[0].1
        let rightFrame = tiledFrames[1].1

        let swapTarget = SplitLayoutGeometry.paneDropTarget(
            at: CGPoint(x: rightFrame.midX, y: rightFrame.midY),
            excluding: first,
            root: root,
            tiledArea: tiledArea,
            tiledFrames: tiledFrames,
            gap: gap
        )
        XCTAssertEqual(swapTarget, .surface(target: second, zone: .swap, rect: rightFrame))

        let splitDownTarget = SplitLayoutGeometry.paneDropTarget(
            at: CGPoint(x: rightFrame.midX, y: rightFrame.maxY - 20),
            excluding: first,
            root: root,
            tiledArea: tiledArea,
            tiledFrames: tiledFrames,
            gap: gap
        )
        let expectedDownRoot = root.movingSurface(first, nextTo: second, direction: .down, share: nil, autoBalance: false)!
        let expectedDownRect = expectedDownRoot.surfaceFrames(in: tiledArea, gap: gap).first { $0.0 == first }!.1
        XCTAssertEqual(
            splitDownTarget,
            .surface(target: second, zone: .split(.down), rect: expectedDownRect)
        )
        XCTAssertEqual(expectedDownRect.width, tiledArea.width, accuracy: 0.5)

        let threeRoot = SplitNode.split(
            axis: .horizontal,
            ratio: 0.5,
            first: .leaf(.local(1)),
            second: .split(axis: .horizontal, ratio: 0.5, first: .leaf(.local(2)), second: .leaf(.local(3)))
        )
        let threeFrames = threeRoot.surfaceFrames(in: tiledArea, gap: gap)
        let thirdFrame = threeFrames.first { $0.0 == third }!.1
        let balancedTarget = SplitLayoutGeometry.paneDropTarget(
            at: CGPoint(x: thirdFrame.maxX - 10, y: thirdFrame.midY),
            excluding: first,
            root: threeRoot,
            tiledArea: tiledArea,
            tiledFrames: threeFrames,
            gap: gap,
            autoBalance: true
        )
        let expectedBalancedRoot = threeRoot.movingSurface(first, nextTo: third, direction: .right, share: nil, autoBalance: true)!
        let expectedBalancedRect = expectedBalancedRoot.surfaceFrames(in: tiledArea, gap: gap).first { $0.0 == first }!.1
        XCTAssertEqual(
            balancedTarget,
            .surface(target: third, zone: .split(.right), rect: expectedBalancedRect)
        )

        let edgeTarget = SplitLayoutGeometry.paneDropTarget(
            at: CGPoint(x: tiledArea.maxX - 10, y: tiledArea.midY),
            excluding: first,
            root: threeRoot,
            tiledArea: tiledArea,
            tiledFrames: threeFrames,
            gap: gap,
            allowTabEdges: true
        )
        XCTAssertEqual(edgeTarget, .tabEdge(.right, rect: FloatingGeometry.edgeRect(.right, in: tiledArea)))

        XCTAssertNil(SplitLayoutGeometry.paneDropTarget(
            at: CGPoint(x: leftFrame.midX, y: leftFrame.midY),
            excluding: first,
            root: root,
            tiledArea: tiledArea,
            tiledFrames: tiledFrames,
            gap: gap
        ))

        XCTAssertNil(SplitLayoutGeometry.paneDropTarget(
            at: CGPoint(x: 2, y: 300),
            excluding: first,
            root: root,
            tiledArea: tiledArea,
            tiledFrames: tiledFrames,
            gap: gap
        ))
        XCTAssertNil(SplitLayoutGeometry.paneDropTarget(
            at: CGPoint(x: 900, y: 300),
            excluding: first,
            root: root,
            tiledArea: tiledArea,
            tiledFrames: tiledFrames,
            gap: gap
        ))

        XCTAssertNil(SplitLayoutGeometry.paneDropTarget(
            at: CGPoint(x: 400, y: 300),
            excluding: first,
            root: root,
            tiledArea: tiledArea,
            tiledFrames: tiledFrames,
            gap: gap
        ))

        let floatingCard = CGRect(x: 450, y: 150, width: 250, height: 250)
        XCTAssertNil(SplitLayoutGeometry.paneDropTarget(
            at: CGPoint(x: rightFrame.midX, y: rightFrame.midY),
            excluding: first,
            root: root,
            tiledArea: tiledArea,
            tiledFrames: tiledFrames,
            occludingFrames: [floatingCard],
            gap: gap
        ))
    }
}
