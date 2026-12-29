import AppKit
import Observation
import QuartzCore
import SwiftUI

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
        refusesFirstResponder = true
        target = self
        action = #selector(clicked)
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

    @objc private func clicked() { run() }
}

/// Compact, non-focus-stealing banner shown on restored local panes after daemon restart/reboot.
@MainActor
final class RestoredBannerView: NSView {
    private let label = NSTextField(labelWithString: "Session restored")
    private let actionButton: ToastButton
    private let dismissButton: ToastButton
    private var showAction = false
    private var currentText = "Session restored"

    init(onOpenPicker: @escaping () -> Void, onDismiss: @escaping () -> Void) {
        self.actionButton = ToastButton(title: "Program Resume\u{2026}", run: onOpenPicker)
        self.dismissButton = ToastButton(title: "\u{00D7}", run: onDismiss)
        super.init(frame: .zero)
        wantsLayer = true
        layer?.cornerRadius = ChromeRadius.control
        layer?.borderWidth = 1

        label.font = NSFont.systemFont(ofSize: 11, weight: .medium)
        label.lineBreakMode = .byTruncatingTail
        label.maximumNumberOfLines = 1
        addSubview(label)

        actionButton.font = NSFont.systemFont(ofSize: 11, weight: .semibold)
        actionButton.isHidden = true
        addSubview(actionButton)

        dismissButton.font = NSFont.systemFont(ofSize: 12, weight: .semibold)
        dismissButton.toolTip = "Dismiss"
        dismissButton.setAccessibilityLabel("Dismiss")
        addSubview(dismissButton)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }
    override var acceptsFirstResponder: Bool { false }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func resetCursorRects() {
        if !bounds.isEmpty {
            addCursorRect(bounds, cursor: .arrow)
        }
    }

    func update(text: String, showAction: Bool, chrome: ChromePalette, maxWidth: CGFloat) {
        self.currentText = text
        self.showAction = showAction
        label.stringValue = text
        label.textColor = chrome.contentPrimary
        actionButton.isHidden = !showAction
        actionButton.contentTintColor = chrome.accent
        dismissButton.contentTintColor = chrome.contentSecondary
        layer?.backgroundColor = chrome.surfaceRaised.withAlphaComponent(0.95).cgColor
        layer?.borderColor = chrome.stroke.cgColor
        refit(maxWidth: maxWidth)
    }

    func refit(maxWidth: CGFloat) {
        let clampedMax = max(140, maxWidth)
        let padX: CGFloat = 10
        let padY: CGFloat = 5
        let gap: CGFloat = 8

        dismissButton.sizeToFit()
        let dismissW = max(16, dismissButton.frame.width)
        let dismissH = dismissButton.frame.height

        var actionW: CGFloat = 0
        var actionH: CGFloat = 0
        if showAction {
            actionButton.sizeToFit()
            actionW = actionButton.frame.width
            actionH = actionButton.frame.height
        }

        let buttonsW = dismissW + gap + (showAction ? actionW + gap : 0)
        let maxLabelW = max(40, clampedMax - padX * 2 - buttonsW)
        label.stringValue = currentText
        label.sizeToFit()
        let labelW = min(maxLabelW, label.frame.width)
        let labelH = label.frame.height

        let height = max(labelH, max(actionH, dismissH)) + padY * 2
        let width = min(clampedMax, padX * 2 + labelW + buttonsW)

        frame.size = NSSize(width: width, height: height)
        label.frame = NSRect(x: padX, y: floor((height - labelH) / 2), width: labelW, height: labelH)
        var x = padX + labelW + gap
        if showAction {
            actionButton.frame = NSRect(x: x, y: floor((height - actionH) / 2), width: actionW, height: actionH)
            x += actionW + gap
        }
        dismissButton.frame = NSRect(x: x, y: floor((height - dismissH) / 2), width: dismissW, height: dismissH)
    }

