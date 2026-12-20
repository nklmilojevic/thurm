import AppKit
import QuartzCore

// MARK: - Sanitization

enum CommandBlockTextSanitizer {
    /// Strips ANSI CSI/OSC/APC/DCS/PM/SOS and 2-byte ESC sequences, plus C1 control introducers.
    nonisolated static func stripTerminalEscapes(_ text: String) -> String {
        let scalars = Array(text.unicodeScalars)
        var out: [Unicode.Scalar] = []
        out.reserveCapacity(scalars.count)
        var i = 0
        let count = scalars.count

        while i < count {
            let s = scalars[i]
            let v = s.value
            if v == 0x1B { // ESC
                if i + 1 >= count { break }
                let next = scalars[i + 1].value
                switch next {
                case 0x5B: // CSI: ESC [ ... final 0x40...0x7E
                    i += 2
                    while i < count {
                        let cv = scalars[i].value
                        i += 1
                        if cv >= 0x40 && cv <= 0x7E { break }
                    }
                    continue
                case 0x5D, 0x50, 0x58, 0x5E, 0x5F: // OSC, DCS, SOS, PM, APC -> BEL or ST (ESC \) or C1 ST (0x9C)
                    i += 2
                    while i < count {
                        let cv = scalars[i].value
                        if cv == 0x07 || cv == 0x9C {
                            i += 1
                            break
                        }
                        if cv == 0x1B && i + 1 < count && scalars[i + 1].value == 0x5C {
                            i += 2
                            break
                        }
                        i += 1
                    }
                    continue
                default:
                    // 2-byte (or nF) escape sequence: skip ESC and the intermediate/final byte(s)
                    i += 2
                    while i < count && scalars[i - 1].value >= 0x20 && scalars[i - 1].value <= 0x2F {
                        i += 1
                    }
                    continue
                }
            } else if v == 0x9B { // C1 CSI
                i += 1
                while i < count {
                    let cv = scalars[i].value
                    i += 1
                    if cv >= 0x40 && cv <= 0x7E { break }
                }
                continue
            } else if v == 0x9D || v == 0x90 || v == 0x98 || v == 0x9E || v == 0x9F {
                i += 1
                while i < count {
                    let cv = scalars[i].value
                    if cv == 0x07 || cv == 0x9C {
                        i += 1
                        break
                    }
                    if cv == 0x1B && i + 1 < count && scalars[i + 1].value == 0x5C {
                        i += 2
                        break
                    }
                    i += 1
                }
                continue
            }
            out.append(s)
            i += 1
        }
        return String(String.UnicodeScalarView(out))
    }

    nonisolated private static func isDisallowedBidiOrFormat(_ scalar: Unicode.Scalar) -> Bool {
        let v = scalar.value
        if v == 0x061C || v == 0x200B || v == 0x200C || v == 0x200E || v == 0x200F || v == 0xFEFF {
            return true
        }
        if (0x202A...0x202E).contains(v) || (0x2060...0x206F).contains(v) || (0xFFF9...0xFFFB).contains(v) {
            return true
        }
        if scalar.properties.generalCategory == .format && v != 0x200D {
            return true
        }
        return false
    }

    nonisolated static func sanitizeSingleLine(_ text: String, maxLength: Int = 512) -> String {
        let stripped = stripTerminalEscapes(text)
        var out: [Unicode.Scalar] = []
        out.reserveCapacity(min(stripped.unicodeScalars.count, maxLength))
        var pendingSpace = false

        for scalar in stripped.unicodeScalars {
            let v = scalar.value
            if v == 0x0A || v == 0x0D || v == 0x09 || v == 0x2028 || v == 0x2029 || v == 0x20 {
                if !out.isEmpty { pendingSpace = true }
                continue
            }
            if v < 0x20 || v == 0x7F || (v >= 0x80 && v <= 0x9F) || isDisallowedBidiOrFormat(scalar) {
                continue
            }
            if pendingSpace {
                if out.count < maxLength {
                    out.append(Unicode.Scalar(0x20)!)
                }
                pendingSpace = false
            }
            if out.count >= maxLength { break }
            out.append(scalar)
        }
        return String(String.UnicodeScalarView(out)).trimmingCharacters(in: .whitespaces)
    }

    nonisolated static func sanitizeMultiline(_ text: String, maxBytes: Int = 512 * 1024) -> String {
        let stripped = stripTerminalEscapes(text)
        var out: [Unicode.Scalar] = []
        out.reserveCapacity(stripped.unicodeScalars.count)
        var prevCR = false
        var utf8Count = 0

        for scalar in stripped.unicodeScalars {
            let v = scalar.value
            if v == 0x0D { // CR -> LF
                prevCR = true
                let lf = Unicode.Scalar(0x0A)!
                if utf8Count + 1 > maxBytes { break }
                out.append(lf)
                utf8Count += 1
                continue
            }
            if v == 0x0A {
                if prevCR {
                    prevCR = false
                    continue
                }
                if utf8Count + 1 > maxBytes { break }
                out.append(scalar)
                utf8Count += 1
                continue
            }
            prevCR = false
            if v == 0x2028 || v == 0x2029 {
                let lf = Unicode.Scalar(0x0A)!
                if utf8Count + 1 > maxBytes { break }
                out.append(lf)
                utf8Count += 1
                continue
            }
            if (v < 0x20 && v != 0x09) || v == 0x7F || (v >= 0x80 && v <= 0x9F) || isDisallowedBidiOrFormat(scalar) {
                continue
            }
            let len = UTF8.width(scalar)
            if utf8Count + len > maxBytes { break }
            out.append(scalar)
            utf8Count += len
        }
        return String(String.UnicodeScalarView(out))
    }

    nonisolated static func longestBacktickRun(in text: String) -> Int {
        var maxRun = 0
        var current = 0
        for scalar in text.unicodeScalars {
            if scalar.value == 0x60 {
                current += 1
                if current > maxRun { maxRun = current }
            } else {
                current = 0
            }
        }
        return maxRun
    }

    /// Formats `text` as a CommonMark inline code span using a delimiter longer than any
    /// backtick run inside `text` (no literal backslash escapes, which CommonMark ignores).
    nonisolated static func inlineCodeSpan(_ text: String) -> String {
        let fence = String(repeating: "`", count: longestBacktickRun(in: text) + 1)
        let needsPad = text.hasPrefix("`")
            || text.hasSuffix("`")
            || (text.hasPrefix(" ") && text.hasSuffix(" ") && text.contains(where: { $0 != " " }))
        return needsPad ? "\(fence) \(text) \(fence)" : "\(fence)\(text)\(fence)"
    }

    /// Wraps `text` in a CommonMark fenced code block with a backtick fence strictly longer
    /// than any backtick run in `text` (no literal backslash injection).
    nonisolated static func escapeMarkdownCodeFence(_ text: String) -> String {
        let fence = String(repeating: "`", count: max(3, longestBacktickRun(in: text) + 1))
        return "\(fence)\n\(text)\n\(fence)"
    }
}

// MARK: - Pure UI State & Hit-Testing

struct CommandBlockRefreshKey: Equatable, Sendable {
    let paneKey: PaneKey
    let snapshotValid: Bool
    let blocksGeneration: UInt64
    let displayOffset: UInt32
    let altScreen: Bool

    nonisolated static func shouldFetch(
        lastKey: CommandBlockRefreshKey?,
        nextKey: CommandBlockRefreshKey,
        force: Bool = false
    ) -> Bool {
        force || lastKey != nextKey
    }
}

