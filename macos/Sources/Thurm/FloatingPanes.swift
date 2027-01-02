import AppKit

/// A pane or browser preview lifted out of a tab's splits: a card above them that the user
/// moves and resizes. Its frame is kept as fractions of the tab's area, so cards scale with
/// the window.
struct FloatingCard: Equatable, Sendable {
    enum Target: Equatable, Sendable {
        case pane(PaneKey)
        case browser(BrowserSurfaceSpec)
        case pluginBlock(PluginBlockSpec)

        var surfaceKey: SurfaceKey {
            switch self {
            case .pane(let key): return .pane(key)
            case .browser(let spec): return .browser(spec.id)
            case .pluginBlock(let spec): return .pluginBlock(spec.key)
            }
        }

        var paneKey: PaneKey? {
            if case .pane(let key) = self { return key }
            return nil
        }

        var browserSpec: BrowserSurfaceSpec? {
            if case .browser(let spec) = self { return spec }
            return nil
        }

        var pluginBlockSpec: PluginBlockSpec? {
            if case .pluginBlock(let spec) = self { return spec }
            return nil
        }
    }

    var target: Target
    var frame: CGRect
    /// Shown over the whole tab.
    var zoomed = false
    /// Placed in cells: its terminal keeps this size, below the size of a card made by hand.
    var cells: CardCells?
    var minimized = false
    /// Where its chip sits while minimized, dragged out of the row of chips: the chip's top left
    /// corner as fractions of the tab's area. `nil` in the row.
    var chip: CGPoint?

    var surfaceKey: SurfaceKey { target.surfaceKey }
    var floatingSurfaceRef: FloatingSurfaceRef {
        switch target {
        case .pane(let pk): return .pane(pk)
        case .browser(let spec): return .browser(spec.id)
        case .pluginBlock(let spec): return .pluginBlock(spec.key)
        }
    }
    var browserSpec: BrowserSurfaceSpec? { target.browserSpec }
    var pluginBlockSpec: PluginBlockSpec? { target.pluginBlockSpec }

    var pane: PaneKey? { target.paneKey }

    init(pane: PaneKey, frame: CGRect, zoomed: Bool = false, cells: CardCells? = nil, minimized: Bool = false,
         chip: CGPoint? = nil) {
        self.target = .pane(pane)
        self.frame = frame
        self.zoomed = zoomed
        self.cells = cells
        self.minimized = minimized
        self.chip = chip
    }

    init(browser: BrowserSurfaceSpec, frame: CGRect, zoomed: Bool = false, minimized: Bool = false,
         chip: CGPoint? = nil) {
        self.target = .browser(browser)
        self.frame = frame
        self.zoomed = zoomed
        self.cells = nil
        self.minimized = minimized
        self.chip = chip
    }

    init(pluginBlock: PluginBlockSpec, frame: CGRect, zoomed: Bool = false, minimized: Bool = false,
         chip: CGPoint? = nil) {
        self.target = .pluginBlock(pluginBlock)
        self.frame = frame
        self.zoomed = zoomed
        self.cells = nil
        self.minimized = minimized
        self.chip = chip
    }

    var minSize: CGSize { cells == nil ? FloatingGeometry.minSize : FloatingGeometry.exactMinSize }

    init(_ saved: FloatingPane) {
        let f = saved.frame.count == 4 ? saved.frame.map { CGFloat($0) } : {
            let d = FloatingGeometry.defaultFraction(index: 0)
            return [d.minX, d.minY, d.width, d.height]
        }()
        self.init(pane: saved.pane, frame: CGRect(x: f[0], y: f[1], width: f[2], height: f[3]), zoomed: saved.zoomed,
                  cells: saved.cells, minimized: saved.minimized,
                  chip: saved.chip.map { CGPoint(x: $0[0], y: $0[1]) })
    }

    init(_ saved: FloatingBrowser) {
        let f = saved.frame.count == 4 ? saved.frame.map { CGFloat($0) } : {
            let d = FloatingGeometry.defaultFraction(index: 0)
            return [d.minX, d.minY, d.width, d.height]
        }()
        self.init(browser: saved.spec, frame: CGRect(x: f[0], y: f[1], width: f[2], height: f[3]), zoomed: saved.zoomed,
                  minimized: saved.minimized,
                  chip: saved.chip.map { CGPoint(x: $0[0], y: $0[1]) })
    }

    init(_ saved: FloatingPluginBlock) {
        let f = saved.frame.count == 4 ? saved.frame.map { CGFloat($0) } : {
            let d = FloatingGeometry.defaultFraction(index: 0)
            return [d.minX, d.minY, d.width, d.height]
        }()
        self.init(pluginBlock: saved.spec, frame: CGRect(x: f[0], y: f[1], width: f[2], height: f[3]), zoomed: saved.zoomed,
                  minimized: saved.minimized,
                  chip: saved.chip.map { CGPoint(x: $0[0], y: $0[1]) })
    }

    var saved: FloatingPane? { savedPane }

    var savedPane: FloatingPane? {
        guard case .pane(let key) = target else { return nil }
        return FloatingPane(pane: key, frame: [frame.minX, frame.minY, frame.width, frame.height].map(Double.init),
                            zoomed: zoomed, cells: cells, minimized: minimized,
                            chip: chip.map { [Double($0.x), Double($0.y)] })
    }

    var savedBrowser: FloatingBrowser? {
        guard case .browser(let spec) = target else { return nil }
        return FloatingBrowser(
            id: spec.id,
            url: spec.url,
            title: spec.title,
            host: spec.host,
            pane: spec.pane,
            hideAddressBar: spec.hideAddressBar,
            frame: [frame.minX, frame.minY, frame.width, frame.height].map(Double.init),
            zoomed: zoomed,
            minimized: minimized,
            chip: chip.map { [Double($0.x), Double($0.y)] }
        )
    }

