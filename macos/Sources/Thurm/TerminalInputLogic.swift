import Foundation
import CoreGraphics
import CThurm

/// Grid size last reported to the daemon.
struct TerminalGridSize: Equatable {
    var cols: Int
    var rows: Int
    var cellWidth: Int
    var cellHeight: Int

    static func compute(boundsSize: CGSize, scale: CGFloat, padXPixels: Int, padYPixels: Int,
                        cellWidth: Int, cellHeight: Int) -> TerminalGridSize {
        let availW = boundsSize.width * scale - CGFloat(2 * padXPixels)
        let availH = boundsSize.height * scale - CGFloat(2 * padYPixels)
        let cols = max(2, Int(availW / CGFloat(max(1, cellWidth))))
        let rows = max(1, Int(availH / CGFloat(max(1, cellHeight))))
        return TerminalGridSize(cols: cols, rows: rows, cellWidth: cellWidth, cellHeight: cellHeight)
    }
}

/// Mouse position in grid terms.
struct TerminalCellPosition: Equatable {
    var col: Int
    var row: Int
    var rightHalf: Bool
    var x: Int
    var y: Int
    /// False in the padding or past the last column or row, where col and row are clamped.
    var inGrid: Bool
}

enum TerminalInputLogic {
    static func cellPosition(point: CGPoint, scale: CGFloat, padXPixels: Int, padYPixels: Int,
                             smoothScrollY: Float, cellWidth: Int, cellHeight: Int,
                             gridCols: Int, gridRows: Int,
                             anchorYOffsetPixels: Int = 0) -> TerminalCellPosition {
        guard cellWidth > 0, cellHeight > 0 else {
            return TerminalCellPosition(col: 0, row: 0, rightHalf: false, x: 0, y: 0, inGrid: false)
        }
        let x = point.x * scale - CGFloat(padXPixels)
        let y = point.y * scale - CGFloat(padYPixels) - CGFloat(smoothScrollY) - CGFloat(anchorYOffsetPixels)
        let fcol = x / CGFloat(cellWidth)
        let frow = y / CGFloat(cellHeight)
        let col = min(max(0, gridCols - 1), max(0, Int(floor(fcol))))
        let row = min(max(0, gridRows - 1), max(0, Int(floor(frow))))
        let rightHalf = fcol - floor(fcol) >= 0.5
        return TerminalCellPosition(col: col, row: row, rightHalf: rightHalf,
                                    x: max(0, Int(x)), y: max(0, Int(y)),
                                    inGrid: isInGrid(col: fcol, row: frow, cols: gridCols, rows: gridRows))
    }

    /// Whether a fractional grid position falls on one of the cols × rows cells.
    static func isInGrid(col: CGFloat, row: CGFloat, cols: Int, rows: Int) -> Bool {
        col >= 0 && row >= 0 && col < CGFloat(cols) && row < CGFloat(rows)
    }
}

/// Accumulates trackpad pinch magnification deltas (`NSEvent.magnification`) into discrete
/// whole-point font size steps without jitter or spamming config reloads.
struct PinchZoomAccumulator: Equatable {
    var accumulated: CGFloat = 0
    let threshold: CGFloat

    init(threshold: CGFloat = 0.12) {
        self.threshold = threshold
    }

    mutating func reset() {
        accumulated = 0
    }

    mutating func consume(magnification: CGFloat) -> Int {
        guard threshold > 0, magnification.isFinite else { return 0 }
        accumulated += magnification
        let steps = Int((accumulated / threshold).rounded(.towardZero))
        if steps != 0 {
            accumulated -= CGFloat(steps) * threshold
        }
        return steps
    }

    mutating func step(magnification: CGFloat, begins: Bool, ends: Bool) -> Int {
        if begins {
            reset()
        }
        let steps = consume(magnification: magnification)
        if ends {
            reset()
        }
        return steps
    }
}