    // Absorb clicks & scrolls so interacting with the banner never leaks to the PTY.
    override func mouseDown(with event: NSEvent) {}
    override func mouseDragged(with event: NSEvent) {}
    override func mouseUp(with event: NSEvent) {}
    override func rightMouseDown(with event: NSEvent) {}
    override func scrollWheel(with event: NSEvent) {}
}

final class DockIntrinsicTrackingHostingView<Content: View>: NSHostingView<Content> {
    var onIntrinsicSizeChanged: (() -> Void)?

    override func invalidateIntrinsicContentSize() {
        super.invalidateIntrinsicContentSize()
        onIntrinsicSizeChanged?()
    }
}

/// Non-resizing AppKit overlay hosting `InlinePermissionDock` at the bottom of `TerminalView`.
/// Absorbs pointer and scroll events so interactions inside the dock never reach the PTY, and
/// never alters `TerminalView.bounds` (no `SIGWINCH`).
@MainActor
final class PermissionDockOverlayView: NSView {
    @MainActor
    @Observable
    final class Model {
        let pane: PaneKey
        var dockState = InlinePermissionDock.DockState()
        var info: PaneInfo?
        var chrome: ChromeColors
        var maxWidth: CGFloat = 560

        init(pane: PaneKey, info: PaneInfo?, chrome: ChromeColors) {
            self.pane = pane
            self.info = info
            self.chrome = chrome
        }
    }

    private struct HostContentView: View {
        @Bindable var model: Model
        @ObservedObject var store = PendingPermissionStore.shared
        let onFocusRequested: (Bool) -> Void

        var body: some View {
            let prompt = store.effectivePrompt(for: model.pane, info: model.info)
            let isWorking = model.info?.alive == true && model.info?.agent?.status == .working
            let supportsActions = store.supportsPermissionActions(model.pane.host)
            let supportsInterrupt = store.supportsAgentInterrupt(model.pane.host)
            let isSubmitting = prompt.map { store.isSubmitting(model.pane, promptId: $0.id) } ?? false
            let isInterrupting = store.isInterrupting(model.pane)
            let errorMessage = store.lastErrors[model.pane]

            InlinePermissionDock(
                prompt: prompt,
                agentName: model.info?.agent?.name,
                agentStatus: model.info?.agent?.status,
                supportsPermissionActions: supportsActions,
                supportsInterrupt: supportsInterrupt,
                showWorkingInterruptPill: true,
                isSubmitting: isSubmitting,
                isInterrupting: isInterrupting,
                errorMessage: errorMessage,
                chrome: model.chrome,
                dockState: $model.dockState,
                onAction: { action in
                    guard let prompt else { return }
                    store.answerPermission(pane: model.pane, promptId: prompt.id, action: action)
                },
                onInterrupt: {
                    store.interruptAgent(pane: model.pane)
                },
                onDismissError: {
                    store.clearError(for: model.pane)
                },
                onFocusRequested: onFocusRequested
            )
            .frame(maxWidth: model.maxWidth, alignment: prompt == nil && isWorking ? .trailing : .center)
        }
    }

    let model: Model
    private let hostingView: DockIntrinsicTrackingHostingView<HostContentView>
    var onFocusRequested: ((Bool) -> Void)?
    var onSizeChanged: (() -> Void)?