    var savedPluginBlock: FloatingPluginBlock? {
        guard case .pluginBlock(let spec) = target else { return nil }
        return FloatingPluginBlock(
            id: spec.id,
            plugin: spec.plugin,
            kind: spec.kind,
            title: spec.title,
            icon: spec.icon,
            host: spec.host,
            pane: spec.pane,
            frame: [frame.minX, frame.minY, frame.width, frame.height].map(Double.init),
            zoomed: zoomed,
            minimized: minimized,
            chip: chip.map { [Double($0.x), Double($0.y)] }
        )
    }
}

/// The edges of a card a drag resizes.
struct FloatingEdges: OptionSet, Hashable, Sendable {
    let rawValue: Int
    static let left = FloatingEdges(rawValue: 1)
    static let right = FloatingEdges(rawValue: 2)
    static let top = FloatingEdges(rawValue: 4)
    static let bottom = FloatingEdges(rawValue: 8)
}

/// Where cards go, in a flipped view (y grows down). Pure, for tests.
enum FloatingGeometry {
    /// A card is never smaller than this, nor larger than its area.
    static let minSize = CGSize(width: 280, height: 160)
    /// The least a card placed in cells keeps to before its terminal's metrics are known: its
    /// header and a row of a few cells. Once known, see `cellMinSize`.
    static let exactMinSize = CGSize(width: 32, height: PaneHeader.height + 20)

    /// The least a card placed in cells keeps to: a terminal of 2 columns by 1 row.
    static func cellMinSize(cell: CGSize, padding: CGPoint) -> CGSize {
        cardSize(CardCells(cols: 2, rows: 1)!, cell: cell, padding: padding)
    }
    /// How far either side of a card's edge a drag resizes it.
    static let band: CGFloat = 5

    /// The card for `fraction` of `area`, at least `minSize` and wholly inside the area.
    static func rect(_ fraction: CGRect, in area: CGRect, minSize: CGSize = FloatingGeometry.minSize) -> CGRect {
        let w = min(max(fraction.width * area.width, minSize.width), area.width)
        let h = min(max(fraction.height * area.height, minSize.height), area.height)
        let x = min(max(area.minX + fraction.minX * area.width, area.minX), area.maxX - w)
        let y = min(max(area.minY + fraction.minY * area.height, area.minY), area.maxY - h)
        return CGRect(x: x, y: y, width: w, height: h).integral
    }

    /// Clamps a pinned output card's `fraction` rect strictly inside `area` (`paneArea`).
    static func pinnedOutputRect(_ fraction: CGRect, in area: CGRect, minSize: CGSize) -> CGRect {
        rect(fraction, in: area, minSize: minSize)
    }

    /// How far a chip dragged out of the row keeps from the tab's edges.
    static let chipInset: CGFloat = 8

    /// The chip of `size` whose top left corner is at `fraction` of `area`, kept inside it.
    static func chipRect(_ fraction: CGPoint, size: CGSize, in area: CGRect) -> CGRect {
        let inner = area.insetBy(dx: chipInset, dy: chipInset)
        let w = min(size.width, max(0, inner.width))
        let x = min(max(area.minX + fraction.x * area.width, inner.minX), max(inner.minX, inner.maxX - w))
        let y = min(max(area.minY + fraction.y * area.height, inner.minY), max(inner.minY, inner.maxY - size.height))
        return CGRect(x: x, y: y, width: w, height: size.height).integral
    }

    /// The top left corner of `rect` as fractions of `area`.
    static func chipFraction(of rect: CGRect, in area: CGRect) -> CGPoint {
        guard area.width > 0, area.height > 0 else { return .zero }
        return CGPoint(x: (rect.minX - area.minX) / area.width, y: (rect.minY - area.minY) / area.height)
    }

    /// `rect` as fractions of `area`.
    static func fraction(of rect: CGRect, in area: CGRect) -> CGRect {
        guard area.width > 0, area.height > 0 else { return rect }
        return CGRect(x: (rect.minX - area.minX) / area.width, y: (rect.minY - area.minY) / area.height,
                      width: rect.width / area.width, height: rect.height / area.height)
    }

    /// The size of a card whose terminal is `cells` (with `cell` and `padding`). The inverse of
    /// `TabContentView.terminalFrame(in:cards:)`: a 1pt border, and the header on top.
    static func cardSize(_ cells: CardCells, cell: CGSize, padding: CGPoint) -> CGSize {
        CGSize(width: CGFloat(cells.cols) * cell.width + 2 * padding.x + 2,
               height: CGFloat(cells.rows) * cell.height + 2 * padding.y + PaneHeader.height + 2)
    }

    /// The cells of a card's terminal `size` (its rectangle with `cardSize`'s border and header).
    static func cells(of size: CGSize, cell: CGSize, padding: CGPoint) -> CardCells? {
        guard cell.width > 0, cell.height > 0 else { return nil }
        return CardCells(cols: max(2, Int(((size.width - 2 - 2 * padding.x) / cell.width).rounded())),
                         rows: max(1, Int(((size.height - 2 - PaneHeader.height - 2 * padding.y) / cell.height).rounded())))
    }

    /// The card whose terminal is `cells`, its first cell (`col`, `row`) cells from the first
    /// cell of a terminal view at `anchor` (both with `cell` and `padding`).
    static func cardRect(anchor: CGPoint, cell: CGSize, padding: CGPoint,
                         col: Int, row: Int, cells: CardCells) -> CGRect {
        let size = cardSize(cells, cell: cell, padding: padding)
        return CGRect(x: anchor.x + CGFloat(col) * cell.width - 1,
                      y: anchor.y + CGFloat(row) * cell.height - PaneHeader.height - 1,
                      width: size.width, height: size.height)
    }