/// Pure eligibility gate for `window.focus_follows_mouse`.
struct FocusFollowsMouseInput: Equatable {
    var enabled: Bool
    var appIsActive: Bool
    var windowIsKey: Bool
    var hasModalWindow: Bool
    var hasAttachedSheet: Bool
    var isTextInputFirstResponder: Bool
    var isMenuTracking: Bool
    var hasPressedMouseButtons: Bool
    var isInteractivelyResizing: Bool
    var isPaletteVisible: Bool
    var isCompletionVisible: Bool
    var targetIsHitView: Bool
    var isAlreadyFocused: Bool
}

enum FocusFollowsMousePolicy {
    static func shouldFocus(_ input: FocusFollowsMouseInput) -> Bool {
        input.enabled
            && input.appIsActive
            && input.windowIsKey
            && !input.hasModalWindow
            && !input.hasAttachedSheet
            && !input.isTextInputFirstResponder
            && !input.isMenuTracking
            && !input.hasPressedMouseButtons
            && !input.isInteractivelyResizing
            && !input.isPaletteVisible
            && !input.isCompletionVisible
            && input.targetIsHitView
            && !input.isAlreadyFocused
    }
}

/// Smooth scrolling (trackpad, primary screen): the scrollback position in fractional
/// lines. The daemon is asked for its whole part once per display tick; the fraction is
/// drawn as a pixel offset from whatever offset the latest frame actually has, so a late
/// frame never jumps.
struct TerminalSmoothScrollState: Equatable {
    var active = false
    var position: CGFloat = 0
    var sentOffset = 0
    var lastInputTime: Double = 0

    mutating func reset() {
        active = false
        position = 0
        sentOffset = 0
        lastInputTime = 0
    }

    mutating func applyTrackpadDelta(_ delta: CGFloat, multiplier: CGFloat, displayOffset: Int,
                                     historySize: Int, now: Double) {
        if !active {
            active = true
            position = CGFloat(displayOffset)
            sentOffset = displayOffset
        }
        position = min(CGFloat(historySize), max(0, position + delta * multiplier))
        lastInputTime = now
    }

    /// Advances easing/settle state on a display tick. Returns the new scrollback offset to send
    /// to the daemon if `want != sentOffset`.
    mutating func step(now: Double, displayOffset: Int) -> Int? {
        let idle = now - lastInputTime
        if idle > 0.08 {
            // Gesture (and momentum) over: ease onto the nearest whole line.
            let target = position.rounded()
            position += (target - position) * 0.35
            if abs(target - position) < 0.01 { position = target }
        }
        let want = max(0, Int(floor(position + 0.0001)))
        var sendOffset: Int?
        if want != sentOffset {
            sentOffset = want
            sendOffset = want
        }
        let settled = position == position.rounded() && displayOffset == sentOffset
        // Something else moved the scrollback (typing, new output while scrolled back).
        let overridden = idle > 0.3 && displayOffset != sentOffset
        if idle > 0.08 && (settled || overridden) {
            active = false
        }
        return sendOffset
    }

    /// Pixels the grid is drawn below its rows while smooth scrolling.
    func pixelOffset(displayOffset: Int, hasPeek: Bool, cellHeight: Int) -> Float {
        guard active, cellHeight > 0 else { return 0 }
        var frac = position - CGFloat(displayOffset)
        if !hasPeek { frac = min(frac, 0) }
        frac = min(max(frac, 0), 0.999)
        return Float((frac * CGFloat(cellHeight)).rounded())
    }
}

/// Whole lines scrolled since the last display tick, sent once per tick so each vsync
/// gets at most one daemon round trip (and the frame is back well before the next one).
struct TerminalPendingScroll: Equatable {
    var lines: Int
    var col: Int
    var row: Int
    var mods: UInt8
}

/// Pure scroll-wheel accumulator and coalesced pending-scroll state.
struct TerminalWheelState: Equatable {
    var accumulator: CGFloat = 0
    var pending: TerminalPendingScroll?

    mutating func beginGesture() {
        accumulator = 0
    }