struct CommandBlockHit: Equatable, Sendable {
    let block: CommandBlockInfo
    let isGutter: Bool
    let isFoldSummaryRow: Bool
    let viewportRow: Int
}

enum CommandBlockUIState {
    /// Returns the block eligible for the Sticky Command Header at the top of the pane.
    /// Shown only when `!altScreen && !copyModeActive`, the block's prompt row scrolled above row 0
    /// (`viewportPromptRow < 0`) while at least two rows remain visible (`viewportEndRow >= 1`),
    /// and its sanitized command is non-empty.
    /// Under `.scrollback`, requires `displayOffset > 0`.
    nonisolated static func stickyBlock(
        in blocks: [CommandBlockInfo],
        altScreen: Bool,
        displayOffset: UInt32,
        copyModeActive: Bool = false,
        mode: CommandBlockStickyHeaderMode = .scrollback
    ) -> CommandBlockInfo? {
        guard !altScreen, !copyModeActive else { return nil }
        switch mode {
        case .off:
            return nil
        case .scrollback:
            guard displayOffset > 0 else { return nil }
        case .always:
            break
        }
        return blocks.last { block in
            guard let promptRow = block.viewportPromptRow,
                  let endRow = block.viewportEndRow,
                  promptRow < 0,
                  endRow >= 1
            else { return false }
            return !CommandBlockTextSanitizer.sanitizeSingleLine(block.command).isEmpty
        }
    }

    /// Computes `ScrollCmd::Offset(n)` (lines from bottom) that places `block.promptAbsRow` at viewport row `0`.
    nonisolated static func jumpToTopOffset(displayOffset: UInt32, viewportPromptRow: Int) -> UInt32 {
        UInt32(max(0, Int(displayOffset) - viewportPromptRow))
    }

    /// Viewport row index of a folded block's summary strip, if visible/resolved.
    nonisolated static func foldSummaryViewportRow(for block: CommandBlockInfo) -> Int? {
        guard block.folded && block.hiddenOutputLines > 0 else { return nil }
        return block.viewportEndRow ?? block.viewportPromptRow.map {
            $0 + max(0, block.outputAbsRow - block.promptAbsRow)
        }
    }

    /// Finds the command block covering `viewportRow`, scanning newest-first.
    nonisolated static func blockAt(viewportRow: Int, in blocks: [CommandBlockInfo]) -> CommandBlockInfo? {
        blocks.last { block in
            guard let start = block.viewportPromptRow,
                  let end = block.viewportEndRow
            else { return false }
            return start <= viewportRow && viewportRow <= end
        }
    }

    /// Hit-tests a view-local pointer coordinate against command block gutters and fold summary rows.
    nonisolated static func blockHit(
        pointInView: CGPoint,
        cellHeight: Int,
        padXPixels: Int,
        padYPixels: Int,
        anchorYOffset: Int,
        scale: CGFloat,
        blocks: [CommandBlockInfo],
        smoothScrollY: Float = 0,
        rows: Int = Int.max,
        hasPeek: Bool = false
    ) -> CommandBlockHit? {
        guard cellHeight > 0, scale > 0, pointInView.x >= 0 else { return nil }
        let yPixels = pointInView.y * scale - CGFloat(padYPixels) - CGFloat(smoothScrollY) - CGFloat(anchorYOffset)
        let row = Int(floor(yPixels / CGFloat(cellHeight)))
        let minRow = hasPeek ? -1 : 0
        guard row >= minRow, row < rows else { return nil }
        guard let block = blockAt(viewportRow: row, in: blocks) else { return nil }
        let gutterMaxX = (CGFloat(padXPixels) / scale) + 4.0
        let isGutter = pointInView.x < gutterMaxX
        let isSummary = foldSummaryViewportRow(for: block) == row
        return CommandBlockHit(
            block: block,
            isGutter: isGutter,
            isFoldSummaryRow: isSummary,
            viewportRow: row
        )
    }

    /// Picks the target block when invoked from a keyboard shortcut / menu without a row click.
    nonisolated static func latestActionableBlock(
        in blocks: [CommandBlockInfo],
        preferFailure: Bool = false
    ) -> CommandBlockInfo? {
        if preferFailure {
            if let failed = blocks.last(where: { ($0.exitCode ?? 0) != 0 }) {
                return failed
            }
        }
        return blocks.last(where: { $0.phase == .finished })
            ?? blocks.last(where: { $0.totalOutputLines > 0 })
            ?? blocks.last
    }
}

// MARK: - Sticky Command Header Overlay

@MainActor
final class StickyCommandHeaderView: NSView, NSPopoverDelegate {
    private let accentBar = NSView()
    private let bottomHairline = NSView()
    private let commandButton = NSButton(title: "", target: nil, action: nil)
    private let statusLabel = NSTextField(labelWithString: "")
    private let jumpButton = NSButton(title: "", target: nil, action: nil)
    private let foldButton = NSButton(title: "", target: nil, action: nil)
    private let copyButton = NSButton(title: "", target: nil, action: nil)
    private let pinButton = NSButton(title: "", target: nil, action: nil)
    private let agentButton = NSButton(title: "", target: nil, action: nil)
    private let lensToggleButton = NSButton(title: "Native", target: nil, action: nil)
    private let buttonsStack = NSStackView()
    private var buttonsStackTrailingConstraint: NSLayoutConstraint?

    private(set) var currentBlock: CommandBlockInfo?
    private(set) var currentLens: CommandLensView?
    private(set) var showingLens: Bool = false
    private(set) var sanitizedCommandText: String = ""
    private var lastRenderedWidth: CGFloat = 0
    private var activeLensPopover: NSPopover?
    private var activeLensBlockId: UInt64?

    var trailingInset: CGFloat = 8 {
        didSet {
            guard trailingInset != oldValue else { return }
            buttonsStackTrailingConstraint?.constant = -trailingInset
        }
    }

    var onJumpToTop: ((CommandBlockInfo) -> Void)?
    var onToggleFold: ((CommandBlockInfo) -> Void)?
    var onCopyOutput: ((CommandBlockInfo) -> Void)?
    var onPinOutput: ((CommandBlockInfo) -> Void)?
    var onSendToAgent: ((CommandBlockInfo) -> Void)?
    var onToggleLens: ((CommandBlockInfo, CommandLensView, NSView) -> Void)?

    static let height: CGFloat = 28

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.cornerRadius = 0
        layer?.borderWidth = 0
        layer?.masksToBounds = false
        layer?.shadowColor = NSColor.black.cgColor
        layer?.shadowOffset = CGSize(width: 0, height: -1)
        layer?.shadowRadius = 3
        layer?.shadowOpacity = 0.24

        accentBar.wantsLayer = true
        accentBar.layer?.cornerRadius = 1.25
        accentBar.layer?.cornerCurve = .continuous

        bottomHairline.wantsLayer = true

        commandButton.isBordered = false
        commandButton.alignment = .left
        commandButton.font = .monospacedSystemFont(ofSize: 11.5, weight: .medium)
        commandButton.lineBreakMode = .byTruncatingMiddle
        commandButton.target = self
        commandButton.action = #selector(jumpClicked)
        commandButton.toolTip = "Jump to command start"
        commandButton.setContentHuggingPriority(.defaultLow, for: .horizontal)
        commandButton.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        statusLabel.font = .monospacedDigitSystemFont(ofSize: 10.5, weight: .semibold)
        statusLabel.lineBreakMode = .byTruncatingTail
        statusLabel.maximumNumberOfLines = 1
        statusLabel.setContentHuggingPriority(.required, for: .horizontal)
        statusLabel.setContentCompressionResistancePriority(.defaultHigh, for: .horizontal)