    /// A card placed in cells, in `area`: at `fraction`'s position, sized to `cells` whatever the
    /// area's size, and wholly inside the area.
    static func rect(_ fraction: CGRect, cells: CardCells, cell: CGSize, padding: CGPoint, in area: CGRect) -> CGRect {
        guard area.width > 0, area.height > 0 else { return rect(fraction, in: area, minSize: exactMinSize) }
        let size = cardSize(cells, cell: cell, padding: padding)
        let sized = CGRect(x: fraction.minX, y: fraction.minY,
                           width: size.width / area.width, height: size.height / area.height)
        // Its size comes from its cells (at least 2x1): no minimum on top of that.
        return rect(sized, in: area, minSize: .zero)
    }

    /// The fraction of a new card: centered, cascading by `index` so several stay apart.
    static func defaultFraction(index: Int) -> CGRect {
        let step = CGFloat(index % 6) * 0.03
        return CGRect(x: 0.22 + step, y: 0.18 + step, width: 0.56, height: 0.6)
    }

    static func centered(at point: CGPoint, in area: CGRect, index: Int) -> CGRect {
        let d = defaultFraction(index: index)
        guard area.width > 0, area.height > 0 else { return d }
        let x = (point.x - area.minX) / area.width - d.width / 2
        let y = (point.y - area.minY) / area.height - d.height / 2
        return CGRect(x: min(max(0, x), 1 - d.width), y: min(max(0, y), 1 - d.height),
                      width: d.width, height: d.height)
    }

    /// The edges of `rect` within `band` of `point` (empty: not on its edge).
    static func edges(at point: CGPoint, of rect: CGRect) -> FloatingEdges {
        let outer = rect.insetBy(dx: -band, dy: -band)
        guard outer.contains(point), !rect.insetBy(dx: band, dy: band).contains(point) else { return [] }
        var edges: FloatingEdges = []
        if point.x < rect.minX + band { edges.insert(.left) } else if point.x > rect.maxX - band { edges.insert(.right) }
        if point.y < rect.minY + band { edges.insert(.top) } else if point.y > rect.maxY - band { edges.insert(.bottom) }
        return edges
    }

    /// `rect` with `edges` moved by `delta`, kept at least `minSize` and inside `area`; the
    /// opposite edges hold still.
    static func resized(_ rect: CGRect, edges: FloatingEdges, by delta: CGVector, in area: CGRect,
                        minSize: CGSize = FloatingGeometry.minSize) -> CGRect {
        var (minX, minY, maxX, maxY) = (rect.minX, rect.minY, rect.maxX, rect.maxY)
        let minW = min(minSize.width, area.width), minH = min(minSize.height, area.height)
        if edges.contains(.left) { minX = min(max(area.minX, minX + delta.dx), maxX - minW) }
        if edges.contains(.right) { maxX = max(min(area.maxX, maxX + delta.dx), minX + minW) }
        if edges.contains(.top) { minY = min(max(area.minY, minY + delta.dy), maxY - minH) }
        if edges.contains(.bottom) { maxY = max(min(area.maxY, maxY + delta.dy), minY + minH) }
        return CGRect(x: minX, y: minY, width: maxX - minX, height: maxY - minY)
    }

    static let edgeReach: CGFloat = 32

    /// The edge of the splits' `area` (flipped) a card dragged to `point` docks at: the nearest
    /// one within `edgeReach`, and none outside the area.
    static func edge(at point: CGPoint, in area: CGRect) -> SplitDirName? {
        guard area.contains(point) else { return nil }
        let distances: [(SplitDirName, CGFloat)] = [
            (.left, point.x - area.minX), (.right, area.maxX - point.x),
            (.up, point.y - area.minY), (.down, area.maxY - point.y),
        ]
        guard let nearest = distances.min(by: { $0.1 < $1.1 }), nearest.1 <= edgeReach else { return nil }
        return nearest.0
    }

    /// The half of `area` a card docked at `edge` takes.
    static func edgeRect(_ edge: SplitDirName, in area: CGRect) -> CGRect {
        switch edge {
        case .left: return CGRect(x: area.minX, y: area.minY, width: area.width / 2, height: area.height)
        case .right: return CGRect(x: area.midX, y: area.minY, width: area.width / 2, height: area.height)
        case .up: return CGRect(x: area.minX, y: area.minY, width: area.width, height: area.height / 2)
        case .down: return CGRect(x: area.minX, y: area.midY, width: area.width, height: area.height / 2)
        }
    }

    /// The side of `rect` a pane dropped at `point` docks on: the one whose triangle (between
    /// the rectangle's diagonals) holds the point.
    static func dockSide(_ point: CGPoint, in rect: CGRect) -> SplitDirName {
        let dx = (point.x - rect.midX) / max(1, rect.width)
        let dy = (point.y - rect.midY) / max(1, rect.height)
        if abs(dx) > abs(dy) { return dx < 0 ? .left : .right }
        return dy < 0 ? .up : .down
    }

    /// The part of `rect` a pane docked on `side` would take: half of it.
    static func dockRect(_ rect: CGRect, side: SplitDirName, gap: CGFloat) -> CGRect {
        let axis: SplitAxis = side == .left || side == .right ? .horizontal : .vertical
        let (a, b, _) = SplitNode.divide(rect, axis: axis, ratio: 0.5, gap: gap)
        return side == .left || side == .up ? a : b
    }