    init(pane: PaneKey, info: PaneInfo?, chrome: ChromeColors) {
        let model = Model(pane: pane, info: info, chrome: chrome)
        self.model = model
        var focusCallback: ((Bool) -> Void)?
        let root = HostContentView(model: model, onFocusRequested: { wantsFocus in
            focusCallback?(wantsFocus)
        })
        let hosting = DockIntrinsicTrackingHostingView(rootView: root)
        hosting.sizingOptions = [.intrinsicContentSize]
        hosting.translatesAutoresizingMaskIntoConstraints = true
        self.hostingView = hosting
        super.init(frame: .zero)
        focusCallback = { [weak self] wantsFocus in
            self?.onFocusRequested?(wantsFocus)
        }
        hosting.onIntrinsicSizeChanged = { [weak self] in
            self?.onSizeChanged?()
        }
        wantsLayer = true
        addSubview(hosting)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func layout() {
        super.layout()
        hostingView.frame = bounds
    }

    override func resetCursorRects() {
        if !bounds.isEmpty {
            addCursorRect(bounds, cursor: .arrow)
        }
    }

    func refit(maxWidth: CGFloat, maxHeight: CGFloat) -> NSSize {
        let clampedMaxWidth = max(120, maxWidth)
        if abs(model.maxWidth - clampedMaxWidth) > 0.5 {
            model.maxWidth = clampedMaxWidth
        }
        hostingView.frame = NSRect(x: 0, y: 0, width: clampedMaxWidth, height: max(40, maxHeight))
        hostingView.layoutSubtreeIfNeeded()
        let fit = hostingView.fittingSize
        let width = min(clampedMaxWidth, max(0, ceil(fit.width)))
        let height = min(max(40, maxHeight), max(0, ceil(fit.height)))
        return NSSize(width: width, height: height)
    }

    // Absorb all pointer & scroll events so clicks/scrolls in the dock never reach `TerminalView`/PTY.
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
}

extension TerminalView {
    // MARK: Overlays

    static func currentChromeColors() -> ChromeColors {
        let t = SessionManager.shared.config.theme
        return ChromeColors(
            background: t.background,
            foreground: t.foreground,
            cursor: t.cursor,
            palette: t.palette,
            isDark: t.isDark,
            p3: themeColorsAreDisplayP3
        )
    }

    private func hidePermissionDockOverlay(info: PaneInfo?) {
        guard let overlay = permissionDockOverlay else { return }
        if overlay.model.info != nil || info != nil {
            overlay.model.info = info
        }
        let heldFocus = (window?.firstResponder as? NSView)?.isDescendant(of: overlay) == true
        overlay.isHidden = true
        if heldFocus {
            restoreFocusAfterPermissionDockInput()
        }
    }

    func updatePermissionDockOverlay() {
        let info = SessionManager.shared.panes[pane]
        guard !isDetached, !isOffline, !isHiddenOrHasHiddenAncestor else {
            hidePermissionDockOverlay(info: (isDetached || isOffline) ? nil : info)
            layoutOverlays()
            return
        }
        let store = PendingPermissionStore.shared
        let prompt = store.effectivePrompt(for: pane, info: info)
        let isWorkingPill = prompt == nil
            && info?.alive == true
            && info?.agent?.status == .working
            && store.supportsAgentInterrupt(pane.host)
        guard prompt != nil || isWorkingPill else {
            hidePermissionDockOverlay(info: info)
            layoutOverlays()
            return
        }

        let overlay = permissionDockOverlay ?? {
            let v = PermissionDockOverlayView(pane: pane, info: info, chrome: Self.currentChromeColors())
            v.onSizeChanged = { [weak self] in
                DispatchQueue.main.async {
                    MainActor.assumeIsolated { self?.layoutOverlays() }
                }
            }
            v.onFocusRequested = { [weak self] wantsFocus in
                guard let self else { return }
                if !wantsFocus {
                    self.restoreFocusAfterPermissionDockInput()
                }
            }
            addSubview(v, positioned: .above, relativeTo: nil)
            permissionDockOverlay = v
            return v
        }()
        overlay.model.info = info
        let nextChrome = Self.currentChromeColors()
        if overlay.model.chrome != nextChrome {
            overlay.model.chrome = nextChrome
        }
        overlay.isHidden = false
        layoutOverlays()
    }

    func restoreFocusAfterPermissionDockInput() {
        guard !isDetached, window != nil else { return }
        if let container {
            container.focus(pane)
        } else if !isHiddenOrHasHiddenAncestor {
            window?.makeFirstResponder(self)
        }
    }

