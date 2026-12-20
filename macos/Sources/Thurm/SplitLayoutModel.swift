import Foundation
import CoreGraphics

/// Orientation of a split: `.horizontal` places children side by side (vertical divider),
/// `.vertical` stacks them (horizontal divider).
enum SplitAxis {
    case horizontal
    case vertical
}

enum FocusDirection {
    case left, right, up, down
}

/// A divider between the two children of a split.
struct SplitDivider: Equatable {
    /// Visible 1pt line.
    let rect: CGRect
    /// Wider area that accepts drags.
    let hitRect: CGRect
    let axis: SplitAxis
    /// Path from the root to the split (false = first child, true = second child).
    let path: [Bool]
    /// Rectangle occupied by that split.
    let container: CGRect
}

/// Binary split tree of terminal panes, browser preview surfaces, and plugin blocks, mirroring `LayoutNode`.
indirect enum SplitNode {
    case leaf(PaneKey)
    case browser(BrowserSurfaceSpec)
    case pluginBlock(PluginBlockSpec)
    case split(axis: SplitAxis, ratio: CGFloat, first: SplitNode, second: SplitNode)

    var panes: [PaneKey] {
        switch self {
        case .leaf(let id):
            return [id]
        case .browser, .pluginBlock:
            return []
        case .split(_, _, let first, let second):
            return first.panes + second.panes
        }
    }

    var browsers: [BrowserSurfaceSpec] {
        switch self {
        case .leaf, .pluginBlock:
            return []
        case .browser(let spec):
            return [spec]
        case .split(_, _, let first, let second):
            return first.browsers + second.browsers
        }
    }

    var pluginBlocks: [PluginBlockSpec] {
        switch self {
        case .leaf, .browser:
            return []
        case .pluginBlock(let spec):
            return [spec]
        case .split(_, _, let first, let second):
            return first.pluginBlocks + second.pluginBlocks
        }
    }

    var surfaces: [SurfaceKey] {
        switch self {
        case .leaf(let id):
            return [.pane(id)]
        case .browser(let spec):
            return [.browser(spec.id)]
        case .pluginBlock(let spec):
            return [.pluginBlock(spec.id)]
        case .split(_, _, let first, let second):
            return first.surfaces + second.surfaces
        }
    }

    func contains(_ id: PaneKey) -> Bool {
        containsSurface(.pane(id))
    }

    func containsBrowser(_ id: String) -> Bool {
        containsSurface(.browser(id))
    }

    func containsPluginBlock(_ id: String) -> Bool {
        containsSurface(.pluginBlock(id))
    }

    func containsSurface(_ target: SurfaceKey) -> Bool {
        switch self {
        case .leaf(let leaf):
            return .pane(leaf) == target
        case .browser(let spec):
            return .browser(spec.id) == target
        case .pluginBlock(let spec):
            return .pluginBlock(spec.id) == target
        case .split(_, _, let first, let second):
            return first.containsSurface(target) || second.containsSurface(target)
        }
    }

    func updatingBrowser(_ spec: BrowserSurfaceSpec) -> SplitNode {
        switch self {
        case .leaf, .pluginBlock:
            return self
        case .browser(let existing):
            return existing.id == spec.id ? .browser(spec) : self
        case .split(let axis, let ratio, let first, let second):
            return .split(axis: axis, ratio: ratio,
                          first: first.updatingBrowser(spec),
                          second: second.updatingBrowser(spec))
        }
    }

    func updatingPluginBlock(_ spec: PluginBlockSpec) -> SplitNode {
        switch self {
        case .leaf, .browser:
            return self
        case .pluginBlock(let existing):
            return existing.id == spec.id ? .pluginBlock(spec) : self
        case .split(let axis, let ratio, let first, let second):
            return .split(axis: axis, ratio: ratio,
                          first: first.updatingPluginBlock(spec),
                          second: second.updatingPluginBlock(spec))
        }
    }

    /// Splits `target`, putting `newNode` on the given side with `share` of the space.
    func insertingSurface(_ newNode: SplitNode, at target: SurfaceKey, direction: SplitDirName,
                          share: CGFloat = 0.5) -> SplitNode {
        switch self {
        case .leaf(let id) where .pane(id) == target:
            return Self.makeSplit(existing: self, inserted: newNode, direction: direction, share: share)
        case .browser(let spec) where .browser(spec.id) == target:
            return Self.makeSplit(existing: self, inserted: newNode, direction: direction, share: share)
        case .pluginBlock(let spec) where .pluginBlock(spec.id) == target:
            return Self.makeSplit(existing: self, inserted: newNode, direction: direction, share: share)
        case .leaf, .browser, .pluginBlock:
            return self
        case .split(let axis, let ratio, let first, let second):
            return .split(axis: axis, ratio: ratio,
                          first: first.insertingSurface(newNode, at: target, direction: direction, share: share),
                          second: second.insertingSurface(newNode, at: target, direction: direction, share: share))
        }
    }

    private static func makeSplit(existing: SplitNode, inserted: SplitNode, direction: SplitDirName,
                                  share: CGFloat) -> SplitNode {
        switch direction {
        case .right: return .split(axis: .horizontal, ratio: 1 - share, first: existing, second: inserted)
        case .left: return .split(axis: .horizontal, ratio: share, first: inserted, second: existing)
        case .down: return .split(axis: .vertical, ratio: 1 - share, first: existing, second: inserted)
        case .up: return .split(axis: .vertical, ratio: share, first: inserted, second: existing)
        }
    }

    /// Splits `target`, putting `newPane` on the given side with `share` of the space.
    func inserting(_ newPane: PaneKey, at target: PaneKey, direction: SplitDirName,
                   share: CGFloat = 0.5) -> SplitNode {
        insertingSurface(.leaf(newPane), at: .pane(target), direction: direction, share: share)
    }

    /// `newNode` on the `edge` side of the whole tree, with `share` of the space.
    func wrappingSurface(_ newNode: SplitNode, edge: SplitDirName, share: CGFloat = 0.5) -> SplitNode {
        Self.makeSplit(existing: self, inserted: newNode, direction: edge, share: share)
    }

    /// `newPane` on the `edge` side of the whole tree, with `share` of the space.
    func wrapping(_ newPane: PaneKey, edge: SplitDirName, share: CGFloat = 0.5) -> SplitNode {
        wrappingSurface(.leaf(newPane), edge: edge, share: share)
    }

    private func leafNode(for target: SurfaceKey) -> SplitNode? {
        switch self {
        case .leaf(let id) where .pane(id) == target:
            return self
        case .browser(let spec) where .browser(spec.id) == target:
            return self
        case .pluginBlock(let spec) where .pluginBlock(spec.id) == target:
            return self
        case .leaf, .browser, .pluginBlock:
            return nil
        case .split(_, _, let first, let second):
            return first.leafNode(for: target) ?? second.leafNode(for: target)
        }
    }

    func movingSurface(_ surface: SurfaceKey, nextTo target: SurfaceKey, direction: SplitDirName,
                       share: CGFloat?, autoBalance: Bool) -> SplitNode? {
        guard surface != target,
              let node = leafNode(for: surface),
              let rest = removingSurface(surface),
              rest.containsSurface(target) else {
            return nil
        }
        let inserted = rest.insertingSurface(node, at: target, direction: direction, share: share ?? 0.5)
        return share == nil && autoBalance ? inserted.equalized() : inserted
    }

    /// Exchanges the places of two surfaces (their splits stay where they are).
    func swappingSurfaces(_ a: SurfaceKey, _ b: SurfaceKey) -> SplitNode {
        guard let nodeA = leafNode(for: a), let nodeB = leafNode(for: b), a != b else {
            return self
        }
        return replacingSurfaces(a, with: nodeB, b, with: nodeA)
    }

    private func replacingSurfaces(_ a: SurfaceKey, with nodeB: SplitNode,
                                   _ b: SurfaceKey, with nodeA: SplitNode) -> SplitNode {
        switch self {
        case .leaf(let id):
            if .pane(id) == a { return nodeB }
            if .pane(id) == b { return nodeA }
            return self
        case .browser(let spec):
            if .browser(spec.id) == a { return nodeB }
            if .browser(spec.id) == b { return nodeA }
            return self
        case .pluginBlock(let spec):
            if .pluginBlock(spec.id) == a { return nodeB }
            if .pluginBlock(spec.id) == b { return nodeA }
            return self
        case .split(let axis, let ratio, let first, let second):
            return .split(axis: axis, ratio: ratio,
                          first: first.replacingSurfaces(a, with: nodeB, b, with: nodeA),
                          second: second.replacingSurfaces(a, with: nodeB, b, with: nodeA))
        }
    }

    /// Exchanges the places of two panes (or replaces `a` with `b` across tabs when only `a` is in `self`).
    func swapping(_ a: PaneKey, _ b: PaneKey) -> SplitNode {
        switch self {
        case .leaf(let id):
            if id == a { return .leaf(b) }
            if id == b { return .leaf(a) }
            return self
        case .browser, .pluginBlock:
            return self
        case .split(let axis, let ratio, let first, let second):
            return .split(axis: axis, ratio: ratio, first: first.swapping(a, b), second: second.swapping(a, b))
        }
    }

    /// Removes a surface; nil when the tree becomes empty.
    func removingSurface(_ target: SurfaceKey) -> SplitNode? {
        switch self {
        case .leaf(let leaf):
            return .pane(leaf) == target ? nil : self
        case .browser(let spec):
            return .browser(spec.id) == target ? nil : self
        case .pluginBlock(let spec):
            return .pluginBlock(spec.id) == target ? nil : self
        case .split(let axis, let ratio, let first, let second):
            let a = first.removingSurface(target)
            let b = second.removingSurface(target)
            if let a = a, let b = b { return .split(axis: axis, ratio: ratio, first: a, second: b) }
            return a ?? b
        }
    }

    /// Removes a pane; nil when the tree becomes empty.
    func removing(_ id: PaneKey) -> SplitNode? {
        removingSurface(.pane(id))
    }

    private var surfaceKeyIfLeaf: SurfaceKey? {
        switch self {
        case .leaf(let id): return .pane(id)
        case .browser(let spec): return .browser(spec.id)
        case .pluginBlock(let spec): return .pluginBlock(spec.id)
        case .split: return nil
        }
    }

    /// The split that holds `target` as a direct child: its axis, and whether `target` is the
    /// second (right or bottom) child. Nil for a lone surface or one not in the tree.
    func sideOfSurface(_ target: SurfaceKey) -> (axis: SplitAxis, second: Bool)? {
        guard case .split(let axis, _, let first, let second) = self else { return nil }
        if first.surfaceKeyIfLeaf == target { return (axis, false) }
        if second.surfaceKeyIfLeaf == target { return (axis, true) }
        return first.sideOfSurface(target) ?? second.sideOfSurface(target)
    }

    /// The split that holds `id` as a direct child: its axis, and whether `id` is the second
    /// (right or bottom) child. Nil for a lone pane or one not in the tree.
    func side(of id: PaneKey) -> (axis: SplitAxis, second: Bool)? {
        sideOfSurface(.pane(id))
    }

    /// `rect` flattened onto its outer edge along `axis`: the far edge for a second child, the
    /// near one for a first. A pane opens out of this edge and closes into it.
    static func collapsed(_ rect: CGRect, axis: SplitAxis, second: Bool) -> CGRect {
        switch axis {
        case .horizontal:
            return CGRect(x: second ? rect.maxX : rect.minX, y: rect.minY, width: 0, height: rect.height)
        case .vertical:
            return CGRect(x: rect.minX, y: second ? rect.maxY : rect.minY, width: rect.width, height: 0)
        }
    }

    /// Frames of every surface inside `rect`, leaving `gap` points for each divider.
    func surfaceFrames(in rect: CGRect, gap: CGFloat) -> [(SurfaceKey, CGRect)] {
        switch self {
        case .leaf(let id):
            return [(.pane(id), rect)]
        case .browser(let spec):
            return [(.browser(spec.id), rect)]
        case .pluginBlock(let spec):
            return [(.pluginBlock(spec.id), rect)]
        case .split(let axis, let ratio, let first, let second):
            let (a, b, _) = SplitNode.divide(rect, axis: axis, ratio: ratio, gap: gap)
            return first.surfaceFrames(in: a, gap: gap) + second.surfaceFrames(in: b, gap: gap)
        }
    }

    /// Frames of every pane inside `rect`, leaving `gap` points for each divider.
    func frames(in rect: CGRect, gap: CGFloat) -> [(PaneKey, CGRect)] {
        surfaceFrames(in: rect, gap: gap).compactMap { key, frame in
            if case .pane(let pane) = key { return (pane, frame) }
            return nil
        }
    }

    func dividers(in rect: CGRect, gap: CGFloat, path: [Bool] = []) -> [SplitDivider] {
        guard case .split(let axis, let ratio, let first, let second) = self else { return [] }
        let (a, b, line) = SplitNode.divide(rect, axis: axis, ratio: ratio, gap: gap)
        let hit = axis == .horizontal ? line.insetBy(dx: -3, dy: 0) : line.insetBy(dx: 0, dy: -3)
        var out = [SplitDivider(rect: line, hitRect: hit, axis: axis, path: path, container: rect)]
        out += first.dividers(in: a, gap: gap, path: path + [false])
        out += second.dividers(in: b, gap: gap, path: path + [true])
        return out
    }

    /// Splits `rect` into (first, second, divider line).
    static func divide(_ rect: CGRect, axis: SplitAxis, ratio: CGFloat, gap: CGFloat) -> (CGRect, CGRect, CGRect) {
        let r = min(0.95, max(0.05, ratio))
        switch axis {
        case .horizontal:
            let avail = max(0, rect.width - gap)
            let w1 = (avail * r).rounded()
            let a = CGRect(x: rect.minX, y: rect.minY, width: w1, height: rect.height)
            let line = CGRect(x: rect.minX + w1, y: rect.minY, width: gap, height: rect.height)
            let b = CGRect(x: rect.minX + w1 + gap, y: rect.minY, width: avail - w1, height: rect.height)
            return (a, b, line)
        case .vertical:
            let avail = max(0, rect.height - gap)
            let h1 = (avail * r).rounded()
            let a = CGRect(x: rect.minX, y: rect.minY, width: rect.width, height: h1)
            let line = CGRect(x: rect.minX, y: rect.minY + h1, width: rect.width, height: gap)
            let b = CGRect(x: rect.minX, y: rect.minY + h1 + gap, width: rect.width, height: avail - h1)
            return (a, b, line)
        }
    }

    func settingRatio(at path: [Bool], to newRatio: CGFloat) -> SplitNode {
        guard case .split(let axis, let ratio, let first, let second) = self else { return self }
        if path.isEmpty {
            return .split(axis: axis, ratio: min(0.95, max(0.05, newRatio)), first: first, second: second)
        }
        let rest = Array(path.dropFirst())
        if path[0] {
            return .split(axis: axis, ratio: ratio, first: first, second: second.settingRatio(at: rest, to: newRatio))
        }
        return .split(axis: axis, ratio: ratio, first: first.settingRatio(at: rest, to: newRatio), second: second)
    }

    /// Number of surfaces along `axis` (for equalizing).
    func weight(along axis: SplitAxis) -> Int {
        switch self {
        case .leaf, .browser, .pluginBlock:
            return 1
        case .split(let a, _, let first, let second):
            if a == axis {
                return first.weight(along: axis) + second.weight(along: axis)
            }
            return max(first.weight(along: axis), second.weight(along: axis))
        }
    }

    func equalized() -> SplitNode {
        guard case .split(let axis, _, let first, let second) = self else { return self }
        let w1 = CGFloat(first.weight(along: axis))
        let w2 = CGFloat(second.weight(along: axis))
        return .split(axis: axis, ratio: w1 / max(1, w1 + w2), first: first.equalized(), second: second.equalized())
    }

    /// Moves the nearest divider of `axis` around `surface` by `delta` (fraction of the split).
    func resizingSurface(_ surface: SurfaceKey, axis: SplitAxis, delta: CGFloat) -> (SplitNode, Bool) {
        guard case .split(let a, let ratio, let first, let second) = self else { return (self, false) }
        if first.containsSurface(surface) {
            let (node, done) = first.resizingSurface(surface, axis: axis, delta: delta)
            if done { return (.split(axis: a, ratio: ratio, first: node, second: second), true) }
        } else if second.containsSurface(surface) {
            let (node, done) = second.resizingSurface(surface, axis: axis, delta: delta)
            if done { return (.split(axis: a, ratio: ratio, first: first, second: node), true) }
        } else {
            return (self, false)
        }
        if a == axis {
            return (.split(axis: a, ratio: min(0.95, max(0.05, ratio + delta)), first: first, second: second), true)
        }
        return (self, false)
    }

    /// Moves the nearest divider of `axis` around `pane` by `delta` (fraction of the split).
    func resizing(_ pane: PaneKey, axis: SplitAxis, delta: CGFloat) -> (SplitNode, Bool) {
        resizingSurface(.pane(pane), axis: axis, delta: delta)
    }

    /// Adjusts the nearest enclosing split of `axis` containing `pane` by `deltaFraction`,
    /// inverting sign when `pane` is in `second` so positive `deltaFraction` always grows `pane`.
    func resizingPane(_ pane: PaneKey, axis: SplitAxis, deltaFraction: CGFloat) -> (SplitNode, Bool) {
        guard case .split(let a, let ratio, let first, let second) = self else { return (self, false) }
        let inFirst = first.contains(pane)
        let inSecond = !inFirst && second.contains(pane)
        guard inFirst || inSecond else { return (self, false) }
        if inFirst {
            let (node, done) = first.resizingPane(pane, axis: axis, deltaFraction: deltaFraction)
            if done { return (.split(axis: a, ratio: ratio, first: node, second: second), true) }
        } else {
            let (node, done) = second.resizingPane(pane, axis: axis, deltaFraction: deltaFraction)
            if done { return (.split(axis: a, ratio: ratio, first: first, second: node), true) }
        }
        if a == axis {
            let signedDelta = inFirst ? deltaFraction : -deltaFraction
            let nextRatio = min(0.95, max(0.05, ratio + signedDelta))
            return (.split(axis: a, ratio: nextRatio, first: first, second: second), true)
        }
        return (self, false)
    }

    /// Sets the share of `pane` along `axis`. When `maximizeAncestors` is true, every enclosing
    /// split along `axis` on the path to `pane` gives `pane`'s branch 0.95 (or 0.05 to the sibling).
    /// Otherwise only the nearest enclosing split along `axis` is adjusted to `targetFraction`
    /// (clamped to `[0.05, 0.95]`).
    func settingPaneShare(_ pane: PaneKey, axis: SplitAxis, targetFraction: CGFloat,
                          maximizeAncestors: Bool) -> (SplitNode, Bool) {
        guard case .split(let a, let ratio, let first, let second) = self else { return (self, false) }
        let inFirst = first.contains(pane)
        let inSecond = !inFirst && second.contains(pane)
        guard inFirst || inSecond else { return (self, false) }

        let (nextFirst, nextSecond, childDone): (SplitNode, SplitNode, Bool)
        if inFirst {
            let (node, done) = first.settingPaneShare(pane, axis: axis, targetFraction: targetFraction,
                                                      maximizeAncestors: maximizeAncestors)
            nextFirst = node
            nextSecond = second
            childDone = done
        } else {
            let (node, done) = second.settingPaneShare(pane, axis: axis, targetFraction: targetFraction,
                                                       maximizeAncestors: maximizeAncestors)
            nextFirst = first
            nextSecond = node
            childDone = done
        }

        if maximizeAncestors {
            if a == axis {
                let nextRatio: CGFloat = inFirst ? 0.95 : 0.05
                return (.split(axis: a, ratio: nextRatio, first: nextFirst, second: nextSecond), true)
            }
            return (.split(axis: a, ratio: ratio, first: nextFirst, second: nextSecond), childDone)
        }

        if childDone {
            return (.split(axis: a, ratio: ratio, first: nextFirst, second: nextSecond), true)
        }
        if a == axis {
            let clamped = min(0.95, max(0.05, targetFraction))
            let nextRatio = inFirst ? clamped : (1.0 - clamped)
            return (.split(axis: a, ratio: nextRatio, first: nextFirst, second: nextSecond), true)
        }
        return (self, false)
    }

    /// Bounding rectangle in `rect` of the nearest enclosing split of `axis` containing `pane`.
    func enclosingSplitContainer(for pane: PaneKey, axis: SplitAxis, in rect: CGRect, gap: CGFloat) -> CGRect? {
        guard case .split(let a, let ratio, let first, let second) = self else { return nil }
        let (aRect, bRect, _) = SplitNode.divide(rect, axis: a, ratio: ratio, gap: gap)
        if first.contains(pane) {
            if let inner = first.enclosingSplitContainer(for: pane, axis: axis, in: aRect, gap: gap) {
                return inner
            }
            return a == axis ? rect : nil
        }
        if second.contains(pane) {
            if let inner = second.enclosingSplitContainer(for: pane, axis: axis, in: bRect, gap: gap) {
                return inner
            }
            return a == axis ? rect : nil
        }
        return nil
    }

    // MARK: Layout conversion

    init(layout: LayoutNode) {
        switch layout {
        case .pane(let id):
            self = .leaf(id)
        case .browser(let spec):
            self = .browser(spec)
        case .pluginBlock(let spec):
            self = .pluginBlock(spec)
        case .split(let dir, let ratio, let first, let second):
            let axis: SplitAxis = (dir == .right || dir == .left) ? .horizontal : .vertical
            // `left`/`up` put `second` before `first`; the tree stores panes in screen order
            // (left/top child first), with `ratio` the share of the left/top child.
            if dir == .left || dir == .up {
                self = .split(axis: axis, ratio: CGFloat(1 - ratio), first: SplitNode(layout: second),
                              second: SplitNode(layout: first))
            } else {
                self = .split(axis: axis, ratio: CGFloat(ratio), first: SplitNode(layout: first),
                              second: SplitNode(layout: second))
            }
        }
    }

    var layoutNode: LayoutNode {
        switch self {
        case .leaf(let id):
            return .pane(id)
        case .browser(let spec):
            return .browser(spec)
        case .pluginBlock(let spec):
            return .pluginBlock(spec)
        case .split(let axis, let ratio, let first, let second):
            return .split(dir: axis == .horizontal ? .right : .down, ratio: Double(ratio),
                          first: first.layoutNode, second: second.layoutNode)
        }
    }
}