    /// The parts of the strip `rect` (a divider's hit area) outside `holes`, cut along its
    /// length: the divider's cursor stays off the cards above it.
    static func uncovered(_ rect: CGRect, axis: SplitAxis, by holes: [CGRect]) -> [CGRect] {
        var parts = [rect]
        for hole in holes {
            parts = parts.flatMap { part -> [CGRect] in
                guard part.intersects(hole) else { return [part] }
                switch axis {
                // A vertical divider (side by side panes) runs top to bottom.
                case .horizontal:
                    return [CGRect(x: part.minX, y: part.minY, width: part.width, height: hole.minY - part.minY),
                            CGRect(x: part.minX, y: hole.maxY, width: part.width, height: part.maxY - hole.maxY)]
                        .filter { $0.size.height > 0 }
                case .vertical:
                    return [CGRect(x: part.minX, y: part.minY, width: hole.minX - part.minX, height: part.height),
                            CGRect(x: hole.maxX, y: part.minY, width: part.maxX - hole.maxX, height: part.height)]
                        .filter { $0.size.width > 0 }
                }
            }
        }
        return parts
    }

    /// The cursor for resizing along `edges`.
    static func cursor(for edges: FloatingEdges) -> NSCursor {
        if #available(macOS 15, *) {
            let position: NSCursor.FrameResizePosition
            switch edges {
            case [.top, .left]: position = .topLeft
            case [.top, .right]: position = .topRight
            case [.bottom, .left]: position = .bottomLeft
            case [.bottom, .right]: position = .bottomRight
            case [.left]: position = .left
            case [.right]: position = .right
            case [.top]: position = .top
            default: position = .bottom
            }
            return .frameResize(position: position, directions: .all)
        }
        return edges.isDisjoint(with: [.left, .right]) ? .resizeUpDown : .resizeLeftRight
    }
}

/// Operational urgency tier for minimized floating pane chips.
enum ParkedPaneUrgency: Int, Comparable, Sendable {
    case idle = 0
    case working = 1
    case done = 2
    case failed = 3
    case question = 4
    case permission = 5

    static func < (lhs: ParkedPaneUrgency, rhs: ParkedPaneUrgency) -> Bool {
        lhs.rawValue < rhs.rawValue
    }

    var accessibilityValue: String? {
        switch self {
        case .permission: return "permission"
        case .question: return "question"
        case .failed: return "failed"
        case .done: return "done"
        case .working: return "working"
        case .idle: return nil
        }
    }

    static func classify(info: PaneInfo?, cachedPrompt: PermissionPrompt? = nil) -> ParkedPaneUrgency {
        guard let info, info.alive, let agent = info.agent else { return .idle }
        if agent.permission != nil
            || cachedPrompt != nil
            || (agent.status == .needsInput && info.blockedKind == .permission)
        {
            return .permission
        }
        if agent.status == .needsInput || info.blockedKind == .question {
            return .question
        }
        if agent.status == .error {
            return .failed
        }
        if agent.status == .done {
            return .done
        }
        if agent.status == .working {
            return .working
        }
        return .idle
    }
}

/// Tracks the start time of each parked pane's current waiting/status episode so metadata
/// updates (like topic or message changes advancing `updatedAtMs`) do not push an older waiter
/// behind a newer one.
struct ParkedPaneWaitTracker: Sendable {
    struct Episode: Equatable, Sendable {
        let urgency: ParkedPaneUrgency
        let permissionId: UInt64?
        let startedAt: Date
    }

    private(set) var episodes: [PaneKey: Episode] = [:]

    static func matchingCachedPrompt(
        info: PaneInfo?,
        cachedPrompt: PermissionPrompt?
    ) -> PermissionPrompt? {
        guard let cachedPrompt else { return nil }
        if let permId = info?.agent?.permission {
            return cachedPrompt.id == permId ? cachedPrompt : nil
        }
        return cachedPrompt
    }

    mutating func resolve(
        for surfaces: [SurfaceKey],
        panes: [PaneKey: PaneInfo],
        prompts: [PaneKey: PermissionPrompt] = [:],
        now: Date = Date()
    ) -> [PaneKey: Date] {
        var result: [PaneKey: Date] = [:]
        var activeKeys = Set<PaneKey>()
        for surface in surfaces {
            guard let key = surface.paneKey else { continue }
            activeKeys.insert(key)
            let info = panes[key]
            let cached = Self.matchingCachedPrompt(info: info, cachedPrompt: prompts[key])
            let urgency = ParkedPaneUrgency.classify(info: info, cachedPrompt: cached)
            let permId = info?.agent?.permission ?? cached?.id
            if let existing = episodes[key],
               existing.urgency == urgency,
               existing.permissionId == permId {
                result[key] = existing.startedAt
                continue
            }
            if let cached {
                episodes[key] = Episode(urgency: urgency, permissionId: permId, startedAt: cached.receivedAt)
                result[key] = cached.receivedAt
                continue
            }
            if let ms = info?.agent?.updatedAtMs, ms > 0 {
                let start = Date(timeIntervalSince1970: Double(ms) / 1000.0)
                episodes[key] = Episode(urgency: urgency, permissionId: permId, startedAt: start)
                result[key] = start
            } else if urgency != .idle {
                episodes[key] = Episode(urgency: urgency, permissionId: permId, startedAt: now)
                result[key] = now
            } else {
                episodes.removeValue(forKey: key)
            }
        }
        episodes = episodes.filter { activeKeys.contains($0.key) }
        return result
    }
}

