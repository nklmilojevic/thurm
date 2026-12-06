import AppKit
import QuartzCore

/// "Disconnected — reconnecting…" over a remote pane whose host is not connected; the pane's
/// last frame shows through.
@MainActor
final class OfflineOverlay: NSView {
    private let label = NSTextField(wrappingLabelWithString: "")
    private let box = NSView()

    var message: String = "" {
        didSet {
            label.stringValue = message
            needsLayout = true
        }
    }

    init() {
        super.init(frame: .zero)
        wantsLayer = true
        layer?.backgroundColor = NSColor(white: 0, alpha: 0.35).cgColor
        box.wantsLayer = true
        box.layer?.backgroundColor = NSColor(white: 0.1, alpha: 0.85).cgColor
        box.layer?.cornerRadius = 9
        label.font = .systemFont(ofSize: 12, weight: .medium)
        label.textColor = .white
        label.alignment = .center
        label.maximumNumberOfLines = 4
        box.addSubview(label)
        addSubview(box)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }

    override func layout() {
        super.layout()
        let maxWidth = min(420, bounds.width - 32)
        label.preferredMaxLayoutWidth = maxWidth - 24
        let size = label.fittingSize
        let w = min(maxWidth, size.width + 24)
        let h = size.height + 16
        box.frame = NSRect(x: (bounds.width - w) / 2, y: (bounds.height - h) / 2, width: w, height: h)
        label.frame = NSRect(x: 12, y: 8, width: w - 24, height: size.height)
    }

    // Swallows clicks (input is blocked), lets the view below keep the cursor.
    override func mouseDown(with event: NSEvent) {}
    override func rightMouseDown(with event: NSEvent) {}
    override func scrollWheel(with event: NSEvent) {}
}

/// Thin bar at the top of a pane: filled to the reported percentage, or dimmed full width while
/// the program is busy without one. The sidebar's tab rows show one too, on a track.
@MainActor
final class ProgressBarView: NSView {
    static let height: CGFloat = 2

    private let fill = CALayer()

    var report: ProgressReport? {
        didSet { if report != oldValue { update() } }
    }

    /// The unfilled part, rounded at the ends (none: clear and square, as on the pane).
    var track: NSColor? {
        didSet { if track != oldValue { update() } }
    }

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.masksToBounds = true
        fill.anchorPoint = .zero
        layer?.addSublayer(fill)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }

    // Never takes clicks from the terminal underneath.
    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    override func layout() {
        super.layout()
        update()
    }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        update()
    }

    private func update() {
        guard let report else { return }
        let color: NSColor
        switch report.state {
        case .normal, .indeterminate: color = .controlAccentColor
        case .error: color = .systemRed
        case .paused: color = .systemYellow
        }
        let width = bounds.width
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        effectiveAppearance.performAsCurrentDrawingAppearance {
            fill.backgroundColor = color.cgColor
            layer?.backgroundColor = track?.cgColor
        }
        layer?.cornerRadius = track == nil ? 0 : bounds.height / 2
        // Indeterminate is a still, dimmed full bar: a sliding segment makes WindowServer
        // recomposite the window at the display's rate for as long as the program is busy.
        let fraction = report.state == .indeterminate ? 1 : CGFloat(report.percent ?? 100) / 100
        fill.opacity = report.state == .indeterminate ? 0.4 : 1
        fill.frame = CGRect(x: 0, y: 0, width: width * fraction, height: bounds.height)
        CATransaction.commit()
    }
}

/// A borderless button in a toast that runs a closure.
@MainActor
private final class ToastButton: NSButton {
    private let run: () -> Void

    init(title: String, run: @escaping () -> Void) {
        self.run = run
        super.init(frame: .zero)
        self.title = title
        isBordered = false
        target = self
        action = #selector(clicked)
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

    @objc private func clicked() { run() }
}

extension TerminalView {
    // MARK: Overlays

    func layoutOverlays() {
        progressBar?.frame = NSRect(x: 0, y: 0, width: bounds.width, height: ProgressBarView.height)
        if let badge = lockBadge {
            badge.frame = NSRect(x: bounds.width - 26, y: 6, width: 18, height: 18)
        }
        offlineOverlay?.frame = bounds
        var bottomY = bounds.height - 10
        if let pill = copyModePill, !pill.isHidden {
            pill.refit(maxWidth: max(44, bounds.width - 24))
            let size = pill.frame.size
            pill.setFrameOrigin(NSPoint(x: max(10, (bounds.width - size.width) / 2), y: bottomY - size.height))
            bottomY -= size.height + 6
        }
        if let toast = toastView {
            let size = toast.frame.size
            toast.setFrameOrigin(NSPoint(x: (bounds.width - size.width) / 2, y: bottomY - size.height - 2))
        }
    }