/// Target pane, side, and preview rect when docking a dragged pane or floating card.
struct SplitDockTarget: Equatable {
    let pane: PaneKey
    let side: SplitDirName
    let rect: CGRect
}

/// Target surface, side, and preview rect when docking a dragged surface or floating card.
struct SplitSurfaceDockTarget: Equatable {
    let surface: SurfaceKey
    let side: SplitDirName
    let rect: CGRect
}

enum SplitPaneDropZone: Equatable, Sendable {
    case split(SplitDirName)
    case swap
}

enum SplitPaneDropTarget: Equatable, Sendable {
    case tabEdge(SplitDirName, rect: CGRect)
    case surface(target: SurfaceKey, zone: SplitPaneDropZone, rect: CGRect)

    var rect: CGRect {
        switch self {
        case .tabEdge(_, let rect), .surface(_, _, let rect):
            return rect
        }
    }

    var indicatorStyle: DockIndicatorStyle {
        if case .surface(_, .swap, _) = self { return .swap }
        return .split
    }
}

/// Resolved drop target for a floating card drag step.
enum SplitCardDropResult: Equatable {
    case dock(SplitDockTarget)
    case sidebarGap
    case edge(SplitDirName)
    case freeMove
}

/// Resolved drop target for a floating surface card drag step.
enum SplitSurfaceCardDropResult: Equatable {
    case dock(SplitSurfaceDockTarget)
    case sidebarGap
    case edge(SplitDirName)
    case freeMove
}