        buttonsStack.orientation = .horizontal
        buttonsStack.spacing = 2
        buttonsStack.alignment = .centerY
        buttonsStack.setContentHuggingPriority(.required, for: .horizontal)
        buttonsStack.setContentCompressionResistancePriority(.required, for: .horizontal)

        configureActionButton(jumpButton, symbol: "arrow.up.to.line", tooltip: "Jump to Top", action: #selector(jumpClicked))
        configureActionButton(foldButton, symbol: "chevron.up", tooltip: "Fold Output", action: #selector(foldClicked))
        configureActionButton(copyButton, symbol: "doc.on.doc", tooltip: "Copy Command Output", action: #selector(copyClicked))
        configureActionButton(pinButton, symbol: "pin", tooltip: "Pin Output to Floating Card", action: #selector(pinClicked))
        configureActionButton(agentButton, symbol: "sparkles", tooltip: "Send Failure to Agent…", action: #selector(agentClicked))

        lensToggleButton.isBordered = false
        lensToggleButton.wantsLayer = true
        lensToggleButton.layer?.cornerRadius = 4
        lensToggleButton.layer?.cornerCurve = .continuous
        lensToggleButton.font = .systemFont(ofSize: 10, weight: .semibold)
        lensToggleButton.toolTip = "Toggle Native Lens / Raw Output"
        lensToggleButton.setAccessibilityLabel("Toggle Native Lens or Raw Output")
        lensToggleButton.setAccessibilityIdentifier("command-lens-toggle")
        lensToggleButton.target = self
        lensToggleButton.action = #selector(lensToggleClicked)
        lensToggleButton.isHidden = true
        lensToggleButton.translatesAutoresizingMaskIntoConstraints = false
        lensToggleButton.setContentHuggingPriority(.required, for: .horizontal)
        lensToggleButton.setContentCompressionResistancePriority(.required, for: .horizontal)
        NSLayoutConstraint.activate([
            lensToggleButton.heightAnchor.constraint(equalToConstant: 20),
            lensToggleButton.widthAnchor.constraint(greaterThanOrEqualToConstant: 44),
        ])

        for btn in [lensToggleButton, jumpButton, foldButton, copyButton, pinButton, agentButton] {
            buttonsStack.addArrangedSubview(btn)
        }

        for v in [accentBar, commandButton, statusLabel, buttonsStack, bottomHairline] as [NSView] {
            v.translatesAutoresizingMaskIntoConstraints = false
            addSubview(v)
        }
        let heightConstraint = heightAnchor.constraint(equalToConstant: Self.height)
        heightConstraint.priority = NSLayoutConstraint.Priority(999)
        let trailingConstraint = buttonsStack.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -trailingInset)
        trailingConstraint.priority = NSLayoutConstraint.Priority(999)
        buttonsStackTrailingConstraint = trailingConstraint
        NSLayoutConstraint.activate([
            heightConstraint,
            accentBar.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 8),
            accentBar.centerYAnchor.constraint(equalTo: centerYAnchor),
            accentBar.widthAnchor.constraint(equalToConstant: 2.5),
            accentBar.heightAnchor.constraint(equalToConstant: 14),
            commandButton.leadingAnchor.constraint(equalTo: accentBar.trailingAnchor, constant: 8),
            commandButton.centerYAnchor.constraint(equalTo: centerYAnchor),
            statusLabel.leadingAnchor.constraint(greaterThanOrEqualTo: commandButton.trailingAnchor, constant: 8),
            statusLabel.centerYAnchor.constraint(equalTo: centerYAnchor),
            buttonsStack.leadingAnchor.constraint(equalTo: statusLabel.trailingAnchor, constant: 6),
            trailingConstraint,
            buttonsStack.centerYAnchor.constraint(equalTo: centerYAnchor),
            bottomHairline.leadingAnchor.constraint(equalTo: leadingAnchor),
            bottomHairline.trailingAnchor.constraint(equalTo: trailingAnchor),
            bottomHairline.bottomAnchor.constraint(equalTo: bottomAnchor),
            bottomHairline.heightAnchor.constraint(equalToConstant: ChromeStroke.width),
        ])
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    private func configureActionButton(_ button: NSButton, symbol: String, tooltip: String, action: Selector) {
        button.isBordered = false
        button.image = NSImage(systemSymbolName: symbol, accessibilityDescription: tooltip)
        button.symbolConfiguration = NSImage.SymbolConfiguration(pointSize: 11, weight: .medium)
        button.toolTip = tooltip
        button.setAccessibilityLabel(tooltip)
        button.target = self
        button.action = action
        button.translatesAutoresizingMaskIntoConstraints = false
        NSLayoutConstraint.activate([
            button.widthAnchor.constraint(equalToConstant: 22),
            button.heightAnchor.constraint(equalToConstant: 22),
        ])
    }

    func update(
        block: CommandBlockInfo,
        chrome: ChromePalette,
        lens: CommandLensView? = nil,
        showingLens: Bool = false
    ) {
        if activeLensBlockId != nil && (lens == nil || activeLensBlockId != block.id) {
            closeActivePopoverOnly()
        }
        currentBlock = block
        currentLens = lens
        self.showingLens = lens != nil && showingLens
        lensToggleButton.isHidden = lens == nil
        if let lens {
            let safeTitle = PluginWidgetSanitizer.sanitizeText(lens.title, maxBytes: PluginWidgetBounds.maxTitleBytes)
            let modeTitle = self.showingLens ? "Raw" : "Native"
            if lensToggleButton.title != modeTitle {
                lensToggleButton.title = modeTitle
            }
            lensToggleButton.toolTip = self.showingLens
                ? "Show Raw Output"
                : "Show Native View (\(safeTitle))"
            lensToggleButton.contentTintColor = self.showingLens ? chrome.canvas : chrome.accent
            lensToggleButton.layer?.backgroundColor = (
                self.showingLens ? chrome.accent : chrome.accent.withAlphaComponent(0.14)
            ).cgColor
        }
        let sanitized = CommandBlockTextSanitizer.sanitizeSingleLine(block.command)
        sanitizedCommandText = sanitized
        if commandButton.title != sanitized {
            commandButton.title = sanitized
        }
        commandButton.contentTintColor = chrome.contentPrimary

        let badge = Self.statusBadgeText(for: block)
        if statusLabel.stringValue != badge {
            statusLabel.stringValue = badge
        }
        statusLabel.isHidden = badge.isEmpty
        if let code = block.exitCode, code != 0 {
            statusLabel.textColor = chrome.danger
        } else if block.phase == .running {
            statusLabel.textColor = chrome.info
        } else {
            statusLabel.textColor = chrome.contentSecondary
        }

        let isFailed = block.exitCode != nil && block.exitCode != 0
        agentButton.isHidden = !isFailed
        let canFold = block.phase == .finished && (block.totalOutputLines > 0 || block.folded)
        foldButton.isHidden = !canFold
        let foldSymbol = block.folded ? "chevron.down" : "chevron.up"
        let foldTip = block.folded ? "Unfold Command Output" : "Fold Command Output"
        foldButton.image = NSImage(systemSymbolName: foldSymbol, accessibilityDescription: foldTip)
        foldButton.toolTip = foldTip
        foldButton.setAccessibilityLabel(foldTip)

        for btn in [jumpButton, foldButton, copyButton, pinButton] {
            btn.contentTintColor = chrome.contentSecondary
        }
        agentButton.contentTintColor = isFailed ? chrome.danger : chrome.accent

        let accentColor: NSColor
        if isFailed {
            accentColor = chrome.danger
        } else if block.phase == .running {
            accentColor = chrome.info
        } else {
            accentColor = chrome.accent
        }
        accentBar.layer?.backgroundColor = accentColor.cgColor

        layer?.cornerRadius = 0
        layer?.borderWidth = 0
        layer?.masksToBounds = false
        layer?.backgroundColor = chrome.surfaceRaised.withAlphaComponent(0.98).cgColor
        layer?.shadowOffset = CGSize(width: 0, height: -1)
        layer?.shadowRadius = 3
        layer?.shadowOpacity = chrome.isDark ? 0.24 : 0.10
        bottomHairline.layer?.backgroundColor = (isFailed ? chrome.danger.withAlphaComponent(0.45) : chrome.strokeStrong).cgColor
    }

    nonisolated static func statusBadgeText(for block: CommandBlockInfo) -> String {
        if block.phase == .running {
            if let ms = block.durationMs, ms >= CommandBlockDurationFormatter.minimumDisplayMilliseconds {
                return "running · \(CommandBlockDurationFormatter.format(milliseconds: ms))"
            }
            return "running"
        }
        var parts: [String] = []
        if let code = block.exitCode {
            parts.append(code == 0 ? "0" : "✗ \(code)")
        }
        if let ms = block.durationMs,
           ms >= CommandBlockDurationFormatter.minimumDisplayMilliseconds || (block.exitCode ?? 0) != 0 {
            parts.append(CommandBlockDurationFormatter.format(milliseconds: ms))
        }
        return parts.joined(separator: " · ")
    }

    func refit(maxWidth: CGFloat) -> NSSize {
        let clampedMax = max(140, maxWidth)
        let cmdWidth = (commandButton.title as NSString).size(withAttributes: [
            .font: commandButton.font ?? NSFont.monospacedSystemFont(ofSize: 11.5, weight: .medium),
        ]).width
        let statusW = statusLabel.isHidden ? 0 : statusLabel.fittingSize.width + 8
        let stackW = buttonsStack.fittingSize.width
        let desired = 8 + 2.5 + 8 + ceil(cmdWidth) + statusW + 6 + stackW + trailingInset
        let width = min(clampedMax, max(160, desired))
        lastRenderedWidth = width
        return NSSize(width: width, height: Self.height)
    }

    override func resetCursorRects() {
        if !bounds.isEmpty {
            addCursorRect(bounds, cursor: .arrow)
        }
    }

    // Absorb pointer & scroll events so interacting with the header never leaks into the PTY.
    override func mouseDown(with event: NSEvent) {}
    override func mouseDragged(with event: NSEvent) {}
    override func mouseUp(with event: NSEvent) {}
    override func rightMouseDown(with event: NSEvent) {}
    override func rightMouseDragged(with event: NSEvent) {}
    override func rightMouseUp(with event: NSEvent) {}
    override func otherMouseDown(with event: NSEvent) {}
    override func otherMouseDragged(with event: NSEvent) {}
    override func otherMouseUp(with event: NSEvent) {}
    override func scrollWheel(with event: NSEvent) {}

    @objc private func jumpClicked() {
        guard let block = currentBlock else { return }
        onJumpToTop?(block)
    }

    @objc private func foldClicked() {
        guard let block = currentBlock else { return }
        onToggleFold?(block)
    }

    @objc private func copyClicked() {
        guard let block = currentBlock else { return }
        onCopyOutput?(block)
    }

    @objc private func pinClicked() {
        guard let block = currentBlock else { return }
        onPinOutput?(block)
    }

    @objc private func agentClicked() {
        guard let block = currentBlock else { return }
        onSendToAgent?(block)
    }

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        if newWindow == nil {
            dismissLensPopover()
        }
        super.viewWillMove(toWindow: newWindow)
    }

    private func closeActivePopoverOnly() {
        guard let popover = activeLensPopover else { return }
        activeLensPopover = nil
        activeLensBlockId = nil
        popover.delegate = nil
        popover.close()
    }

    func dismissLensPopover() {
        closeActivePopoverOnly()
        if showingLens {
            showingLens = false
            if let cur = currentBlock {
                update(block: cur, chrome: SessionManager.shared.config.chrome, lens: currentLens, showingLens: false)
            }
        }
    }

    func toggleLensPopover(
        for block: CommandBlockInfo,
        lens: CommandLensView,
        relativeTo anchor: NSView,
        chrome: ChromePalette,
        onCopyRaw: @escaping () -> Void
    ) {
        if let existing = activeLensPopover, existing.isShown, activeLensBlockId == block.id {
            activeLensPopover = nil
            activeLensBlockId = nil
            existing.close()
            update(block: block, chrome: chrome, lens: lens, showingLens: false)
            return
        }
        closeActivePopoverOnly()
        let popover = CommandLensPresentation.makePopover(
            lens: lens,
            chrome: chrome,
            onCopyRaw: onCopyRaw,
            onClose: { [weak self] in
                guard let self else { return }
                self.activeLensPopover = nil
                self.activeLensBlockId = nil
                if let cur = self.currentBlock {
                    self.update(block: cur, chrome: chrome, lens: self.currentLens, showingLens: false)
                }
            }
        )
        popover.delegate = self
        activeLensPopover = popover
        activeLensBlockId = block.id
        update(block: block, chrome: chrome, lens: lens, showingLens: true)
        popover.show(relativeTo: anchor.bounds, of: anchor, preferredEdge: .maxY)
    }

    func popoverDidClose(_ notification: Notification) {
        guard (notification.object as? NSPopover) === activeLensPopover else { return }
        activeLensPopover = nil
        activeLensBlockId = nil
        if let cur = currentBlock {
            update(block: cur, chrome: SessionManager.shared.config.chrome, lens: currentLens, showingLens: false)
        }
    }

    @objc private func lensToggleClicked() {
        guard let block = currentBlock, let lens = currentLens else { return }
        onToggleLens?(block, lens, lensToggleButton)
    }
}

// MARK: - Command Lenses

/// Structured view decoded from `lens_updated` / `lenses.get` for an OSC 133 command block.
struct CommandLensView: Codable, Equatable, Sendable {
    static let maxCachedPerPane = 64

    let pane: UInt64
    let blockId: UInt64
    let lensId: String
    let title: String
    let exitCode: Int32?
    let nodes: [PluginWidgetNode]
    let updatedSeq: UInt64

    enum CodingKeys: String, CodingKey {
        case pane
        case blockId = "block_id"
        case lensId = "lens_id"
        case title
        case exitCode = "exit_code"
        case nodes
        case updatedSeq = "updated_seq"
    }

    init(
        pane: UInt64,
        blockId: UInt64,
        lensId: String,
        title: String,
        exitCode: Int32? = nil,
        nodes: [PluginWidgetNode] = [],
        updatedSeq: UInt64 = 0
    ) {
        self.pane = pane
        self.blockId = blockId
        self.lensId = lensId
        self.title = title
        self.exitCode = exitCode
        self.nodes = nodes
        self.updatedSeq = updatedSeq
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        pane = try c.decodeIfPresent(UInt64.self, forKey: .pane) ?? 0
        blockId = try c.decodeIfPresent(UInt64.self, forKey: .blockId) ?? 0
        let rawLensId = try c.decodeIfPresent(String.self, forKey: .lensId) ?? ""
        lensId = PluginWidgetSanitizer.sanitizeId(rawLensId) ?? ""
        let rawTitle = try c.decodeIfPresent(String.self, forKey: .title) ?? lensId
        title = PluginWidgetSanitizer.sanitizeText(rawTitle, maxBytes: PluginWidgetBounds.maxTitleBytes)
        exitCode = try c.decodeIfPresent(Int32.self, forKey: .exitCode)
        nodes = try c.decodeIfPresent([PluginWidgetNode].self, forKey: .nodes) ?? []
        updatedSeq = try c.decodeIfPresent(UInt64.self, forKey: .updatedSeq) ?? 0
    }
}

// MARK: - Pinned Output Floating Card

struct PinnedOutputCardModel: Identifiable, Equatable, Sendable {
    static let maxCardsPerTab = 8

    let id: UUID
    let sourcePane: PaneKey
    let command: String
    let exitCode: Int32?
    let durationMs: UInt64?
    let outputText: String
    var fractionRect: CGRect

    init(
        id: UUID = UUID(),
        sourcePane: PaneKey,
        command: String,
        exitCode: Int32? = nil,
        durationMs: UInt64? = nil,
        outputText: String,
        fractionRect: CGRect? = nil
    ) {
        self.id = id
        self.sourcePane = sourcePane
        self.command = CommandBlockTextSanitizer.sanitizeSingleLine(command)
        self.exitCode = exitCode
        self.durationMs = durationMs
        self.outputText = CommandBlockTextSanitizer.sanitizeMultiline(outputText)
        self.fractionRect = fractionRect ?? Self.defaultFraction(index: 0)
    }

    nonisolated static func defaultFraction(index: Int) -> CGRect {
        let step = CGFloat(index % 6) * 0.03
        return CGRect(x: min(0.45, 0.36 + step), y: min(0.42, 0.14 + step), width: 0.46, height: 0.46)
    }
}

@MainActor
private final class PinnedOutputTextView: NSTextView {
    var onMouseDownFocus: (() -> Void)?

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func mouseDown(with event: NSEvent) {
        onMouseDownFocus?()
        super.mouseDown(with: event)
    }

    override func becomeFirstResponder() -> Bool {
        let ok = super.becomeFirstResponder()
        if ok { onMouseDownFocus?() }
        return ok
    }
}

@MainActor
private final class PinnedOutputScrollView: NSScrollView {
    var onMouseDownFocus: (() -> Void)?

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func mouseDown(with event: NSEvent) {
        onMouseDownFocus?()
        super.mouseDown(with: event)
    }
}

@MainActor
final class PinnedOutputCardView: NSView {
    static let minSize = CGSize(width: 260, height: 150)

    private let back = FloatingCardBack()
    private let rim = FloatingCardRim()
    private let headerBar = NSView()
    private let pinIcon = NSImageView()
    private let titleLabel = NSTextField(labelWithString: "")
    private let badgeLabel = NSTextField(labelWithString: "")
    private let copyButton = NSButton(title: "", target: nil, action: nil)
    private let closeButton = NSButton(title: "", target: nil, action: nil)
    private let scrollView = PinnedOutputScrollView()
    private let textView = PinnedOutputTextView()

    private(set) var model: PinnedOutputCardModel
    var areaProvider: (() -> CGRect)?
    var onFocus: ((UUID) -> Void)?
    var onCopy: ((PinnedOutputCardModel) -> Void)?
    var onClose: ((UUID) -> Void)?
    var onGeometryChange: ((UUID, CGRect) -> Void)?

    private var draggingHeader: (startOrigin: CGPoint, fromWindowPoint: CGPoint)?
    private var resizingCard: (edges: FloatingEdges, startFrame: CGRect, fromWindowPoint: CGPoint)?

    init(model: PinnedOutputCardModel) {
        self.model = model
        super.init(frame: .zero)
        wantsLayer = true
        layer?.cornerRadius = TabContentView.cardRadius
        layer?.cornerCurve = .continuous

        back.translatesAutoresizingMaskIntoConstraints = false
        rim.translatesAutoresizingMaskIntoConstraints = false

        headerBar.wantsLayer = true
        headerBar.translatesAutoresizingMaskIntoConstraints = false

        pinIcon.image = NSImage(systemSymbolName: "pin.fill", accessibilityDescription: "Pinned Command Output")
        pinIcon.symbolConfiguration = NSImage.SymbolConfiguration(pointSize: 11, weight: .medium)
        pinIcon.translatesAutoresizingMaskIntoConstraints = false

        titleLabel.font = .monospacedSystemFont(ofSize: 11.5, weight: .semibold)
        titleLabel.lineBreakMode = .byTruncatingTail
        titleLabel.maximumNumberOfLines = 1
        titleLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        titleLabel.translatesAutoresizingMaskIntoConstraints = false

        badgeLabel.font = .monospacedDigitSystemFont(ofSize: 10.5, weight: .semibold)
        badgeLabel.lineBreakMode = .byClipping
        badgeLabel.maximumNumberOfLines = 1
        badgeLabel.setContentHuggingPriority(.required, for: .horizontal)
        badgeLabel.setContentCompressionResistancePriority(.required, for: .horizontal)
        badgeLabel.translatesAutoresizingMaskIntoConstraints = false

        copyButton.isBordered = false
        copyButton.image = NSImage(systemSymbolName: "doc.on.doc", accessibilityDescription: "Copy Pinned Output")
        copyButton.symbolConfiguration = NSImage.SymbolConfiguration(pointSize: 11.5, weight: .regular)
        copyButton.toolTip = "Copy Pinned Output"
        copyButton.target = self
        copyButton.action = #selector(copyClicked)
        copyButton.translatesAutoresizingMaskIntoConstraints = false

        closeButton.isBordered = false
        closeButton.image = NSImage(systemSymbolName: "xmark", accessibilityDescription: "Close Pinned Output")
        closeButton.symbolConfiguration = NSImage.SymbolConfiguration(pointSize: 11.5, weight: .regular)
        closeButton.toolTip = "Close Pinned Card"
        closeButton.target = self
        closeButton.action = #selector(closeClicked)
        closeButton.translatesAutoresizingMaskIntoConstraints = false

        headerBar.addSubview(pinIcon)
        headerBar.addSubview(titleLabel)
        headerBar.addSubview(badgeLabel)
        headerBar.addSubview(copyButton)
        headerBar.addSubview(closeButton)

        scrollView.hasVerticalScroller = true
        scrollView.hasHorizontalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.drawsBackground = false
        scrollView.borderType = .noBorder
        scrollView.translatesAutoresizingMaskIntoConstraints = false

        textView.isEditable = false
        textView.isSelectable = true
        textView.isRichText = false
        textView.usesFontPanel = false
        textView.usesFindPanel = false
        textView.drawsBackground = false
        textView.textContainerInset = NSSize(width: 8, height: 8)
        textView.isHorizontallyResizable = true
        textView.isVerticallyResizable = true
        textView.autoresizingMask = [.width]
        textView.textContainer?.widthTracksTextView = false
        textView.textContainer?.containerSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
        scrollView.documentView = textView
        scrollView.onMouseDownFocus = { [weak self] in
            guard let self else { return }
            self.onFocus?(self.model.id)
        }
        textView.onMouseDownFocus = { [weak self] in
            guard let self else { return }
            self.onFocus?(self.model.id)
        }

        addSubview(back)
        addSubview(headerBar)
        addSubview(scrollView)
        addSubview(rim)

        NSLayoutConstraint.activate([
            back.leadingAnchor.constraint(equalTo: leadingAnchor),
            back.trailingAnchor.constraint(equalTo: trailingAnchor),
            back.topAnchor.constraint(equalTo: topAnchor),
            back.bottomAnchor.constraint(equalTo: bottomAnchor),

            rim.leadingAnchor.constraint(equalTo: leadingAnchor),
            rim.trailingAnchor.constraint(equalTo: trailingAnchor),
            rim.topAnchor.constraint(equalTo: topAnchor),
            rim.bottomAnchor.constraint(equalTo: bottomAnchor),

            headerBar.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 1),
            headerBar.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -1),
            headerBar.topAnchor.constraint(equalTo: topAnchor, constant: 1),
            headerBar.heightAnchor.constraint(equalToConstant: PaneHeader.height),

            pinIcon.leadingAnchor.constraint(equalTo: headerBar.leadingAnchor, constant: 10),
            pinIcon.centerYAnchor.constraint(equalTo: headerBar.centerYAnchor),
            pinIcon.widthAnchor.constraint(equalToConstant: 13),
            pinIcon.heightAnchor.constraint(equalToConstant: 13),

            titleLabel.leadingAnchor.constraint(equalTo: pinIcon.trailingAnchor, constant: 6),
            titleLabel.centerYAnchor.constraint(equalTo: headerBar.centerYAnchor),

            badgeLabel.leadingAnchor.constraint(greaterThanOrEqualTo: titleLabel.trailingAnchor, constant: 8),
            badgeLabel.centerYAnchor.constraint(equalTo: headerBar.centerYAnchor),

            copyButton.leadingAnchor.constraint(equalTo: badgeLabel.trailingAnchor, constant: 6),
            copyButton.centerYAnchor.constraint(equalTo: headerBar.centerYAnchor),
            copyButton.widthAnchor.constraint(equalToConstant: 24),
            copyButton.heightAnchor.constraint(equalToConstant: 24),

            closeButton.leadingAnchor.constraint(equalTo: copyButton.trailingAnchor, constant: 2),
            closeButton.trailingAnchor.constraint(equalTo: headerBar.trailingAnchor, constant: -6),
            closeButton.centerYAnchor.constraint(equalTo: headerBar.centerYAnchor),
            closeButton.widthAnchor.constraint(equalToConstant: 24),
            closeButton.heightAnchor.constraint(equalToConstant: 24),

            scrollView.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 4),
            scrollView.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -4),
            scrollView.topAnchor.constraint(equalTo: headerBar.bottomAnchor),
            scrollView.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -4),
        ])

        update(model: model)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    var displayedTextForTesting: String { textView.string }
    var displayedTitleForTesting: String { titleLabel.stringValue }
    var bodyTextViewForTesting: NSTextView { textView }

    func update(model: PinnedOutputCardModel) {
        self.model = model
        titleLabel.stringValue = model.command.isEmpty ? "Command Output" : model.command
        toolTip = titleLabel.stringValue
        textView.string = model.outputText.isEmpty ? "(no output)" : model.outputText

        var badgeParts: [String] = []
        if let code = model.exitCode, code != 0 {
            badgeParts.append("✗ \(code)")
        }
        if let ms = model.durationMs,
           ms >= CommandBlockDurationFormatter.minimumDisplayMilliseconds || (model.exitCode ?? 0) != 0 {
            badgeParts.append(CommandBlockDurationFormatter.format(milliseconds: ms))
        }
        let badge = badgeParts.joined(separator: " · ")
        badgeLabel.stringValue = badge
        badgeLabel.isHidden = badge.isEmpty
        applyTheme()
    }

    func applyTheme() {
        let cfg = SessionManager.shared.config
        let chrome = cfg.chrome
        back.fill = colorFromRGB(cfg.theme.background)
        rim.update(focused: false)
        headerBar.layer?.backgroundColor = chrome.surfaceRaised.cgColor
        titleLabel.textColor = chrome.contentPrimary
        pinIcon.contentTintColor = chrome.accent
        copyButton.contentTintColor = chrome.contentSecondary
        closeButton.contentTintColor = chrome.contentSecondary
        if let code = model.exitCode, code != 0 {
            badgeLabel.textColor = chrome.danger
        } else {
            badgeLabel.textColor = chrome.contentSecondary
        }
        let fontSize = max(10.5, min(14, SessionManager.shared.effectiveFontSize - 1))
        textView.font = NSFont(name: cfg.fontFamily, size: fontSize)
            ?? NSFont.monospacedSystemFont(ofSize: fontSize, weight: .regular)
        textView.textColor = colorFromRGB(cfg.theme.foreground)
    }

    static func resizeEdges(at localPoint: NSPoint, in bounds: CGRect) -> FloatingEdges {
        let band = FloatingGeometry.band
        guard bounds.contains(localPoint) else { return [] }
        var edges: FloatingEdges = []
        if localPoint.x <= bounds.minX + band { edges.insert(.left) } else if localPoint.x >= bounds.maxX - band { edges.insert(.right) }
        if localPoint.y <= bounds.minY + band { edges.insert(.top) } else if localPoint.y >= bounds.maxY - band { edges.insert(.bottom) }
        return edges
    }

    override func hitTest(_ point: NSPoint) -> NSView? {
        let local = convert(point, from: superview)
        guard bounds.contains(local) else { return nil }
        let copyPoint = convert(local, to: copyButton)
        if !copyButton.isHidden && copyButton.bounds.contains(copyPoint) { return copyButton }
        let closePoint = convert(local, to: closeButton)
        if !closeButton.isHidden && closeButton.bounds.contains(closePoint) { return closeButton }
        if !Self.resizeEdges(at: local, in: bounds).isEmpty {
            return self
        }
        return super.hitTest(point) ?? self
    }

    override func resetCursorRects() {
        let band = FloatingGeometry.band
        let r = bounds
        guard r.width > band * 2, r.height > band * 2 else { return }
        let parts: [(CGRect, FloatingEdges)] = [
            (CGRect(x: 0, y: band, width: band, height: r.height - band * 2), .left),
            (CGRect(x: r.maxX - band, y: band, width: band, height: r.height - band * 2), .right),
            (CGRect(x: band, y: 0, width: r.width - band * 2, height: band), .top),
            (CGRect(x: band, y: r.maxY - band, width: r.width - band * 2, height: band), .bottom),
            (CGRect(x: 0, y: 0, width: band, height: band), [.top, .left]),
            (CGRect(x: r.maxX - band, y: 0, width: band, height: band), [.top, .right]),
            (CGRect(x: 0, y: r.maxY - band, width: band, height: band), [.bottom, .left]),
            (CGRect(x: r.maxX - band, y: r.maxY - band, width: band, height: band), [.bottom, .right]),
        ]
        for (rect, edges) in parts {
            addCursorRect(rect, cursor: FloatingGeometry.cursor(for: edges))
        }
    }

    override func mouseDown(with event: NSEvent) {
        onFocus?(model.id)
        let local = convert(event.locationInWindow, from: nil)
        let edges = Self.resizeEdges(at: local, in: bounds)
        if !edges.isEmpty {
            resizingCard = (edges, frame, event.locationInWindow)
            return
        }
        if headerBar.frame.contains(local) {
            draggingHeader = (frame.origin, event.locationInWindow)
        }
    }

    override func mouseDragged(with event: NSEvent) {
        let area = areaProvider?() ?? superview?.bounds ?? frame
        guard area.width > 0, area.height > 0 else { return }
        if let r = resizingCard {
            let cur = event.locationInWindow
            let dx = cur.x - r.fromWindowPoint.x
            let dy = superview?.isFlipped == true ? (r.fromWindowPoint.y - cur.y) : (cur.y - r.fromWindowPoint.y)
            let resized = FloatingGeometry.resized(r.startFrame, edges: r.edges, by: CGVector(dx: dx, dy: dy),
                                                   in: area, minSize: Self.minSize)
            let fraction = FloatingGeometry.fraction(of: resized, in: area)
            let clamped = FloatingGeometry.rect(fraction, in: area, minSize: Self.minSize)
            model.fractionRect = FloatingGeometry.fraction(of: clamped, in: area)
            frame = clamped
            onGeometryChange?(model.id, model.fractionRect)
            return
        }
        if let d = draggingHeader {
            let cur = event.locationInWindow
            let dx = cur.x - d.fromWindowPoint.x
            let dy = superview?.isFlipped == true ? (d.fromWindowPoint.y - cur.y) : (cur.y - d.fromWindowPoint.y)
            let rawOrigin = CGPoint(x: d.startOrigin.x + dx, y: d.startOrigin.y + dy)
            let rawRect = CGRect(origin: rawOrigin, size: frame.size)
            let fraction = FloatingGeometry.fraction(of: rawRect, in: area)
            let clamped = FloatingGeometry.rect(fraction, in: area, minSize: Self.minSize)
            model.fractionRect = FloatingGeometry.fraction(of: clamped, in: area)
            frame = clamped
            onGeometryChange?(model.id, model.fractionRect)
        }
    }

    override func mouseUp(with event: NSEvent) {
        draggingHeader = nil
        resizingCard = nil
        window?.invalidateCursorRects(for: self)
    }

    override func rightMouseDown(with event: NSEvent) {}
    override func scrollWheel(with event: NSEvent) {}

    @objc private func copyClicked() {
        onFocus?(model.id)
        PasteboardCache.shared.writeString(model.outputText)
        onCopy?(model)
    }

    @objc private func closeClicked() {
        onClose?(model.id)
    }
}

