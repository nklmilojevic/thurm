import AppKit
import QuartzCore

// Folded sidebar usage footer and its floating details card.
//
// At rest, the bottom of the sidebar shows only a compact single row of circular provider badges
// (each provider's glyph inside a subtle remaining-quota ring, tinted on warning/danger or marked
// on error — no inline percentages or multi-row text). Hovering previews a floating card styled
// like `TabHoverCard` with per-window quota bars, reset countdowns, Antigravity model groups, and
// a refresh button; clicking pins or toggles the card without stealing keyboard focus from the
// terminal.

// MARK: - Model

/// What one provider shows in the folded strip and the floating usage card, compared to skip
/// rebuilding views when nothing visible changed.
struct UsageRowModel: Equatable, Sendable {
    struct Gauge: Equatable, Sendable {
        var label: String
        var left: Int
    }

    struct WindowDetail: Equatable, Sendable {
        var label: String
        var title: String
        var left: Int
        var resetText: String?
    }

    struct GroupDetail: Equatable, Sendable {
        var name: String
        var windows: [WindowDetail]
    }

    var provider: UsageProvider
    var gauges: [Gauge]
    var windows: [WindowDetail]
    /// Non-empty when the provider tracks multiple model groups (e.g. Antigravity).
    var groups: [GroupDetail]
    /// Tightest remaining percentage across `gauges`, or nil when no windows are known yet.
    var tightestLeft: Int?
    var updatedText: String?
    var problem: String?
    var stale: Bool
    var tooltip: String

    init(provider: UsageProvider, report: UsageReport, now: Date) {
        self.provider = provider
        gauges = report.windows.map { Gauge(label: $0.label, left: Int($0.leftPercent(at: now).rounded(.down))) }
        windows = report.windows.map { Self.detail(for: $0, now: now) }
        if report.groups.count > 1 {
            groups = report.groups.compactMap { group in
                guard !group.windows.isEmpty else { return nil }
                return GroupDetail(name: group.name, windows: group.windows.map { Self.detail(for: $0, now: now) })
            }
        } else {
            groups = []
        }
        tightestLeft = gauges.map(\.left).min()
        updatedText = report.updated.map { Self.formatUpdated(at: $0, now: now) }
        problem = report.problem
        stale = report.problem != nil

        var lines = [provider.name]
        let time = DateFormatter()
        time.doesRelativeDateFormatting = true
        time.dateStyle = .short
        time.timeStyle = .short
        if report.groups.count > 1 {
            for group in report.groups where !group.windows.isEmpty {
                let prefix = group.name.isEmpty ? "" : "\(group.name) — "
                for w in group.windows {
                    var line = "\(prefix)\(w.title): \(Int(w.leftPercent(at: now).rounded(.down)))% left"
                    if let r = w.resetsAt, r > now { line += ", resets \(time.string(from: r))" }
                    lines.append(line)
                }
            }
        } else {
            for w in report.windows {
                var line = "\(w.title): \(Int(w.leftPercent(at: now).rounded(.down)))% left"
                if let r = w.resetsAt, r > now { line += ", resets \(time.string(from: r))" }
                lines.append(line)
            }
        }
        if report.windows.isEmpty { lines.append("No usage known yet") }
        if let updated = report.updated { lines.append("Updated \(time.string(from: updated))") }
        if let problem = report.problem { lines.append(problem) }
        tooltip = lines.joined(separator: "\n")
    }

    private static func detail(for window: UsageWindow, now: Date) -> WindowDetail {
        let left = Int(window.leftPercent(at: now).rounded(.down))
        let resetText = window.resetsAt.flatMap { formatReset(at: $0, now: now) }
        return WindowDetail(label: window.label, title: window.title, left: left, resetText: resetText)
    }

    /// Compact countdown until `resetsAt` (nil once already reset).
    static func formatReset(at resetsAt: Date, now: Date) -> String? {
        let remaining = resetsAt.timeIntervalSince(now)
        guard remaining > 0 else { return nil }
        if remaining < 60 { return "resets soon" }
        let totalMinutes = Int(ceil(remaining / 60))
        if totalMinutes < 60 {
            return "resets in \(totalMinutes)m"
        }
        if totalMinutes < 24 * 60 {
            let hours = totalMinutes / 60
            let mins = totalMinutes % 60
            return mins == 0 ? "resets in \(hours)h" : "resets in \(hours)h \(mins)m"
        }
        let totalHours = Int((remaining / 3600).rounded())
        let days = totalHours / 24
        let hours = totalHours % 24
        return hours == 0 ? "resets in \(days)d" : "resets in \(days)d \(hours)h"
    }

    /// Compact relative age since the report was last refreshed.
    static func formatUpdated(at updated: Date, now: Date) -> String {
        let age = max(0, now.timeIntervalSince(updated))
        if age < 45 { return "just now" }
        if age < 3600 { return "\(max(1, Int((age / 60).rounded())))m ago" }
        if age < 24 * 3600 { return "\(max(1, Int((age / 3600).rounded())))h ago" }
        return "\(max(1, Int((age / 86400).rounded())))d ago"
    }

    @MainActor
    static func color(left: Int, chrome: ChromePalette) -> NSColor {
        left < 10 ? chrome.danger : left < 25 ? chrome.warning : chrome.contentSecondary
    }

    static func accessibilitySummary(_ models: [UsageRowModel]) -> String {
        guard !models.isEmpty else { return "Usage limits" }
        let parts = models.map { m -> String in
            if let left = m.tightestLeft {
                return m.stale ? "\(m.provider.name) \(left)% left (stale)" : "\(m.provider.name) \(left)% left"
            }
            return m.stale ? "\(m.provider.name) unavailable" : "\(m.provider.name) pending"
        }
        return "Usage limits: " + parts.joined(separator: ", ")
    }
}

// MARK: - Sidebar Footer Strip

/// The bottom of the sidebar: a compact single-row strip of provider icon badges that reveals the
/// full usage breakdown on hover or click.
@MainActor
final class UsagePanel: NSView {
    private let pill = UsageTriggerPill()
    private(set) var shown: [UsageRowModel] = []
    private var themed: Theme?
    /// Holds the panel at no height while it is hidden.
    private var collapsed: NSLayoutConstraint!