/// Pure layout, hit-testing, focus-navigation, and drop geometry for `TabContentView` and `CardChrome`.
enum SplitLayoutGeometry {
    static func blend(_ a: CGRect, _ b: CGRect, _ t: CGFloat) -> CGRect {
        CGRect(x: a.minX + (b.minX - a.minX) * t, y: a.minY + (b.minY - a.minY) * t,
               width: max(0, a.width + (b.width - a.width) * t),
               height: max(0, a.height + (b.height - a.height) * t))
    }

    static func dividerRatio(for point: CGPoint, divider: SplitDivider) -> CGFloat {
        switch divider.axis {
        case .horizontal:
            return (point.x - divider.container.minX) / max(1, divider.container.width)
        case .vertical:
            return (point.y - divider.container.minY) / max(1, divider.container.height)
        }
    }

    static func dividerAt<ID>(_ point: CGPoint, dividers: [SplitDivider], cardFrames: [(ID, CGRect)],
                              band: CGFloat) -> SplitDivider? {
        guard !cardFrames.contains(where: { $0.1.insetBy(dx: -band, dy: -band).contains(point) }) else { return nil }
        return dividers.first { $0.hitRect.contains(point) }
    }

    /// The frame next to `cur` in `direction`: overlapping ones first, then the closest. A card
    /// and a pane it lies over go by their centers.
    static func neighbor<ID>(of cur: CGRect, among frames: [(ID, CGRect)],
                             _ direction: FocusDirection) -> ID? {
        var best: (ID, CGFloat)?
        for (id, f) in frames {
            let overlap: Bool
            let distance: CGFloat
            if f.intersects(cur.insetBy(dx: 2, dy: 2)) {
                let ahead: CGFloat
                switch direction {
                case .left: ahead = cur.midX - f.midX
                case .right: ahead = f.midX - cur.midX
                case .up: ahead = cur.midY - f.midY
                case .down: ahead = f.midY - cur.midY
                }
                guard ahead > 0 else { continue }
                overlap = true
                distance = 0
            } else {
                switch direction {
                case .left:
                    guard f.maxX <= cur.minX + 2 else { continue }
                    overlap = f.maxY > cur.minY && f.minY < cur.maxY
                    distance = cur.minX - f.maxX
                case .right:
                    guard f.minX >= cur.maxX - 2 else { continue }
                    overlap = f.maxY > cur.minY && f.minY < cur.maxY
                    distance = f.minX - cur.maxX
                case .up:
                    guard f.maxY <= cur.minY + 2 else { continue }
                    overlap = f.maxX > cur.minX && f.minX < cur.maxX
                    distance = cur.minY - f.maxY
                case .down:
                    guard f.minY >= cur.maxY - 2 else { continue }
                    overlap = f.maxX > cur.minX && f.minX < cur.maxX
                    distance = f.minY - cur.maxY
                }
            }
            // Prefer overlapping neighbours, then the closest center.
            let centerDistance = hypot(f.midX - cur.midX, f.midY - cur.midY)
            let score = (overlap ? 0 : 100_000) + distance * 10 + centerDistance
            if best == nil || score < best!.1 {
                best = (id, score)
            }
        }
        return best?.0
    }

