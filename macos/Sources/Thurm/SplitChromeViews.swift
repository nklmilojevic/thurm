import AppKit
import QuartzCore

/// Flat fills under the terminals (see `TabContentView.updateBackdrop`), one layer each.
/// Clicks pass through.
@MainActor
final class SplitBackdrop: NSView {
    private var fills: [CALayer] = []

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }

    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    func show(_ rects: [(NSRect, NSColor)]) {
        guard let layer else { return }
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        while fills.count < rects.count {
            let fill = CALayer()
            layer.addSublayer(fill)
            fills.append(fill)
        }
        for (i, fill) in fills.enumerated() {
            guard i < rects.count else {
                fill.isHidden = true
                continue
            }
            fill.isHidden = false
            fill.frame = rects[i].0
            fill.backgroundColor = rects[i].1.cgColor
        }
        CATransaction.commit()
    }
}

/// The accent ring around the focused pane in splits without cards (`window.active_pane_border`),
/// over the terminals, inside the pane's rectangle. Clicks pass through.
@MainActor
final class FocusRing: NSView {
    static let width: CGFloat = 1.5

    var ring: NSRect?

    private let shape = CAShapeLayer()

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        shape.fillColor = nil
        layer?.addSublayer(shape)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }

    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        shape.contentsScale = window?.backingScaleFactor ?? 2
    }

    func refresh() {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        defer { CATransaction.commit() }
        guard let ring, ring.width > Self.width, ring.height > Self.width else {
            shape.isHidden = true
            return
        }
        shape.isHidden = false
        shape.frame = bounds
        shape.path = CGPath(rect: ring.insetBy(dx: Self.width / 2, dy: Self.width / 2), transform: nil)
        shape.strokeColor = SessionManager.shared.config.chrome.accent.cgColor
        shape.lineWidth = Self.width
    }
}

/// Split cards' gutters (in the sidebar's color) and faint outlines, over the panes so the rounded
/// corners cover the terminals' square ones. Clicks pass through. A card corner near a window
/// corner follows the window's curve, so the two stay concentric. Shape layers, not a drawn
/// view: a layout move changes their paths each frame, which the render server rasterizes,
/// instead of the app repainting and uploading a window-sized bitmap.
@MainActor
final class CardChrome: NSView {
    var area: NSRect = .zero
    var cards: [(rect: NSRect, focused: Bool)] = []
    /// `window.active_pane_border`: the focused card's outline in the accent color.
    var accentsFocused = false
    var opacity: CGFloat = 1
    var windowRadius: CGFloat = 0
    /// The window's corners, in this view.
    var windowCorners: [NSPoint] = []
    /// The divider being hovered or dragged, and how far its highlight has eased in (0...1).
    var highlight: (rect: NSRect, axis: SplitAxis, amount: CGFloat)?
    var scale: CGFloat = 2

    private let gutter = CAShapeLayer()
    private var outlines: [CAShapeLayer] = []
    private let bar = CALayer()

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.addSublayer(gutter)
        layer?.addSublayer(bar)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }

    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    /// Applies the properties above to the layers.
    func refresh() {
        guard let layer else { return }
        let chrome = SessionManager.shared.config.chrome
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        defer { CATransaction.commit() }
        // A card opening or closing can be flatter than its outline; it has nothing to show.
        let cards = cards.filter { $0.rect.width >= 1 && $0.rect.height >= 1 }
        let radii = cards.map { corners(of: $0.rect) }
        gutter.frame = bounds
        gutter.contentsScale = scale
        gutter.path = CardPath.gutter(area, cards: zip(cards, radii).map { ($0.rect, $1) })
        gutter.fillColor = chrome.surface.withAlphaComponent(opacity).cgColor
        // A hairline around each card, a touch brighter around the focused pane. Light on dark
        // themes, so it reads as an edge. Each outline layer covers only its card, which bounds
        // the blend.
        while outlines.count < cards.count {
            let outline = CAShapeLayer()
            outline.fillColor = nil
            layer.insertSublayer(outline, below: bar)
            outlines.append(outline)
        }
        let blend = chrome.isDark ? CIFilter(name: "CIAdditionCompositing") : nil
        for (i, outline) in outlines.enumerated() {
            guard i < cards.count else {
                outline.isHidden = true
                continue
            }
            let (card, r) = (cards[i], radii[i])
            outline.isHidden = false
            outline.frame = card.rect
            outline.contentsScale = scale
            let accent = card.focused && accentsFocused
            let inset = accent ? FocusRing.width / 2 : 0.5
            let local = CGRect(origin: .zero, size: card.rect.size).insetBy(dx: inset, dy: inset)
            outline.path = CardPath.rounded(local, radii: r.map { $0 - inset })
            let color = card.focused ? chrome.strokeStrong : chrome.stroke
            outline.strokeColor = accent ? chrome.accent.cgColor
                : color.withAlphaComponent(color.alphaComponent * max(opacity, 0.6)).cgColor
            outline.lineWidth = accent ? FocusRing.width : ChromeStroke.width
            let filter = accent ? nil : blend
            if (outline.compositingFilter == nil) != (filter == nil) { outline.compositingFilter = filter }
        }
        if let highlight, highlight.amount > 0 {
            let r = highlight.rect
            let width = 1 + 2 * highlight.amount
            bar.isHidden = false
            bar.frame = highlight.axis == .horizontal
                ? NSRect(x: r.midX - width / 2, y: r.minY, width: width, height: r.height)
                : NSRect(x: r.minX, y: r.midY - width / 2, width: r.width, height: width)
            bar.backgroundColor = (chrome.surface.blended(withFraction: 0.35 * highlight.amount, of: chrome.contentPrimary)
                ?? chrome.contentPrimary).cgColor
        } else {
            bar.isHidden = true
        }
    }

    /// Radii of `rect`'s corners (top left, top right, bottom right, bottom left): the window's,
    /// less the distance, where a window corner is close; else the cards' own.
    private func corners(of rect: NSRect) -> [CGFloat] {
        SplitLayoutGeometry.cornerRadii(of: rect, baseRadius: TabContentView.cardRadius,
                                          windowRadius: windowRadius, windowCorners: windowCorners)
    }
}