    /// Exposed for tests.
    var triggerView: NSView { pill }
    var badgeCount: Int { pill.badges.count }

    init() {
        super.init(frame: .zero)
        pill.translatesAutoresizingMaskIntoConstraints = false
        addSubview(pill)
        // Below the collapsed height, which wins while the panel is hidden.
        let bottom = pill.bottomAnchor.constraint(equalTo: bottomAnchor)
        bottom.priority = .defaultHigh
        collapsed = heightAnchor.constraint(equalToConstant: 0)
        NSLayoutConstraint.activate([
            bottom,
            collapsed,
            pill.topAnchor.constraint(equalTo: topAnchor, constant: 4),
            pill.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 10),
            pill.trailingAnchor.constraint(lessThanOrEqualTo: trailingAnchor, constant: -10),
        ])
        isHidden = true
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window == nil {
            dismissCard()
        }
    }

    func dismissCard() {
        UsageHoverCard.shared.dismissIfAnchored(to: pill)
    }

    func reload() {
        let config = SessionManager.shared.config
        let now = Date()
        let models = Self.models(selected: config.sidebarUsage, reports: UsageLimits.shared.reports, now: now)
        apply(models: models, theme: config.theme, chrome: config.chrome, sidebarColor: config.sidebarColor)
    }

    func apply(models: [UsageRowModel], theme: Theme, chrome: ChromePalette, sidebarColor: NSColor) {
        if models.isEmpty {
            shown = []
            themed = theme
            pill.configure(models: [], chrome: chrome, sidebarColor: sidebarColor)
            isHidden = true
            collapsed.isActive = true
            UsageHoverCard.shared.dismissIfAnchored(to: pill)
            return
        }
        isHidden = false
        collapsed.isActive = false
        guard models != shown || theme != themed else { return }
        shown = models
        themed = theme
        pill.configure(models: models, chrome: chrome, sidebarColor: sidebarColor)
        if UsageHoverCard.shared.isAnchored(to: pill) {
            UsageHoverCard.shared.refresh()
        }
    }

    /// A model for every chosen provider, also before its first read and when it has nothing to
    /// show, so there is a badge to explain why and to refresh from the card.
    static func models(selected: Set<UsageProvider>, reports: [UsageProvider: UsageReport],
                       now: Date) -> [UsageRowModel] {
        UsageProvider.allCases.filter(selected.contains).map { p in
            UsageRowModel(provider: p, report: reports[p] ?? UsageReport(windows: [], updated: nil), now: now)
        }
    }
}

/// Interactive rounded container wrapping the folded provider badges. Transparent at rest so the
/// borderless sidebar stays quiet; softly highlights on hover or while the usage card is pinned.
@MainActor
final class UsageTriggerPill: NSView {
    private let stack = NSStackView()
    private(set) var badges: [UsageBadgeView] = []
    private var chrome: ChromePalette = SessionManager.shared.config.chrome
    private var hovered = false {
        didSet { if hovered != oldValue { updateAppearance() } }
    }
    private var pressed = false {
        didSet { if pressed != oldValue { updateAppearance() } }
    }
    private(set) var cardMode: UsageHoverCard.Mode = .hidden {
        didSet { if cardMode != oldValue { updateAppearance() } }
    }
    /// Set when the user clicks to close a pinned card so hover doesn't immediately reopen it
    /// before the pointer leaves and re-enters.
    var suppressHoverUntilExit = false

    var isHighlighted: Bool { hovered || pressed || cardMode != .hidden }

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.cornerRadius = ChromeRadius.control
        layer?.borderWidth = ChromeStroke.width
        layer?.borderColor = NSColor.clear.cgColor
        layer?.backgroundColor = NSColor.clear.cgColor

        stack.orientation = .horizontal
        stack.alignment = .centerY
        stack.spacing = 6
        stack.edgeInsets = NSEdgeInsets(top: 4, left: 6, bottom: 4, right: 6)
        stack.translatesAutoresizingMaskIntoConstraints = false
        addSubview(stack)
        NSLayoutConstraint.activate([
            stack.topAnchor.constraint(equalTo: topAnchor),
            stack.leadingAnchor.constraint(equalTo: leadingAnchor),
            stack.trailingAnchor.constraint(equalTo: trailingAnchor),
            stack.bottomAnchor.constraint(equalTo: bottomAnchor),
        ])

        addTrackingArea(NSTrackingArea(rect: .zero,
                                       options: [.mouseEnteredAndExited, .activeInActiveApp, .inVisibleRect],
                                       owner: self))
        setAccessibilityElement(true)
        setAccessibilityRole(.button)
        setAccessibilityHelp("Hover or click to view subscription usage limits")
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    func configure(models: [UsageRowModel], chrome: ChromePalette, sidebarColor: NSColor) {
        self.chrome = chrome
        for v in stack.arrangedSubviews {
            stack.removeArrangedSubview(v)
            v.removeFromSuperview()
        }
        badges = models.map { model in
            let badge = UsageBadgeView(model: model, chrome: chrome, sidebarColor: sidebarColor,
                                       highlighted: isHighlighted)
            stack.addArrangedSubview(badge)
            return badge
        }
        setAccessibilityLabel(UsageRowModel.accessibilitySummary(models))
        updateAppearance()
    }

    func setCardMode(_ mode: UsageHoverCard.Mode) {
        cardMode = mode
    }

    private func updateAppearance() {
        let fill: NSColor
        if pressed {
            fill = chrome.controlPressed
        } else if cardMode == .pinned {
            fill = chrome.controlSelected
        } else if hovered || cardMode == .hovering {
            fill = chrome.controlHover
        } else {
            fill = .clear
        }
        layer?.backgroundColor = fill.cgColor
        layer?.borderColor = (cardMode == .pinned ? chrome.strokeStrong : NSColor.clear).cgColor
        let lit = isHighlighted
        for badge in badges {
            badge.highlighted = lit
        }
    }