    static func nearestPane<ID>(to center: CGPoint, among frames: [(ID, CGRect)]) -> ID? {
        frames.min(by: { a, b in
            hypot(a.1.midX - center.x, a.1.midY - center.y) < hypot(b.1.midX - center.x, b.1.midY - center.y)
        })?.0
    }

    static let paneSwapInsetFraction: CGFloat = 0.28

    static func paneDropZone(at point: CGPoint, in rect: CGRect) -> SplitPaneDropZone {
        let center = rect.insetBy(dx: rect.width * paneSwapInsetFraction, dy: rect.height * paneSwapInsetFraction)
        if center.width > 0 && center.height > 0 && center.contains(point) {
            return .swap
        }
        return .split(FloatingGeometry.dockSide(point, in: rect))
    }

    static func paneDropTarget(
        at point: CGPoint,
        excluding surface: SurfaceKey,
        root: SplitNode,
        tiledArea: CGRect,
        tiledFrames: [(SurfaceKey, CGRect)],
        occludingFrames: [CGRect] = [],
        gap: CGFloat,
        autoBalance: Bool = false,
        allowTabEdges: Bool = false
    ) -> SplitPaneDropTarget? {
        guard tiledArea.contains(point),
              !occludingFrames.contains(where: { $0.contains(point) })
        else {
            return nil
        }
        if allowTabEdges, let edge = FloatingGeometry.edge(at: point, in: tiledArea) {
            return .tabEdge(edge, rect: FloatingGeometry.edgeRect(edge, in: tiledArea))
        }
        guard let (id, rect) = tiledFrames.first(where: { $0.0 != surface && $0.1.contains(point) }) else {
            return nil
        }
        let zone = paneDropZone(at: point, in: rect)
        let previewRect: CGRect
        switch zone {
        case .swap:
            previewRect = rect
        case .split(let side):
            let proposed = root.movingSurface(
                surface,
                nextTo: id,
                direction: side,
                share: nil,
                autoBalance: autoBalance
            )
            previewRect = proposed?.surfaceFrames(in: tiledArea, gap: gap).first { $0.0 == surface }?.1
                ?? FloatingGeometry.dockRect(rect, side: side, gap: gap)
        }
        return .surface(target: id, zone: zone, rect: previewRect)
    }