    static func normalizedDelta(scrollingDeltaY: CGFloat, hasPreciseDeltas: Bool,
                                cellHeightPoints: CGFloat) -> CGFloat {
        var delta = scrollingDeltaY
        if hasPreciseDeltas {
            // Trackpad: points → lines.
            delta /= max(1, cellHeightPoints)
        } else if delta != 0 {
            // Mouse wheel: whole notches.
            delta = delta < 0 ? min(-1, delta.rounded()) : max(1, delta.rounded())
        }
        return delta
    }

    mutating func consume(delta: CGFloat, multiplier: CGFloat, rawMouseMode: Bool,
                          col: Int, row: Int, mods: UInt8) -> (lines: Int, flushed: TerminalPendingScroll?) {
        // Like Alacritty: `scroll_multiplier` lines per line of movement, except for apps that
        // get the wheel as mouse reports.
        accumulator += delta * (rawMouseMode ? 1 : multiplier)
        let lines = Int(accumulator.rounded(.towardZero))
        guard lines != 0 else { return (0, nil) }
        accumulator -= CGFloat(lines)
        var flushed: TerminalPendingScroll?
        if let prev = pending, prev.mods == mods, (prev.lines > 0) == (lines > 0) {
            pending = TerminalPendingScroll(lines: prev.lines + lines, col: col, row: row, mods: mods)
        } else {
            flushed = pending
            pending = TerminalPendingScroll(lines: lines, col: col, row: row, mods: mods)
        }
        return (lines, flushed)
    }

    mutating func takePending() -> TerminalPendingScroll? {
        let value = pending
        pending = nil
        return value
    }
}

/// Pure rendering, progress bar, and cursor-blink policies.
enum TerminalRenderPolicy {
    /// Whether `renderNow()` should hold the previous image on screen while waiting for a resized
    /// frame from the daemon.
    ///
    /// - A held grid (`holdGridSize`) always draws its current snapshot at its held drawable size.
    /// - Before any frame has been drawn (`!hasDrawn`), a valid snapshot paints immediately
    ///   (pinned top-left) instead of blank-stalling up to 250 ms behind `waitingForResizeFrame`;
    ///   an invalid snapshot still waits cleanly for the initial grid or timeout.
    /// - Once a frame is on screen (`hasDrawn`), an in-flight resize suppresses mismatched frames
    ///   until the resized snapshot arrives (`sized`) or times out (`resizeTimedOut`).
    static func shouldSuppressRender(hasDrawn: Bool, snapshotValid: Bool, sized: Bool,
                                     waitingForResizeFrame: Bool, resizeTimedOut: Bool,
                                     holdGridSize: Bool) -> Bool {
        if holdGridSize || !waitingForResizeFrame || sized || resizeTimedOut { return false }
        return hasDrawn || !snapshotValid
    }

    /// The progress a pane shows. A working agent's "busy" without a percentage is left out: its
    /// dot already says it is working. An idle agent's dot is hidden, so its busy bar shows.
    static func shownProgress(_ info: PaneInfo?) -> ProgressReport? {
        guard let progress = info?.progress else { return nil }
        let working = info?.agent?.status == .working
        return working && progress.state == .indeterminate ? nil : progress
    }

    static func isCursorBlinkOn(elapsed: Double, period: Double = 0.53) -> Bool {
        guard period > 0 else { return true }
        return Int(max(0, elapsed) / period) % 2 == 0
    }

    static func nextBlinkDelay(elapsed: Double, period: Double = 0.53) -> Double {
        guard period > 0 else { return 0 }
        let clamped = max(0, elapsed)
        return (floor(clamped / period) + 1) * period - clamped
    }
}

/// What a drop or paste on a remote pane sends to its host.
enum TerminalUploadPlan: Equatable {
    /// Nothing: text, a link, or nothing usable.
    case none
    /// Regular files and folders on this Mac.
    case files([URL])
    /// An unsupported item (symlink, FIFO, socket, device) is among the selected items.
    case invalidFile(String)
    /// Image data (a screenshot, an image dragged out of a browser).
    case image
}