    override func mouseEntered(with event: NSEvent) {
        hovered = true
        if !suppressHoverUntilExit {
            UsageHoverCard.shared.hoverEnter(self)
        }
    }

    override func mouseExited(with event: NSEvent) {
        hovered = false
        pressed = false
        suppressHoverUntilExit = false
        UsageHoverCard.shared.hoverExit(self)
    }

    override func mouseDown(with event: NSEvent) {
        pressed = true
    }

    override func mouseUp(with event: NSEvent) {
        let inside = bounds.contains(convert(event.locationInWindow, from: nil))
        pressed = false
        guard inside else { return }
        UsageHoverCard.shared.togglePin(self)
    }

    override func accessibilityPerformPress() -> Bool {
        UsageHoverCard.shared.togglePin(self)
        return true
    }
}

/// One compact circular badge for the folded footer: provider glyph inside a subtle clockwise
/// remaining-quota ring, with a small warning dot when the provider has a problem.
@MainActor
final class UsageBadgeView: NSView {
    static let side: CGFloat = 22
    static let iconSide: CGFloat = 10
    static let ringWidth: CGFloat = 1.5

    let model: UsageRowModel
    private let chrome: ChromePalette
    private let sidebarColor: NSColor
    private let iconView = NSImageView()
    var highlighted: Bool {
        didSet {
            if highlighted != oldValue {
                syncIconTint()
                needsDisplay = true
            }
        }
    }

    init(model: UsageRowModel, chrome: ChromePalette, sidebarColor: NSColor, highlighted: Bool = false) {
        self.model = model
        self.chrome = chrome
        self.sidebarColor = sidebarColor
        self.highlighted = highlighted
        super.init(frame: NSRect(x: 0, y: 0, width: Self.side, height: Self.side))
        setAccessibilityElement(false)

        iconView.image = model.provider.icon.glyph(size: Self.iconSide)
        iconView.imageScaling = .scaleNone
        iconView.translatesAutoresizingMaskIntoConstraints = false
        iconView.setAccessibilityElement(false)
        addSubview(iconView)
        NSLayoutConstraint.activate([
            iconView.centerXAnchor.constraint(equalTo: centerXAnchor),
            iconView.centerYAnchor.constraint(equalTo: centerYAnchor),
            iconView.widthAnchor.constraint(equalToConstant: Self.iconSide),
            iconView.heightAnchor.constraint(equalToConstant: Self.iconSide),
        ])
        syncIconTint()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var intrinsicContentSize: NSSize { NSSize(width: Self.side, height: Self.side) }

    private var activeTint: NSColor {
        if model.stale { return chrome.contentDisabled }
        if let left = model.tightestLeft {
            if left < 10 { return chrome.danger }
            if left < 25 { return chrome.warning }
        }
        return highlighted ? chrome.contentPrimary : chrome.contentSecondary
    }

    private func syncIconTint() {
        iconView.contentTintColor = activeTint
    }

    override func draw(_ dirtyRect: NSRect) {
        let width = Self.ringWidth
        let rect = bounds.insetBy(dx: width / 2, dy: width / 2)
        let center = NSPoint(x: rect.midX, y: rect.midY)
        let radius = rect.width / 2

        let trackColor = model.tightestLeft == nil ? chrome.stroke : chrome.strokeStrong
        trackColor.setStroke()
        let full = NSBezierPath(ovalIn: rect)
        full.lineWidth = width
        full.stroke()

        if let left = model.tightestLeft, left > 0 {
            let fraction = min(1, max(0, CGFloat(left) / 100))
            let arc = NSBezierPath()
            arc.appendArc(withCenter: center, radius: radius,
                          startAngle: 90, endAngle: 90 - 360 * fraction, clockwise: true)
            arc.lineWidth = width
            arc.lineCapStyle = .round
            activeTint.setStroke()
            arc.stroke()
        }

        if model.stale {
            let dotCenter = NSPoint(x: bounds.maxX - 2.5, y: bounds.maxY - 2.5)
            sidebarColor.setFill()
            NSBezierPath(ovalIn: NSRect(x: dotCenter.x - 3, y: dotCenter.y - 3, width: 6, height: 6)).fill()
            chrome.warning.setFill()
            NSBezierPath(ovalIn: NSRect(x: dotCenter.x - 2, y: dotCenter.y - 2, width: 4, height: 4)).fill()
        }
    }
}

// MARK: - Floating Card View

@MainActor
private final class UsageFlippedView: NSView {
    override var isFlipped: Bool { true }
}

/// Horizontal remaining-quota bar drawn inside the floating usage card.
@MainActor
private final class UsageBarView: NSView {
    private let fraction: CGFloat
    private let fillColor: NSColor
    private let trackColor: NSColor
    private let barWidth: CGFloat

    init(left: Int, width: CGFloat, fill: NSColor, track: NSColor) {
        fraction = min(1, max(0, CGFloat(left) / 100))
        barWidth = width
        fillColor = fill
        trackColor = track
        super.init(frame: .zero)
        setAccessibilityElement(false)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var intrinsicContentSize: NSSize { NSSize(width: barWidth, height: 4) }

    override func draw(_ dirtyRect: NSRect) {
        let trackRect = CGRect(x: 0, y: 0, width: bounds.width, height: bounds.height)
        let radius = bounds.height / 2
        trackColor.setFill()
        NSBezierPath(roundedRect: trackRect, xRadius: radius, yRadius: radius).fill()
        guard fraction > 0 else { return }
        var fillRect = trackRect
        fillRect.size.width = max(bounds.height, trackRect.width * fraction)
        fillColor.setFill()
        NSBezierPath(roundedRect: fillRect, xRadius: radius, yRadius: radius).fill()
    }
}

/// Compact refresh button in the card header that works on first click inside a non-activating panel.
@MainActor
private final class UsageRefreshButton: NSView {
    static let side: CGFloat = 22
    private let iconLayer = CALayer()
    private var chrome: ChromePalette
    private var hovered = false {
        didSet { if hovered != oldValue { updateColors() } }
    }
    private var pressed = false {
        didSet { if pressed != oldValue { updateColors() } }
    }
    var onPress: (() -> Void)?