// MARK: - Agent Target Resolution

enum CommandBlockAgentTargetResolver {
    /// Resolves candidate live agent panes prioritized by:
    /// (a) active/waiting agent in the same tab ->
    /// (b) active/waiting agent in the same workspace/window ->
    /// (c) any connected agent pane.
    nonisolated static func resolveCandidates(
        panes: [PaneKey: PaneInfo],
        currentPane: PaneKey,
        currentTabPanes: [PaneKey],
        currentWorkspacePanes: [PaneKey] = [],
        isConnected: (HostId) -> Bool = { _ in true }
    ) -> [PaneInfo] {
        let tabSet = Set(currentTabPanes)
        let tabOrder = Dictionary(uniqueKeysWithValues: currentTabPanes.enumerated().map { ($0.element, $0.offset) })
        let workspaceSet = Set(currentWorkspacePanes)

        let candidates = panes.values.filter { info in
            info.alive != false && info.agent != nil && isConnected(info.host)
        }

        return candidates.sorted { lhs, rhs in
            let lhsTier = scopeTier(for: lhs.key, tabSet: tabSet, workspaceSet: workspaceSet)
            let rhsTier = scopeTier(for: rhs.key, tabSet: tabSet, workspaceSet: workspaceSet)
            if lhsTier != rhsTier { return lhsTier < rhsTier }

            let lhsSelf = lhs.key == currentPane ? 1 : 0
            let rhsSelf = rhs.key == currentPane ? 1 : 0
            if lhsSelf != rhsSelf { return lhsSelf < rhsSelf }

            let lhsReady = statusPriority(lhs.agent?.status)
            let rhsReady = statusPriority(rhs.agent?.status)
            if lhsReady != rhsReady { return lhsReady < rhsReady }

            if let li = tabOrder[lhs.key], let ri = tabOrder[rhs.key], li != ri {
                return li < ri
            }
            if lhs.host != rhs.host { return lhs.host < rhs.host }
            return lhs.id < rhs.id
        }
    }