    func layoutOverlays() {
        let wasStickyEffectivelyVisible = isStickyCommandHeaderEffectivelyVisible
        progressBar?.frame = NSRect(x: 0, y: 0, width: bounds.width, height: ProgressBarView.height)
        let hasProgress = progressBar != nil && progressBar?.isHidden == false
        if let sticky = stickyCommandHeader, !sticky.isHidden {
            let topY: CGFloat = hasProgress ? ProgressBarView.height : 0
            var nextTrailingInset: CGFloat = 8
            var collapsedByFindBar = false
            if let container, let bar = container.findBar, !bar.isHidden {
                let barInSelf = convert(bar.frame, from: container)
                if barInSelf.minY < topY + StickyCommandHeaderView.height
                    && barInSelf.maxY > topY
                    && barInSelf.maxX > 0
                    && barInSelf.minX < bounds.width {
                    let candidateInset = max(8, bounds.width - barInSelf.minX + 8)
                    if barInSelf.minX < 180 || bounds.width - candidateInset < 180 {
                        collapsedByFindBar = true
                    } else {
                        nextTrailingInset = candidateInset
                    }
                }
            }
            if bounds.width >= 180,
               bounds.height >= StickyCommandHeaderView.height + 16,
               !collapsedByFindBar {
                sticky.trailingInset = nextTrailingInset
                sticky.frame = NSRect(x: 0, y: topY, width: bounds.width, height: StickyCommandHeaderView.height)
            } else {
                sticky.frame = .zero
            }
        }
        if let badge = lockBadge {
            let stickyVisible = isStickyCommandHeaderEffectivelyVisible
            let badgeY: CGFloat = stickyVisible
                ? stickyCommandHeader!.frame.maxY + 6
                : (hasProgress ? ProgressBarView.height + 6 : 6)
            badge.frame = NSRect(x: bounds.width - 26, y: badgeY, width: 18, height: 18)
        }
        offlineOverlay?.frame = bounds
        var bottomY = bounds.height - 10
        if let dock = permissionDockOverlay, !dock.isHidden {
            let maxWidth = min(560, max(160, bounds.width - 24))
            let maxHeight = max(80, bounds.height - 24)
            let size = dock.refit(maxWidth: maxWidth, maxHeight: maxHeight)
            if size.width > 0 && size.height > 0 {
                let info = dock.model.info
                let hasPrompt = PendingPermissionStore.shared.effectivePrompt(for: pane, info: info) != nil
                let originX: CGFloat
                if hasPrompt {
                    originX = max(12, floor((bounds.width - size.width) / 2))
                } else {
                    originX = max(12, bounds.width - size.width - 12)
                }
                dock.frame = NSRect(x: originX, y: bottomY - size.height, width: size.width, height: size.height)
                bottomY -= size.height + 6
            }
        }
        if let banner = restoredBannerView, !banner.isHidden {
            banner.refit(maxWidth: max(140, bounds.width - 24))
            let size = banner.frame.size
            banner.setFrameOrigin(NSPoint(x: max(10, floor((bounds.width - size.width) / 2)), y: bottomY - size.height))
            bottomY -= size.height + 6
        }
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
        if wasStickyEffectivelyVisible != isStickyCommandHeaderEffectivelyVisible {
            updateLinkState()
        }
        layoutFlowCardOverlays()
    }