    init(chrome: ChromePalette) {
        self.chrome = chrome
        super.init(frame: NSRect(x: 0, y: 0, width: Self.side, height: Self.side))
        wantsLayer = true
        layer?.cornerRadius = 6
        iconLayer.contentsGravity = .center
        iconLayer.anchorPoint = CGPoint(x: 0.5, y: 0.5)
        layer?.addSublayer(iconLayer)
        addTrackingArea(NSTrackingArea(rect: .zero,
                                       options: [.mouseEnteredAndExited, .activeAlways, .inVisibleRect],
                                       owner: self))
        toolTip = "Refresh usage"
        setAccessibilityElement(true)
        setAccessibilityRole(.button)
        setAccessibilityLabel("Refresh usage")
        updateColors()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var intrinsicContentSize: NSSize { NSSize(width: Self.side, height: Self.side) }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        iconLayer.bounds = bounds
        iconLayer.position = CGPoint(x: bounds.midX, y: bounds.midY)
        CATransaction.commit()
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        updateColors()
    }

    func apply(chrome: ChromePalette) {
        self.chrome = chrome
        updateColors()
    }

    private func updateColors() {
        let bg: NSColor = pressed ? chrome.controlPressed : hovered ? chrome.controlHover : .clear
        layer?.backgroundColor = bg.cgColor
        let tint = (hovered || pressed) ? chrome.contentPrimary : chrome.contentSecondary
        let config = NSImage.SymbolConfiguration(pointSize: 11, weight: .medium)
            .applying(.init(paletteColors: [tint]))
        guard let symbol = NSImage(systemSymbolName: "arrow.clockwise", accessibilityDescription: "Refresh usage")?
            .withSymbolConfiguration(config) else { return }
        let scale = window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2
        let pixelW = max(1, Int((symbol.size.width * scale).rounded()))
        let pixelH = max(1, Int((symbol.size.height * scale).rounded()))
        if let rep = NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: pixelW, pixelsHigh: pixelH,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
        ) {
            rep.size = symbol.size
            NSGraphicsContext.saveGraphicsState()
            NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
            symbol.draw(in: NSRect(origin: .zero, size: symbol.size))
            NSGraphicsContext.restoreGraphicsState()
            iconLayer.contentsScale = scale
            iconLayer.contents = rep.cgImage
        }
    }

    private func spinOnce() {
        guard !Motion.reduced else { return }
        let anim = CABasicAnimation(keyPath: "transform.rotation.z")
        anim.fromValue = 0
        anim.toValue = -CGFloat.pi * 2
        anim.duration = 0.35 * Motion.speed.scale
        anim.timingFunction = CAMediaTimingFunction(name: .easeOut)
        iconLayer.add(anim, forKey: "refreshSpin")
    }

    override func mouseEntered(with event: NSEvent) { hovered = true }
    override func mouseExited(with event: NSEvent) { hovered = false; pressed = false }
    override func mouseDown(with event: NSEvent) { pressed = true }
    override func mouseUp(with event: NSEvent) {
        let inside = bounds.contains(convert(event.locationInWindow, from: nil))
        pressed = false
        guard inside else { return }
        spinOnce()
        onPress?()
    }

    override func accessibilityPerformPress() -> Bool {
        spinOnce()
        onPress?()
        return true
    }
}

/// Content view of the floating usage card, styled to match `HoverCardView`.
@MainActor
final class UsageCardView: NSView {
    static let width: CGFloat = 280
    static let inset: CGFloat = 12
    static let contentWidth: CGFloat = width - 2 * inset

    private let headerTitle = NSTextField(labelWithString: "Usage")
    private let refreshButton: UsageRefreshButton
    private let scroll = NSScrollView()
    private let scrollDoc = UsageFlippedView()
    private let sectionsStack = NSStackView()
    private var bodyHeightConstraint: NSLayoutConstraint!

    var onHover: ((Bool) -> Void)?
    var onRefresh: (() -> Void)?

    init() {
        let chrome = SessionManager.shared.config.chrome
        refreshButton = UsageRefreshButton(chrome: chrome)
        super.init(frame: NSRect(x: 0, y: 0, width: Self.width, height: 100))
        wantsLayer = true
        layer?.cornerRadius = ChromeRadius.window
        layer?.borderWidth = ChromeStroke.width
        layer?.masksToBounds = true

        headerTitle.font = .systemFont(ofSize: 13, weight: .semibold)
        headerTitle.translatesAutoresizingMaskIntoConstraints = false
        refreshButton.translatesAutoresizingMaskIntoConstraints = false
        refreshButton.onPress = { [weak self] in self?.onRefresh?() }

        sectionsStack.orientation = .vertical
        sectionsStack.alignment = .leading
        sectionsStack.spacing = 10
        sectionsStack.translatesAutoresizingMaskIntoConstraints = false
        scrollDoc.addSubview(sectionsStack)
        NSLayoutConstraint.activate([
            sectionsStack.topAnchor.constraint(equalTo: scrollDoc.topAnchor),
            sectionsStack.leadingAnchor.constraint(equalTo: scrollDoc.leadingAnchor),
            sectionsStack.widthAnchor.constraint(equalToConstant: Self.contentWidth),
        ])

        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.documentView = scrollDoc
        scroll.translatesAutoresizingMaskIntoConstraints = false

        addSubview(headerTitle)
        addSubview(refreshButton)
        addSubview(scroll)

        bodyHeightConstraint = scroll.heightAnchor.constraint(equalToConstant: 40)
        NSLayoutConstraint.activate([
            widthAnchor.constraint(equalToConstant: Self.width),
            headerTitle.topAnchor.constraint(equalTo: topAnchor, constant: Self.inset),
            headerTitle.leadingAnchor.constraint(equalTo: leadingAnchor, constant: Self.inset),
            refreshButton.centerYAnchor.constraint(equalTo: headerTitle.centerYAnchor),
            refreshButton.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -Self.inset + 5),
            refreshButton.widthAnchor.constraint(equalToConstant: UsageRefreshButton.side),
            refreshButton.heightAnchor.constraint(equalToConstant: UsageRefreshButton.side),
            scroll.topAnchor.constraint(equalTo: headerTitle.bottomAnchor, constant: 10),
            scroll.leadingAnchor.constraint(equalTo: leadingAnchor, constant: Self.inset),
            scroll.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -Self.inset),
            scroll.bottomAnchor.constraint(equalTo: bottomAnchor, constant: -Self.inset),
            bodyHeightConstraint,
        ])