    nonisolated private static func scopeTier(
        for key: PaneKey,
        tabSet: Set<PaneKey>,
        workspaceSet: Set<PaneKey>
    ) -> Int {
        if tabSet.contains(key) { return 0 }
        if workspaceSet.contains(key) { return 1 }
        return 2
    }

    nonisolated private static func statusPriority(_ status: AgentStatus?) -> Int {
        switch status {
        case .needsInput: return 0
        case .idle: return 1
        case .done: return 2
        case .working: return 3
        case .error: return 4
        case nil: return 5
        }
    }
}

// MARK: - Block Action Router

@MainActor
final class CommandBlockActionRouter {
    var fetchOutputText: (PaneKey, UInt64, Int) -> String? = { pane, blockId, maxBytes in
        Core.shared.commandBlockOutputText(pane, blockId: blockId, maxBytes: maxBytes)
    }
    var fetchFailureContext: (PaneKey, UInt64) -> CommandBlockFailureContext? = { pane, blockId in
        Core.shared.commandBlockFailureContext(pane, blockId: blockId)
    }
    var toggleFold: (PaneKey, UInt64) -> Bool? = { pane, blockId in
        Core.shared.toggleCommandBlockFold(pane, blockId: blockId)
    }
    var copyToClipboard: (String) -> Void = { text in
        PasteboardCache.shared.writeString(text)
    }
    var sendPrompt: (PaneKey, String, @escaping @MainActor @Sendable (Result<AgentPromptSubmitOutcome, AgentStoreError>) -> Void) -> Void = { pane, text, completion in
        AgentStreamStore.shared.sendPrompt(pane: pane, text: text, attachments: [], completion: completion)
    }
    var focusPane: (PaneKey) -> Void = { pane in
        SessionManager.shared.focusPane(pane, activate: false)
    }
    var isHostConnected: (HostId) -> Bool = { host in
        Core.shared.isConnected(host)
    }
    var showToast: ((String, TerminalView?) -> Void)?
    var pinCard: ((PinnedOutputCardModel, TerminalView?) -> Bool)?
    var fetchBlocks: ((PaneKey) -> [CommandBlockInfo])?