/// Pure, deterministic sorter for minimized floating pane chips.
enum ParkedPaneSorter {
    static func sort(
        _ surfaces: [SurfaceKey],
        enabled: Bool,
        panes: [PaneKey: PaneInfo],
        prompts: [PaneKey: PermissionPrompt] = [:],
        waitStarts: [PaneKey: Date] = [:]
    ) -> [SurfaceKey] {
        guard enabled, surfaces.count > 1 else { return surfaces }
        return surfaces.enumerated()
            .sorted { a, b in
                let keyA = a.element.paneKey
                let keyB = b.element.paneKey
                let infoA = keyA.flatMap { panes[$0] }
                let infoB = keyB.flatMap { panes[$0] }
                let cachedA = ParkedPaneWaitTracker.matchingCachedPrompt(
                    info: infoA,
                    cachedPrompt: keyA.flatMap { prompts[$0] }
                )
                let cachedB = ParkedPaneWaitTracker.matchingCachedPrompt(
                    info: infoB,
                    cachedPrompt: keyB.flatMap { prompts[$0] }
                )
                let urgencyA = ParkedPaneUrgency.classify(info: infoA, cachedPrompt: cachedA)
                let urgencyB = ParkedPaneUrgency.classify(info: infoB, cachedPrompt: cachedB)
                if urgencyA != urgencyB {
                    return urgencyA > urgencyB
                }
                let tsA: Date? = keyA.flatMap { waitStarts[$0] }
                    ?? cachedA?.receivedAt
                    ?? infoA?.agent?.updatedAtMs.flatMap { $0 > 0 ? Date(timeIntervalSince1970: Double($0) / 1000.0) : nil }
                let tsB: Date? = keyB.flatMap { waitStarts[$0] }
                    ?? cachedB?.receivedAt
                    ?? infoB?.agent?.updatedAtMs.flatMap { $0 > 0 ? Date(timeIntervalSince1970: Double($0) / 1000.0) : nil }
                switch (tsA, tsB) {
                case let (ta?, tb?) where ta != tb:
                    return ta < tb
                case (_?, nil):
                    return true
                case (nil, _?):
                    return false
                default:
                    return a.offset < b.offset
                }
            }
            .map(\.element)
    }
}

/// Under a card: its fill and shadow. The terminal's background color, opaque, so the panes
/// below never show through (even in a translucent window), and the header sits on it.
@MainActor
final class FloatingCardBack: NSView {
    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        guard let layer else { return }
        layer.cornerRadius = TabContentView.cardRadius
        layer.cornerCurve = .continuous
        layer.shadowColor = NSColor.black.cgColor
        layer.shadowOpacity = 0.32
        layer.shadowRadius = 14
        layer.shadowOffset = CGSize(width: 0, height: -5)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    var fill: NSColor = .black {
        didSet { layer?.backgroundColor = fill.withAlphaComponent(1).cgColor }
    }
}

/// Over a card: its outline, in the accent color while it has the focus. Clicks pass through.
@MainActor
final class FloatingCardRim: NSView {
    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.cornerRadius = TabContentView.cardRadius
        layer?.cornerCurve = .continuous
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    func update(focused: Bool) {
        let chrome = SessionManager.shared.config.chrome
        let accent = focused && SessionManager.shared.config.activePaneBorder
        layer?.borderWidth = accent ? 1.5 : ChromeStroke.width
        layer?.borderColor = (accent ? chrome.accent : focused ? chrome.strokeStrong : chrome.stroke).cgColor
    }
}

enum DockIndicatorStyle: Equatable {
    case split
    case swap
}

@MainActor
final class DockIndicator: NSView {
    private static let minSwapBadgeSize = CGSize(width: 88, height: 44)

    private var currentStyle: DockIndicatorStyle?
    private let swapBadge = NSView()
    private let swapIcon = NSImageView()
    private let swapLabel = NSTextField(labelWithString: "Swap")

    var styleForTesting: DockIndicatorStyle? { currentStyle }
    var isSwapBadgeVisibleForTesting: Bool { !isHidden && !swapBadge.isHidden }

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.cornerRadius = TabContentView.cardRadius
        layer?.cornerCurve = .continuous
        layer?.borderWidth = 2
        isHidden = true

        swapBadge.wantsLayer = true
        swapBadge.layer?.cornerRadius = 11
        swapBadge.layer?.cornerCurve = .continuous
        swapBadge.layer?.borderWidth = 1
        swapBadge.isHidden = true
        swapBadge.translatesAutoresizingMaskIntoConstraints = false

        swapIcon.image = NSImage(systemSymbolName: "arrow.left.arrow.right", accessibilityDescription: "Swap")
        swapIcon.symbolConfiguration = .init(pointSize: 11, weight: .semibold)
        swapIcon.imageScaling = .scaleProportionallyDown
        swapIcon.translatesAutoresizingMaskIntoConstraints = false

        swapLabel.font = .systemFont(ofSize: 11, weight: .semibold)
        swapLabel.lineBreakMode = .byClipping
        swapLabel.translatesAutoresizingMaskIntoConstraints = false

        swapBadge.addSubview(swapIcon)
        swapBadge.addSubview(swapLabel)
        addSubview(swapBadge)
        NSLayoutConstraint.activate([
            swapBadge.centerXAnchor.constraint(equalTo: centerXAnchor),
            swapBadge.centerYAnchor.constraint(equalTo: centerYAnchor),
            swapBadge.heightAnchor.constraint(equalToConstant: 22),
            swapIcon.leadingAnchor.constraint(equalTo: swapBadge.leadingAnchor, constant: 8),
            swapIcon.centerYAnchor.constraint(equalTo: swapBadge.centerYAnchor),
            swapIcon.widthAnchor.constraint(equalToConstant: 13),
            swapIcon.heightAnchor.constraint(equalToConstant: 13),
            swapLabel.leadingAnchor.constraint(equalTo: swapIcon.trailingAnchor, constant: 5),
            swapLabel.trailingAnchor.constraint(equalTo: swapBadge.trailingAnchor, constant: -8),
            swapLabel.centerYAnchor.constraint(equalTo: swapBadge.centerYAnchor),
        ])
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    func show(_ rect: CGRect?) {
        show(rect, style: .split)
    }