    static func surfaceDockTarget(at point: CGPoint, excluding surface: SurfaceKey,
                                  tiledFrames: [(SurfaceKey, CGRect)], gap: CGFloat) -> SplitSurfaceDockTarget? {
        guard let (id, rect) = tiledFrames.first(where: { $0.0 != surface && $0.1.contains(point) }) else {
            return nil
        }
        let side = FloatingGeometry.dockSide(point, in: rect)
        return SplitSurfaceDockTarget(surface: id, side: side, rect: FloatingGeometry.dockRect(rect, side: side, gap: gap))
    }

    static func surfaceDockAnchor(for cardRect: CGRect, tiledFocus: SurfaceKey, tiles: [(SurfaceKey, CGRect)],
                                  fallbackSurface: SurfaceKey) -> (surface: SurfaceKey, side: SplitDirName) {
        let center = CGPoint(x: cardRect.midX, y: cardRect.midY)
        let anchor = tiles.first { $0.0 == tiledFocus }
            ?? tiles.min { hypot($0.1.midX - center.x, $0.1.midY - center.y) < hypot($1.1.midX - center.x, $1.1.midY - center.y) }
        guard let anchor else { return (fallbackSurface, .right) }
        return (anchor.0, FloatingGeometry.dockSide(center, in: anchor.1))
    }