        // The card's panel is never key: track pointer always so hover transitions stay smooth.
        addTrackingArea(NSTrackingArea(rect: .zero,
                                       options: [.activeAlways, .inVisibleRect, .mouseEnteredAndExited],
                                       owner: self))
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    override func mouseEntered(with event: NSEvent) {
        onHover?(true)
    }

    override func mouseExited(with event: NSEvent) {
        onHover?(false)
    }

    /// Rebuilds the card for `models` and returns its fitted size capped to `maxHeight`.
    @discardableResult
    func show(_ models: [UsageRowModel], chrome: ChromePalette, maxHeight: CGFloat, preserveScroll: Bool) -> NSSize {
        let savedScroll = preserveScroll ? scroll.contentView.bounds.origin : .zero
        layer?.backgroundColor = chrome.surfaceRaised.cgColor
        layer?.borderColor = chrome.strokeStrong.cgColor
        headerTitle.textColor = chrome.contentPrimary
        refreshButton.apply(chrome: chrome)

        for v in sectionsStack.arrangedSubviews {
            sectionsStack.removeArrangedSubview(v)
            v.removeFromSuperview()
        }

        for (index, model) in models.enumerated() {
            if index > 0 {
                let divider = NSView()
                divider.wantsLayer = true
                divider.layer?.backgroundColor = chrome.stroke.cgColor
                divider.translatesAutoresizingMaskIntoConstraints = false
                NSLayoutConstraint.activate([
                    divider.widthAnchor.constraint(equalToConstant: Self.contentWidth),
                    divider.heightAnchor.constraint(equalToConstant: 1),
                ])
                sectionsStack.addArrangedSubview(divider)
            }
            sectionsStack.addArrangedSubview(providerSection(model, chrome: chrome))
        }

        sectionsStack.layoutSubtreeIfNeeded()
        let naturalBody = ceil(sectionsStack.fittingSize.height)
        let chromeOverhead = Self.inset * 2 + ceil(headerTitle.intrinsicContentSize.height) + 10
        let maxBody = max(60, maxHeight - chromeOverhead)
        let clampedBody = min(naturalBody, maxBody)
        bodyHeightConstraint.constant = clampedBody
        scrollDoc.frame = NSRect(x: 0, y: 0, width: Self.contentWidth, height: naturalBody)
        layoutSubtreeIfNeeded()

        if preserveScroll && savedScroll != .zero {
            let constrained = scroll.contentView.constrainBoundsRect(
                NSRect(origin: savedScroll, size: scroll.contentView.bounds.size)
            ).origin
            scroll.contentView.scroll(to: constrained)
        } else {
            scroll.contentView.scroll(to: .zero)
        }
        scroll.reflectScrolledClipView(scroll.contentView)

        return NSSize(width: Self.width, height: ceil(chromeOverhead + clampedBody))
    }

    private func providerSection(_ model: UsageRowModel, chrome: ChromePalette) -> NSView {
        let section = NSStackView()
        section.orientation = .vertical
        section.alignment = .leading
        section.spacing = 6
        section.translatesAutoresizingMaskIntoConstraints = false
        section.widthAnchor.constraint(equalToConstant: Self.contentWidth).isActive = true

        section.addArrangedSubview(providerHeader(model, chrome: chrome))

        if !model.groups.isEmpty {
            for (i, group) in model.groups.enumerated() {
                let block = NSStackView()
                block.orientation = .vertical
                block.alignment = .leading
                block.spacing = 5
                block.widthAnchor.constraint(equalToConstant: Self.contentWidth).isActive = true
                if !group.name.isEmpty {
                    let heading = label(group.name, size: 11, weight: .medium,
                                        color: model.stale ? chrome.contentDisabled : chrome.contentSecondary,
                                        width: Self.contentWidth)
                    block.addArrangedSubview(heading)
                    block.setCustomSpacing(4, after: heading)
                }
                for w in group.windows {
                    block.addArrangedSubview(windowRow(w, stale: model.stale, chrome: chrome))
                }
                section.addArrangedSubview(block)
                if i < model.groups.count - 1 {
                    section.setCustomSpacing(10, after: block)
                }
            }
        } else if !model.windows.isEmpty {
            for w in model.windows {
                section.addArrangedSubview(windowRow(w, stale: model.stale, chrome: chrome))
            }
        } else if model.problem == nil {
            section.addArrangedSubview(label("No usage known yet", size: 11.5, color: chrome.contentTertiary,
                                             width: Self.contentWidth))
        }

        if let problem = model.problem {
            let color = model.windows.isEmpty ? chrome.warning : chrome.contentSecondary
            section.addArrangedSubview(label(problem, size: 11, color: color, width: Self.contentWidth, lines: 3))
        }

        return section
    }