    func show(_ rect: CGRect?, style: DockIndicatorStyle) {
        guard let rect else {
            isHidden = true
            currentStyle = nil
            swapBadge.isHidden = true
            return
        }
        currentStyle = style
        let chrome = SessionManager.shared.config.chrome
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        switch style {
        case .split:
            layer?.backgroundColor = chrome.accent.withAlphaComponent(0.18).cgColor
            layer?.borderColor = chrome.accent.withAlphaComponent(0.7).cgColor
            swapBadge.isHidden = true
        case .swap:
            layer?.backgroundColor = chrome.accent.withAlphaComponent(0.14).cgColor
            layer?.borderColor = chrome.accent.withAlphaComponent(0.85).cgColor
            swapBadge.layer?.backgroundColor = chrome.surfaceRaised.cgColor
            swapBadge.layer?.borderColor = chrome.accent.cgColor
            swapIcon.contentTintColor = chrome.accent
            swapLabel.textColor = chrome.contentPrimary
            swapBadge.isHidden = rect.width < Self.minSwapBadgeSize.width
                || rect.height < Self.minSwapBadgeSize.height
        }
        CATransaction.commit()
        frame = rect
        isHidden = false
    }
}

@MainActor
final class MinimizedCardsBar: NSView {
    static let spacing: CGFloat = 6

    var onRestore: ((PaneKey) -> Void)?
    var onRestoreSurface: ((SurfaceKey) -> Void)?
    /// A press on a chip (see `MinimizedCardChip.onPress`).
    var onPress: ((PaneKey, NSEvent) -> Bool)?
    var onPressSurface: ((SurfaceKey, NSEvent) -> Bool)?
    var surfaces: [SurfaceKey] = [] {
        didSet { if surfaces != oldValue { rebuild() } }
    }
    var panes: [PaneKey] {
        get { surfaces.compactMap(\.paneKey) }
        set { surfaces = newValue.map { .pane($0) } }
    }
    private(set) var chips: [MinimizedCardChip] = []
    private var chipsBySurface: [SurfaceKey: MinimizedCardChip] = [:]
    let overflow = NSButton(title: "", target: nil, action: nil)
    private(set) var overflowSurfaces: [SurfaceKey] = []
    var overflowPanes: [PaneKey] { overflowSurfaces.compactMap(\.paneKey) }

    override init(frame: NSRect) {
        super.init(frame: frame)
        isHidden = true
        overflow.bezelStyle = .inline
        overflow.font = .systemFont(ofSize: 11, weight: .medium)
        overflow.target = self
        overflow.action = #selector(showOverflow)
        overflow.isHidden = true
        addSubview(overflow)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }

    private func rebuild() {
        let keepSet = Set(surfaces)
        for (surface, chip) in chipsBySurface where !keepSet.contains(surface) {
            chip.removeFromSuperview()
            chipsBySurface.removeValue(forKey: surface)
        }
        chips = surfaces.map { surface in
            if let existing = chipsBySurface[surface] {
                return existing
            }
            let chip = MinimizedCardChip(surface: surface)
            chip.onClick = { [weak self] in
                if let onRestoreSurface = self?.onRestoreSurface {
                    onRestoreSurface(surface)
                } else if case .pane(let pane) = surface {
                    self?.onRestore?(pane)
                }
            }
            chip.onPress = { [weak self] event in
                if let onPressSurface = self?.onPressSurface {
                    return onPressSurface(surface, event)
                }
                if case .pane(let pane) = surface {
                    return self?.onPress?(pane, event) ?? false
                }
                return false
            }
            chipsBySurface[surface] = chip
            addSubview(chip)
            return chip
        }
        var order: [ObjectIdentifier: Int] = [:]
        order.reserveCapacity(chips.count + 1)
        for (idx, chip) in chips.enumerated() {
            order[ObjectIdentifier(chip)] = idx
        }
        order[ObjectIdentifier(overflow)] = chips.count
        sortSubviews({ lhs, rhs, context in
            guard let context else { return .orderedSame }
            let map = context.assumingMemoryBound(to: [ObjectIdentifier: Int].self).pointee
            let li = map[ObjectIdentifier(lhs)] ?? Int.max
            let ri = map[ObjectIdentifier(rhs)] ?? Int.max
            if li < ri { return .orderedAscending }
            if li > ri { return .orderedDescending }
            return .orderedSame
        }, context: &order)
    }

    func refresh() {
        chips.forEach { $0.refresh() }
    }