    func refreshCommandBlocks(force: Bool = false) {
        let altScreen = (renderer.snapshot.info.modes & TermMode.altScreen) != 0
        if isDetached || isOffline || altScreen || !renderer.snapshot.valid {
            let hadState = !commandBlocks.isEmpty || hoveredBlockId != nil || lastCommandBlocksFetchKey != nil
            commandBlocks = []
            hoveredBlockId = nil
            lastCommandBlocksFetchKey = nil
            lastRunningStickyRefreshTime = 0
            runningStickyDeferredUntil = 0
            if hadState || stickyCommandHeader?.isHidden == false {
                updateStickyCommandHeader()
            } else {
                updateLinkState()
            }
            return
        }
        let nextKey = CommandBlockRefreshKey(
            paneKey: pane,
            snapshotValid: renderer.snapshot.valid,
            blocksGeneration: renderer.snapshot.info.blocks_generation,
            displayOffset: renderer.snapshot.info.display_offset,
            altScreen: altScreen
        )
        let now = commandBlocksNowProviderForTesting?() ?? CACurrentMediaTime()
        let keyChanged = CommandBlockRefreshKey.shouldFetch(
            lastKey: lastCommandBlocksFetchKey,
            nextKey: nextKey,
            force: force
        )
        var didFetch = keyChanged
        if !didFetch,
           isStickyCommandHeaderEffectivelyVisible,
           stickyCommandHeader?.currentBlock?.phase == .running,
           now - lastRunningStickyRefreshTime >= 1.0,
           now >= runningStickyDeferredUntil {
            didFetch = true
        }
        if didFetch {
            let fetchResult: Core.CommandBlocksFetchResult
            if let syncFetcher = commandBlocksSyncFetcherForTesting {
                fetchResult = syncFetcher(
                    pane,
                    renderer.snapshot.info.blocks_generation,
                    keyChanged
                )
            } else if let resultFetcher = commandBlocksResultFetcherForTesting {
                fetchResult = resultFetcher(pane)
            } else if let fetcher = commandBlocksFetcherForTesting {
                fetchResult = .blocks(fetcher(pane))
            } else {
                fetchResult = Core.shared.commandBlocksResult(
                    pane,
                    expectedBlocksGeneration: renderer.snapshot.info.blocks_generation,
                    allowCachedSnapshot: keyChanged
                )
            }
            switch fetchResult {
            case .blocks(let blocks):
                commandBlocks = blocks
                lastCommandBlocksFetchKey = nextKey
                lastRunningStickyRefreshTime = now
                runningStickyDeferredUntil = 0
            case .deferred:
                runningStickyDeferredUntil = now + 0.05
                didFetch = false
                updateLinkState()
            }
        }
        if isInCopyMode {
            hoveredBlockId = nil
        } else if let hovered = hoveredBlockId, !commandBlocks.contains(where: { $0.id == hovered }) {
            hoveredBlockId = nil
        }
        if didFetch {
            updateStickyCommandHeader()
        }
    }

    func updateStickyCommandHeader() {
        let altScreen = (renderer.snapshot.info.modes & TermMode.altScreen) != 0
        let mode = SessionManager.shared.config.commandBlocksStickyHeader
        guard !isDetached, !isOffline, !isHiddenOrHasHiddenAncestor, !isInCopyMode,
              let stickyBlock = CommandBlockUIState.stickyBlock(
                  in: commandBlocks,
                  altScreen: altScreen,
                  displayOffset: renderer.snapshot.info.display_offset,
                  copyModeActive: isInCopyMode,
                  mode: mode
              )
        else {
            let wasVisible = stickyCommandHeader?.isHidden == false
            stickyCommandHeader?.dismissLensPopover()
            stickyCommandHeader?.isHidden = true
            if wasVisible {
                layoutOverlays()
            }
            updateLinkState()
            return
        }

        let header = stickyCommandHeader ?? {
            let v = StickyCommandHeaderView(frame: .zero)
            v.onJumpToTop = { [weak self] block in
                guard let self else { return }
                self.commandBlockActionRouter.jumpToTop(
                    pane: self.pane,
                    block: block,
                    displayOffset: self.renderer.snapshot.info.display_offset
                )
            }
            v.onToggleFold = { [weak self] block in
                guard let self else { return }
                _ = self.commandBlockActionRouter.toggleFold(pane: self.pane, blockId: block.id, in: self)
            }
            v.onCopyOutput = { [weak self] block in
                guard let self else { return }
                _ = self.commandBlockActionRouter.copyOutput(pane: self.pane, block: block, in: self)
            }
            v.onPinOutput = { [weak self] block in
                guard let self else { return }
                _ = self.commandBlockActionRouter.pinOutput(pane: self.pane, block: block, in: self)
            }
            v.onSendToAgent = { [weak self] block in
                guard let self else { return }
                self.sendFailureToAgent(for: block, anchorView: self.stickyCommandHeader)
            }
            v.onToggleLens = { [weak self, weak v] block, lens, anchor in
                guard let self, let v else { return }
                let chrome = SessionManager.shared.config.chrome
                v.toggleLensPopover(for: block, lens: lens, relativeTo: anchor, chrome: chrome) { [weak self] in
                    guard let self else { return }
                    _ = self.commandBlockActionRouter.copyOutput(pane: self.pane, block: block, in: self)
                }
            }
            if let relative = offlineOverlay ?? permissionDockOverlay ?? toastView {
                addSubview(v, positioned: .below, relativeTo: relative)
            } else {
                addSubview(v)
            }
            stickyCommandHeader = v
            return v
        }()
        let activeLens = stickyBlock.daemonId.flatMap { Extensions.shared.lensView(for: self.pane, blockId: $0) }
        header.update(
            block: stickyBlock,
            chrome: SessionManager.shared.config.chrome,
            lens: activeLens,
            showingLens: header.showingLens && header.currentBlock?.id == stickyBlock.id
        )
        header.isHidden = false
        layoutOverlays()
        updateLinkState()
    }