/// Draggable horizontal divider between the Chat surface (top) and collapsible Metal Terminal
/// drawer (bottom). Exposes a generous hit strip while drawing a crisp 1pt hairline that
/// highlights on hover or active drag.
@MainActor
final class ChatTerminalDrawerDividerView: NSView {
    let pane: PaneKey
    var onDragBegin: (() -> Void)?
    var onDragChanged: ((NSPoint) -> Void)?
    var onDragEnd: (() -> Void)?

    private let lineLayer = CALayer()
    private let gripLayer = CALayer()
    private var isHovering = false
    private var isDragging = false
    private var dragGrabOffsetY: CGFloat = 0

    init(pane: PaneKey) {
        self.pane = pane
        super.init(frame: .zero)
        wantsLayer = true
        layer?.addSublayer(lineLayer)
        gripLayer.cornerRadius = 1.5
        layer?.addSublayer(gripLayer)
        applyTheme()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }

    override func layout() {
        super.layout()
        updateLayers()
    }

    override func resetCursorRects() {
        addCursorRect(bounds, cursor: .resizeUpDown)
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(
            rect: bounds,
            options: [.mouseEnteredAndExited, .activeInKeyWindow, .inVisibleRect],
            owner: self
        ))
    }

    override func mouseEntered(with event: NSEvent) {
        isHovering = true
        updateLayers()
    }

    override func mouseExited(with event: NSEvent) {
        isHovering = false
        updateLayers()
    }

    override func mouseDown(with event: NSEvent) {
        let centerInWindow = convert(NSPoint(x: bounds.midX, y: bounds.midY), to: nil)
        dragGrabOffsetY = event.locationInWindow.y - centerInWindow.y
        isDragging = true
        updateLayers()
        onDragBegin?()
    }

    override func mouseDragged(with event: NSEvent) {
        guard isDragging else { return }
        var adjusted = event.locationInWindow
        adjusted.y -= dragGrabOffsetY
        onDragChanged?(adjusted)
    }

    override func mouseUp(with event: NSEvent) {
        guard isDragging else { return }
        isDragging = false
        dragGrabOffsetY = 0
        updateLayers()
        onDragEnd?()
    }

    func applyTheme() {
        updateLayers()
    }

    private func updateLayers() {
        let chrome = SessionManager.shared.config.chrome
        let active = isDragging || isHovering
        let lineHeight: CGFloat = active ? 2 : ChatTerminalDrawerGeometry.dividerThickness
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        defer { CATransaction.commit() }
        lineLayer.frame = CGRect(
            x: 0,
            y: (bounds.height - lineHeight) * 0.5,
            width: bounds.width,
            height: lineHeight
        )
        lineLayer.backgroundColor = (active ? chrome.accent : chrome.strokeStrong).cgColor

        let gripWidth = min(32, max(0, bounds.width - 24))
        let gripHeight: CGFloat = 3
        gripLayer.isHidden = gripWidth < 12
        gripLayer.frame = CGRect(
            x: (bounds.width - gripWidth) * 0.5,
            y: (bounds.height - gripHeight) * 0.5,
            width: gripWidth,
            height: gripHeight
        )
        gripLayer.backgroundColor = (active ? chrome.accent : chrome.contentTertiary.withAlphaComponent(0.45)).cgColor
    }
}