    func fit(maxWidth: CGFloat) -> CGSize {
        let height = MinimizedCardChip.height
        let widths = chips.map { min($0.fittingSize.width, maxWidth) }
        func rowWidth(_ widths: [CGFloat]) -> CGFloat {
            widths.reduce(0, +) + Self.spacing * CGFloat(max(0, widths.count - 1))
        }
        var shown = chips.count
        var visibleWidths = widths
        while rowWidth(visibleWidths) > maxWidth && shown > 0 {
            shown -= 1
            overflow.title = "+\(chips.count - shown)"
            let more = min(overflow.fittingSize.width + 8, maxWidth)
            visibleWidths = Array(widths.prefix(shown)) + [more]
        }
        overflowSurfaces = chips[shown...].map(\.surface)
        overflow.isHidden = overflowSurfaces.isEmpty
        overflow.setAccessibilityLabel("\(overflowSurfaces.count) more minimized panes")
        let hiddenChips = chips[shown...]
        let focusedMovedToOverflow: Bool = {
            guard !overflowSurfaces.isEmpty,
                  let focused = window?.firstResponder as? MinimizedCardChip
            else { return false }
            return hiddenChips.contains { $0 === focused }
        }()
        let views: [NSView] = Array(chips.prefix(shown)) + (overflowSurfaces.isEmpty ? [] : [overflow])
        for chip in hiddenChips { chip.isHidden = true }
        for chip in chips.prefix(shown) { chip.isHidden = false }
        var x: CGFloat = 0
        for (view, width) in zip(views, visibleWidths) {
            view.frame = NSRect(x: x, y: 0, width: width, height: height)
            x += width + Self.spacing
        }
        if focusedMovedToOverflow {
            window?.makeFirstResponder(overflow)
        }
        return CGSize(width: rowWidth(visibleWidths), height: views.isEmpty ? 0 : height)
    }

    func overflowMenu() -> NSMenu {
        let menu = NSMenu()
        for surface in overflowSurfaces {
            let item = NSMenuItem(title: MinimizedCardChip.title(for: surface),
                                  action: #selector(restoreFromMenu(_:)), keyEquivalent: "")
            item.target = self
            item.representedObject = surface
            menu.addItem(item)
        }
        return menu
    }

    @objc private func showOverflow() {
        overflowMenu().popUp(positioning: nil, at: NSPoint(x: overflow.frame.minX, y: overflow.frame.maxY), in: self)
    }

    @objc func restoreFromMenu(_ sender: NSMenuItem) {
        guard let surface = sender.representedObject as? SurfaceKey else { return }
        if let onRestoreSurface {
            onRestoreSurface(surface)
        } else if case .pane(let pane) = surface {
            onRestore?(pane)
        }
    }
}

@MainActor
final class MinimizedCardChip: NSView {
    static let height: CGFloat = 26
    static let maxTitleWidth: CGFloat = 180

    let surface: SurfaceKey
    var pane: PaneKey? { surface.paneKey }
    var onClick: (() -> Void)?
    /// Tracks a press until the button is released; true when it moved the chip (or was
    /// cancelled), false for a click.
    var onPress: ((NSEvent) -> Bool)?
    private let icon = NSImageView()
    private let dot = NSView()
    private let title = NSTextField(labelWithString: "")
    private var iconKind: PaneIcon?
    private var status: AgentStatus?
    private var urgency: ParkedPaneUrgency = .idle
    private var hovering = false {
        didSet { if hovering != oldValue { refresh() } }
    }

    convenience init(pane: PaneKey) {
        self.init(surface: .pane(pane))
    }