/// Pure text, shell-escaping, URL matching, completion, and upload-planning helpers.
enum TerminalTextInputLogic {
    private static let rejectedShellCategories: Set<Unicode.GeneralCategory> = [
        .control, .format, .lineSeparator, .paragraphSeparator,
    ]

    private static let urlRegex: NSRegularExpression? = try? NSRegularExpression(
        pattern: "(?:https?|ftp|file)://[^\\s<>\"'`]+|mailto:[^\\s<>\"'`]+", options: [])
    private static let trailingURLPunctuation = Set(".,;:!?)]}'\"".utf16)

    private static func isSafeShellASCII(_ scalar: Unicode.Scalar) -> Bool {
        switch scalar.value {
        case 0x30...0x39, 0x41...0x5A, 0x61...0x7A, 0x2F, 0x2E, 0x5F, 0x2D:
            return true
        default:
            return false
        }
    }

    /// nil for text with control, format, or line/paragraph-separator scalars: no escape is safe
    /// in every shell (a backslash before a line break continues the line, and format scalars can
    /// merge with metacharacters into grapheme clusters), so such text is not typed at all.
    static func shellEscape(_ s: String) -> String? {
        var out = ""
        out.reserveCapacity(s.count)
        for scalar in s.unicodeScalars {
            if rejectedShellCategories.contains(scalar.properties.generalCategory) {
                return nil
            }
            if isSafeShellASCII(scalar) {
                out.unicodeScalars.append(scalar)
            } else {
                out.append("\\")
                out.unicodeScalars.append(scalar)
            }
        }
        return out
    }

    /// Computes the shell input to replace `word` with `text`: only the missing suffix when
    /// `escaped` extends `typed`, else backspaces over `typed` first.
    static func completionInput(text: String, replacing word: String, final: Bool) -> String? {
        guard let escaped = shellEscape(text), let typed = shellEscape(word) else { return nil }
        var out = ""
        if escaped.hasPrefix(typed) {
            out = String(escaped.dropFirst(typed.count))
        } else {
            // Erase what is on the line: the word as typed, escapes included.
            out = String(repeating: "\u{7f}", count: typed.count) + escaped
        }
        if final { out += " " }
        return out
    }

    static func commonCompletionPrefix(_ candidates: [String]) -> String {
        guard let first = candidates.first else { return "" }
        return candidates.dropFirst().reduce(first) { $0.commonPrefix(with: $1) }
    }

    /// Outcome of evaluating whether a paste needs user confirmation.
    enum PasteConfirmationKind: Equatable, Sendable {
        case multiline(lines: Int)
        case unsafeSequence
    }

    /// Whether `text` is safe to paste without confirmation (no CR, LF, or `\x1b[201~`).
    static func pasteIsSafe(_ text: String) -> Bool {
        var copy = text
        return copy.withUTF8 { buf in
            guard let base = buf.baseAddress else { return true }
            return thurm_paste_is_safe(base, buf.count)
        }
    }

    /// Evaluates whether pasting `text` requires confirmation, warning on `\x1b[201~` even when
    /// bracketed paste is enabled or multiline confirmation is disabled.
    static func pasteConfirmation(
        _ text: String,
        confirmEnabled: Bool,
        bracketedPaste: Bool,
        isSafe: (String) -> Bool = { pasteIsSafe($0) }
    ) -> PasteConfirmationKind? {
        guard !isSafe(text) else { return nil }
        let stripped = String(text.unicodeScalars.filter { $0 != "\n" && $0 != "\r" })
        if !isSafe(stripped) {
            return .unsafeSequence
        }
        guard confirmEnabled, !bracketedPaste else { return nil }
        let nonEmpty = text.components(separatedBy: .newlines).filter { !$0.isEmpty }.count
        return .multiline(lines: max(1, nonEmpty))
    }