    static func resolveSurfaceCardDrop(point: CGPoint, tiledArea: CGRect, hasSidebarDrop: Bool,
                                       commandPressed: Bool, preferEdges: Bool, excluding surface: SurfaceKey,
                                       tiledFrames: [(SurfaceKey, CGRect)], gap: CGFloat) -> SplitSurfaceCardDropResult {
        guard !hasSidebarDrop else { return .sidebarGap }
        let edge = FloatingGeometry.edge(at: point, in: tiledArea)
        if commandPressed && !(preferEdges && edge != nil),
           let target = surfaceDockTarget(at: point, excluding: surface, tiledFrames: tiledFrames, gap: gap) {
            return .dock(target)
        }
        if let edge { return .edge(edge) }
        return .freeMove
    }

    /// The pane of the splits under `point` a card dropped there docks next to, its side, and
    /// the part of it the card would take.
    static func dockTarget(at point: CGPoint, excluding pane: PaneKey, tiledFrames: [(PaneKey, CGRect)],
                           gap: CGFloat) -> SplitDockTarget? {
        guard let (id, rect) = tiledFrames.first(where: { $0.0 != pane && $0.1.contains(point) }) else {
            return nil
        }
        let side = FloatingGeometry.dockSide(point, in: rect)
        return SplitDockTarget(pane: id, side: side, rect: FloatingGeometry.dockRect(rect, side: side, gap: gap))
    }