    private func providerHeader(_ model: UsageRowModel, chrome: ChromePalette) -> NSView {
        let row = NSView()
        row.translatesAutoresizingMaskIntoConstraints = false

        let glyphSide: CGFloat = 13
        let icon = NSImageView(image: model.provider.icon.glyph(size: glyphSide))
        icon.contentTintColor = model.stale ? chrome.contentDisabled : chrome.contentPrimary
        icon.translatesAutoresizingMaskIntoConstraints = false

        let name = NSTextField(labelWithString: model.provider.name)
        name.font = .systemFont(ofSize: 12.5, weight: .medium)
        name.textColor = model.stale ? chrome.contentSecondary : chrome.contentPrimary
        name.lineBreakMode = .byTruncatingTail
        name.translatesAutoresizingMaskIntoConstraints = false

        row.addSubview(icon)
        row.addSubview(name)

        var constraints: [NSLayoutConstraint] = [
            row.widthAnchor.constraint(equalToConstant: Self.contentWidth),
            row.heightAnchor.constraint(greaterThanOrEqualToConstant: 16),
            icon.leadingAnchor.constraint(equalTo: row.leadingAnchor),
            icon.centerYAnchor.constraint(equalTo: row.centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: glyphSide),
            icon.heightAnchor.constraint(equalToConstant: glyphSide),
            name.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            name.centerYAnchor.constraint(equalTo: row.centerYAnchor),
            name.topAnchor.constraint(equalTo: row.topAnchor),
            name.bottomAnchor.constraint(equalTo: row.bottomAnchor),
        ]

        if let updated = model.updatedText {
            let age = NSTextField(labelWithString: updated)
            age.font = .monospacedDigitSystemFont(ofSize: 10.5, weight: .regular)
            age.textColor = chrome.contentTertiary
            age.translatesAutoresizingMaskIntoConstraints = false
            age.setContentHuggingPriority(.required, for: .horizontal)
            age.setContentCompressionResistancePriority(.required, for: .horizontal)
            row.addSubview(age)
            constraints += [
                name.trailingAnchor.constraint(lessThanOrEqualTo: age.leadingAnchor, constant: -8),
                age.trailingAnchor.constraint(equalTo: row.trailingAnchor),
                age.firstBaselineAnchor.constraint(equalTo: name.firstBaselineAnchor),
            ]
        } else {
            constraints.append(name.trailingAnchor.constraint(lessThanOrEqualTo: row.trailingAnchor))
        }

        NSLayoutConstraint.activate(constraints)
        return row
    }

    private func windowRow(_ window: UsageRowModel.WindowDetail, stale: Bool, chrome: ChromePalette) -> NSView {
        let container = NSStackView()
        container.orientation = .vertical
        container.alignment = .leading
        container.spacing = 3
        container.widthAnchor.constraint(equalToConstant: Self.contentWidth).isActive = true

        let header = NSView()
        header.translatesAutoresizingMaskIntoConstraints = false

        let para = NSMutableParagraphStyle()
        para.lineBreakMode = .byTruncatingTail
        let titleAttr = NSMutableAttributedString(string: window.title, attributes: [
            .font: NSFont.systemFont(ofSize: 11.5, weight: .regular),
            .foregroundColor: stale ? chrome.contentDisabled : chrome.contentSecondary,
            .paragraphStyle: para,
        ])
        if let resetText = window.resetText {
            titleAttr.append(NSAttributedString(string: " · \(resetText)", attributes: [
                .font: NSFont.monospacedDigitSystemFont(ofSize: 10.5, weight: .regular),
                .foregroundColor: chrome.contentTertiary,
                .paragraphStyle: para,
            ]))
        }
        let title = NSTextField(labelWithAttributedString: titleAttr)
        title.maximumNumberOfLines = 1
        title.translatesAutoresizingMaskIntoConstraints = false
        title.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        let percentColor: NSColor
        if stale {
            percentColor = chrome.contentDisabled
        } else if window.left < 25 {
            percentColor = UsageRowModel.color(left: window.left, chrome: chrome)
        } else {
            percentColor = chrome.contentPrimary
        }
        let percent = NSTextField(labelWithString: "\(window.left)%")
        percent.font = .monospacedDigitSystemFont(ofSize: 11.5, weight: .medium)
        percent.textColor = percentColor
        percent.translatesAutoresizingMaskIntoConstraints = false
        percent.setContentHuggingPriority(.required, for: .horizontal)
        percent.setContentCompressionResistancePriority(.required, for: .horizontal)

        header.addSubview(title)
        header.addSubview(percent)

        NSLayoutConstraint.activate([
            header.widthAnchor.constraint(equalToConstant: Self.contentWidth),
            title.leadingAnchor.constraint(equalTo: header.leadingAnchor),
            title.trailingAnchor.constraint(lessThanOrEqualTo: percent.leadingAnchor, constant: -8),
            title.topAnchor.constraint(equalTo: header.topAnchor),
            title.bottomAnchor.constraint(equalTo: header.bottomAnchor),
            percent.trailingAnchor.constraint(equalTo: header.trailingAnchor),
            percent.firstBaselineAnchor.constraint(equalTo: title.firstBaselineAnchor),
        ])

        let barColor = stale ? chrome.contentDisabled : UsageRowModel.color(left: window.left, chrome: chrome)
        let bar = UsageBarView(left: window.left, width: Self.contentWidth, fill: barColor, track: chrome.stroke)
        container.addArrangedSubview(header)
        container.addArrangedSubview(bar)
        return container
    }

    private func label(_ text: String, size: CGFloat, weight: NSFont.Weight = .regular, color: NSColor,
                       width: CGFloat, lines: Int = 1) -> NSTextField {
        let field = NSTextField(wrappingLabelWithString: text)
        field.font = .systemFont(ofSize: size, weight: weight)
        field.textColor = color
        field.maximumNumberOfLines = lines
        field.lineBreakMode = .byTruncatingTail
        field.cell?.truncatesLastVisibleLine = true
        field.preferredMaxLayoutWidth = width
        field.widthAnchor.constraint(lessThanOrEqualToConstant: width).isActive = true
        return field
    }
}

// MARK: - Floating Card Controller

/// Shows, pins, refreshes, and hides the single floating usage card.
/// Hovering over a sidebar's `UsageTriggerPill` previews the card transiently (moving onto the
/// card keeps it open so the user can read details or click Refresh). Clicking the pill pins the
/// card open (or closes it when already pinned); outside clicks, Escape, window deactivation, or
/// sidebar collapse dismiss a pinned card cleanly.
@MainActor
final class UsageHoverCard {
    static let shared = UsageHoverCard()

    enum Mode: Equatable, Sendable {
        case hidden
        case hovering
        case pinned
    }

    static let hoverDelay: TimeInterval = 0.2
    static let graceDelay: TimeInterval = 0.18
    static let spacing: CGFloat = 6