    nonisolated static func formatFailurePrompt(_ context: CommandBlockFailureContext) -> String {
        let cmd = CommandBlockTextSanitizer.sanitizeSingleLine(context.command, maxLength: 1024)
        let cleanTail = CommandBlockTextSanitizer.sanitizeMultiline(context.outputTail, maxBytes: 16 * 1024)
            .trimmingCharacters(in: .whitespacesAndNewlines)

        var lines: [String] = []
        lines.append("A command failed in my terminal; please help diagnose and fix it.")
        lines.append("")
        if !cmd.isEmpty {
            lines.append("Command: \(CommandBlockTextSanitizer.inlineCodeSpan(cmd))")
        }
        if let code = context.exitCode {
            lines.append("Exit code: \(code)")
        }
        if let ms = context.durationMs {
            lines.append("Duration: \(CommandBlockDurationFormatter.format(milliseconds: ms))")
        }
        if let cwd = context.cwd {
            let cleanCwd = CommandBlockTextSanitizer.sanitizeSingleLine(cwd, maxLength: 512)
            if !cleanCwd.isEmpty {
                lines.append("Working directory: \(CommandBlockTextSanitizer.inlineCodeSpan(cleanCwd))")
            }
        }
        if !cleanTail.isEmpty {
            lines.append("")
            lines.append(context.truncated ? "Output (tail):" : "Output:")
            lines.append(CommandBlockTextSanitizer.escapeMarkdownCodeFence(cleanTail))
        }
        return lines.joined(separator: "\n")
    }