    /// Where Dock Pane puts a card: next to the pane of the splits focused last (else the one
    /// nearest the card), on the side the card is over.
    static func dockAnchor(for cardRect: CGRect, tiledFocus: PaneKey, tiles: [(PaneKey, CGRect)],
                           fallbackPane: PaneKey) -> (pane: PaneKey, side: SplitDirName) {
        let center = CGPoint(x: cardRect.midX, y: cardRect.midY)
        let anchor = tiles.first { $0.0 == tiledFocus }
            ?? tiles.min { hypot($0.1.midX - center.x, $0.1.midY - center.y) < hypot($1.1.midX - center.x, $1.1.midY - center.y) }
        guard let anchor else { return (fallbackPane, .right) }
        return (anchor.0, FloatingGeometry.dockSide(center, in: anchor.1))
    }

    static func resolveCardDrop(point: CGPoint, tiledArea: CGRect, hasSidebarDrop: Bool,
                                commandPressed: Bool, preferEdges: Bool, excluding pane: PaneKey,
                                tiledFrames: [(PaneKey, CGRect)], gap: CGFloat) -> SplitCardDropResult {
        guard !hasSidebarDrop else { return .sidebarGap }
        let edge = FloatingGeometry.edge(at: point, in: tiledArea)
        if commandPressed && !(preferEdges && edge != nil),
           let target = dockTarget(at: point, excluding: pane, tiledFrames: tiledFrames, gap: gap) {
            return .dock(target)
        }
        if let edge { return .edge(edge) }
        return .freeMove
    }

    /// A pane's terminal in its rectangle: all of it, or with cards inside the card's 1pt
    /// border and below the header.
    static func terminalFrame(in rect: CGRect, cards: Bool, headerHeight: CGFloat) -> CGRect {
        guard cards else { return rect }
        let inner = CGRect(x: rect.minX + 1, y: rect.minY + 1, width: max(0, rect.width - 2),
                           height: max(0, rect.height - 2))
        return CGRect(x: inner.minX, y: inner.minY + headerHeight, width: inner.width,
                      height: max(0, inner.height - headerHeight))
    }

    /// A top pane at the window's leading edge (sidebar collapsed) keeps its header's icon and
    /// title clear of the traffic lights and toolbar buttons.
    static func headerInset(inner: CGRect, rect: CGRect, splitAreaMinY: CGFloat, controlsMaxX: CGFloat?,
                            defaultLeading: CGFloat) -> CGFloat {
        if let controlsMaxX, inner.minX < controlsMaxX, rect.minY <= splitAreaMinY + 1 {
            return controlsMaxX - inner.minX + 10
        }
        return defaultLeading
    }

    /// Radii of `rect`'s corners (top left, top right, bottom right, bottom left): the window's,
    /// less the distance, where a window corner is close; else the cards' own.
    static func cornerRadii(of rect: CGRect, baseRadius: CGFloat, windowRadius: CGFloat,
                            windowCorners: [CGPoint]) -> [CGFloat] {
        let points = [CGPoint(x: rect.minX, y: rect.minY), CGPoint(x: rect.maxX, y: rect.minY),
                      CGPoint(x: rect.maxX, y: rect.maxY), CGPoint(x: rect.minX, y: rect.maxY)]
        return points.map { p in
            guard windowRadius > baseRadius else { return baseRadius }
            let inset = windowCorners.map { max(abs($0.x - p.x), abs($0.y - p.y)) }.min() ?? .infinity
            return inset < windowRadius ? max(baseRadius, windowRadius - inset) : baseRadius
        }
    }
}

/// Pure hit-testing policy for `window.pane_headers = "hover"`.
enum PaneHeaderHoverPolicy {
    /// Narrow top-edge reveal strip when hidden so row 0/1 text selection remains unobstructed.
    static let triggerStripHeight: CGFloat = 8