    /// Returns the number of non-empty lines when multi-line paste confirmation is required,
    /// or `nil` when pasting can proceed without prompting.
    static func multilinePasteLineCount(_ text: String, confirmEnabled: Bool,
                                        bracketedPaste: Bool) -> Int? {
        let multiline = text.unicodeScalars.contains { $0 == "\n" || $0 == "\r" }
        guard confirmEnabled && multiline && !bracketedPaste else { return nil }
        let nonEmpty = text.components(separatedBy: .newlines).filter { !$0.isEmpty }.count
        return max(1, nonEmpty)
    }

    /// Command+Backspace / Command+Left / Command+Right line-editing fallback sequences.
    static func commandLineEditSequence(keyCode: UInt16, hasShift: Bool, hasControl: Bool,
                                        hasOption: Bool) -> String? {
        guard !hasShift, !hasControl, !hasOption else { return nil }
        switch keyCode {
        case 0x33: return "\u{15}"
        case 0x7B: return "\u{01}"
        case 0x7C: return "\u{05}"
        default: return nil
        }
    }

    /// Finds a plain-text URL in `text` whose column span covers `col`.
    static func plainURLMatch(in text: String, columnMap: [Int],
                              at col: Int) -> (url: URL, start: Int, end: Int)? {
        guard let regex = urlRegex, !text.isEmpty, !columnMap.isEmpty else { return nil }
        let ns = text as NSString
        for match in regex.matches(in: text, options: [], range: NSRange(location: 0, length: ns.length)) {
            var range = match.range
            while range.length > 0
                && trailingURLPunctuation.contains(ns.character(at: range.location + range.length - 1)) {
                range.length -= 1
            }
            guard range.length > 0, range.location + range.length <= columnMap.count else { continue }
            let startCol = columnMap[range.location]
            let endCol = columnMap[range.location + range.length - 1]
            guard col >= startCol && col <= endCol else { continue }
            if let url = URL(string: ns.substring(with: range)) {
                return (url, startCol, endCol)
            }
        }
        return nil
    }

    static func isFinderFilenameText(_ text: String, fileURLs: [URL]) -> Bool {
        if text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return true }
        let lines = text.trimmingCharacters(in: .newlines)
            .split(whereSeparator: \.isNewline)
            .map(String.init)
        return lines == fileURLs.map(\.lastPathComponent) || lines == fileURLs.map(\.path)
    }

    static func uploadPlan(fileURLs: [URL], hasImage: Bool, stringValue: String?, pasting: Bool,
                           isUploadableItem: (URL) -> Bool) -> TerminalUploadPlan {
        if !fileURLs.isEmpty {
            if pasting, let text = stringValue, !isFinderFilenameText(text, fileURLs: fileURLs) {
                return .none
            }
            for url in fileURLs where !isUploadableItem(url) {
                let name = url.lastPathComponent.isEmpty ? url.path : url.lastPathComponent
                return .invalidFile(name)
            }
            return .files(fileURLs)
        }
        if hasImage, !pasting || stringValue == nil {
            return .image
        }
        return .none
    }

    static func uploadToastTitle(fileCount: Int, totalBytes: UInt64, fraction: Double? = nil,
                                 hasFolders: Bool = false) -> String {
        let base: String
        if hasFolders && totalBytes == 0 {
            base = fileCount <= 1 ? "Uploading folder" : "Uploading \(fileCount) items"
        } else {
            let size = ByteCountFormatter.string(fromByteCount: Int64(clamping: totalBytes), countStyle: .file)
            if hasFolders {
                base = fileCount <= 1 ? "Uploading folder, \(size)" : "Uploading \(fileCount) items, \(size)"
            } else {
                base = fileCount <= 1 ? "Uploading \(size)" : "Uploading \(fileCount) files, \(size)"
            }
        }
        if let fraction {
            let pct = Int((min(1, max(0, fraction)) * 100).rounded())
            if pct > 0 {
                return "\(base) · \(pct)%"
            }
        }
        return base
    }

    static func uploadItemTitle(urls: [URL]) -> String {
        guard let first = urls.first else { return "Upload" }
        let name = first.lastPathComponent.isEmpty ? first.path : first.lastPathComponent
        if urls.count == 1 { return name }
        return "\(name) and \(urls.count - 1) more"
    }
}