    func updateCopyModeOverlay() {
        guard let state = copyModeState else {
            copyModePill?.removeFromSuperview()
            copyModePill = nil
            layoutOverlays()
            return
        }
        let hasHeader = container.map { $0.showsHeaders || $0.isFloating(pane) } ?? false
        let includeModeBadge = !hasHeader
        guard let text = CopyModeStatusPresentation.bottomPillText(for: state, includeModeBadge: includeModeBadge) else {
            copyModePill?.removeFromSuperview()
            copyModePill = nil
            layoutOverlays()
            return
        }
        let pill = copyModePill ?? {
            let p = CopyModeStatusPillView()
            addSubview(p)
            copyModePill = p
            return p
        }()
        pill.isHidden = false
        pill.update(text: text, maxWidth: max(44, bounds.width - 24))
        layoutOverlays()
    }

    func setLockBadgeVisible(_ visible: Bool) {
        if visible && lockBadge == nil {
            let badge = NSImageView()
            badge.image = NSImage(systemSymbolName: "lock.fill", accessibilityDescription: "Secure Keyboard Entry")
            badge.symbolConfiguration = NSImage.SymbolConfiguration(pointSize: 13, weight: .semibold)
            badge.contentTintColor = NSColor.systemOrange
            badge.toolTip = "Secure Keyboard Entry is on"
            addSubview(badge)
            lockBadge = badge
        }
        lockBadge?.isHidden = !visible
        layoutOverlays()
    }

    /// Progress bar along the top edge (OSC 9;4), like Ghostty's.
    func setProgress(_ report: ProgressReport?) {
        guard let report else {
            progressBar?.removeFromSuperview()
            progressBar = nil
            return
        }
        if progressBar == nil {
            let bar = ProgressBarView()
            addSubview(bar)
            progressBar = bar
            layoutOverlays()
        }
        progressBar?.report = report
    }

    /// The pane's host is not connected: the last frame stays, under "Disconnected —
    /// reconnecting…" (with the retry countdown), and input is blocked. nil: connected.
    func setOffline(_ message: String?) {
        guard let message else {
            offlineOverlay?.removeFromSuperview()
            offlineOverlay = nil
            return
        }
        if isInCopyMode {
            exitCopyModeSession()
        } else {
            clearCopyModeUI()
        }
        let overlay = offlineOverlay ?? OfflineOverlay()
        overlay.message = message
        if overlay.superview !== self {
            addSubview(overlay, positioned: .above, relativeTo: nil)
            offlineOverlay = overlay
        }
        layoutOverlays()
    }

    /// Input goes nowhere while the pane's host is disconnected.
    var isOffline: Bool { offlineOverlay != nil }

    /// Small transient message at the bottom of the pane, with a button when `action` is given
    /// (its title and what it does).
    func showToast(_ text: String, duration: TimeInterval = 2.5, action: (String, () -> Void)? = nil) {
        toastView?.removeFromSuperview()
        let label = NSTextField(labelWithString: text)
        label.font = NSFont.systemFont(ofSize: 11, weight: .medium)
        let chrome = SessionManager.shared.config.chrome
        label.textColor = chrome.contentPrimary
        label.sizeToFit()
        var button: NSButton?
        if let (title, run) = action {
            let b = ToastButton(title: title, run: run)
            b.font = NSFont.systemFont(ofSize: 11, weight: .semibold)
            b.contentTintColor = chrome.accent
            b.sizeToFit()
            button = b
        }
        let extra = button.map { $0.frame.width + 8 } ?? 0
        let height = max(label.frame.height, button?.frame.height ?? 0) + 8
        let box = NSView(frame: NSRect(x: 0, y: 0, width: label.frame.width + 20 + extra, height: height))
        box.wantsLayer = true
        box.layer?.backgroundColor = chrome.surfaceRaised.withAlphaComponent(0.92).cgColor
        box.layer?.cornerRadius = ChromeRadius.control
        label.frame.origin = NSPoint(x: 10, y: (height - label.frame.height) / 2)
        box.addSubview(label)
        if let button {
            button.frame.origin = NSPoint(x: label.frame.maxX + 8, y: (height - button.frame.height) / 2)
            box.addSubview(button)
        }
        box.alphaValue = 0
        addSubview(box)
        toastView = box
        layoutOverlays()
        NSAnimationContext.runAnimationGroup { ctx in
            ctx.duration = Motion.duration(Motion.fast)
            ctx.timingFunction = Motion.timingFunction
            box.animator().alphaValue = 1
        }
        // An earlier toast's fade and removal, still due, are not this one's.
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(fadeToast), object: nil)
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(removeToast), object: nil)
        perform(#selector(fadeToast), with: nil, afterDelay: duration)
    }

    @objc func fadeToast() {
        NSAnimationContext.runAnimationGroup { ctx in
            ctx.duration = Motion.duration(Motion.fast)
            ctx.timingFunction = Motion.timingFunction
            toastView?.animator().alphaValue = 0
        }
        perform(#selector(removeToast), with: nil, afterDelay: Motion.duration(Motion.fast))
    }

    @objc func removeToast() {
        toastView?.removeFromSuperview()
        toastView = nil
        // A transfer under way comes back with its Cancel once the message is gone.
        if !transfers.isEmpty { refreshTransferToast() }
    }

    /// "Restored" toast for panes that survived a daemon restart / reboot.
    func maybeShowRestoredToast() {
        guard !restoredToastShown, subscribed, let info = SessionManager.shared.panes[pane], info.restored else { return }
        restoredToastShown = true
        showToast("Session restored")
    }
}