    init(surface: SurfaceKey) {
        self.surface = surface
        super.init(frame: .zero)
        wantsLayer = true
        layer?.cornerRadius = Self.height / 2
        layer?.cornerCurve = .continuous
        layer?.borderWidth = ChromeStroke.width
        icon.imageScaling = .scaleProportionallyDown
        dot.wantsLayer = true
        dot.layer?.cornerRadius = 3
        title.font = .systemFont(ofSize: 11, weight: .medium)
        title.lineBreakMode = .byTruncatingTail
        title.maximumNumberOfLines = 1
        for v in [icon, dot, title] as [NSView] {
            v.translatesAutoresizingMaskIntoConstraints = false
            addSubview(v)
        }
        NSLayoutConstraint.activate([
            heightAnchor.constraint(equalToConstant: Self.height),
            icon.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 9),
            icon.centerYAnchor.constraint(equalTo: centerYAnchor),
            icon.widthAnchor.constraint(equalToConstant: 13),
            icon.heightAnchor.constraint(equalToConstant: 13),
            dot.widthAnchor.constraint(equalToConstant: 6),
            dot.heightAnchor.constraint(equalToConstant: 6),
            dot.trailingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 2),
            dot.bottomAnchor.constraint(equalTo: icon.bottomAnchor, constant: 1),
            title.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 6),
            title.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -10),
            title.centerYAnchor.constraint(equalTo: centerYAnchor),
            title.widthAnchor.constraint(lessThanOrEqualToConstant: Self.maxTitleWidth),
        ])
        addTrackingArea(NSTrackingArea(rect: .zero, options: [.mouseEnteredAndExited, .activeInActiveApp, .inVisibleRect],
                                       owner: self))
        refresh()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    static func title(for surface: SurfaceKey) -> String {
        switch surface {
        case .pane(let pane):
            return PaneHeader.title(of: pane, info: SessionManager.shared.panes[pane])
        case .browser(let id):
            let ctrl = BrowserManager.shared.controllers[id]
            let spec = BrowserManager.shared.specs[id]
            let rawTitle = (ctrl?.currentTitle).flatMap { $0.isEmpty ? nil : $0 }
                ?? spec?.title.flatMap { $0.isEmpty ? nil : $0 }
            let rawURL = ctrl?.logicalURLString ?? spec?.url ?? "Browser"
            let host = ctrl?.host ?? spec?.effectiveHost ?? localHost
            let base = rawTitle ?? URL(string: rawURL)?.host ?? rawURL
            return host == localHost ? base : "\(host) · \(base)"
        case .pluginBlock(let key):
            if let block = Extensions.shared.pluginBlock(id: key.id, host: key.effectiveHost) {
                return block.title
            }
            if let spec = savedPluginBlockSpec(for: key), !spec.title.isEmpty {
                return spec.title
            }
            return "Plugin Block"
        }
    }

    private static func savedPluginBlockSpec(for key: PluginBlockKey) -> PluginBlockSpec? {
        for tab in SessionManager.shared.liveTabs {
            if let spec = (tab.content.root.pluginBlocks + tab.content.floating.compactMap(\.pluginBlockSpec))
                .first(where: { $0.key == key }) {
                return spec
            }
        }
        for ws in SessionManager.shared.workspaces {
            if let cached = ws.cachedTabs {
                for tab in cached {
                    if let spec = (tab.content.root.pluginBlocks + tab.content.floating.compactMap(\.pluginBlockSpec))
                        .first(where: { $0.key == key }) {
                        return spec
                    }
                }
            }
            for tab in ws.hiddenTabs {
                if let spec = tab.allPluginBlocks.first(where: { $0.key == key }) {
                    return spec
                }
            }
        }
        return nil
    }

    func refresh() {
        let chrome = SessionManager.shared.config.chrome
        let text = Self.title(for: surface)
        if title.stringValue != text { title.stringValue = text }
        toolTip = "\(text)\nClick to restore, drag to move"
        title.textColor = hovering ? chrome.contentPrimary : chrome.contentSecondary
        icon.contentTintColor = hovering ? chrome.contentPrimary : chrome.contentSecondary
        layer?.backgroundColor = chrome.surfaceRaised.cgColor

        switch surface {
        case .pane(let pane):
            let info = SessionManager.shared.panes[pane]
            let kind = PaneIcon(info)
            if kind != iconKind {
                iconKind = kind
                icon.image = kind.glyph(size: 13)
            }
            status = info?.agent?.status
            urgency = ParkedPaneUrgency.classify(
                info: info,
                cachedPrompt: PendingPermissionStore.shared.prompts[pane]
            )
            let borderColor: NSColor
            switch urgency {
            case .permission, .question:
                dot.isHidden = false
                dot.layer?.backgroundColor = chrome.warning.cgColor
                borderColor = chrome.warning.withAlphaComponent(hovering ? 0.85 : 0.55)
            case .failed:
                dot.isHidden = false
                dot.layer?.backgroundColor = chrome.danger.cgColor
                borderColor = chrome.danger.withAlphaComponent(hovering ? 0.85 : 0.5)
            case .done:
                dot.isHidden = false
                dot.layer?.backgroundColor = chrome.success.cgColor
                borderColor = chrome.success.withAlphaComponent(hovering ? 0.7 : 0.4)
            case .working:
                dot.isHidden = false
                dot.layer?.backgroundColor = (status?.color ?? chrome.accent).cgColor
                borderColor = hovering ? chrome.strokeStrong : chrome.stroke
            case .idle:
                dot.isHidden = status == nil || status == .idle
                dot.layer?.backgroundColor = status?.color.cgColor
                borderColor = hovering ? chrome.strokeStrong : chrome.stroke
            }
            layer?.borderColor = borderColor.cgColor
        case .browser:
            iconKind = nil
            if icon.image == nil {
                icon.image = NSImage(systemSymbolName: "globe", accessibilityDescription: "Browser Preview")
            }
            status = nil
            urgency = .idle
            dot.isHidden = true
            layer?.borderColor = (hovering ? chrome.strokeStrong : chrome.stroke).cgColor
        case .pluginBlock(let key):
            iconKind = nil
            let rawIcon = Extensions.shared.pluginBlock(id: key.id, host: key.effectiveHost)?.icon
                ?? Self.savedPluginBlockSpec(for: key)?.icon
            let symbol = PluginWidgetIcons.resolveSFSymbol(rawIcon, defaultFallback: PluginWidgetIcons.fallbackSymbol)
            if icon.image == nil || icon.identifier?.rawValue != symbol {
                let img = PluginWidgetIcons.nsImage(for: rawIcon, pointSize: 13)
                icon.image = img
                icon.identifier = NSUserInterfaceItemIdentifier(symbol)
            }
            status = nil
            urgency = .idle
            dot.isHidden = true
            layer?.borderColor = (hovering ? chrome.strokeStrong : chrome.stroke).cgColor
        }
    }

    override func isAccessibilityElement() -> Bool { true }
    override func accessibilityRole() -> NSAccessibility.Role? { .button }
    override func accessibilityLabel() -> String? { "Restore \(title.stringValue)" }
    override func accessibilityValue() -> Any? { urgency.accessibilityValue ?? status?.rawValue }

    override func accessibilityPerformPress() -> Bool {
        onClick?()
        return true
    }

    override var acceptsFirstResponder: Bool { true }
    override var canBecomeKeyView: Bool { true }

    override func keyDown(with event: NSEvent) {
        if event.charactersIgnoringModifiers == " " || event.keyCode == 36 || event.keyCode == 76 {
            onClick?()
        } else {
            super.keyDown(with: event)
        }
    }

    override func drawFocusRingMask() {
        NSBezierPath(roundedRect: bounds, xRadius: Self.height / 2, yRadius: Self.height / 2).fill()
    }

    override var focusRingMaskBounds: NSRect { bounds }

    override func mouseEntered(with event: NSEvent) { hovering = true }
    override func mouseExited(with event: NSEvent) { hovering = false }

    /// A press that neither moved the chip nor was cancelled, released over the chip (`chip`,
    /// in the coordinates of `released`).
    static func isClick(moved: Bool, cancelled: Bool, released: CGPoint, chip: CGRect) -> Bool {
        !moved && !cancelled && chip.contains(released)
    }

    override func mouseDown(with event: NSEvent) {
        guard let onPress else { return }
        if !onPress(event) { onClick?() }
    }

    override func mouseUp(with event: NSEvent) {
        if onPress == nil, bounds.contains(convert(event.locationInWindow, from: nil)) { onClick?() }
    }

    override func resetCursorRects() {
        addCursorRect(bounds, cursor: .pointingHand)
    }
}