    func jumpToTop(pane: PaneKey, block: CommandBlockInfo, displayOffset: UInt32) {
        guard let promptRow = block.viewportPromptRow else { return }
        let target = CommandBlockUIState.jumpToTopOffset(displayOffset: displayOffset, viewportPromptRow: promptRow)
        Core.shared.send(object: ["Scroll": ["pane": pane.number, "scroll": ["Offset": NSNumber(value: target)]]],
                         host: pane.host)
    }

    @discardableResult
    func copyOutput(pane: PaneKey, block: CommandBlockInfo, in view: TerminalView?) -> Bool {
        guard let raw = fetchOutputText(pane, block.id, 512 * 1024) else {
            notify("No command output available", in: view)
            return false
        }
        let clean = CommandBlockTextSanitizer.sanitizeMultiline(raw)
        guard !clean.isEmpty else {
            notify("Command produced no output", in: view)
            return false
        }
        copyToClipboard(clean)
        let lineCount = max(1, clean.split(separator: "\n", omittingEmptySubsequences: false).count)
        let suffix = lineCount == 1 ? "1 line" : "\(lineCount) lines"
        notify("Copied output (\(suffix))", in: view)
        return true
    }

    @discardableResult
    func toggleFold(pane: PaneKey, blockId: UInt64, in view: TerminalView?) -> Bool? {
        let result = toggleFold(pane, blockId)
        if let view {
            view.refreshCommandBlocks(force: true)
            view.needsRender = true
        }
        return result
    }