    private let panel: NSPanel
    private let card = UsageCardView()
    private(set) var mode: Mode = .hidden
    private weak var anchor: UsageTriggerPill?
    private weak var observedWindow: NSWindow?
    private var pending: DispatchWorkItem?
    // Teardown handles removed synchronously on `MainActor` in `dismiss()` and in `deinit`.
    private nonisolated(unsafe) var localMonitor: Any?
    private nonisolated(unsafe) var windowObservers: [NSObjectProtocol] = []
    private nonisolated(unsafe) var appObserver: NSObjectProtocol?
    private var refreshPending = false
    private let modelsProvider: () -> [UsageRowModel]
    private let refreshAction: () -> Void

    var isVisible: Bool { panel.isVisible }

    init(
        modelsProvider: @escaping () -> [UsageRowModel] = {
            let config = SessionManager.shared.config
            return UsagePanel.models(selected: config.sidebarUsage, reports: UsageLimits.shared.reports, now: Date())
        },
        refreshAction: @escaping () -> Void = { UsageLimits.shared.refreshNow() }
    ) {
        self.modelsProvider = modelsProvider
        self.refreshAction = refreshAction
        panel = NSPanel(contentRect: card.frame, styleMask: [.borderless, .nonactivatingPanel],
                        backing: .buffered, defer: true)
        panel.isFloatingPanel = true
        panel.hasShadow = true
        panel.backgroundColor = .clear
        panel.isOpaque = false
        panel.level = .popUpMenu
        panel.acceptsMouseMovedEvents = true
        panel.hidesOnDeactivate = true
        panel.contentView = card

        card.onRefresh = { [weak self] in
            self?.refreshAction()
        }
        card.onHover = { [weak self] inside in
            guard let self, self.mode == .hovering, let anchor = self.anchor else { return }
            if inside {
                self.pending?.cancel()
                self.pending = nil
            } else {
                self.scheduleGraceHide(for: anchor)
            }
        }
        appObserver = NotificationCenter.default.addObserver(
            forName: NSApplication.didResignActiveNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.dismiss() }
        }
    }

    deinit {
        if let localMonitor { NSEvent.removeMonitor(localMonitor) }
        if let appObserver { NotificationCenter.default.removeObserver(appObserver) }
        windowObservers.forEach(NotificationCenter.default.removeObserver)
    }

    func isAnchored(to view: NSView) -> Bool {
        anchor === view && panel.isVisible
    }

    /// The pointer entered `pill`. Schedules a short hover preview unless already pinned here.
    func hoverEnter(_ pill: UsageTriggerPill) {
        guard NSApp.isActive else { return }
        if mode == .pinned, anchor === pill { return }
        if mode == .hovering, anchor === pill {
            pending?.cancel()
            pending = nil
            return
        }
        pending?.cancel()
        pending = nil
        if mode == .pinned { dismiss() }
        setAnchor(pill)
        let work = DispatchWorkItem { [weak self, weak pill] in
            MainActor.assumeIsolated {
                guard let self, let pill, self.anchor === pill, self.mode == .hidden,
                      self.pointerInside(pill) else { return }
                self.pending = nil
                self.present(for: pill, mode: .hovering)
            }
        }
        pending = work
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.hoverDelay, execute: work)
    }

    /// The pointer left `pill`. Keeps the card up while pinned or while the pointer moves onto it.
    func hoverExit(_ pill: UsageTriggerPill) {
        guard anchor === pill else { return }
        if mode == .pinned { return }
        pending?.cancel()
        pending = nil
        guard mode == .hovering else {
            setAnchor(nil)
            return
        }
        scheduleGraceHide(for: pill)
    }

    /// Click on `pill`: pins a hidden or hover-previewed card, or unpins and closes a pinned one.
    func togglePin(_ pill: UsageTriggerPill) {
        pending?.cancel()
        pending = nil
        if mode == .pinned, anchor === pill {
            dismiss()
            pill.suppressHoverUntilExit = true
            return
        }
        let models = currentModels()
        guard !models.isEmpty else {
            dismiss()
            return
        }
        if mode == .hovering, anchor === pill, panel.isVisible {
            mode = .pinned
            pill.setCardMode(.pinned)
            installPinnedMonitor()
        } else {
            present(for: pill, mode: .pinned, models: models)
        }
        if Self.shouldRefreshOnPin(models) {
            refreshAction()
        }
    }

    func dismissIfHovering() {
        if mode == .hovering { dismiss() }
    }

    func dismissIfAnchored(to view: NSView) {
        if anchor === view { dismiss() }
    }

    func dismiss() {
        pending?.cancel()
        pending = nil
        removePinnedMonitor()
        removeWindowObservers()
        let previous = anchor
        mode = .hidden
        anchor = nil
        previous?.setCardMode(.hidden)
        if panel.isVisible {
            panel.parent?.removeChildWindow(panel)
            panel.orderOut(nil)
        }
    }

    /// Coalesced live refresh while visible (updated reports, theme switches, or timer ticks).
    func refresh() {
        guard panel.isVisible, !refreshPending else { return }
        refreshPending = true
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated {
                guard let self else { return }
                self.refreshPending = false
                guard self.panel.isVisible, let anchor = self.anchor else { return }
                let models = self.currentModels()
                guard !models.isEmpty else {
                    self.dismiss()
                    return
                }
                self.layoutPanel(for: anchor, models: models, preserveScroll: true)
            }
        }
    }

    /// Whether pinning the card should also trigger an immediate refresh (stale or not loaded yet).
    static func shouldRefreshOnPin(_ models: [UsageRowModel]) -> Bool {
        models.contains { $0.stale || $0.gauges.isEmpty }
    }

    /// Places the card directly above `anchor` aligned to its leading edge, falling back below or
    /// to the right when near the top of the screen, and clamps within `visibleFrame`.
    static func placement(anchor: NSRect, cardSize: NSSize, visibleFrame: NSRect,
                          spacing: CGFloat = UsageHoverCard.spacing) -> NSRect {
        let margin: CGFloat = 4
        var origin: NSPoint
        if anchor.maxY + spacing + cardSize.height <= visibleFrame.maxY - margin {
            origin = NSPoint(x: anchor.minX, y: anchor.maxY + spacing)
        } else if anchor.minY - spacing - cardSize.height >= visibleFrame.minY + margin {
            origin = NSPoint(x: anchor.minX, y: anchor.minY - spacing - cardSize.height)
        } else {
            origin = NSPoint(x: anchor.maxX + spacing, y: anchor.minY)
        }
        let maxX = max(visibleFrame.minX + margin, visibleFrame.maxX - cardSize.width - margin)
        let maxY = max(visibleFrame.minY + margin, visibleFrame.maxY - cardSize.height - margin)
        origin.x = min(max(origin.x, visibleFrame.minX + margin), maxX)
        origin.y = min(max(origin.y, visibleFrame.minY + margin), maxY)
        return NSRect(origin: origin, size: cardSize)
    }

    // MARK: Private

    private func setAnchor(_ pill: UsageTriggerPill?) {
        if anchor !== pill {
            anchor?.setCardMode(.hidden)
            anchor = pill
        }
    }

    private func currentModels() -> [UsageRowModel] {
        modelsProvider()
    }

    private func scheduleGraceHide(for pill: UsageTriggerPill) {
        pending?.cancel()
        let work = DispatchWorkItem { [weak self, weak pill] in
            MainActor.assumeIsolated {
                guard let self, let pill, self.mode == .hovering, self.anchor === pill,
                      !self.pointerInside(pill) else { return }
                self.pending = nil
                self.dismiss()
            }
        }
        pending = work
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.graceDelay, execute: work)
    }

    private func pointerInside(_ pill: NSView) -> Bool {
        let mouse = NSEvent.mouseLocation
        if panel.isVisible, panel.frame.contains(mouse) { return true }
        guard let window = pill.window else { return false }
        let local = pill.convert(window.convertPoint(fromScreen: mouse), from: nil)
        return pill.bounds.contains(local)
    }

    /// Opens immediately in hover preview mode (used by hover delay and tests).
    func showHoverPreview(for pill: UsageTriggerPill) {
        present(for: pill, mode: .hovering)
    }

    private func present(for pill: UsageTriggerPill, mode newMode: Mode, models: [UsageRowModel]? = nil) {
        let list = models ?? currentModels()
        guard !list.isEmpty, pill.window != nil else {
            dismiss()
            return
        }
        TabHoverCard.shared.dismiss()
        setAnchor(pill)
        mode = newMode
        pill.setCardMode(newMode)
        if newMode == .pinned {
            installPinnedMonitor()
        } else {
            removePinnedMonitor()
        }
        let wasVisible = panel.isVisible
        layoutPanel(for: pill, models: list, preserveScroll: false)
        guard !wasVisible else { return }
        let duration = Motion.duration(Motion.fast)
        if duration == 0 {
            panel.alphaValue = 1
            panel.orderFront(nil)
        } else {
            panel.alphaValue = 0
            panel.orderFront(nil)
            NSAnimationContext.runAnimationGroup { ctx in
                ctx.duration = duration
                panel.animator().alphaValue = 1
            }
        }
    }

    private func layoutPanel(for pill: UsageTriggerPill, models: [UsageRowModel], preserveScroll: Bool) {
        guard let window = pill.window, let screen = window.screen ?? NSScreen.main else {
            dismiss()
            return
        }
        observeWindow(window)
        let config = SessionManager.shared.config
        let chrome = config.chrome
        panel.appearance = NSAppearance(named: chrome.isDark ? .darkAqua : .aqua)
        let visible = screen.visibleFrame
        let maxHeight = max(160, (visible.height * 0.7).rounded(.down))
        let cardSize = card.show(models, chrome: chrome, maxHeight: maxHeight, preserveScroll: preserveScroll)
        let anchorRect = window.convertToScreen(pill.convert(pill.bounds, to: nil))
        let frame = Self.placement(anchor: anchorRect, cardSize: cardSize, visibleFrame: visible)
        panel.setFrame(frame, display: true)
        if panel.parent !== window {
            panel.parent?.removeChildWindow(panel)
            window.addChildWindow(panel, ordered: .above)
        }
    }

    private func installPinnedMonitor() {
        guard localMonitor == nil else { return }
        localMonitor = NSEvent.addLocalMonitorForEvents(
            matching: [.leftMouseDown, .rightMouseDown, .otherMouseDown, .keyDown]
        ) { [weak self] event in
            let eventType = event.type
            let keyCode = eventType == .keyDown ? event.keyCode : 0
            let mods = event.modifierFlags.intersection([.command, .control, .option, .shift])
            let eventWindow = event.window
            let locationInWindow = event.locationInWindow
            let consume = MainActor.assumeIsolated { () -> Bool in
                guard let self, self.mode == .pinned, self.panel.isVisible else { return false }
                if eventType == .keyDown {
                    if keyCode == 53, mods.isEmpty {
                        self.dismiss()
                        return true
                    }
                    return false
                }
                if eventWindow === self.panel { return false }
                if let anchor = self.anchor, eventWindow === anchor.window {
                    let local = anchor.convert(locationInWindow, from: nil)
                    if anchor.bounds.contains(local) { return false }
                }
                self.dismiss()
                return false
            }
            return consume ? nil : event
        }
    }

    private func removePinnedMonitor() {
        if let localMonitor { NSEvent.removeMonitor(localMonitor) }
        localMonitor = nil
    }

    private func observeWindow(_ window: NSWindow) {
        guard observedWindow !== window else { return }
        removeWindowObservers()
        observedWindow = window
        let center = NotificationCenter.default
        let names: [Notification.Name] = [
            NSWindow.willCloseNotification,
            NSWindow.didResignKeyNotification,
            NSWindow.willMoveNotification,
            NSWindow.didResizeNotification,
        ]
        windowObservers = names.map { name in
            center.addObserver(forName: name, object: window, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated { self?.dismiss() }
            }
        }
    }

    private func removeWindowObservers() {
        windowObservers.forEach(NotificationCenter.default.removeObserver)
        windowObservers.removeAll()
        observedWindow = nil
    }
}