    /// Returns which tiled pane (if any) should show its hover-reveal header at `point`
    /// (in `TabContentView` coordinates). Floating cards and interactive overlays occlude
    /// the tiled panes underneath so hovering them does not reveal a background header.
    static func hoveredPane<ID: Equatable>(
        mode: PaneHeadersMode,
        point: CGPoint?,
        tiledFrames: [(ID, CGRect)],
        occludingFrames: [CGRect],
        currentHovered: ID?,
        headerHeight: CGFloat = 30,
        allowsHover: Bool = true,
        isSuppressed: Bool = false
    ) -> ID? {
        guard mode == .hover, allowsHover, !isSuppressed, let point else { return nil }
        if occludingFrames.contains(where: { $0.contains(point) }) {
            return nil
        }
        guard let hit = tiledFrames.first(where: { $0.1.contains(point) }) else {
            return nil
        }
        // Only reveal when entering the narrow top strip; once revealed for a pane, keep open
        // across the full header height + 4pt hysteresis so users can interact with buttons.
        let bandHeight = currentHovered == hit.0 ? max(triggerStripHeight, headerHeight + 4) : triggerStripHeight
        let band = CGRect(x: hit.1.minX, y: hit.1.minY, width: hit.1.width, height: min(bandHeight, hit.1.height))
        return band.contains(point) ? hit.0 : nil
    }
}

/// The split cards' shapes, apart from `CardChrome` for tests.
enum CardPath {
    /// The pane area with the cards cut out. Cards are cut out of their union rather than with an
    /// even-odd path: during a zoom they overlap, and the overlap would flip back to gutter over
    /// the terminals.
    static func gutter(_ area: CGRect, cards: [(rect: CGRect, radii: [CGFloat])]) -> CGPath {
        let full = CGPath(rect: area, transform: nil)
        let holes = cards.map { rounded($0.rect, radii: $0.radii) }.reduce(nil) { (union: CGPath?, card: CGPath) in
            union.map { $0.union(card) } ?? card
        }
        return holes.map { full.subtracting($0) } ?? full
    }

    /// A rounded rectangle with its own radius per corner, clockwise from the top left (flipped).
    static func rounded(_ r: CGRect, radii: [CGFloat]) -> CGPath {
        let limit = min(r.width, r.height) / 2
        let (tl, tr, br, bl) = (min(radii[0], limit), min(radii[1], limit), min(radii[2], limit), min(radii[3], limit))
        let p = CGMutablePath()
        p.move(to: CGPoint(x: r.minX + tl, y: r.minY))
        p.addLine(to: CGPoint(x: r.maxX - tr, y: r.minY))
        p.addArc(tangent1End: CGPoint(x: r.maxX, y: r.minY), tangent2End: CGPoint(x: r.maxX, y: r.minY + tr), radius: tr)
        p.addLine(to: CGPoint(x: r.maxX, y: r.maxY - br))
        p.addArc(tangent1End: CGPoint(x: r.maxX, y: r.maxY), tangent2End: CGPoint(x: r.maxX - br, y: r.maxY), radius: br)
        p.addLine(to: CGPoint(x: r.minX + bl, y: r.maxY))
        p.addArc(tangent1End: CGPoint(x: r.minX, y: r.maxY), tangent2End: CGPoint(x: r.minX, y: r.maxY - bl), radius: bl)
        p.addLine(to: CGPoint(x: r.minX, y: r.minY + tl))
        p.addArc(tangent1End: CGPoint(x: r.minX, y: r.minY), tangent2End: CGPoint(x: r.minX + tl, y: r.minY), radius: tl)
        p.closeSubpath()
        return p
    }
}

/// Pure vertical split geometry for a pane's Chat surface (top) and collapsible Metal Terminal
/// drawer (bottom) separated by a draggable horizontal divider.
enum ChatTerminalDrawerGeometry {
    static let defaultChatRatio: CGFloat = 0.65
    static let minChatRatio: CGFloat = 0.20
    static let maxChatRatio: CGFloat = 0.80
    static let dividerThickness: CGFloat = 1
    static let dividerHitHeight: CGFloat = 9

    struct Frames: Equatable {
        let chat: CGRect
        let divider: CGRect
        let terminal: CGRect
    }

    static func clampedRatio(_ ratio: CGFloat) -> CGFloat {
        guard ratio.isFinite else { return defaultChatRatio }
        return min(max(ratio, minChatRatio), maxChatRatio)
    }

    static func frames(in bodyFrame: CGRect, chatRatio: CGFloat) -> Frames {
        let ratio = clampedRatio(chatRatio)
        let gap = min(dividerThickness, max(0, bodyFrame.height))
        let available = max(0, bodyFrame.height - gap)
        let chatHeight = min(max(0, (available * ratio).rounded()), available)
        let terminalHeight = max(0, available - chatHeight)

        let chatRect = CGRect(
            x: bodyFrame.minX,
            y: bodyFrame.minY,
            width: bodyFrame.width,
            height: chatHeight
        )
        let dividerRect = CGRect(
            x: bodyFrame.minX,
            y: chatRect.maxY,
            width: bodyFrame.width,
            height: gap
        )
        let terminalRect = CGRect(
            x: bodyFrame.minX,
            y: dividerRect.maxY,
            width: bodyFrame.width,
            height: terminalHeight
        )
        return Frames(chat: chatRect, divider: dividerRect, terminal: terminalRect)
    }

    static func ratio(forPointerY y: CGFloat, in bodyFrame: CGRect) -> CGFloat {
        let available = bodyFrame.height - dividerThickness
        guard available > 0 else { return defaultChatRatio }
        let raw = (y - bodyFrame.minY - dividerThickness * 0.5) / available
        return clampedRatio(raw)
    }
}