    @discardableResult
    func pinOutput(pane: PaneKey, block: CommandBlockInfo, in view: TerminalView?) -> Bool {
        var resolvedBlock = block
        if block.phase == .running {
            let blocks: [CommandBlockInfo]
            if let fetchBlocks {
                blocks = fetchBlocks(pane)
            } else if let fetcher = view?.commandBlocksFetcherForTesting {
                blocks = fetcher(pane)
            } else {
                blocks = Core.shared.commandBlocks(pane)
            }
            if let fresh = blocks.first(where: { $0.id == block.id }) {
                resolvedBlock = fresh
            }
        }
        let raw = fetchOutputText(pane, block.id, 512 * 1024)
            ?? fetchFailureContext(pane, block.id)?.outputTail
            ?? ""
        let clean = CommandBlockTextSanitizer.sanitizeMultiline(raw)
        let index = view?.container?.pinnedOutputCards.count ?? 0
        let model = PinnedOutputCardModel(
            sourcePane: pane,
            command: resolvedBlock.command,
            exitCode: resolvedBlock.exitCode,
            durationMs: resolvedBlock.durationMs,
            outputText: clean,
            fractionRect: PinnedOutputCardModel.defaultFraction(index: index)
        )
        if let pinCard {
            return pinCard(model, view)
        }
        guard let container = view?.container else { return false }
        return container.addPinnedOutputCard(model)
    }

    func sendFailureToAgent(
        pane: PaneKey,
        block: CommandBlockInfo,
        currentTabPanes: [PaneKey],
        currentWorkspacePanes: [PaneKey],
        allPanes: [PaneKey: PaneInfo],
        anchorView: NSView?,
        in view: TerminalView?
    ) {
        let context: CommandBlockFailureContext
        if let fetched = fetchFailureContext(pane, block.id) {
            context = fetched
        } else {
            let tail = fetchOutputText(pane, block.id, 16 * 1024) ?? ""
            context = CommandBlockFailureContext(
                id: block.id,
                command: block.command,
                exitCode: block.exitCode,
                durationMs: block.durationMs,
                cwd: allPanes[pane]?.cwd,
                outputTail: tail,
                truncated: false
            )
        }
        let formattedPrompt = Self.formatFailurePrompt(context)
        let candidates = CommandBlockAgentTargetResolver.resolveCandidates(
            panes: allPanes,
            currentPane: pane,
            currentTabPanes: currentTabPanes,
            currentWorkspacePanes: currentWorkspacePanes,
            isConnected: isHostConnected
        )

        if candidates.isEmpty {
            copyToClipboard(formattedPrompt)
            notify("No active agent pane — failure context copied to clipboard", in: view)
            return
        }

        if candidates.count == 1 {
            dispatchPrompt(formattedPrompt, to: candidates[0], in: view)
            return
        }

        presentAgentPicker(candidates: candidates, anchorView: anchorView, in: view) { [weak self] chosen in
            self?.dispatchPrompt(formattedPrompt, to: chosen, in: view)
        }
    }

    private func dispatchPrompt(_ prompt: String, to target: PaneInfo, in view: TerminalView?) {
        let targetKey = target.key
        let agentName = target.agent?.name ?? target.displayTitle
        sendPrompt(targetKey, prompt) { [weak self] result in
            guard let self else { return }
            switch result {
            case .success(.submitted), .success(.completed), .success(.needsInput):
                self.focusPane(targetKey)
                self.notify("Sent failure context to \(agentName)", in: view)
            case .success(.exited):
                self.copyToClipboard(prompt)
                self.notify("Agent exited — failure context copied to clipboard", in: view)
            case .success(.timeout):
                self.copyToClipboard(prompt)
                self.notify("Timed out sending to \(agentName) — copied to clipboard", in: view)
            case .failure(let error):
                self.copyToClipboard(prompt)
                self.notify("\(error.localizedDescription) — failure context copied to clipboard", in: view)
            }
        }
    }

    private func presentAgentPicker(
        candidates: [PaneInfo],
        anchorView: NSView?,
        in view: TerminalView?,
        onSelect: @escaping (PaneInfo) -> Void
    ) {
        let menu = NSMenu(title: "Send Failure to Agent")
        for candidate in candidates {
            let agentName = candidate.agent?.name ?? "Agent"
            let title = "\(agentName) — \(candidate.displayTitle)"
            let item = BlockMenuItem(title) {
                onSelect(candidate)
            }
            menu.addItem(item)
        }
        if let anchorView {
            menu.popUp(positioning: nil, at: NSPoint(x: 0, y: anchorView.bounds.maxY + 2), in: anchorView)
        } else if let view {
            let point = view.pointerLocation() ?? NSPoint(x: view.bounds.midX, y: view.bounds.midY)
            menu.popUp(positioning: nil, at: point, in: view)
        }
    }

    private func notify(_ text: String, in view: TerminalView?) {
        if let showToast {
            showToast(text, view)
            return
        }
        view?.showToast(text)
    }
}