    func updateCopyModeOverlay() {
        defer { updateStickyCommandHeader() }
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
            layoutOverlays()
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
            let wasOffline = offlineOverlay != nil
            offlineOverlay?.removeFromSuperview()
            offlineOverlay = nil
            updatePermissionDockOverlay()
            updateStickyCommandHeader()
            if wasOffline, subscribed, !isDetached {
                Extensions.shared.fetchLenses(for: pane)
            }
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
        updatePermissionDockOverlay()
        updateStickyCommandHeader()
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

    private func hideRestoredBanner() {
        guard let banner = restoredBannerView, !banner.isHidden else { return }
        banner.isHidden = true
        layoutOverlays()
    }

    private func updateRestoredBanner(text: String, showAction: Bool) {
        let banner = restoredBannerView ?? {
            let targetPane = pane
            let v = RestoredBannerView(
                onOpenPicker: {
                    SessionManager.shared.showProgramResumePicker(forPane: targetPane)
                },
                onDismiss: { [weak self] in
                    PostRebootResumeBannerStore.shared.state.dismiss(pane: targetPane)
                    self?.hideRestoredBanner()
                }
            )
            addSubview(v, positioned: .above, relativeTo: nil)
            restoredBannerView = v
            return v
        }()
        banner.isHidden = false
        banner.update(
            text: text,
            showAction: showAction,
            chrome: SessionManager.shared.config.chrome,
            maxWidth: max(140, bounds.width - 24)
        )
        layoutOverlays()
    }

    /// "Restored" banner/toast for panes that survived a daemon restart / reboot.
    func maybeShowRestoredToast() {
        guard !isDetached, subscribed, let info = SessionManager.shared.panes[pane], info.restored else {
            hideRestoredBanner()
            return
        }
        if pane.host != localHost {
            guard !restoredToastShown else { return }
            restoredToastShown = true
            showToast("Session restored")
            return
        }
        let store = PostRebootResumeBannerStore.shared
        guard store.state.shouldShowBanner(for: pane, info: info) else {
            hideRestoredBanner()
            return
        }
        restoredToastShown = true
        let supportsV2 = Core.shared.supportsProgramResumeV2(host: pane.host)
        updateRestoredBanner(
            text: store.state.bannerText(for: pane),
            showAction: supportsV2 && !store.state.records(for: pane).isEmpty
        )
        if supportsV2, store.beginFetch(pane) {
            let targetPane = pane
            Core.shared.resumeRecordsV2Async(pane: targetPane) { [weak self] paneList in
                let records = paneList?.first(where: { $0.pane == targetPane })?.records
                store.finishFetch(pane: targetPane, records: records)
                guard let self, !self.isDetached else { return }
                let currentInfo = SessionManager.shared.panes[targetPane]
                guard store.state.shouldShowBanner(for: targetPane, info: currentInfo) else {
                    self.hideRestoredBanner()
                    return
                }
                self.updateRestoredBanner(
                    text: store.state.bannerText(for: targetPane),
                    showAction: Core.shared.supportsProgramResumeV2(host: targetPane.host)
                        && !store.state.records(for: targetPane).isEmpty
                )
            }
        }
    }
}
