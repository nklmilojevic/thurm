import AppKit

@MainActor
extension AgentStatus {
    /// The status dot's color (sidebar rows, pane headers, tabs).
    var color: NSColor {
        let chrome = SessionManager.shared.config.chrome
        switch self {
        case .working: return chrome.info
        case .needsInput: return chrome.warning
        case .done: return chrome.success
        case .error: return chrome.danger
        case .idle: return chrome.contentTertiary
        }
    }
}

/// The strip above a split pane (`window.pane_headers`): what runs in it, and buttons to split,
/// float, zoom or close it. Clicking it focuses the pane; double-clicking zooms it. On a floating
/// pane it is always shown, and dragging it moves the pane.
@MainActor
final class PaneHeader: NSView {
    nonisolated static let height: CGFloat = 30

    let surface: SurfaceKey
    var pane: PaneKey? { surface.paneKey }
    weak var content: TabContentView?

    private let dragHandle = PaneDragHandle()
    private let icon = NSImageView()
    private let dot = NSView()
    private let title = NSTextField(labelWithString: "")
    private let statusLabel = NSTextField(labelWithString: "")
    private let copyBadgeContainer = NSView()
    private let copyBadgeLabel = NSTextField(labelWithString: "")
    private let todoButton = HeaderBadgeButton(labelCompressionResistance: .defaultLow + 2)
    private let diffButton = HeaderBadgeButton(labelCompressionResistance: .defaultLow)
    private let uploadsButton = HeaderBadgeButton(labelCompressionResistance: .defaultHigh)
    private let uploadsPopover = PaneUploadsPopover()
    private let pluginBadgeStack = PluginBadgeStripView(
        pillHeight: HeaderBadgeButton.backdropHeight,
        fontSize: HeaderBadgeButton.labelFontSize,
        maxPillWidth: 112,
        spacing: 4,
        style: .header
    )
    private let badgeStack = NSStackView()
    var widgetStore: PluginWidgetStore = Extensions.shared.widgets
    var uploadStore: PaneUploadStore = .shared {
        didSet {
            if oldValue !== uploadStore {
                observeUploadStore()
                updateUploadsBadge()
            }
        }
    }
    private nonisolated(unsafe) var uploadStoreObserver: NSObjectProtocol?
    private let buttons = NSStackView()
    private var chatButton: HeaderButton?
    private var moreButton: HeaderButton?
    private var splitButtons: [NSButton] = []
    private var floatButton: NSButton?
    private var minimizeButton: NSButton?
    private var focused = false
    private var hasDiffStats = false
    private var hasPluginBadges = false
    private var iconKind: PaneIcon?
    private var baseLeadingInset: CGFloat = PaneHeader.leading
    private var headerHovered = false
    private lazy var dragHandleLeading = dragHandle.leadingAnchor.constraint(
        equalTo: leadingAnchor,
        constant: max(2, Self.leading - 2)
    )
    private lazy var iconLeading = icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: Self.leading)
    private lazy var pluginBadgeMaxWidth = pluginBadgeStack.widthAnchor.constraint(lessThanOrEqualToConstant: 400)
    static let minDiffBadgeHeaderWidth: CGFloat = 320
    static let minPluginBadgeWidth: CGFloat = 56
    static let dragHandleWidth: CGFloat = 18
    static let dragHandleAdvance: CGFloat = 18

    struct ProgramBackground: Equatable {
        let rgb: UInt32
        let color: NSColor
    }

    /// Top-edge program background tint when `window.program_header_color` is active.
    var programBackground: ProgramBackground? = nil
    /// Hover-reveal overlay header (`window.pane_headers = "hover"`): paints its own opaque/tinted surface over the terminal grid.
    var isHoverOverlay = false {
        didSet {
            if isHoverOverlay != oldValue {
                syncDragHandleVisibility()
            }
        }
    }

    static let leading: CGFloat = 10

    var leadingInset: CGFloat {
        get { baseLeadingInset }
        set {
            guard baseLeadingInset != newValue else { return }
            baseLeadingInset = newValue
            updateLeadingLayout()
        }
    }

    private var canDragPane: Bool { content?.canDragSplitSurface(surface) == true }
    private var isDragHandleVisible: Bool { !dragHandle.isHidden }

    convenience init(pane: PaneKey) {
        self.init(surface: .pane(pane))
    }

    init(surface: SurfaceKey) {
        self.surface = surface
        super.init(frame: .zero)
        icon.imageScaling = .scaleProportionallyDown
        icon.setContentCompressionResistancePriority(.required, for: .horizontal)
        dot.wantsLayer = true
        dot.layer?.cornerRadius = 3
        title.font = .systemFont(ofSize: 13, weight: .semibold)
        title.lineBreakMode = .byTruncatingTail
        title.maximumNumberOfLines = 1
        title.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        statusLabel.font = .systemFont(ofSize: 11, weight: .regular)
        statusLabel.lineBreakMode = .byTruncatingTail
        statusLabel.maximumNumberOfLines = 1
        statusLabel.setContentCompressionResistancePriority(.fittingSizeCompression, for: .horizontal)
        statusLabel.setContentHuggingPriority(.defaultHigh, for: .horizontal)
        statusLabel.isHidden = true
        todoButton.target = self
        todoButton.action = #selector(toggleTodo)
        todoButton.isHidden = true
        diffButton.target = self
        diffButton.action = #selector(toggleDiff)
        diffButton.isHidden = true
        uploadsButton.target = self
        uploadsButton.action = #selector(toggleUploads)
        uploadsButton.isHidden = true
        copyBadgeContainer.wantsLayer = true
        copyBadgeContainer.layer?.cornerRadius = 9
        copyBadgeContainer.layer?.borderWidth = 0.5
        copyBadgeContainer.setContentHuggingPriority(.required, for: .horizontal)
        copyBadgeContainer.setContentCompressionResistancePriority(.required, for: .horizontal)
        copyBadgeContainer.isHidden = true
        copyBadgeLabel.font = .monospacedSystemFont(ofSize: 10, weight: .bold)
        copyBadgeLabel.lineBreakMode = .byTruncatingTail
        copyBadgeLabel.maximumNumberOfLines = 1
        copyBadgeLabel.setContentHuggingPriority(.required, for: .horizontal)
        copyBadgeLabel.setContentCompressionResistancePriority(.required, for: .horizontal)
        copyBadgeLabel.translatesAutoresizingMaskIntoConstraints = false
        copyBadgeContainer.addSubview(copyBadgeLabel)
        NSLayoutConstraint.activate([
            copyBadgeLabel.leadingAnchor.constraint(equalTo: copyBadgeContainer.leadingAnchor, constant: 7),
            copyBadgeLabel.trailingAnchor.constraint(equalTo: copyBadgeContainer.trailingAnchor, constant: -7),
            copyBadgeLabel.centerYAnchor.constraint(equalTo: copyBadgeContainer.centerYAnchor),
            copyBadgeContainer.heightAnchor.constraint(equalToConstant: 19),
        ])
        badgeStack.orientation = .horizontal
        badgeStack.spacing = 6
        badgeStack.alignment = .centerY
        badgeStack.clipsToBounds = true
        badgeStack.setContentHuggingPriority(.required, for: .horizontal)
        badgeStack.setContentCompressionResistancePriority(.defaultLow + 1, for: .horizontal)
        badgeStack.addArrangedSubview(pluginBadgeStack)
        badgeStack.addArrangedSubview(copyBadgeContainer)
        badgeStack.addArrangedSubview(diffButton)
        badgeStack.addArrangedSubview(todoButton)
        badgeStack.addArrangedSubview(uploadsButton)
        buttons.orientation = .horizontal
        buttons.spacing = 0
        buttons.setContentCompressionResistancePriority(.required, for: .horizontal)
        for (symbol, label, action) in [
            ("bubble.left.and.text.bubble.right", "Show Agent Chat", #selector(toggleChat)),
            ("rectangle.split.2x1", "Split Right", #selector(splitRight)),
            ("rectangle.split.1x2", "Split Down", #selector(splitDown)),
            ("minus", "Minimize Floating Pane", #selector(minimize)),
            ("pip.exit", "Float Pane", #selector(toggleFloat)),
            ("arrow.up.left.and.arrow.down.right", "Zoom", #selector(zoom)),
            ("ellipsis", "More Actions", #selector(showMoreMenu)),
            ("xmark", "Close Pane", #selector(close)),
        ] {
            let b = HeaderButton(image: NSImage(systemSymbolName: symbol, accessibilityDescription: label)!,
                                 target: self, action: action)
            b.isBordered = false
            b.symbolConfiguration = .init(pointSize: 12, weight: .regular)
            b.toolTip = label
            // The whole header-high cell takes the click, not just the glyph.
            b.widthAnchor.constraint(equalToConstant: 26).isActive = true
            b.heightAnchor.constraint(equalToConstant: Self.height).isActive = true
            buttons.addArrangedSubview(b)
            if action == #selector(toggleChat) {
                b.isHidden = true
                chatButton = b
            }
            if action == #selector(showMoreMenu) { moreButton = b }
            if action == #selector(splitRight) || action == #selector(splitDown) { splitButtons.append(b) }
            if action == #selector(toggleFloat) { floatButton = b }
            if action == #selector(minimize) { minimizeButton = b }
        }
        dragHandle.isHidden = true
        dragHandle.onStateChange = { [weak self] in
            self?.syncDragHandleVisibility()
        }
        dragHandle.onDragStart = { [weak self] event in
            guard let self, let content = self.content else { return }
            content.focusSurface(self.surface)
            content.trackPaneDragSurface(self.surface, from: event, allowTabEdges: false)
        }
        dragHandle.onDragEnd = { [weak self] in
            self?.syncHoverWithCurrentPointer()
        }
        for v in [dragHandle, icon, dot, title, statusLabel, badgeStack, buttons] as [NSView] {
            v.translatesAutoresizingMaskIntoConstraints = false
            addSubview(v)
        }
        let minTitleWidth = title.widthAnchor.constraint(greaterThanOrEqualToConstant: 48)
        minTitleWidth.priority = .defaultHigh
        NSLayoutConstraint.activate([
            dragHandleLeading,
            dragHandle.centerYAnchor.constraint(equalTo: centerYAnchor),
            dragHandle.widthAnchor.constraint(equalToConstant: Self.dragHandleWidth),
            dragHandle.heightAnchor.constraint(equalToConstant: Self.height),
            iconLeading,
            icon.centerYAnchor.constraint(equalTo: centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: 15),
            icon.heightAnchor.constraint(equalToConstant: 15),
            dot.widthAnchor.constraint(equalToConstant: 6),
            dot.heightAnchor.constraint(equalToConstant: 6),
            dot.trailingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 2),
            dot.bottomAnchor.constraint(equalTo: icon.bottomAnchor, constant: 1),
            title.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 7),
            title.centerYAnchor.constraint(equalTo: centerYAnchor),
            minTitleWidth,
            statusLabel.leadingAnchor.constraint(equalTo: title.trailingAnchor, constant: 8),
            statusLabel.centerYAnchor.constraint(equalTo: centerYAnchor),
            statusLabel.trailingAnchor.constraint(lessThanOrEqualTo: badgeStack.leadingAnchor, constant: -6),
            title.trailingAnchor.constraint(lessThanOrEqualTo: badgeStack.leadingAnchor, constant: -6),
            badgeStack.trailingAnchor.constraint(equalTo: buttons.leadingAnchor, constant: -6),
            badgeStack.centerYAnchor.constraint(equalTo: centerYAnchor),
            pluginBadgeMaxWidth,
            buttons.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -6),
            buttons.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeInActiveApp, .inVisibleRect],
                                       owner: self))
        observeUploadStore()
        update(focused: false)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    deinit {
        if let uploadStoreObserver {
            NotificationCenter.default.removeObserver(uploadStoreObserver)
        }
    }

    private func observeUploadStore() {
        if let uploadStoreObserver {
            NotificationCenter.default.removeObserver(uploadStoreObserver)
            self.uploadStoreObserver = nil
        }
        guard case .pane(let myPane) = surface else { return }
        uploadStoreObserver = NotificationCenter.default.addObserver(
            forName: PaneUploadStore.didChangeNotification,
            object: uploadStore,
            queue: .main
        ) { [weak self] note in
            let changedPane = note.userInfo?[PaneUploadStore.paneUserInfoKey] as? PaneKey
            MainActor.assumeIsolated {
                guard let self else { return }
                if changedPane == nil || changedPane == myPane {
                    self.updateUploadsBadge()
                }
            }
        }
    }

    /// Updates only this pane header's uploads badge without refreshing sibling headers or backdrop.
    private func updateUploadsBadge() {
        guard case .pane(let pane) = surface else { return }
        let cfg = SessionManager.shared.config
        let labelFont = NSFont.monospacedDigitSystemFont(ofSize: HeaderBadgeButton.labelFontSize, weight: .medium)
        let wasHidden = uploadsButton.isHidden
        if let uploads = uploadStore.summary(for: pane) {
            let accent = cfg.chrome.accent
            let restTint = accent.withAlphaComponent(focused ? 0.92 : 0.72)
            let hoverTint = accent.withAlphaComponent(1.0)
            let text = uploads.badgeText
            uploadsButton.configure(HeaderBadgeButton.Style(
                symbolName: "arrow.up.circle.fill",
                accessibilityDescription: "Uploads",
                normalIconTint: restTint,
                hoverIconTint: hoverTint,
                normalText: NSAttributedString(
                    string: text,
                    attributes: [.font: labelFont, .foregroundColor: restTint]
                ),
                hoverText: NSAttributedString(
                    string: text,
                    attributes: [.font: labelFont, .foregroundColor: hoverTint]
                ),
                hoverFill: accent.withAlphaComponent(0.14)
            ))
            uploadsButton.toolTip = uploads.toolTipText
            uploadsButton.setAccessibilityLabel(uploads.accessibilityLabelText)
            if uploadsButton.isHidden {
                uploadsButton.isHidden = false
            }
            uploadsPopover.applyThemeIfOpen()
        } else {
            if !uploadsButton.isHidden {
                uploadsButton.isHidden = true
            }
            uploadsPopover.close()
        }
        if uploadsButton.isHidden != wasHidden {
            updatePluginBadgeBudget()
        }
    }

    override var isFlipped: Bool { true }

    override func mouseEntered(with event: NSEvent) {
        setHeaderHovered(true)
    }

    override func mouseExited(with event: NSEvent) {
        setHeaderHovered(false)
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window == nil {
            setHeaderHovered(false)
            uploadsPopover.close()
        }
    }

    override var isHidden: Bool {
        didSet {
            if isHidden {
                if headerHovered { setHeaderHovered(false) }
                uploadsPopover.close()
            }
        }
    }

    private func setHeaderHovered(_ hovering: Bool) {
        guard headerHovered != hovering else { return }
        headerHovered = hovering
        syncDragHandleVisibility()
    }

    private func syncDragHandleVisibility() {
        let shouldShow = canDragPane && (headerHovered || isHoverOverlay || dragHandle.isDragging)
        let revealed = dragHandle.isHidden && shouldShow
        if dragHandle.isHidden == shouldShow {
            dragHandle.isHidden = !shouldShow
        }
        updateLeadingLayout()
        if revealed, let window, window.isVisible {
            let local = convert(window.mouseLocationOutsideOfEventStream, from: nil)
            let handleRect = CGRect(x: max(2, baseLeadingInset - 2), y: 0, width: Self.dragHandleWidth, height: bounds.height)
            if handleRect.contains(local) {
                dragHandle.setHoveredIfIdle()
            }
        }
    }

    private func updateLeadingLayout() {
        let handleLead = max(2, baseLeadingInset - 2)
        let iconLead = baseLeadingInset + (isDragHandleVisible ? Self.dragHandleAdvance : 0)
        var changed = false
        if dragHandleLeading.constant != handleLead {
            dragHandleLeading.constant = handleLead
            changed = true
        }
        if iconLeading.constant != iconLead {
            iconLeading.constant = iconLead
            changed = true
        }
        if changed {
            needsLayout = true
        }
    }

    private func syncHoverWithCurrentPointer() {
        guard !isHidden, let window, window.isVisible else {
            setHeaderHovered(false)
            return
        }
        let local = convert(window.mouseLocationOutsideOfEventStream, from: nil)
        setHeaderHovered(bounds.contains(local))
    }

    private func updateDragHandle(fg: NSColor) {
        dragHandle.tint = fg.withAlphaComponent(0.45)
        dragHandle.hoverTint = fg.withAlphaComponent(0.9)
        dragHandle.hoverFill = fg.withAlphaComponent(0.1)
        syncDragHandleVisibility()
    }

    private func appendDragTooltip(floats: Bool) {
        if floats {
            toolTip = (toolTip ?? "") + "\nDrag the header, or hold Command + Option and drag inside the pane, to move it."
        } else if canDragPane {
            toolTip = (toolTip ?? "") + "\nDrag the handle, or hold Command + Option and drag inside the pane, to move or swap it."
        }
    }

    override func layout() {
        let shouldHideDiff = !(hasDiffStats && bounds.width >= Self.minDiffBadgeHeaderWidth)
        if diffButton.isHidden != shouldHideDiff {
            diffButton.isHidden = shouldHideDiff
        }
        updatePluginBadgeBudget()
        super.layout()
        if pluginBadgeStack.isHidden {
            pluginBadgeStack.frame = .zero
        }
    }

    private func updatePluginBadgeBudget() {
        guard hasPluginBadges else {
            if !pluginBadgeStack.isHidden {
                pluginBadgeStack.isHidden = true
            }
            return
        }
        guard bounds.width > 0 else {
            if !pluginBadgeStack.isHidden {
                pluginBadgeStack.isHidden = true
            }
            return
        }

        let visibleButtonCount = buttons.arrangedSubviews.reduce(0) { $0 + ($1.isHidden ? 0 : 1) }
        let buttonsWidth = CGFloat(visibleButtonCount) * 26
        let minTitleReserve = max(48, min(ceil(title.intrinsicContentSize.width), 72))
        let leftUsed = baseLeadingInset + (isDragHandleVisible ? Self.dragHandleAdvance : 0) + 15 + 7 + minTitleReserve + 6
        let rightUsed = buttonsWidth + 6 + (visibleButtonCount > 0 ? 6 : 0)

        let siblingBadges = [copyBadgeContainer, diffButton, todoButton, uploadsButton].filter { !$0.isHidden }
        let siblingWidth = siblingBadges.reduce(CGFloat(0)) { $0 + $1.fittingSize.width }
            + CGFloat(siblingBadges.count) * badgeStack.spacing

        let available = max(0, floor(bounds.width - leftUsed - rightUsed - siblingWidth))
        let fitSize = pluginBadgeStack.fitWithin(maxWidth: available, minTruncatedWidth: Self.minPluginBadgeWidth)
        if fitSize.width > 0 {
            pluginBadgeMaxWidth.constant = available
            if pluginBadgeStack.isHidden {
                pluginBadgeStack.isHidden = false
            }
        } else if !pluginBadgeStack.isHidden {
            pluginBadgeStack.isHidden = true
        }
    }

    var isDiffBadgeVisibleForTesting: Bool {
        !diffButton.isHidden
    }

    func clickDiffBadgeForTesting() {
        toggleDiff()
    }

    var isTodoBadgeVisibleForTesting: Bool {
        !todoButton.isHidden
    }

    func clickTodoBadgeForTesting() {
        toggleTodo()
    }

    var isUploadsBadgeVisibleForTesting: Bool {
        !uploadsButton.isHidden
    }

    var uploadsBadgeTextForTesting: String? {
        uploadsButton.isHidden ? nil : uploadsButton.textForTesting
    }

    var uploadsBadgeToolTipForTesting: String? {
        uploadsButton.toolTip
    }

    var uploadsBadgeAccessibilityLabelForTesting: String? {
        uploadsButton.accessibilityLabel()
    }

    func clickUploadsBadgeForTesting() {
        toggleUploads()
    }

    var uploadsPopoverForTesting: NSPopover? {
        uploadsPopover.popoverForTesting
    }

    var uploadsPopoverControllerForTesting: PaneUploadsViewController? {
        uploadsPopover.controllerForTesting
    }

    var todoBadgeTextForTesting: String? {
        todoButton.isHidden ? nil : todoButton.textForTesting
    }

    var diffBadgeTextForTesting: String? {
        diffButton.isHidden ? nil : diffButton.textForTesting
    }

    var todoBadgeAttributedTextForTesting: NSAttributedString? {
        todoButton.isHidden ? nil : todoButton.attributedTextForTesting
    }

    var diffBadgeAttributedTextForTesting: NSAttributedString? {
        diffButton.isHidden ? nil : diffButton.attributedTextForTesting
    }

    var todoBadgeToolTipForTesting: String? {
        todoButton.toolTip
    }

    var diffBadgeToolTipForTesting: String? {
        diffButton.toolTip
    }

    var todoBadgeAccessibilityLabelForTesting: String? {
        todoButton.accessibilityLabel()
    }

    var diffBadgeAccessibilityLabelForTesting: String? {
        diffButton.accessibilityLabel()
    }

    func setTodoBadgeHoveringForTesting(_ hovering: Bool) {
        todoButton.setHoveringForTesting(hovering)
    }

    func setDiffBadgeHoveringForTesting(_ hovering: Bool) {
        diffButton.setHoveringForTesting(hovering)
    }

    var todoBadgeBackdropLayerForTesting: CALayer {
        todoButton.backdropLayerForTesting
    }

    var diffBadgeBackdropLayerForTesting: CALayer {
        diffButton.backdropLayerForTesting
    }

    var todoBadgeViewForTesting: NSView {
        todoButton
    }

    var diffBadgeViewForTesting: NSView {
        diffButton
    }

    var todoBadgeInsetsForTesting: (leading: CGFloat, iconLabelGap: CGFloat, trailing: CGFloat)? {
        todoButton.isHidden ? nil : todoButton.insetsForTesting
    }

    var diffBadgeInsetsForTesting: (leading: CGFloat, iconLabelGap: CGFloat, trailing: CGFloat)? {
        diffButton.isHidden ? nil : diffButton.insetsForTesting
    }

    var todoBadgeLabelFontForTesting: NSFont? {
        todoButton.fontForTesting
    }

    var diffBadgeLabelFontForTesting: NSFont? {
        diffButton.fontForTesting
    }

    var todoBadgeSymbolNameForTesting: String? {
        todoButton.symbolNameForTesting
    }

    var todoBadgeIconTintForTesting: NSColor? {
        todoButton.iconTintForTesting
    }

    var visibleHeaderButtonBackdropFrameInHeaderForTesting: NSRect? {
        for case let b as HeaderButton in buttons.arrangedSubviews where !b.isHidden {
            return convert(b.backdropLayerForTesting.frame, from: b)
        }
        return nil
    }

    var copyBadgeTextForTesting: String? {
        copyBadgeContainer.isHidden ? nil : copyBadgeLabel.stringValue
    }

    var isChatToggleVisibleForTesting: Bool {
        !(chatButton?.isHidden ?? true)
    }

    var chatToggleToolTipForTesting: String? {
        chatButton?.toolTip
    }

    func clickChatToggleForTesting() {
        toggleChat()
    }

    var pluginBadgeTextsForTesting: [String] {
        pluginBadgeStack.badgeTexts
    }

    var visiblePluginBadgeTextsForTesting: [String] {
        pluginBadgeStack.visibleBadgeTexts
    }

    var isPluginBadgesHiddenForTesting: Bool {
        pluginBadgeStack.isHidden
    }

    var pluginBadgeStackViewForTesting: NSView {
        pluginBadgeStack
    }

    var pluginBadgePillViewsForTesting: [PluginBadgePillView] {
        pluginBadgeStack.pillViewsForTesting
    }

    var isDragHandleVisibleForTesting: Bool {
        isDragHandleVisible
    }

    var dragHandleViewForTesting: NSView {
        dragHandle
    }

    var iconViewForTesting: NSView {
        icon
    }

    func setHeaderHoveringForTesting(_ hovering: Bool) {
        setHeaderHovered(hovering)
    }

    func setDragHandleHoveringForTesting(_ hovering: Bool) {
        dragHandle.setHoveringForTesting(hovering)
    }

    /// Refreshes the icon, title and colors from the surface's info and the theme.
    func update(focused: Bool, copyMode: CopyModeState? = nil) {
        self.focused = focused
        let cfg = SessionManager.shared.config
        let floats = content?.isFloatingSurface(surface) ?? false

        guard case .pane(let pane) = surface else {
            let text: String
            let summary: String?
            iconKind = nil
            switch surface {
            case .pluginBlock(let key):
                let spec = content?.blockControllers[key]?.spec
                let block = Extensions.shared.pluginBlock(id: key.id, host: key.effectiveHost)
                let symbol = PluginWidgetIcons.resolveSFSymbol(block?.icon ?? spec?.icon)
                if icon.image == nil || icon.image?.name() != symbol {
                    icon.image = NSImage(systemSymbolName: symbol, accessibilityDescription: "Plugin Block")
                }
                let rawTitle = (block?.title).flatMap { $0.isEmpty ? nil : $0 }
                    ?? (spec?.title).flatMap { $0.isEmpty ? nil : $0 }
                text = rawTitle ?? "Plugin Block"
                let pluginName = block?.plugin ?? spec?.plugin ?? ""
                summary = (pluginName.isEmpty || pluginName == text) ? nil : pluginName
            case .browser(let id):
                let ctrl = BrowserManager.shared.controllers[id]
                let spec = BrowserManager.shared.specs[id]
                text = MinimizedCardChip.title(for: surface)
                let logicalURL = ctrl?.logicalURLString ?? spec?.url ?? ""
                let hideAddressBar = ctrl?.isAddressBarHidden ?? spec?.hideAddressBar ?? false
                if icon.image == nil || icon.image?.name() != "globe" {
                    icon.image = NSImage(systemSymbolName: "globe", accessibilityDescription: "Browser Preview")
                }
                summary = (hideAddressBar || logicalURL.isEmpty || logicalURL == text) ? nil : logicalURL
            case .pane:
                text = ""
                summary = nil
            }
            if title.stringValue != text { title.stringValue = text }
            if statusLabel.stringValue != (summary ?? "") { statusLabel.stringValue = summary ?? "" }
            let hideStatus = summary == nil
            if statusLabel.isHidden != hideStatus { statusLabel.isHidden = hideStatus }
            setAccessibilityValue(summary)
            var tipParts = [text, summary].compactMap { $0 }
            if case .browser(let id) = surface, summary == nil {
                let ctrl = BrowserManager.shared.controllers[id]
                let spec = BrowserManager.shared.specs[id]
                let logicalURL = ctrl?.logicalURLString ?? spec?.url ?? ""
                if !logicalURL.isEmpty && logicalURL != text {
                    tipParts.append(logicalURL)
                }
            }
            toolTip = tipParts.joined(separator: "\n")
            appendDragTooltip(floats: floats)

            let fg = colorFromRGB(cfg.theme.foreground)
            title.textColor = focused ? cfg.chrome.contentPrimary : cfg.chrome.contentSecondary
            statusLabel.textColor = cfg.chrome.contentTertiary
            icon.contentTintColor = fg.withAlphaComponent(focused ? 0.9 : 0.55)
            updateHeaderChromeSurface(cfg: cfg, prog: nil, floats: floats)
            updateDragHandle(fg: fg)

            for case let b as HeaderButton in buttons.arrangedSubviews {
                if b === chatButton || b === moreButton {
                    if !b.isHidden { b.isHidden = true }
                    continue
                }
                b.tint = fg.withAlphaComponent(focused ? 0.45 : 0.3)
                b.hoverTint = fg.withAlphaComponent(0.9)
                b.hoverFill = fg.withAlphaComponent(0.1)
            }
            dot.isHidden = true
            hasPluginBadges = false
            pluginBadgeStack.update(badges: [], chrome: cfg.chrome)
            if !copyBadgeContainer.isHidden { copyBadgeContainer.isHidden = true }
            hasDiffStats = false
            if !diffButton.isHidden { diffButton.isHidden = true }
            if !todoButton.isHidden { todoButton.isHidden = true }
            if !uploadsButton.isHidden { uploadsButton.isHidden = true }
            uploadsPopover.close()
            for b in splitButtons where b.isHidden != floats { b.isHidden = floats }
            if let b = minimizeButton, b.isHidden == floats { b.isHidden = !floats }
            if let b = floatButton {
                let symbol = floats ? "pip.enter" : "pip.exit"
                if b.toolTip != (floats ? "Dock Pane" : "Float Pane") {
                    b.image = NSImage(systemSymbolName: symbol, accessibilityDescription: floats ? "Dock Pane" : "Float Pane")
                    b.toolTip = floats ? "Dock Pane" : "Float Pane"
                }
                let hidden = !floats && !(content?.canFloatSurface(surface) ?? false)
                if b.isHidden != hidden { b.isHidden = hidden }
            }
            return
        }

        let info = SessionManager.shared.panes[pane]
        let kind = PaneIcon(info)
        if kind != iconKind {
            iconKind = kind
            icon.image = kind.glyph(size: 15)
        }
        let text = Self.title(of: pane, info: info)
        if title.stringValue != text { title.stringValue = text }
        let summary = Self.programSummary(info: info)
        if statusLabel.stringValue != (summary ?? "") { statusLabel.stringValue = summary ?? "" }
        let hideStatus = summary == nil
        if statusLabel.isHidden != hideStatus { statusLabel.isHidden = hideStatus }
        setAccessibilityValue(summary)
        let tipLines = [text, info?.cwd] + Self.programTooltipLines(info: info).map { Optional($0) }
        toolTip = tipLines.compactMap { $0 }.joined(separator: "\n")
        appendDragTooltip(floats: floats)

        let prog = cfg.programHeaderColor ? programBackground : nil
        let fg: NSColor
        if let prog {
            let contrastedRGB = ColorAdjuster.contrasted(cfg.theme.foreground, over: prog.rgb,
                                                         minimum: 4.5, p3: cfg.displayP3)
            fg = colorFromRGB(contrastedRGB)
            title.textColor = fg.withAlphaComponent(focused ? 0.92 : 0.65)
            statusLabel.textColor = info?.blockedKind == .permission ? cfg.chrome.warning : fg.withAlphaComponent(0.55)
        } else {
            fg = colorFromRGB(cfg.theme.foreground)
            title.textColor = focused ? cfg.chrome.contentPrimary : cfg.chrome.contentSecondary
            statusLabel.textColor = info?.blockedKind == .permission ? cfg.chrome.warning : cfg.chrome.contentTertiary
        }
        updateHeaderChromeSurface(cfg: cfg, prog: prog, floats: floats)
        updateDragHandle(fg: fg)
        icon.contentTintColor = fg.withAlphaComponent(focused ? 0.9 : 0.55)
        let chatActive = content?.isChatActive(pane) ?? false
        let showChatToggle = chatActive || (content?.canShowChat(pane) ?? SessionManager.shared.canOpenChat(for: pane))
        for case let b as HeaderButton in buttons.arrangedSubviews {
            if b === moreButton, b.isHidden {
                b.isHidden = false
            }
            if b === chatButton {
                let symbol = chatActive ? "terminal" : "bubble.left.and.text.bubble.right"
                let label = chatActive ? "Show Terminal (⇧⌘M)" : "Show Agent Chat (⇧⌘M)"
                if b.toolTip != label {
                    b.image = NSImage(systemSymbolName: symbol, accessibilityDescription: label)
                    b.toolTip = label
                }
                if chatActive {
                    b.tint = cfg.chrome.accent
                    b.hoverTint = cfg.chrome.accent
                    b.hoverFill = cfg.chrome.accent.withAlphaComponent(0.14)
                } else {
                    b.tint = fg.withAlphaComponent(focused ? 0.6 : 0.4)
                    b.hoverTint = fg.withAlphaComponent(0.95)
                    b.hoverFill = fg.withAlphaComponent(0.1)
                }
                if b.isHidden != !showChatToggle { b.isHidden = !showChatToggle }
                continue
            }
            b.tint = fg.withAlphaComponent(focused ? 0.45 : 0.3)
            b.hoverTint = fg.withAlphaComponent(0.9)
            b.hoverFill = fg.withAlphaComponent(0.1)
        }
        let status = info?.agent?.status
        dot.isHidden = status == nil || status == .idle
        dot.layer?.backgroundColor = status?.color.cgColor
        if let activeCopyMode = copyMode ?? content?.copyModeState(for: pane) {
            let badgeText = CopyModeStatusPresentation.headerBadgeText(for: activeCopyMode)
            if copyBadgeLabel.stringValue != badgeText {
                copyBadgeLabel.stringValue = badgeText
            }
            let badgeTint = activeCopyMode.selectionKind != nil ? cfg.chrome.warning : cfg.chrome.accent
            copyBadgeLabel.textColor = badgeTint
            copyBadgeContainer.layer?.backgroundColor = badgeTint.withAlphaComponent(cfg.chrome.isDark ? 0.18 : 0.14).cgColor
            copyBadgeContainer.layer?.borderColor = badgeTint.withAlphaComponent(0.35).cgColor
            if copyBadgeContainer.isHidden { copyBadgeContainer.isHidden = false }
        } else if !copyBadgeContainer.isHidden {
            copyBadgeContainer.isHidden = true
        }
        let labelFont = NSFont.monospacedDigitSystemFont(ofSize: HeaderBadgeButton.labelFontSize, weight: .medium)
        if let git = info?.git, git.added > 0 || git.removed > 0 {
            hasDiffStats = true
            let restAlpha: CGFloat = focused ? 0.88 : 0.68
            let hoverAlpha: CGFloat = 1.0
            let restSlashAlpha: CGFloat = focused ? 0.42 : 0.28
            let hoverSlashAlpha: CGFloat = 0.65

            func makeDiffText(alpha: CGFloat, slashAlpha: CGFloat) -> NSAttributedString {
                let attr = NSMutableAttributedString()
                if git.added > 0 {
                    attr.append(NSAttributedString(
                        string: "+\(git.added)",
                        attributes: [.font: labelFont, .foregroundColor: cfg.chrome.success.withAlphaComponent(alpha)]
                    ))
                }
                if git.added > 0 && git.removed > 0 {
                    attr.append(NSAttributedString(
                        string: "/",
                        attributes: [.font: labelFont, .foregroundColor: fg.withAlphaComponent(slashAlpha)]
                    ))
                }
                if git.removed > 0 {
                    attr.append(NSAttributedString(
                        string: "-\(git.removed)",
                        attributes: [.font: labelFont, .foregroundColor: cfg.chrome.danger.withAlphaComponent(alpha)]
                    ))
                }
                return attr
            }

            diffButton.configure(HeaderBadgeButton.Style(
                symbolName: "doc.text.magnifyingglass",
                accessibilityDescription: "Git diff",
                normalIconTint: fg.withAlphaComponent(focused ? 0.55 : 0.38),
                hoverIconTint: fg.withAlphaComponent(0.92),
                normalText: makeDiffText(alpha: restAlpha, slashAlpha: restSlashAlpha),
                hoverText: makeDiffText(alpha: hoverAlpha, slashAlpha: hoverSlashAlpha),
                hoverFill: fg.withAlphaComponent(0.1)
            ))
            let branchLabel = git.branch.isEmpty ? "HEAD" : git.branch
            diffButton.toolTip = "Git diff on \(branchLabel): +\(git.added) -\(git.removed) (⌥⌘G)"
            var parts: [String] = []
            if git.added > 0 { parts.append("+\(git.added)") }
            if git.removed > 0 { parts.append("-\(git.removed)") }
            diffButton.setAccessibilityLabel("Git diff: \(parts.joined(separator: ", "))")
            let shouldHideDiff = bounds.width < Self.minDiffBadgeHeaderWidth
            if diffButton.isHidden != shouldHideDiff {
                diffButton.isHidden = shouldHideDiff
            }
        } else {
            hasDiffStats = false
            if !diffButton.isHidden {
                diffButton.isHidden = true
            }
        }
        if let todo = TodoStore.shared.summary(for: pane), todo.total > 0 {
            let symbol = todo.isAllDone ? "checkmark.circle.fill" : "checklist"
            let baseTint: NSColor
            if todo.isAllDone {
                baseTint = cfg.chrome.success
            } else if todo.active > 0 {
                baseTint = cfg.chrome.info
            } else {
                baseTint = fg
            }
            let hasSemantic = todo.isAllDone || todo.active > 0
            let restTint = hasSemantic
                ? baseTint.withAlphaComponent(focused ? 0.88 : 0.68)
                : fg.withAlphaComponent(focused ? 0.60 : 0.42)
            let hoverTint = hasSemantic
                ? baseTint.withAlphaComponent(1.0)
                : fg.withAlphaComponent(0.95)
            let todoText = "\(todo.done)/\(todo.total)"
            todoButton.configure(HeaderBadgeButton.Style(
                symbolName: symbol,
                accessibilityDescription: "Todo checklist",
                normalIconTint: restTint,
                hoverIconTint: hoverTint,
                normalText: NSAttributedString(
                    string: todoText,
                    attributes: [.font: labelFont, .foregroundColor: restTint]
                ),
                hoverText: NSAttributedString(
                    string: todoText,
                    attributes: [.font: labelFont, .foregroundColor: hoverTint]
                ),
                hoverFill: fg.withAlphaComponent(0.1)
            ))
            todoButton.toolTip = todo.activeText.map { "Active: \($0) (\(todo.done)/\(todo.total))" }
                ?? "Todo checklist (\(todo.done)/\(todo.total))"
            todoButton.setAccessibilityLabel(
                todo.activeText.map { "Tasks: \(todo.done) of \(todo.total), active: \($0)" }
                    ?? "Tasks: \(todo.done) of \(todo.total)"
            )
            if todoButton.isHidden {
                todoButton.isHidden = false
            }
        } else if !todoButton.isHidden {
            todoButton.isHidden = true
        }
        updateUploadsBadge()
        let pluginBadges = widgetStore.paneBadges(for: pane, target: .header)
        hasPluginBadges = !pluginBadges.isEmpty
        pluginBadgeStack.update(badges: pluginBadges, chrome: cfg.chrome)
        if bounds.width > 0 {
            updatePluginBadgeBudget()
        }
        needsLayout = true
        // A floating pane docks rather than splits; the splits' only pane cannot float.
        for b in splitButtons where b.isHidden != floats { b.isHidden = floats }
        if let b = minimizeButton, b.isHidden == floats { b.isHidden = !floats }
        if let b = floatButton {
            let symbol = floats ? "pip.enter" : "pip.exit"
            if b.toolTip != (floats ? "Dock Pane" : "Float Pane") {
                b.image = NSImage(systemSymbolName: symbol, accessibilityDescription: floats ? "Dock Pane" : "Float Pane")
                b.toolTip = floats ? "Dock Pane" : "Float Pane"
            }
            let hidden = !floats && !(content?.canFloatSurface(surface) ?? false)
            if b.isHidden != hidden { b.isHidden = hidden }
        }
    }

    private func updateHeaderChromeSurface(cfg: AppConfig, prog: ProgramBackground?, floats: Bool) {
        if isHoverOverlay && !floats {
            if !wantsLayer { wantsLayer = true }
            let surface = prog?.color ?? cfg.chrome.surfaceRaised.withAlphaComponent(0.96)
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            layer?.cornerRadius = 0
            layer?.masksToBounds = false
            layer?.backgroundColor = surface.cgColor
            layer?.borderWidth = 0
            layer?.shadowColor = NSColor.black.cgColor
            layer?.shadowOpacity = cfg.chrome.isDark ? 0.3 : 0.14
            layer?.shadowRadius = 4
            layer?.shadowOffset = NSSize(width: 0, height: -1)
            CATransaction.commit()
        } else if let prog, floats {
            if !wantsLayer { wantsLayer = true }
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            layer?.cornerRadius = TabContentView.cardRadius - 1
            layer?.cornerCurve = .continuous
            layer?.maskedCorners = [.layerMinXMinYCorner, .layerMaxXMinYCorner]
            layer?.masksToBounds = true
            layer?.backgroundColor = prog.color.withAlphaComponent(1).cgColor
            layer?.shadowOpacity = 0
            CATransaction.commit()
        } else if layer?.backgroundColor != nil || (layer?.shadowOpacity ?? 0) != 0 {
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            layer?.backgroundColor = nil
            layer?.cornerRadius = 0
            layer?.masksToBounds = false
            layer?.shadowOpacity = 0
            CATransaction.commit()
        }
    }

    static func title(of pane: PaneKey, info: PaneInfo?) -> String {
        var text = info?.displayTitle ?? ""
        if let agent = info?.agent, text.isEmpty || text == "Thurm" { text = agent.name }
        if pane.isRemote { text = "\(pane.host) · \(text)" }
        return text
    }

    /// Concise summary of the pane's leading OSC 7501 program record (`kind`, `title`/`message`, `progress`).
    static func programSummary(info: PaneInfo?) -> String? {
        guard let lead = info?.leadProgram else { return nil }
        var parts: [String] = []
        if lead.state == .blocked, let kind = lead.kind {
            parts.append(kind.label)
        }
        if let text = lead.displayText {
            if parts.last != text {
                parts.append(text)
            }
        } else if !lead.id.isEmpty {
            parts.append(lead.id)
        }
        if let progress = lead.progress {
            parts.append("\(progress)%")
        }
        if parts.isEmpty {
            return lead.state.rawValue
        }
        return parts.joined(separator: " · ")
    }

    /// Detailed lines for `PaneHeader.toolTip` surfacing each active OSC 7501 record's
    /// `id`, `state`, `blockedKind`, `progress`, `title`, and `message`.
    static func programTooltipLines(info: PaneInfo?) -> [String] {
        guard let programs = info?.programs, !programs.isEmpty else { return [] }
        let active = programs.filter { !$0.seen }
        let records = active.isEmpty ? programs : active
        return records.reversed().map { record in
            let scope = record.id.isEmpty ? (record.app ?? "program") : record.id
            var tags: [String] = []
            if record.state == .blocked, let kind = record.kind {
                tags.append("blocked (\(kind.rawValue))")
            } else {
                tags.append(record.state.rawValue)
            }
            if let progress = record.progress {
                tags.append("\(progress)%")
            }
            if record.seen {
                tags.append("seen")
            }
            let prefix = "\(scope) [\(tags.joined(separator: ", "))]"
            if let text = record.displayText {
                return "\(prefix) \(text)"
            }
            return prefix
        }
    }

    override func mouseDown(with event: NSEvent) {
        guard let content else { return }
        if event.clickCount == 2 {
            content.focusSurface(surface)
            content.toggleZoom()
        } else {
            content.focusSurface(surface)
            if content.isFloatingSurface(surface) {
                content.trackCardDragSurface(surface, from: event)
            }
        }
    }

    /// Header buttons act on their own surface, which the window's actions take as the focused one.
    private func act(_ action: (TerminalWindowController) -> Void) {
        guard let content, let controller = content.controller else { return }
        content.focusSurface(surface)
        action(controller)
    }

    override func menu(for event: NSEvent) -> NSMenu? {
        guard pane != nil else { return super.menu(for: event) }
        return buildMoreMenu()
    }

    func buildMoreMenu() -> NSMenu {
        let menu = NSMenu(title: "Pane Actions")
        if pane != nil {
            let review = NSMenuItem(title: "Review with Codex", action: #selector(reviewWithCodex), keyEquivalent: "")
            review.target = self
            menu.addItem(review)
            let cont = NSMenuItem(title: "Continue in Claude", action: #selector(continueInClaude), keyEquivalent: "")
            cont.target = self
            menu.addItem(cont)
            let handOff = NSMenuItem(title: "Hand Off to Agent…", action: #selector(handOffToAgent), keyEquivalent: "")
            handOff.target = self
            menu.addItem(handOff)
            menu.addItem(.separator())
        }
        let newTask = NSMenuItem(title: "New Agent Task…", action: #selector(newAgentTaskFromHeader), keyEquivalent: "")
        newTask.target = self
        menu.addItem(newTask)
        let compare = NSMenuItem(title: "Compare Agents in Arena…", action: #selector(compareArenaFromHeader), keyEquivalent: "")
        compare.target = self
        menu.addItem(compare)
        if let pane {
            menu.addItem(.separator())
            let copyLink = NSMenuItem(title: "Copy Session Link", action: #selector(copySessionLink), keyEquivalent: "")
            copyLink.target = self
            copyLink.isEnabled = ExternalRoute.sessionURL(for: pane) != nil
            menu.addItem(copyLink)
        }
        return menu
    }

    @objc private func toggleChat() { act { $0.togglePaneChat(nil) } }
    @objc private func splitRight() { act { $0.splitRight(nil) } }
    @objc private func splitDown() { act { $0.splitDown(nil) } }
    @objc private func toggleFloat() { act { $0.toggleFloat(nil) } }
    @objc private func minimize() { act { $0.minimizeFloatingPane(nil) } }
    @objc private func zoom() { act { $0.toggleZoom(nil) } }
    @objc private func close() { act { $0.closePane(nil) } }
    @objc private func toggleTodo() { act { $0.toggleTodoInspector(nil) } }
    @objc private func toggleDiff() { act { $0.toggleDiffInspector(nil) } }
    @objc private func toggleUploads() {
        guard let pane else { return }
        content?.focusSurface(surface)
        uploadsPopover.toggle(for: pane, store: uploadStore, relativeTo: uploadsButton)
    }

    @objc private func showMoreMenu() {
        guard let moreButton else { return }
        let menu = buildMoreMenu()
        menu.popUp(positioning: nil, at: NSPoint(x: 0, y: moreButton.bounds.height), in: moreButton)
    }

    @objc private func reviewWithCodex() {
        guard let pane else { return }
        CrossAgentHandoffCoordinator.shared.reviewWithCodex(from: pane)
    }

    @objc private func continueInClaude() {
        guard let pane else { return }
        CrossAgentHandoffCoordinator.shared.continueInClaude(from: pane)
    }

    @objc private func handOffToAgent() {
        guard let pane else { return }
        CrossAgentHandoffCoordinator.shared.showHandOffSheet(from: pane, over: window)
    }

    @objc private func newAgentTaskFromHeader() {
        if let pane {
            content?.focus(pane)
        } else {
            content?.focusSurface(surface)
        }
        NewTaskSheetPresenter.shared.present(mode: .single, over: window)
    }

    @objc private func compareArenaFromHeader() {
        if let pane {
            content?.focus(pane)
        } else {
            content?.focusSurface(surface)
        }
        NewTaskSheetPresenter.shared.present(mode: .compare, over: window)
    }

    @objc private func copySessionLink() {
        guard let pane else { return }
        SessionManager.shared.copySessionLink(for: pane, toastIn: content?.views[pane] ?? content?.focusedView)
    }
}

/// A pane header button: brightens and shows a rounded backdrop while the pointer is over it, so
/// its (header-high) click target is visible.
@MainActor
private final class HeaderButton: NSButton {
    var tint: NSColor = .secondaryLabelColor { didSet { refresh() } }
    var hoverTint: NSColor = .labelColor { didSet { refresh() } }
    var hoverFill: NSColor = .clear { didSet { refresh() } }
    private var hovering = false {
        didSet { if hovering != oldValue { refresh() } }
    }

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeInActiveApp, .inVisibleRect],
                                       owner: self))
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func mouseEntered(with event: NSEvent) { hovering = true }
    override func mouseExited(with event: NSEvent) { hovering = false }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window == nil { hovering = false }
    }

    override func layout() {
        super.layout()
        // The backdrop is a square around the glyph, not the full header-high cell.
        let side = min(bounds.width, 22)
        backdrop.frame = NSRect(x: (bounds.width - side) / 2, y: (bounds.height - side) / 2, width: side, height: side)
    }

    private lazy var backdrop: CALayer = {
        let l = CALayer()
        l.cornerRadius = 5
        layer?.insertSublayer(l, at: 0)
        return l
    }()

    var backdropLayerForTesting: CALayer { backdrop }

    private func refresh() {
        contentTintColor = hovering ? hoverTint : tint
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        backdrop.backgroundColor = hovering ? hoverFill.cgColor : nil
        CATransaction.commit()
    }
}

/// A frameless compact badge button in the pane header (e.g. git diff stats or task count):
/// stays transparent at rest and reveals a 22pt rounded hover backdrop matching `HeaderButton`.
@MainActor
private final class HeaderBadgeButton: NSButton {
    static let backdropHeight: CGFloat = 22
    static let backdropCornerRadius: CGFloat = 5
    static let horizontalInset: CGFloat = 6
    static let iconLabelSpacing: CGFloat = 4
    static let symbolPointSize: CGFloat = 11
    static let labelFontSize: CGFloat = 11

    struct Style {
        var symbolName: String
        var accessibilityDescription: String
        var normalIconTint: NSColor
        var hoverIconTint: NSColor
        var normalText: NSAttributedString
        var hoverText: NSAttributedString
        var hoverFill: NSColor
    }

    private let iconView = NSImageView()
    private let badgeLabel = NSTextField(labelWithString: "")
    private var style: Style?
    private var currentSymbolName: String?
    private var currentAccessibilityDescription: String?
    private var hovering = false {
        didSet { if hovering != oldValue { refresh() } }
    }

    private lazy var backdrop: CALayer = {
        let l = CALayer()
        l.cornerRadius = Self.backdropCornerRadius
        layer?.insertSublayer(l, at: 0)
        return l
    }()

    init(labelCompressionResistance: NSLayoutConstraint.Priority) {
        super.init(frame: .zero)
        wantsLayer = true
        isBordered = false
        title = ""
        image = nil
        (cell as? NSButtonCell)?.highlightsBy = []
        setContentHuggingPriority(.required, for: .horizontal)
        setContentCompressionResistancePriority(labelCompressionResistance, for: .horizontal)

        iconView.translatesAutoresizingMaskIntoConstraints = false
        iconView.imageScaling = .scaleProportionallyDown
        iconView.symbolConfiguration = .init(pointSize: Self.symbolPointSize, weight: .medium)
        iconView.setContentHuggingPriority(.required, for: .horizontal)
        iconView.setContentCompressionResistancePriority(.required, for: .horizontal)
        iconView.setAccessibilityElement(false)

        badgeLabel.translatesAutoresizingMaskIntoConstraints = false
        badgeLabel.font = .monospacedDigitSystemFont(ofSize: Self.labelFontSize, weight: .medium)
        badgeLabel.lineBreakMode = .byTruncatingTail
        badgeLabel.maximumNumberOfLines = 1
        badgeLabel.cell?.wraps = false
        badgeLabel.cell?.usesSingleLineMode = true
        badgeLabel.setContentHuggingPriority(.required, for: .horizontal)
        badgeLabel.setContentCompressionResistancePriority(labelCompressionResistance, for: .horizontal)
        badgeLabel.setAccessibilityElement(false)

        addSubview(iconView)
        addSubview(badgeLabel)
        NSLayoutConstraint.activate([
            heightAnchor.constraint(equalToConstant: PaneHeader.height),
            iconView.leadingAnchor.constraint(equalTo: leadingAnchor, constant: Self.horizontalInset),
            iconView.centerYAnchor.constraint(equalTo: centerYAnchor),
            badgeLabel.leadingAnchor.constraint(equalTo: iconView.trailingAnchor, constant: Self.iconLabelSpacing),
            badgeLabel.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -Self.horizontalInset),
            badgeLabel.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeInActiveApp, .inVisibleRect],
                                       owner: self))
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var intrinsicContentSize: NSSize {
        NSSize(width: NSView.noIntrinsicMetric, height: PaneHeader.height)
    }

    override func draw(_ dirtyRect: NSRect) {}

    override func hitTest(_ point: NSPoint) -> NSView? {
        guard !isHidden, isEnabled, alphaValue > 0 else { return nil }
        let local = convert(point, from: superview)
        return bounds.contains(local) ? self : nil
    }

    override func mouseEntered(with event: NSEvent) { hovering = true }
    override func mouseExited(with event: NSEvent) { hovering = false }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window == nil { hovering = false }
    }

    override var isHidden: Bool {
        didSet {
            if isHidden && hovering { hovering = false }
        }
    }

    override func layout() {
        super.layout()
        let pillHeight = min(bounds.height, Self.backdropHeight)
        backdrop.frame = NSRect(
            x: 0,
            y: (bounds.height - pillHeight) / 2,
            width: bounds.width,
            height: pillHeight
        )
    }

    func configure(_ style: Style) {
        self.style = style
        if style.symbolName != currentSymbolName || style.accessibilityDescription != currentAccessibilityDescription {
            currentSymbolName = style.symbolName
            currentAccessibilityDescription = style.accessibilityDescription
            iconView.image = NSImage(
                systemSymbolName: style.symbolName,
                accessibilityDescription: style.accessibilityDescription
            )?.withSymbolConfiguration(.init(pointSize: Self.symbolPointSize, weight: .medium))
        }
        refresh()
    }

    private func refresh() {
        if let style {
            iconView.contentTintColor = hovering ? style.hoverIconTint : style.normalIconTint
            badgeLabel.attributedStringValue = hovering ? style.hoverText : style.normalText
        }
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        if let style {
            backdrop.backgroundColor = hovering ? style.hoverFill.cgColor : nil
        } else if !hovering {
            backdrop.backgroundColor = nil
        }
        CATransaction.commit()
    }

    var textForTesting: String { badgeLabel.stringValue }
    var attributedTextForTesting: NSAttributedString { badgeLabel.attributedStringValue }
    var fontForTesting: NSFont? { badgeLabel.font }
    var backdropLayerForTesting: CALayer { backdrop }
    var symbolNameForTesting: String? { currentSymbolName }
    var iconTintForTesting: NSColor? { iconView.contentTintColor }

    var insetsForTesting: (leading: CGFloat, iconLabelGap: CGFloat, trailing: CGFloat) {
        let iconRect = iconView.alignmentRect(forFrame: iconView.frame)
        let labelRect = badgeLabel.alignmentRect(forFrame: badgeLabel.frame)
        return (
            leading: iconRect.minX,
            iconLabelGap: labelRect.minX - iconRect.maxX,
            trailing: bounds.width - labelRect.maxX
        )
    }

    func setHoveringForTesting(_ hovering: Bool) {
        self.hovering = hovering
    }
}

/// Hover-revealed 2x3 grip handle at the leading edge of a movable split `PaneHeader`.
/// Temporarily pins `window.isMovable = false` while hovered or dragged so titlebar window
/// dragging in `fullHeight` mode cannot steal a pane drag.
@MainActor
private final class PaneDragHandle: NSView {
    enum InteractionState {
        case idle
        case hovered
        case dragging
    }

    private static let backdropSize = CGSize(width: 16, height: 22)
    private static let backdropCornerRadius: CGFloat = 5
    private static let dotDiameter: CGFloat = 2
    private static let dotPitch: CGFloat = 4

    var tint: NSColor = .secondaryLabelColor { didSet { refresh() } }
    var hoverTint: NSColor = .labelColor { didSet { refresh() } }
    var hoverFill: NSColor = .clear { didSet { refresh() } }
    var onDragStart: ((NSEvent) -> Void)?
    var onDragEnd: (() -> Void)?
    var onStateChange: (() -> Void)?

    private var state: InteractionState = .idle {
        didSet {
            guard state != oldValue else { return }
            syncWindowMovable()
            refresh()
            onStateChange?()
        }
    }

    var isDragging: Bool { state == .dragging }

    private nonisolated(unsafe) weak var pinnedWindow: NSWindow?
    private let backdrop = CALayer()
    private let dotsLayer = CAShapeLayer()

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        toolTip = "Drag to reposition pane"

        backdrop.cornerRadius = Self.backdropCornerRadius
        backdrop.cornerCurve = .continuous
        layer?.addSublayer(backdrop)
        layer?.addSublayer(dotsLayer)

        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeInActiveApp, .inVisibleRect],
                                       owner: self))
        refresh()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    deinit {
        if let window = pinnedWindow, Thread.isMainThread {
            MainActor.assumeIsolated {
                window.isMovable = true
            }
        }
    }

    override var isFlipped: Bool { true }
    override var mouseDownCanMoveWindow: Bool { false }

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .handle }
    override func accessibilityLabel() -> String? { "Drag to reposition pane" }

    override var isHidden: Bool {
        didSet {
            if isHidden && state == .hovered {
                state = .idle
            }
            syncWindowMovable()
            window?.invalidateCursorRects(for: self)
        }
    }

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        super.viewWillMove(toWindow: newWindow)
        if newWindow !== pinnedWindow {
            releaseWindowMovable()
        }
        if newWindow == nil {
            state = .idle
        }
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        syncWindowMovable()
    }

    override func resetCursorRects() {
        guard !isHidden else { return }
        addCursorRect(bounds, cursor: .openHand)
    }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        backdrop.frame = NSRect(
            x: (bounds.width - Self.backdropSize.width) / 2,
            y: (bounds.height - Self.backdropSize.height) / 2,
            width: Self.backdropSize.width,
            height: Self.backdropSize.height
        )
        dotsLayer.frame = bounds
        let path = CGMutablePath()
        let midX = bounds.midX
        let midY = bounds.midY
        let halfCol = Self.dotPitch / 2
        let radius = Self.dotDiameter / 2
        for colOffset in [-halfCol, halfCol] {
            for rowIndex in [-1, 0, 1] {
                let cx = midX + colOffset
                let cy = midY + CGFloat(rowIndex) * Self.dotPitch
                path.addEllipse(in: CGRect(x: cx - radius, y: cy - radius, width: Self.dotDiameter, height: Self.dotDiameter))
            }
        }
        dotsLayer.path = path
        CATransaction.commit()
    }

    override func mouseEntered(with event: NSEvent) {
        if state == .idle {
            state = .hovered
        }
    }

    override func mouseExited(with event: NSEvent) {
        if state == .hovered {
            state = .idle
        }
    }

    override func mouseDown(with event: NSEvent) {
        guard !isHidden, let onDragStart else { return }
        state = .dragging
        onDragStart(event)
        syncHoverWithCurrentPointer()
        onDragEnd?()
    }

    func syncHoverWithCurrentPointer() {
        guard !isHidden, let window, window.isVisible else {
            state = .idle
            return
        }
        let local = convert(window.mouseLocationOutsideOfEventStream, from: nil)
        state = bounds.contains(local) ? .hovered : .idle
    }

    func setHoveredIfIdle() {
        if !isHidden && state == .idle {
            state = .hovered
        }
    }

    func setHoveringForTesting(_ hovering: Bool) {
        if hovering {
            state = .hovered
        } else if state == .hovered {
            state = .idle
        }
    }

    private func syncWindowMovable() {
        let shouldPin = !isHidden && (state == .hovered || state == .dragging)
        if shouldPin {
            guard let window else {
                releaseWindowMovable()
                return
            }
            if pinnedWindow !== window {
                releaseWindowMovable()
                if window.isMovable {
                    window.isMovable = false
                    pinnedWindow = window
                }
            }
        } else {
            releaseWindowMovable()
        }
    }

    private func releaseWindowMovable() {
        if let pinnedWindow {
            pinnedWindow.isMovable = true
            self.pinnedWindow = nil
        }
    }

    private func refresh() {
        let active = state == .hovered || state == .dragging
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        dotsLayer.fillColor = (active ? hoverTint : tint).cgColor
        backdrop.backgroundColor = active ? hoverFill.cgColor : nil
        CATransaction.commit()
    }
}
