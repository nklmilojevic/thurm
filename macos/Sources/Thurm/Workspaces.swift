import AppKit

private final class WorkspaceTabTeardown: @unchecked Sendable {
    // Synchronizes `cachedTabs` between MainActor mutations and `Workspace.deinit`.
    private let lock = NSLock()
    private var tabs: [TabItem]?

    func set(_ tabs: [TabItem]?) {
        lock.lock()
        self.tabs = tabs
        lock.unlock()
    }

    func take() -> [TabItem]? {
        lock.lock()
        defer { lock.unlock() }
        let old = tabs
        tabs = nil
        return old
    }
}

/// A named set of tabs, after tty7's workspaces: every window shows one workspace; the others
/// keep their shells running in the daemon until a window switches to them.
@MainActor
final class Workspace {
    let id: UInt64
    var name: String
    var lastActive: Date
    /// Its tabs while no window shows it. Assigning directly invalidates any cached live
    /// `TabItem`s so external updates (restore, tests, layout mutations) stay authoritative.
    var hiddenTabs: [TabLayout] {
        didSet {
            if !syncingHiddenTabs {
                invalidateCachedTabs()
            }
        }
    }
    var hiddenSelectedTab: Int
    private nonisolated let cachedTabTeardown = WorkspaceTabTeardown()
    /// Live `TabItem`s parked while no window shows this workspace in sidebar mode, eliminating
    /// `TabContentView` / `TerminalView` reconstruction on workspace switches. When non-nil, its
    /// elements correspond 1:1 with `hiddenTabs`.
    private(set) var cachedTabs: [TabItem]? {
        didSet { cachedTabTeardown.set(cachedTabs) }
    }
    private var syncingHiddenTabs = false
    /// Whose panes it shows: this Mac's daemon, or a `[[remote]]` host's (a remote workspace).
    let host: HostId
    /// The workspace ID on `host`'s daemon when `isRemote`, used to keep remote workspaces mapped
    /// 1:1 across layout syncs without colliding with this Mac's local workspace IDs.
    var remoteWorkspaceID: UInt64?

    init(id: UInt64, name: String, lastActive: Date = Date(), hiddenTabs: [TabLayout] = [],
         hiddenSelectedTab: Int = 0, host: HostId = localHost, remoteWorkspaceID: UInt64? = nil) {
        self.id = id
        self.name = name
        self.lastActive = lastActive
        self.hiddenTabs = hiddenTabs
        self.hiddenSelectedTab = hiddenSelectedTab
        self.host = host
        self.remoteWorkspaceID = remoteWorkspaceID
    }

    convenience init(layout l: WorkspaceLayout) {
        self.init(id: l.id, name: l.name, lastActive: Date(timeIntervalSince1970: TimeInterval(l.lastActive)),
                  hiddenTabs: l.tabs, hiddenSelectedTab: l.selectedTab, host: l.host ?? localHost)
    }

    deinit {
        guard let old = cachedTabTeardown.take() else { return }
        if Thread.isMainThread {
            MainActor.assumeIsolated {
                var removedBrowsers: [String] = []
                for tab in old {
                    removedBrowsers.append(contentsOf: tab.content.browserIds)
                    tab.content.detachAll()
                    tab.isClosed = true
                }
                if !removedBrowsers.isEmpty {
                    DispatchQueue.main.async {
                        MainActor.assumeIsolated {
                            SessionManager.shared.pruneClosedBrowsers(removedBrowsers)
                        }
                    }
                }
            }
        } else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    var removedBrowsers: [String] = []
                    for tab in old {
                        removedBrowsers.append(contentsOf: tab.content.browserIds)
                        tab.content.detachAll()
                        tab.isClosed = true
                    }
                    SessionManager.shared.pruneClosedBrowsers(removedBrowsers)
                }
            }
        }
    }

    var isRemote: Bool { host != localHost }

    /// Parks live tabs when switching away from this workspace in sidebar mode while keeping
    /// `hiddenTabs` / `hiddenSelectedTab` synchronized for persistence, pickers, and the sidebar.
    func parkTabs(_ tabs: [TabItem], selected: Int) {
        let selectedTab = tabs.indices.contains(selected) ? tabs[selected] : nil
        let removedBeforeSelected = tabs.prefix(min(max(0, selected), tabs.count))
            .filter { $0.content.isEmpty }.count
        let kept = tabs.filter { !$0.content.isEmpty }
        for tab in kept {
            tab.keepUnreadUntilFocusLeavesOrInteracted = false
        }
        syncingHiddenTabs = true
        hiddenTabs = kept.map { $0.tabLayout() }
        if kept.isEmpty {
            hiddenSelectedTab = 0
        } else if let selectedTab, let idx = kept.firstIndex(where: { $0 === selectedTab }) {
            hiddenSelectedTab = idx
        } else {
            hiddenSelectedTab = min(max(0, selected - removedBeforeSelected), kept.count - 1)
        }
        cachedTabs = kept.isEmpty ? nil : kept
        syncingHiddenTabs = false
    }

    /// Takes the cached live tabs when switching back to this workspace in sidebar mode,
    /// honoring the current `hiddenSelectedTab`.
    func takeCachedTabs() -> (tabs: [TabItem], selected: Int)? {
        guard let cached = cachedTabs, cached.count == hiddenTabs.count, !cached.isEmpty else {
            invalidateCachedTabs()
            return nil
        }
        let sel = min(max(0, hiddenSelectedTab), cached.count - 1)
        syncingHiddenTabs = true
        cachedTabs = nil
        hiddenTabs = []
        hiddenSelectedTab = 0
        syncingHiddenTabs = false
        return (cached, sel)
    }

    /// Appends a live tab while preserving `cachedTabs` if already warm.
    func appendParkedTab(_ tab: TabItem) {
        let layout = tab.tabLayout()
        if var cached = cachedTabs, cached.count == hiddenTabs.count {
            cached.append(tab)
            syncingHiddenTabs = true
            cachedTabs = cached
            hiddenTabs.append(layout)
            syncingHiddenTabs = false
        } else {
            tab.content.detachAll()
            tab.isClosed = true
            hiddenTabs.append(layout)
        }
    }

    /// Toggles a boolean tab flag at `index` in both `hiddenTabs` and `cachedTabs` without
    /// invalidating the cache.
    private func toggleHiddenFlag(at index: Int,
                                  layoutKeyPath: WritableKeyPath<TabLayout, Bool?>,
                                  itemKeyPath: ReferenceWritableKeyPath<TabItem, Bool>) {
        guard hiddenTabs.indices.contains(index) else { return }
        let next = hiddenTabs[index][keyPath: layoutKeyPath] != true
        syncingHiddenTabs = true
        hiddenTabs[index][keyPath: layoutKeyPath] = next ? true : nil
        if let cached = cachedTabs, cached.indices.contains(index) {
            cached[index][keyPath: itemKeyPath] = next
        }
        syncingHiddenTabs = false
    }

    /// Toggles pin at `index` in both `hiddenTabs` and `cachedTabs` without invalidating the cache.
    func toggleHiddenPin(at index: Int) {
        toggleHiddenFlag(at: index, layoutKeyPath: \.pinned, itemKeyPath: \.pinned)
    }

    /// Toggles mute at `index` in both `hiddenTabs` and `cachedTabs` without invalidating the cache.
    func toggleHiddenMute(at index: Int) {
        toggleHiddenFlag(at: index, layoutKeyPath: \.muted, itemKeyPath: \.muted)
    }

    /// Toggles unread at `index` in both `hiddenTabs` and `cachedTabs` without invalidating the cache.
    func toggleHiddenUnread(at index: Int) {
        toggleHiddenFlag(at: index, layoutKeyPath: \.unread, itemKeyPath: \.unread)
    }

    /// Updates `hiddenTabs[index]` from its live `cachedTabs[index]` without invalidating `cachedTabs`.
    func syncCachedTab(at index: Int) {
        guard let cached = cachedTabs, cached.indices.contains(index), hiddenTabs.indices.contains(index) else { return }
        syncingHiddenTabs = true
        hiddenTabs[index] = cached[index].tabLayout()
        syncingHiddenTabs = false
    }

    /// Updates `spec` in any parked tab (`cachedTabs` and `hiddenTabs`) matching both browser ID
    /// and effective host, without invalidating `cachedTabs`.
    @discardableResult
    func updateParkedBrowserSpec(_ spec: BrowserSurfaceSpec, matchingHost: HostId? = nil) -> Bool {
        let expectedHost = matchingHost ?? spec.effectiveHost
        var updated = false
        syncingHiddenTabs = true
        defer { syncingHiddenTabs = false }
        if let cached = cachedTabs {
            for i in cached.indices where cached[i].content.containsBrowser(spec.id, host: expectedHost) {
                cached[i].content.updateBrowserSpec(spec, matchingHost: expectedHost)
                if hiddenTabs.indices.contains(i) {
                    hiddenTabs[i] = cached[i].tabLayout()
                }
                updated = true
            }
        }
        for i in hiddenTabs.indices where hiddenTabs[i].updateBrowserSpec(spec, matchingHost: expectedHost) {
            updated = true
        }
        return updated
    }

    /// Removes any single-pane tab holding only `pane`, preserving `cachedTabs` for remaining tabs.
    func removeSinglePaneTab(_ pane: PaneKey) -> Bool {
        let before = hiddenTabs.count
        guard before > 0 else { return false }
        if let cached = cachedTabs, cached.count == hiddenTabs.count {
            let selectedTab = cached.indices.contains(hiddenSelectedTab) ? cached[hiddenSelectedTab] : nil
            var keptCached: [TabItem] = []
            var keptLayouts: [TabLayout] = []
            var removedBeforeSelected = 0
            for (index, (tab, layout)) in zip(cached, hiddenTabs).enumerated() {
                if layout.panes == [pane] {
                    if index < hiddenSelectedTab { removedBeforeSelected += 1 }
                    tab.content.detachAll()
                    tab.isClosed = true
                } else {
                    keptCached.append(tab)
                    keptLayouts.append(layout)
                }
            }
            if keptLayouts.count != before {
                syncingHiddenTabs = true
                cachedTabs = keptCached.isEmpty ? nil : keptCached
                hiddenTabs = keptLayouts
                if keptCached.isEmpty {
                    hiddenSelectedTab = 0
                } else if let selectedTab, let idx = keptCached.firstIndex(where: { $0 === selectedTab }) {
                    hiddenSelectedTab = idx
                } else {
                    hiddenSelectedTab = min(max(0, hiddenSelectedTab - removedBeforeSelected), keptCached.count - 1)
                }
                syncingHiddenTabs = false
            }
        } else {
            let removedBeforeSelected = hiddenTabs.prefix(hiddenSelectedTab).filter { $0.panes == [pane] }.count
            hiddenTabs.removeAll { $0.panes == [pane] }
            hiddenSelectedTab = hiddenTabs.isEmpty
                ? 0
                : min(max(0, hiddenSelectedTab - removedBeforeSelected), hiddenTabs.count - 1)
        }
        return before > 0 && hiddenTabs.isEmpty
    }

    /// Retains only panes matching `keep`, preserving cached live `TabItem`s whenever possible.
    func retainHiddenPanes(_ keep: (PaneKey) -> Bool) {
        if let cached = cachedTabs, cached.count == hiddenTabs.count {
            let selectedTab = cached.indices.contains(hiddenSelectedTab) ? cached[hiddenSelectedTab] : nil
            var remaining: [TabItem] = []
            var removedBrowsers: [String] = []
            var removedBeforeSelected = 0
            var changed = false
            for (index, tab) in cached.enumerated() {
                let toRemove = tab.content.paneIds.filter { !keep($0) }
                if toRemove.isEmpty {
                    remaining.append(tab)
                } else {
                    changed = true
                    var empty = false
                    for id in toRemove { empty = tab.content.remove(pane: id) }
                    if empty {
                        if index < hiddenSelectedTab { removedBeforeSelected += 1 }
                        removedBrowsers.append(contentsOf: tab.content.browserIds)
                        tab.content.detachAll()
                        tab.isClosed = true
                    } else {
                        remaining.append(tab)
                    }
                }
            }
            if changed {
                syncingHiddenTabs = true
                cachedTabs = remaining.isEmpty ? nil : remaining
                hiddenTabs = remaining.map { $0.tabLayout() }
                if remaining.isEmpty {
                    hiddenSelectedTab = 0
                } else if let selectedTab, let idx = remaining.firstIndex(where: { $0 === selectedTab }) {
                    hiddenSelectedTab = idx
                } else {
                    hiddenSelectedTab = min(max(0, hiddenSelectedTab - removedBeforeSelected), remaining.count - 1)
                }
                syncingHiddenTabs = false
                SessionManager.shared.pruneClosedBrowsers(removedBrowsers)
            }
        } else {
            let removedBeforeSelected = hiddenTabs.prefix(hiddenSelectedTab).filter {
                retainTabs([$0], keep).isEmpty
            }.count
            let kept = retainTabs(hiddenTabs, keep)
            if kept != hiddenTabs {
                hiddenTabs = kept
            }
            hiddenSelectedTab = hiddenTabs.isEmpty
                ? 0
                : min(max(0, hiddenSelectedTab - removedBeforeSelected), hiddenTabs.count - 1)
        }
    }

    /// Drops cached live tabs and detaches their views.
    func invalidateCachedTabs() {
        guard let old = cachedTabs else { return }
        cachedTabs = nil
        var removedBrowsers: [String] = []
        for tab in old {
            removedBrowsers.append(contentsOf: tab.content.browserIds)
            tab.content.detachAll()
            tab.isClosed = true
        }
        SessionManager.shared.pruneClosedBrowsers(removedBrowsers)
    }
}

/// Default workspace names ("quiet-otter"), like tty7's codenames.
enum Codename {
    private static let adjectives = [
        "amber", "bold", "brisk", "calm", "clever", "cosmic", "crisp", "dapper", "eager", "fuzzy",
        "gentle", "golden", "happy", "hidden", "jolly", "keen", "lucky", "mellow", "misty", "nimble",
        "noble", "polar", "proud", "quiet", "rapid", "rusty", "shiny", "silent", "sly", "sunny",
        "swift", "tidy", "velvet", "vivid", "wild", "witty", "young", "zesty",
    ]
    private static let nouns = [
        "badger", "beacon", "comet", "cedar", "falcon", "fern", "fox", "harbor", "heron", "island",
        "koala", "lark", "lynx", "maple", "meadow", "moose", "nebula", "orca", "otter", "owl",
        "panda", "pebble", "pine", "puffin", "quartz", "raven", "river", "robin", "sparrow",
        "summit", "tiger", "tundra", "walrus", "willow", "wolf", "yak", "zebra",
    ]

    static func make(avoiding taken: Set<String>) -> String {
        for _ in 0..<64 {
            let name = "\(adjectives.randomElement()!)-\(nouns.randomElement()!)"
            if !taken.contains(name) { return name }
        }
        var n = 2
        while taken.contains("workspace-\(n)") { n += 1 }
        return "workspace-\(n)"
    }
}

/// An NSMenuItem that runs a closure.
@MainActor
final class BlockMenuItem: NSMenuItem {
    private let block: () -> Void

    init(_ title: String, key: String = "", mods: NSEvent.ModifierFlags = [.command], block: @escaping () -> Void) {
        self.block = block
        super.init(title: title, action: #selector(run), keyEquivalent: key)
        keyEquivalentModifierMask = mods
        target = self
    }

    required init(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    @objc private func run() { block() }
}

extension SessionManager {
    func workspace(_ id: UInt64) -> Workspace? {
        workspaces.first { $0.id == id }
    }

    /// Takes `pane`'s own tab out of the background workspaces; one left empty goes too.
    func takeHiddenTab(_ pane: PaneKey) {
        for ws in workspaces where !isShown(ws) {
            if ws.removeSinglePaneTab(pane) {
                workspaces.removeAll { $0 === ws }
            }
        }
    }

    /// The workspace showing `pane`, or holding it in a hidden tab.
    func workspace(containing pane: PaneKey) -> Workspace? {
        if let t = tab(for: pane) { return workspace(t.workspaceID) }
        return hiddenTabLocation(for: pane)?.workspace
    }

    /// Locates `pane` inside an unshown workspace's hidden/cached tabs.
    func hiddenTabLocation(for pane: PaneKey) -> (workspace: Workspace, index: Int)? {
        for ws in workspaces where !isShown(ws) {
            if let cached = ws.cachedTabs,
               let idx = cached.firstIndex(where: { $0.content.contains(pane) }) {
                return (ws, idx)
            }
            if let idx = ws.hiddenTabs.firstIndex(where: { $0.panes.contains(pane) }) {
                return (ws, idx)
            }
        }
        return nil
    }

    /// Mutates a tab in a hidden workspace (updating `cachedTabs` in place when warm, or
    /// `hiddenTabs` directly otherwise) without forcing the workspace onto screen.
    func mutateHiddenTab(in ws: Workspace, at index: Int,
                         cachedAction: (TabItem) -> Void,
                         layoutAction: (inout TabLayout) -> Void) {
        if let cached = ws.cachedTabs, cached.indices.contains(index) {
            cachedAction(cached[index])
            ws.syncCachedTab(at: index)
        } else if ws.hiddenTabs.indices.contains(index) {
            var tab = ws.hiddenTabs[index]
            layoutAction(&tab)
            ws.hiddenTabs[index] = tab
        }
        refreshSidebars()
    }

    func splitHiddenTab(in ws: Workspace, at index: Int, target: PaneKey, newPane: PaneKey,
                        direction: SplitDirName, share: CGFloat? = nil, takeFocus: Bool = true) {
        mutateHiddenTab(in: ws, at: index, cachedAction: { tab in
            tab.content.split(target: target, newPane: newPane, direction: direction,
                              share: share, takeFocus: takeFocus)
        }, layoutAction: { tab in
            var node = SplitNode(layout: tab.root)
            let anchor = node.contains(target) ? target : (node.panes.first ?? target)
            node = node.inserting(newPane, at: anchor, direction: direction, share: share ?? 0.5)
            if share == nil && config.autoBalance { node = node.equalized() }
            tab.root = node.layoutNode
            tab.zoomed = nil
            if takeFocus { tab.focused = newPane.id }
        })
    }

    func equalizeHiddenTab(in ws: Workspace, at index: Int) {
        mutateHiddenTab(in: ws, at: index, cachedAction: { tab in
            tab.content.equalize()
        }, layoutAction: { tab in
            tab.root = SplitNode(layout: tab.root).equalized().layoutNode
        })
    }

    func setHiddenTabTitle(in ws: Workspace, at index: Int, title: String?) {
        let normalized = (title?.isEmpty ?? true) ? nil : title
        mutateHiddenTab(in: ws, at: index, cachedAction: { tab in
            tab.titleOverride = normalized
        }, layoutAction: { tab in
            tab.title = normalized
        })
    }

    func zoomHiddenTab(in ws: Workspace, at index: Int, pane: PaneKey, on: Bool?) {
        mutateHiddenTab(in: ws, at: index, cachedAction: { tab in
            tab.content.zoom(pane, on)
        }, layoutAction: { tab in
            if var floating = tab.floating, let i = floating.firstIndex(where: { $0.pane == pane }) {
                let next = on ?? !floating[i].zoomed
                floating[i].zoomed = next
                if next {
                    floating[i].minimized = false
                    tab.floatingHidden = nil
                    tab.focused = pane.id
                }
                tab.floating = floating
                return
            }
            guard tab.root.panes.contains(pane) else { return }
            let wantZoom = on ?? (tab.zoomed != pane.id)
            if wantZoom {
                guard tab.root.panes.count > 1 else { return }
                tab.zoomed = pane.id
                tab.focused = pane.id
            } else {
                tab.zoomed = nil
            }
        })
    }

    func floatHiddenTab(in ws: Workspace, at index: Int, pane: PaneKey, on: Bool?) {
        mutateHiddenTab(in: ws, at: index, cachedAction: { tab in
            tab.content.setFloating(pane, on)
        }, layoutAction: { tab in
            var floating = tab.floating ?? []
            if let fi = floating.firstIndex(where: { $0.pane == pane }) {
                guard on != true else { return }
                let card = floating.remove(at: fi)
                var node = SplitNode(layout: tab.root)
                let anchor = node.panes.first ?? pane
                node = node.inserting(card.pane, at: anchor, direction: .right)
                if config.autoBalance { node = node.equalized() }
                tab.root = node.layoutNode
                tab.floating = floating.isEmpty ? nil : floating
                if floating.isEmpty { tab.floatingHidden = nil }
                tab.focused = pane.id
            } else {
                guard on != false, tab.root.panes.count > 1,
                      var rest = SplitNode(layout: tab.root).removing(pane) else { return }
                if config.autoBalance { rest = rest.equalized() }
                if tab.zoomed == pane.id { tab.zoomed = nil }
                let def = FloatingGeometry.defaultFraction(index: floating.count)
                floating.append(FloatingPane(pane: pane, frame: [def.minX, def.minY, def.width, def.height].map(Double.init)))
                tab.root = rest.layoutNode
                tab.floating = floating
                tab.floatingHidden = nil
                tab.focused = pane.id
            }
        })
    }

    func openFloatingInHiddenTab(in ws: Workspace, at index: Int, pane: PaneKey,
                                 place: FloatPlace?, takeFocus: Bool, minimized: Bool) {
        mutateHiddenTab(in: ws, at: index, cachedAction: { tab in
            tab.content.addNewFloating(pane, place: place, takeFocus: takeFocus, minimized: minimized)
        }, layoutAction: { tab in
            guard !tab.panes.contains(pane) else { return }
            var floating = tab.floating ?? []
            let def = FloatingGeometry.defaultFraction(index: floating.count)
            let frame: [Double]
            let cells: CardCells?
            if case let .fraction(r) = place {
                frame = [r.minX, r.minY, r.width, r.height].map(Double.init)
                cells = nil
            } else if case let .cells(_, _, _, size) = place {
                frame = [def.minX, def.minY, def.width, def.height].map(Double.init)
                cells = size
            } else {
                frame = [def.minX, def.minY, def.width, def.height].map(Double.init)
                cells = nil
            }
            floating.append(FloatingPane(pane: pane, frame: frame, cells: cells, minimized: minimized))
            tab.floating = floating
            if !minimized { tab.floatingHidden = nil }
            if takeFocus && !minimized { tab.focused = pane.id }
        })
    }

    func minimizeHiddenTab(in ws: Workspace, at index: Int, pane: PaneKey,
                           minimized: Bool, place: FloatPlace?) {
        mutateHiddenTab(in: ws, at: index, cachedAction: { tab in
            tab.content.minimize(pane, minimized, at: place)
        }, layoutAction: { tab in
            if minimized && !((tab.floating ?? []).contains { $0.pane == pane }) {
                guard tab.root.panes.count > 1,
                      var rest = SplitNode(layout: tab.root).removing(pane) else { return }
                if config.autoBalance { rest = rest.equalized() }
                if tab.zoomed == pane.id { tab.zoomed = nil }
                var floating = tab.floating ?? []
                let def = FloatingGeometry.defaultFraction(index: floating.count)
                let frame: [Double]
                let cells: CardCells?
                if case let .fraction(r) = place {
                    frame = [r.minX, r.minY, r.width, r.height].map(Double.init)
                    cells = nil
                } else if case let .cells(_, _, _, size) = place {
                    frame = [def.minX, def.minY, def.width, def.height].map(Double.init)
                    cells = size
                } else {
                    frame = [def.minX, def.minY, def.width, def.height].map(Double.init)
                    cells = nil
                }
                floating.append(FloatingPane(pane: pane, frame: frame, cells: cells, minimized: true))
                tab.root = rest.layoutNode
                tab.floating = floating
                if tab.focused == pane.id, let first = tab.root.panes.first { tab.focused = first.id }
                return
            }
            guard var floating = tab.floating, let i = floating.firstIndex(where: { $0.pane == pane }) else { return }
            floating[i].minimized = minimized
            if case let .fraction(r) = place {
                floating[i].frame = [r.minX, r.minY, r.width, r.height].map(Double.init)
                floating[i].cells = nil
            } else if case let .cells(_, _, _, size) = place {
                floating[i].cells = size
            }
            if !minimized {
                tab.floatingHidden = nil
                tab.focused = pane.id
            } else if tab.focused == pane.id, let first = tab.root.panes.first {
                tab.focused = first.id
            }
            tab.floating = floating
        })
    }

    func placeHiddenTab(in ws: Workspace, at index: Int, pane: PaneKey, place: FloatPlace) {
        mutateHiddenTab(in: ws, at: index, cachedAction: { tab in
            tab.content.placeFloating(pane, at: place)
        }, layoutAction: { tab in
            if !((tab.floating ?? []).contains { $0.pane == pane }) {
                guard tab.root.panes.count > 1,
                      var rest = SplitNode(layout: tab.root).removing(pane) else { return }
                if config.autoBalance { rest = rest.equalized() }
                if tab.zoomed == pane.id { tab.zoomed = nil }
                var floating = tab.floating ?? []
                let def = FloatingGeometry.defaultFraction(index: floating.count)
                floating.append(FloatingPane(pane: pane, frame: [def.minX, def.minY, def.width, def.height].map(Double.init)))
                tab.root = rest.layoutNode
                tab.floating = floating
            }
            guard var floating = tab.floating, let i = floating.firstIndex(where: { $0.pane == pane }) else { return }
            if case let .fraction(r) = place {
                floating[i].frame = [r.minX, r.minY, r.width, r.height].map(Double.init)
                floating[i].cells = nil
            } else if case let .cells(_, _, _, size) = place {
                floating[i].cells = size
            }
            floating[i].minimized = false
            tab.floating = floating
            tab.floatingHidden = nil
        })
    }

    var currentWorkspace: Workspace? {
        currentController.flatMap { workspace($0.workspaceID) }
    }

    @discardableResult
    func makeWorkspace(name: String? = nil, host: HostId = localHost) -> Workspace {
        let id = (workspaces.map(\.id).max() ?? 0) + 1
        let taken = Set(workspaces.map(\.name))
        // A remote host's first workspace is named after it.
        var fallback = Codename.make(avoiding: taken)
        if host != localHost {
            fallback = taken.contains(host) ? "\(host)-\(Codename.make(avoiding: taken))" : host
        }
        let ws = Workspace(id: id, name: name ?? fallback, host: host)
        workspaces.append(ws)
        return ws
    }

    /// The controllers of `c`'s window (its tab group), in tab order.
    func group(of c: TerminalWindowController) -> [TerminalWindowController] {
        guard let w = c.window else { return [c] }
        return (w.tabGroup?.windows ?? [w])
            .compactMap { $0.windowController as? TerminalWindowController }
            .filter { !$0.isClosed }
    }

    /// Every live tab of `c`'s window (hosted `TabItem`s in sidebar mode, plus any sibling
    /// native `tabGroup` controllers' tabs in native mode), in tab order.
    func windowTabs(of c: TerminalWindowController) -> [TabItem] {
        group(of: c).flatMap(\.tabs).filter { !$0.isClosed }
    }

    /// A controller of the window showing `ws`, preferring its selected tab.
    func controllerShowing(_ ws: Workspace) -> TerminalWindowController? {
        let shown = liveControllers.filter { $0.workspaceID == ws.id }
        return shown.first { $0.window?.tabGroup?.selectedWindow === $0.window } ?? shown.first
    }

    func isShown(_ ws: Workspace) -> Bool { controllerShowing(ws) != nil }

    /// Most recently used first.
    var workspacesByRecency: [Workspace] {
        workspaces.sorted { $0.lastActive > $1.lastActive }
    }

    /// Makes the window of `c` show `target` in place: its tabs replace the window's tabs,
    /// whose panes keep running in the (now hidden) previous workspace. When another window
    /// shows `target` already, that window comes to the front instead.
    func switchWorkspace(in c: TerminalWindowController, to target: Workspace) {
        // The quick terminal shows no workspace: switch the last regular window.
        if c.isQuick {
            if let r = currentRegularController {
                switchWorkspace(in: r, to: target)
            } else {
                openWorkspaceInNewWindow(target)
            }
            return
        }
        guard target.id != c.workspaceID else { return }
        if let other = controllerShowing(target) {
            (other.window?.tabGroup?.selectedWindow ?? other.window)?.makeKeyAndOrderFront(nil)
            return
        }
        guard let hostWindow = c.window else { return }

        if Core.shared.isDirectHost(target.host),
           target.cachedTabs == nil,
           target.hiddenTabs.isEmpty {
            switchEmptyDirectWorkspaceAsync(in: c, to: target)
            return
        }

        // Single-window sidebar mode: swap the active TabContentView in place on the same
        // TerminalWindow / TabSplitViewController / TabSidebarViewController — zero NSWindow churn!
        if c.usesSingleWindowTabs && group(of: c).count == 1 {
            let targetTabs: [TabItem]
            let targetSelected: Int
            if let cached = target.takeCachedTabs() {
                targetTabs = cached.tabs
                targetSelected = cached.selected
            } else {
                var created = target.hiddenTabs.map { TabItem(layout: $0) }
                if created.isEmpty {
                    let size = gridSize(forPoints: c.content.bounds.size)
                    if let pane = createPane(cols: size.cols, rows: size.rows, inheritFrom: nil, host: target.host) {
                        created.append(TabItem(root: .leaf(pane), focused: pane, zoomed: nil))
                    }
                }
                guard !created.isEmpty else { return }
                targetSelected = min(max(0, target.hiddenSelectedTab), created.count - 1)
                target.hiddenTabs = []
                target.hiddenSelectedTab = 0
                targetTabs = created
            }

            let previousWorkspace = workspace(c.workspaceID)
            let (oldTabs, oldSelected) = c.replaceTabs(targetTabs, selectedIndex: targetSelected, workspaceID: target.id)
            if let previousWorkspace {
                previousWorkspace.parkTabs(oldTabs, selected: oldSelected)
            } else {
                let keptIDs = Set(targetTabs.map(ObjectIdentifier.init))
                var removedBrowsers: [String] = []
                for tab in oldTabs where !keptIDs.contains(ObjectIdentifier(tab)) {
                    removedBrowsers.append(contentsOf: tab.content.browserIds)
                    tab.content.detachAll()
                    tab.isClosed = true
                }
                pruneClosedBrowsers(removedBrowsers)
            }
            prewarmWorkspaceTabs(targetTabs, excluding: c.selectedTab)
            c.window?.makeKeyAndOrderFront(nil)
            c.sidebar?.reload()
            if let window = c.window,
               let view = c.content.activeResponder(for: c.content.focusedSurface) ?? c.content.focusedView,
               !((window.firstResponder as? NSView)?.isDescendant(of: c.content) ?? false) {
                window.makeFirstResponder(view)
            }
            c.content.focusedView?.reportFocus()
            tabSelected(c.selectedTab, in: c)
            return
        }

        // Native-tab mode: batch window creation, tabGroup attachment, and old-window teardown
        // under `isSwitchingWorkspace` to suppress KVO storms and redundant layout passes.
        let old = group(of: c)
        let selectedWindow = hostWindow.tabGroup?.selectedWindow ?? hostWindow
        if let current = workspace(c.workspaceID) {
            let kept = old.flatMap(\.tabs).filter { !$0.content.isEmpty }
            for tab in kept {
                storePendingHiddenTabInspector(tab.inspector, for: tab.content.paneIds)
            }
            let selController = selectedWindow.windowController as? TerminalWindowController
            let selTab = selController?.selectedTab
            current.hiddenTabs = kept.map { $0.tabLayout() }
            current.hiddenSelectedTab = selTab.flatMap { st in kept.firstIndex { $0 === st } } ?? 0
        }

        var created: [TerminalWindowController] = []
        var selected: TerminalWindowController?
        withWorkspaceSwitchBatch {
            var anchor = selectedWindow
            @MainActor
            func add(_ nc: TerminalWindowController) {
                nc.workspaceID = target.id
                guard let w = nc.window else { return }
                w.setFrame(selectedWindow.frame, display: false)
                anchor.addTabbedWindow(w, ordered: .above)
                anchor = w
                created.append(nc)
            }
            for tab in target.hiddenTabs {
                let t = makeController(root: SplitNode(layout: tab.root), focused: tab.focusedKey, zoomed: tab.zoomedKey,
                                       title: tab.title, frame: nil, floating: tab.floating,
                                       floatingBrowsers: tab.floatingBrowsers, floatingPluginBlocks: tab.floatingPluginBlocks,
                                       floatingOrder: tab.floatingOrder,
                                       floatingHidden: tab.floatingHidden,
                                       focusedBrowser: tab.focusedBrowser, zoomedBrowser: tab.zoomedBrowser,
                                       focusedPluginBlock: tab.focusedPluginBlock,
                                       focusedPluginBlockHost: tab.focusedPluginBlockHost,
                                       zoomedPluginBlock: tab.zoomedPluginBlock,
                                       zoomedPluginBlockHost: tab.zoomedPluginBlockHost)
                t.adopt(tab)
                add(t)
            }
            if created.isEmpty {
                let size = gridSize(forPoints: c.content.bounds.size)
                if let pane = createPane(cols: size.cols, rows: size.rows, inheritFrom: nil, host: target.host) {
                    add(makeController(root: .leaf(pane), focused: pane, zoomed: nil, title: nil, frame: nil))
                }
            }
            guard !created.isEmpty else { return }
            let chosen = created[min(max(0, target.hiddenSelectedTab), created.count - 1)]
            selected = chosen
            target.hiddenTabs = []
            target.hiddenSelectedTab = 0
            target.lastActive = Date()
            // The old tabs leave every listing now; only lay out `selected`'s sidebar eagerly
            // (non-selected tabs defer until shown).
            for o in old { o.isClosed = true }
            let shownSplit = (selectedWindow.windowController as? TerminalWindowController)?.tabSplit
            chosen.tabSplit?.match(shownSplit)
            for n in created where n !== chosen {
                n.pendingSidebarMatch = chosen.tabSplit ?? shownSplit
            }
            chosen.window?.makeKeyAndOrderFront(nil)
            for o in old {
                o.closingWithoutConfirmation = true
                o.window?.close()
            }
        }
        guard let selected else { return }
        for n in created { n.updateTitle() }
        (selected.window as? TerminalWindow)?.finishWorkspaceSwitchSync()
        prewarmWorkspaceTabs(created.flatMap(\.tabs), excluding: selected.selectedTab)
        refreshSidebars()
        focusChanged()
        scheduleLayoutSave()
    }

    private func switchEmptyDirectWorkspaceAsync(in c: TerminalWindowController, to target: Workspace) {
        let host = target.host
        guard Core.shared.isConnected(host) else {
            if !isShown(target) && target.hiddenTabs.isEmpty && (target.cachedTabs?.isEmpty ?? true) {
                workspaces.removeAll { $0 === target }
                refreshSidebars()
            }
            c.content.focusedView?.showToast(
                "\(host) is not connected (\(Remotes.shared.phaseLabel(host)))", duration: 4)
            return
        }
        let size = gridSize(forPoints: c.content.bounds.size)
        let epoch = Core.shared.connectionEpoch(for: host)
        let targetID = target.id
        c.content.focusedView?.showToast("Opening shell on \(host)…", duration: 4)
        createPaneAsync(cols: size.cols, rows: size.rows, inheritFrom: nil, host: host,
                        timeout: SessionManager.directCreatePaneTimeout) { [weak self, weak c] result in
            guard let self else { return }
            switch result {
            case .failure(let error):
                if let ws = self.workspace(targetID),
                   !self.isShown(ws),
                   ws.hiddenTabs.isEmpty,
                   (ws.cachedTabs?.isEmpty ?? true) {
                    self.workspaces.removeAll { $0 === ws }
                    self.refreshSidebars()
                }
                let toastView = (c?.isClosed == false ? c : self.currentController)?.content.focusedView
                toastView?.showToast(error.localizedDescription, duration: 5)
            case .success(let pane):
                let valid = self.validateOrCleanupAsyncPane(
                    pane,
                    expectedEpoch: epoch,
                    controller: c,
                    requiresController: true
                )
                guard valid, let c else {
                    if let ws = self.workspace(targetID),
                       !self.isShown(ws),
                       ws.hiddenTabs.isEmpty,
                       (ws.cachedTabs?.isEmpty ?? true) {
                        self.workspaces.removeAll { $0 === ws }
                        self.refreshSidebars()
                    }
                    return
                }
                guard let ws = self.workspace(targetID) else {
                    self.sendClosePane(pane)
                    return
                }
                if self.isShown(ws) || !ws.hiddenTabs.isEmpty || ws.cachedTabs != nil {
                    self.addHiddenTab(pane, handoff: nil, to: ws, in: c, reveal: true)
                    return
                }
                ws.hiddenTabs = [TabLayout(title: nil, root: .pane(pane), focused: pane.id, zoomed: nil)]
                ws.hiddenSelectedTab = 0
                self.switchWorkspace(in: c, to: ws)
                c.content.focusedView?.showToast("Workspace \(ws.name)")
            }
        }
    }

    /// A hidden workspace's tab clicked in the sidebar: `c`'s window switches to the workspace,
    /// on that tab.
    func showHiddenTab(_ tab: HiddenTab, from c: TerminalWindowController?) {
        guard let ws = workspace(tab.workspace), tab.index < ws.hiddenTabs.count else { return }
        ws.hiddenSelectedTab = tab.index
        if let c = c ?? currentController {
            switchWorkspace(in: c, to: ws)
        } else {
            openWorkspaceInNewWindow(ws)
        }
    }

    func togglePin(_ tab: TabItem) {
        tab.pinned.toggle()
        scheduleLayoutSave()
    }

    func togglePin(_ c: TerminalWindowController) {
        togglePin(c.selectedTab)
    }

    func isPinned(_ tab: HiddenTab) -> Bool {
        guard let ws = workspace(tab.workspace), tab.index < ws.hiddenTabs.count else { return false }
        return ws.hiddenTabs[tab.index].pinned == true
    }

    func togglePin(_ tab: HiddenTab) {
        guard let ws = workspace(tab.workspace), tab.index < ws.hiddenTabs.count else { return }
        ws.toggleHiddenPin(at: tab.index)
        refreshSidebars()
        scheduleLayoutSave()
    }

    func toggleMute(_ tab: TabItem) {
        setMuted(tab, !tab.muted)
    }

    func setMuted(_ tab: TabItem, _ muted: Bool) {
        guard tab.muted != muted else { return }
        tab.muted = muted
        if muted {
            Notifications.shared.withdraw(panes: Set(tab.content.paneIds))
        }
        scheduleLayoutSave()
    }

    func isMuted(_ tab: HiddenTab) -> Bool {
        guard let ws = workspace(tab.workspace), tab.index < ws.hiddenTabs.count else { return false }
        return ws.hiddenTabs[tab.index].muted == true
    }

    func toggleMute(_ tab: HiddenTab) {
        guard let ws = workspace(tab.workspace), tab.index < ws.hiddenTabs.count else { return }
        ws.toggleHiddenMute(at: tab.index)
        if ws.hiddenTabs[tab.index].muted == true {
            Notifications.shared.withdraw(panes: Set(ws.hiddenTabs[tab.index].panes))
        }
        updateDockBadge()
        refreshSidebars()
        scheduleLayoutSave()
    }

    func toggleUnread(_ tab: TabItem) {
        setUnread(tab, !tab.unread)
    }

    func markTabUnread(_ tab: TabItem) {
        setUnread(tab, true)
    }

    func setUnread(_ tab: TabItem, _ unread: Bool) {
        if unread {
            tab.keepUnreadUntilFocusLeavesOrInteracted = isTabCurrentlyActive(tab)
            tab.unread = true
        } else {
            tab.keepUnreadUntilFocusLeavesOrInteracted = false
            tab.unread = false
        }
        scheduleLayoutSave()
    }

    func isUnread(_ tab: HiddenTab) -> Bool {
        guard let ws = workspace(tab.workspace), tab.index < ws.hiddenTabs.count else { return false }
        return ws.hiddenTabs[tab.index].unread == true
    }

    func toggleUnread(_ tab: HiddenTab) {
        guard let ws = workspace(tab.workspace), tab.index < ws.hiddenTabs.count else { return }
        ws.toggleHiddenUnread(at: tab.index)
        updateDockBadge()
        refreshSidebars()
        scheduleLayoutSave()
    }

    /// True if `pane` belongs to a tab (live, cached, or hidden) whose `muted` flag is set.
    func isPaneMuted(_ pane: PaneKey) -> Bool {
        if let t = tab(for: pane) { return t.muted }
        if let (ws, idx) = hiddenTabLocation(for: pane) {
            if let cached = ws.cachedTabs, cached.indices.contains(idx) {
                return cached[idx].muted
            }
            if ws.hiddenTabs.indices.contains(idx) {
                return ws.hiddenTabs[idx].muted == true
            }
        }
        return false
    }

    func unreadTabCount(in ws: Workspace) -> Int {
        if let shownIn = controllerShowing(ws) {
            return windowTabs(of: shownIn).filter(\.unread).count
        }
        if let cached = ws.cachedTabs {
            return cached.filter(\.unread).count
        }
        return ws.hiddenTabs.filter { $0.unread == true }.count
    }

    func unreadTabsNotCoveredBy(_ alertPanes: Set<PaneKey>) -> Int {
        var count = 0
        var seenLive = Set<ObjectIdentifier>()
        for t in regularTabs {
            let oid = ObjectIdentifier(t)
            guard seenLive.insert(oid).inserted, t.unread, !t.muted else { continue }
            if !t.content.paneIds.contains(where: alertPanes.contains) {
                count += 1
            }
        }
        for ws in workspaces where !isShown(ws) {
            if let cached = ws.cachedTabs {
                for t in cached where t.unread && !t.muted {
                    if !t.content.paneIds.contains(where: alertPanes.contains) {
                        count += 1
                    }
                }
            } else {
                for t in ws.hiddenTabs where t.unread == true && t.muted != true {
                    if !t.panes.contains(where: alertPanes.contains) {
                        count += 1
                    }
                }
            }
        }
        return count
    }

    /// Adds `pane` to hidden workspace `ws`. With `reveal`, select the new tab in `c`'s window,
    /// or open a window if there is none. Otherwise, keep the workspace hidden.
    func addHiddenTab(_ pane: PaneKey, handoff: String?, to ws: Workspace, in c: TerminalWindowController?,
                      reveal: Bool) {
        if ws.cachedTabs != nil {
            let tab = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
            tab.handoffID = handoff
            ws.appendParkedTab(tab)
        } else {
            ws.hiddenTabs.append(TabLayout(title: nil, root: .pane(pane), focused: pane.id, zoomed: nil, handoff: handoff))
        }
        if reveal {
            ws.hiddenSelectedTab = ws.hiddenTabs.count - 1
            if let c {
                switchWorkspace(in: c, to: ws)
            } else {
                openWorkspaceInNewWindow(ws)
            }
        } else {
            let label = ws.isRemote ? "\(ws.name) (\(ws.host))" : ws.name
            (currentRegularController ?? c)?.content.focusedView?.showToast(
                "New tab in workspace \(label) · ⇧⌘O to switch", duration: 5)
            refreshSidebars()
            scheduleLayoutSave()
        }
    }

    func canTearOffTab(_ tab: TabItem) -> Bool {
        guard let c = tab.windowController, !c.isQuick, !c.isClosed, !tab.isClosed,
              tab.wall == nil, c.window != nil else { return false }
        return windowTabs(of: c).count > 1
    }

    /// Detaches `tab` from its window into a new standalone window backed by its own workspace,
    /// preserving all split/floating panes without restarting PTYs.
    @discardableResult
    func tearOffTabToNewWindow(_ tab: TabItem, at screenPoint: NSPoint? = nil) -> TerminalWindowController? {
        guard let c = tab.windowController, canTearOffTab(tab) else {
            NSSound.beep()
            return nil
        }
        let host = workspace(c.workspaceID)?.host ?? tab.host
        let newWS = makeWorkspace(host: host)
        let sourceFrame = (c.window?.tabGroup?.selectedWindow ?? c.window)?.frame
        let size = sourceFrame?.size ?? defaultContentSize()
        let screens = NSScreen.screens.map(\.visibleFrame)
        let preferredScreen = (c.window?.screen ?? NSScreen.main)?.visibleFrame
        let targetFrame = SessionReconnectPolicy.tornOffWindowFrame(
            size: size,
            dropPoint: screenPoint,
            sourceFrame: sourceFrame,
            screens: screens,
            preferredScreen: preferredScreen
        )

        if c.usesSingleWindowTabs && group(of: c).count == 1 {
            guard !c.removeTab(tab, detach: false, notifySelection: false) else {
                workspaces.removeAll { $0 === newWS }
                return nil
            }
            let nc = makeController(tabs: [tab], selectedIndex: 0, frame: targetFrame)
            nc.workspaceID = newWS.id
            nc.tabSplit?.match(c.tabSplit)
            showAsNewWindow(nc, frame: targetFrame)
            if let view = tab.content.focusedView {
                nc.window?.makeFirstResponder(view)
                view.reportFocus()
            }
            for paneId in tab.content.visiblePaneIds {
                tab.content.views[paneId]?.invalidatePresentedFrame()
            }
            if !tab.keepUnreadUntilFocusLeavesOrInteracted && tab.unread {
                tab.unread = false
            }
            nc.updateTitle()
            c.updateTitle()
            refreshSidebars()
            scheduleLayoutSave()
            return nc
        }

        guard let w = c.window else {
            workspaces.removeAll { $0 === newWS }
            return nil
        }
        let oldSiblings = group(of: c).filter { $0 !== c }
        c.workspaceID = newWS.id
        withWorkspaceSwitchBatch {
            w.tabGroup?.removeWindow(w)
        }
        showAsNewWindow(c, frame: targetFrame)
        c.content.needsLayout = true
        w.layoutIfNeeded()
        if let view = c.content.focusedView {
            w.makeFirstResponder(view)
            view.reportFocus()
        }
        for paneId in c.content.visiblePaneIds {
            c.content.views[paneId]?.invalidatePresentedFrame()
        }
        if !tab.keepUnreadUntilFocusLeavesOrInteracted && tab.unread {
            tab.unread = false
        }
        for sibling in oldSiblings {
            sibling.updateTitle()
            (sibling.window as? TerminalWindow)?.tabStrip?.reload()
        }
        c.updateTitle()
        (w as? TerminalWindow)?.tabStrip?.reload()
        refreshSidebars()
        scheduleLayoutSave()
        return c
    }

    func openWindowMoveTargets(for tab: TabItem) -> [TerminalWindowController] {
        guard let src = tab.windowController, !src.isQuick, !src.isClosed, !tab.isClosed,
              src.window != nil, tab.wall == nil else { return [] }
        let srcGroup = Set(group(of: src).map(ObjectIdentifier.init))
        var seenGroups = Set<ObjectIdentifier>()
        var targets: [TerminalWindowController] = []
        for c in regularControllers where c.window != nil && !srcGroup.contains(ObjectIdentifier(c)) {
            let g = group(of: c)
            let rep = g.first { $0.window?.tabGroup?.selectedWindow === $0.window } ?? g[0]
            let gid = ObjectIdentifier(rep)
            guard seenGroups.insert(gid).inserted else { continue }
            let targetHost = workspace(rep.workspaceID)?.host ?? rep.host
            if targetHost == tab.host {
                targets.append(rep)
            }
        }
        return targets
    }

    func fillMoveToWindowMenu(_ menu: NSMenu, forTab tab: TabItem?) {
        menu.removeAllItems()
        let targets = tab.map(openWindowMoveTargets(for:)) ?? []
        for target in targets {
            let title = workspace(target.workspaceID).map(TabSidebarViewController.heading)
                ?? target.window?.title
                ?? "Window"
            menu.addItem(BlockMenuItem(title) { [weak tab, weak target] in
                guard let tab, let target else { return }
                _ = SessionManager.shared.moveTab(tab, toWindow: target)
            })
        }
        if targets.isEmpty {
            let none = NSMenuItem(title: "No Other Windows", action: nil, keyEquivalent: "")
            none.isEnabled = false
            menu.addItem(none)
        }
    }

    /// Moves `tab` live into another open regular window `target` on the same host, closing an
    /// emptied single-tab source window and its workspace cleanly.
    @discardableResult
    func moveTab(_ tab: TabItem, toWindow target: TerminalWindowController, select: Bool = true) -> Bool {
        guard let src = tab.windowController, !src.isQuick, !src.isClosed, !tab.isClosed,
              !target.isQuick, !target.isClosed, src.window != nil, target.window != nil,
              !group(of: target).contains(where: { $0 === src }),
              tab.wall == nil,
              (workspace(target.workspaceID)?.host ?? target.host) == tab.host
        else { return false }

        let oldSiblings = group(of: src).filter { $0 !== src }
        let oldWsID = src.workspaceID
        let srcIsSingleWindow = src.usesSingleWindowTabs && oldSiblings.isEmpty
        let targetIsSingleWindow = target.usesSingleWindowTabs && group(of: target).count == 1

        if targetIsSingleWindow {
            if srcIsSingleWindow && src.tabs.count > 1 {
                _ = src.removeTab(tab, detach: false, notifySelection: select)
            } else {
                src.markTabsTransferred()
                tab.content.removeFromSuperview()
                if !srcIsSingleWindow, let w = src.window {
                    withWorkspaceSwitchBatch { w.tabGroup?.removeWindow(w) }
                }
                src.window?.close()
                if oldSiblings.isEmpty {
                    workspaces.removeAll { $0.id == oldWsID }
                }
            }
            target.insertTab(tab, at: target.tabs.count, select: select)
            if select {
                target.window?.makeKeyAndOrderFront(nil)
                if let view = tab.content.focusedView {
                    target.window?.makeFirstResponder(view)
                    view.reportFocus()
                }
            }
            for paneId in tab.content.visiblePaneIds {
                tab.content.views[paneId]?.invalidatePresentedFrame()
            }
        } else {
            let anchor = group(of: target).last ?? target
            let prevSelected = target.window?.tabGroup?.selectedWindow ?? target.window
            if srcIsSingleWindow {
                if src.tabs.count > 1 {
                    _ = src.removeTab(tab, detach: false, notifySelection: select)
                } else {
                    src.markTabsTransferred()
                    tab.content.removeFromSuperview()
                    src.window?.close()
                    workspaces.removeAll { $0.id == oldWsID }
                }
                let nc = makeController(tabs: [tab], selectedIndex: 0, frame: target.window?.frame)
                if select {
                    attachAsTab(nc, to: anchor)
                    nc.window?.makeKeyAndOrderFront(nil)
                    if let view = tab.content.focusedView {
                        nc.window?.makeFirstResponder(view)
                        view.reportFocus()
                    }
                } else {
                    withWorkspaceSwitchBatch {
                        attachAsTab(nc, to: anchor)
                        prevSelected?.tabGroup?.selectedWindow = prevSelected
                    }
                }
                for paneId in tab.content.visiblePaneIds {
                    tab.content.views[paneId]?.invalidatePresentedFrame()
                }
                nc.updateTitle()
            } else {
                if select {
                    if let w = src.window {
                        withWorkspaceSwitchBatch { w.tabGroup?.removeWindow(w) }
                    }
                    if oldSiblings.isEmpty {
                        workspaces.removeAll { $0.id == oldWsID }
                    }
                    attachAsTab(src, to: anchor)
                    src.window?.makeKeyAndOrderFront(nil)
                    if let view = src.content.focusedView {
                        src.window?.makeFirstResponder(view)
                        view.reportFocus()
                    }
                } else {
                    withWorkspaceSwitchBatch {
                        if let w = src.window {
                            w.tabGroup?.removeWindow(w)
                        }
                        if oldSiblings.isEmpty {
                            workspaces.removeAll { $0.id == oldWsID }
                        }
                        attachAsTab(src, to: anchor)
                        prevSelected?.tabGroup?.selectedWindow = prevSelected
                    }
                }
                for paneId in tab.content.visiblePaneIds {
                    tab.content.views[paneId]?.invalidatePresentedFrame()
                }
                src.updateTitle()
                (src.window as? TerminalWindow)?.tabStrip?.reload()
            }
            (target.window as? TerminalWindow)?.tabStrip?.reload()
        }
        for sibling in oldSiblings {
            sibling.updateTitle()
            (sibling.window as? TerminalWindow)?.tabStrip?.reload()
        }
        refreshSidebars()
        updateDockBadge()
        scheduleLayoutSave()
        return true
    }

    func canMergeWindows(into target: TerminalWindowController?) -> Bool {
        guard let anchor = target ?? currentRegularController, !anchor.isQuick, !anchor.isClosed else { return false }
        let anchorGroup = Set(group(of: anchor).map(ObjectIdentifier.init))
        let anchorHost = workspace(anchor.workspaceID)?.host ?? anchor.host
        return regularControllers.contains { c in
            c.window != nil
                && !anchorGroup.contains(ObjectIdentifier(c))
                && (workspace(c.workspaceID)?.host ?? c.host) == anchorHost
                && c.tabs.contains { !$0.isClosed && $0.wall == nil }
        }
    }

    func mergeAllWindows(into target: TerminalWindowController? = nil) {
        guard let anchor = target ?? currentRegularController, canMergeWindows(into: anchor) else { return }
        let anchorGroup = Set(group(of: anchor).map(ObjectIdentifier.init))
        let anchorHost = workspace(anchor.workspaceID)?.host ?? anchor.host
        let tabsToMove = regularControllers
            .filter { $0.window != nil && !anchorGroup.contains(ObjectIdentifier($0)) && (workspace($0.workspaceID)?.host ?? $0.host) == anchorHost }
            .flatMap(\.tabs)
            .filter { !$0.isClosed && $0.wall == nil }
        for tab in tabsToMove {
            _ = moveTab(tab, toWindow: anchor, select: false)
        }
    }

    /// Moves `tab` out of its window into a new workspace, in the background.
    func moveTabToNewWorkspace(_ tab: TabItem) {
        guard let c = tab.windowController, !c.isQuick, windowTabs(of: c).count > 1 else {
            NSSound.beep()
            return
        }
        moveInBackground(tab, to: makeWorkspace(host: workspace(c.workspaceID)?.host ?? tab.host))
    }

    /// Moves `c`'s selected tab out of its window into a new workspace, in the background.
    func moveTabToNewWorkspace(_ c: TerminalWindowController) {
        moveTabToNewWorkspace(c.selectedTab)
    }

    private func moveInBackground(_ tab: TabItem, to ws: Workspace) {
        guard let c = tab.windowController else { return }
        if c.usesSingleWindowTabs && group(of: c).count == 1 && c.tabs.count > 1 {
            _ = c.removeTab(tab, detach: false)
            ws.appendParkedTab(tab)
        } else {
            storePendingHiddenTabInspector(tab.inspector, for: tab.content.paneIds)
            ws.hiddenTabs.append(tab.tabLayout())
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
        currentRegularController?.content.focusedView?.showToast("Tab moved to workspace \(ws.name)", duration: 4)
        refreshSidebars()
        scheduleLayoutSave()
    }

    func moveTargets(for tab: TabItem) -> [Workspace] {
        guard let c = tab.windowController, !c.isQuick, !c.isClosed, !tab.isClosed,
              c.window != nil, tab.wall == nil else { return [] }
        let host = workspace(c.workspaceID)?.host ?? tab.host
        return workspacesByRecency.filter { $0.id != c.workspaceID && $0.host == host && !isShown($0) }
    }

    func moveTargets(for c: TerminalWindowController) -> [Workspace] {
        moveTargets(for: c.selectedTab)
    }

    func moveTab(_ tab: TabItem, to ws: Workspace) {
        guard moveTargets(for: tab).contains(where: { $0 === ws }), let c = tab.windowController else {
            NSSound.beep()
            return
        }
        if windowTabs(of: c).count > 1 {
            moveInBackground(tab, to: ws)
            return
        }
        if c.usesSingleWindowTabs && group(of: c).count == 1 {
            tab.content.removeFromSuperview()
            ws.appendParkedTab(tab)
            workspaces.removeAll { $0.id == c.workspaceID }
            c.workspaceID = 0
            ws.hiddenSelectedTab = ws.hiddenTabs.count - 1
            switchWorkspace(in: c, to: ws)
            currentController?.content.focusedView?.showToast("Tab moved to workspace \(ws.name)", duration: 4)
            return
        }
        ws.hiddenTabs.append(tab.tabLayout())
        c.content.isHidden = true
        c.content.detachAll()
        workspaces.removeAll { $0.id == c.workspaceID }
        c.workspaceID = 0
        ws.hiddenSelectedTab = ws.hiddenTabs.count - 1
        switchWorkspace(in: c, to: ws)
        currentController?.content.focusedView?.showToast("Tab moved to workspace \(ws.name)", duration: 4)
    }

    func moveTab(_ c: TerminalWindowController, to ws: Workspace) {
        moveTab(c.selectedTab, to: ws)
    }

    func fillMoveTabMenu(_ menu: NSMenu, forTab tab: TabItem?) {
        menu.removeAllItems()
        let targets = tab.map(moveTargets(for:)) ?? []
        for ws in targets {
            menu.addItem(BlockMenuItem(TabSidebarViewController.heading(ws)) { [weak tab] in
                guard let tab else { return }
                SessionManager.shared.moveTab(tab, to: ws)
            })
        }
        if targets.isEmpty {
            let none = NSMenuItem(title: "No Other Workspaces", action: nil, keyEquivalent: "")
            none.isEnabled = false
            menu.addItem(none)
        }
    }

    func fillMoveTabMenu(_ menu: NSMenu, for c: TerminalWindowController?) {
        fillMoveTabMenu(menu, forTab: c?.selectedTab)
    }

    /// Folds extra window groups that share a duplicate or invalid `workspaceID` (for example, an
    /// uncoordinated AppKit tab drag-out), while leaving independent standalone windows with their
    /// own distinct workspaces intact.
    func foldExtraWindows() {
        var groups: [[TerminalWindowController]] = []
        for c in regularControllers where c.window != nil && !groups.contains(where: { $0.contains { $0 === c } }) {
            groups.append(group(of: c))
        }
        guard groups.count > 1 else { return }
        let key = NSApp?.keyWindow
        func rank(_ g: [TerminalWindowController]) -> (Int, Int) {
            (g.flatMap(\.tabs).count, g.contains { $0.window === key } ? 0 : 1)
        }
        var byWorkspace: [UInt64: [Int]] = [:]
        var orphanIndices: [Int] = []
        for (i, g) in groups.enumerated() {
            let wsID = g.first?.workspaceID ?? 0
            if wsID == 0 || workspace(wsID) == nil {
                orphanIndices.append(i)
            } else {
                byWorkspace[wsID, default: []].append(i)
            }
        }
        var indicesToFold: [Int] = []
        for (_, idxs) in byWorkspace where idxs.count > 1 {
            let keep = idxs.max { rank(groups[$0]) < rank(groups[$1]) } ?? idxs[0]
            for i in idxs where i != keep {
                indicesToFold.append(i)
            }
        }
        if !orphanIndices.isEmpty {
            let hasValidOwner = !byWorkspace.isEmpty
            let keepOrphan = hasValidOwner ? nil : (orphanIndices.max { rank(groups[$0]) < rank(groups[$1]) })
            for i in orphanIndices where i != keepOrphan {
                indicesToFold.append(i)
            }
        }
        guard !indicesToFold.isEmpty else { return }
        let keptGroup = groups.enumerated().first { idx, _ in !indicesToFold.contains(idx) }?.element
        for idx in indicesToFold {
            let g = groups[idx]
            let layouts = g.flatMap(\.tabs).filter { !$0.content.isEmpty }.map { $0.tabLayout() }
            for c in g {
                c.closingWithoutConfirmation = true
                c.window?.close()
            }
            guard !layouts.isEmpty else { continue }
            let ws = makeWorkspace(host: g.first?.host ?? localHost)
            ws.hiddenTabs += layouts
            keptGroup?.first?.content.focusedView?.showToast(
                "\(layouts.count == 1 ? "Tab" : "Tabs") moved to workspace \(ws.name)", duration: 4)
        }
        refreshSidebars()
        scheduleLayoutSave()
    }

    /// Shows a hidden workspace in a new window (restore with no window left).
    func openWorkspaceInNewWindow(_ ws: Workspace, frame: NSRect? = nil) {
        if config.sidebarTabs {
            let items: [TabItem]
            let selected: Int
            if let cached = ws.takeCachedTabs() {
                items = cached.tabs
                selected = cached.selected
            } else {
                items = ws.hiddenTabs.map { TabItem(layout: $0) }
                guard !items.isEmpty else { return }
                selected = min(max(0, ws.hiddenSelectedTab), items.count - 1)
                ws.hiddenTabs = []
                ws.hiddenSelectedTab = 0
            }
            let c = makeController(tabs: items, selectedIndex: selected, frame: frame)
            c.workspaceID = ws.id
            showAsNewWindow(c, frame: frame)
            ws.lastActive = Date()
            prewarmWorkspaceTabs(items, excluding: c.selectedTab)
            scheduleLayoutSave()
            return
        }
        var created: [TerminalWindowController] = []
        withWorkspaceSwitchBatch {
            var previous: TerminalWindowController?
            for tab in ws.hiddenTabs {
                let c = makeController(root: SplitNode(layout: tab.root), focused: tab.focusedKey, zoomed: tab.zoomedKey,
                                       title: tab.title, frame: frame, floating: tab.floating,
                                       floatingBrowsers: tab.floatingBrowsers, floatingPluginBlocks: tab.floatingPluginBlocks,
                                       floatingOrder: tab.floatingOrder,
                                       floatingHidden: tab.floatingHidden,
                                       focusedBrowser: tab.focusedBrowser, zoomedBrowser: tab.zoomedBrowser,
                                       focusedPluginBlock: tab.focusedPluginBlock,
                                       focusedPluginBlockHost: tab.focusedPluginBlockHost,
                                       zoomedPluginBlock: tab.zoomedPluginBlock,
                                       zoomedPluginBlockHost: tab.zoomedPluginBlockHost)
                c.workspaceID = ws.id
                c.adopt(tab)
                if let prev = previous { attachAsTab(c, to: prev) } else { showAsNewWindow(c, frame: frame) }
                previous = c
                created.append(c)
            }
            guard !created.isEmpty else { return }
            created[min(max(0, ws.hiddenSelectedTab), created.count - 1)].window?.makeKeyAndOrderFront(nil)
            ws.hiddenTabs = []
            ws.lastActive = Date()
        }
        guard !created.isEmpty else { return }
        for c in created { c.updateTitle() }
        if let sel = created.first(where: { $0.window?.tabGroup?.selectedWindow === $0.window }) ?? created.first {
            (sel.window as? TerminalWindow)?.finishWorkspaceSwitchSync()
        }
        refreshSidebars()
        scheduleLayoutSave()
    }

    /// A `thurm://workspace/<name>` URL: brings the named workspace forward, opening it when hidden.
    /// Unknown names do nothing; no workspace is created.
    func showWorkspace(named name: String) {
        guard let ws = workspaces.first(where: { $0.name.caseInsensitiveCompare(name) == .orderedSame }) else {
            return
        }
        if let c = controllerShowing(ws) {
            c.window?.makeKeyAndOrderFront(nil)
        } else if let c = currentRegularController {
            switchWorkspace(in: c, to: ws)
        } else {
            openWorkspaceInNewWindow(ws)
        }
    }

    /// A `thurm://new-workspace` URL: a new workspace whose shell starts in `cwd`, shown
    /// in the front window.
    func newWorkspace(cwd: String?, host: HostId = localHost) {
        let size = gridSize(forPoints: currentRegularController?.content.bounds.size ?? defaultContentSize())
        if Core.shared.isDirectHost(host) {
            guard Core.shared.isConnected(host) else {
                currentController?.content.focusedView?.showToast(
                    "\(host) is not connected (\(Remotes.shared.phaseLabel(host)))", duration: 4)
                return
            }
            let epoch = Core.shared.connectionEpoch(for: host)
            currentController?.content.focusedView?.showToast("Opening shell on \(host)…", duration: 4)
            createPaneAsync(cols: size.cols, rows: size.rows, inheritFrom: nil, host: host, cwd: cwd,
                            timeout: SessionManager.directCreatePaneTimeout) { [weak self] result in
                guard let self else { return }
                switch result {
                case .failure(let error):
                    self.currentController?.content.focusedView?.showToast(error.localizedDescription, duration: 5)
                case .success(let pane):
                    guard self.validateOrCleanupAsyncPane(
                        pane,
                        expectedEpoch: epoch,
                        controller: nil,
                        requiresController: false
                    ) else { return }
                    self.newWindow(pane: pane, workspace: self.makeWorkspace(host: pane.host))
                }
            }
            return
        }
        guard let pane = createPane(cols: size.cols, rows: size.rows, inheritFrom: nil, host: host, cwd: cwd) else { return }
        newWindow(pane: pane, workspace: makeWorkspace(host: pane.host))
    }

    /// ⌘⇧N: a new workspace with a fresh shell (on `host`), in the front window.
    func newWorkspace(host: HostId = localHost) {
        if Core.shared.isDirectHost(host), !Core.shared.isConnected(host) {
            currentController?.content.focusedView?.showToast(
                "\(host) is not connected (\(Remotes.shared.phaseLabel(host)))", duration: 4)
            return
        }
        let ws = makeWorkspace(host: host)
        if let c = currentController {
            switchWorkspace(in: c, to: ws)
        } else {
            newWindow(workspace: ws)
        }
        if !Core.shared.isDirectHost(host) {
            currentController?.content.focusedView?.showToast("Workspace \(ws.name)")
        }
    }

    func renameWorkspace(_ ws: Workspace) {
        let alert = NSAlert()
        alert.messageText = "Rename Workspace"
        let field = NSTextField(string: ws.name)
        field.frame = NSRect(x: 0, y: 0, width: 260, height: 24)
        alert.accessoryView = field
        alert.addButton(withTitle: "Rename")
        alert.addButton(withTitle: "Cancel")
        alert.window.initialFirstResponder = field
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        let name = field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty else { return }
        ws.name = name
        refreshSidebars()
        scheduleLayoutSave()
    }

    /// Hidden workspaces eligible to receive a closing window's focus, skipping empty workspaces
    /// on disconnected remote hosts (which cannot create a pane).
    func fallbackWorkspaceCandidates(excluding excludedID: UInt64?) -> [Workspace] {
        workspacesByRecency.filter { ws in
            guard !isShown(ws), ws.id != excludedID else { return false }
            let isEmpty = ws.hiddenTabs.isEmpty && (ws.cachedTabs?.isEmpty ?? true)
            if isEmpty && ws.isRemote && !TabSidebarViewController.isConnected(ws.host) {
                return false
            }
            return true
        }
    }

    /// Ends the workspace's shells and forgets it. Its window moves on to the most recent
    /// hidden workspace, or closes when there is none.
    func closeWorkspace(_ ws: Workspace) {
        let shownIn = controllerShowing(ws)
        let tabs = shownIn.map { windowTabs(of: $0).count } ?? ws.hiddenTabs.count
        let alert = NSAlert()
        alert.messageText = "Close workspace “\(ws.name)”?"
        alert.informativeText = "Its \(tabs) \(tabs == 1 ? "tab" : "tabs") and the programs running in them are closed."
        alert.alertStyle = .warning
        alert.addButton(withTitle: "Close Workspace")
        alert.addButton(withTitle: "Cancel")
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        closeWorkspaceAfterConfirmation(ws)
    }

    func closeWorkspaceAfterConfirmation(_ ws: Workspace) {
        let shownIn = controllerShowing(ws)
        let ids = shownIn.map { windowTabs(of: $0).flatMap { $0.content.paneIds } }
            ?? ws.hiddenTabs.flatMap { $0.panes }
        let closingBrowsers = shownIn.map { windowTabs(of: $0).flatMap { $0.content.browserIds } }
            ?? ws.hiddenTabs.flatMap { $0.allBrowsers.map(\.id) }
        for id in ids { sendClosePane(id) }
        ws.hiddenTabs.removeAll()
        ws.invalidateCachedTabs()
        workspaces.removeAll { $0 === ws }
        if let c = shownIn {
            let old = group(of: c)
            for o in old { o.workspaceID = 0 }
            var switched = false
            for next in fallbackWorkspaceCandidates(excluding: nil) {
                switchWorkspace(in: c, to: next)
                if c.isClosed || c.workspaceID == next.id || controllerShowing(next) != nil {
                    switched = true
                    break
                }
            }
            if !switched {
                for o in old where !o.isClosed {
                    o.closingWithoutConfirmation = true
                    o.window?.close()
                }
            }
        }
        pruneClosedBrowsers(closingBrowsers)
        refreshSidebars()
        scheduleLayoutSave()
    }

    /// `c`, the last tab of its workspace, is closing: its window moves on to the most recent
    /// hidden workspace instead of closing (which would quit the app), and the emptied workspace
    /// goes. False when there is no other workspace to show.
    func showNextWorkspace(closing c: TerminalWindowController) -> Bool {
        let oldID = c.workspaceID
        guard !isTerminating, !c.isQuick, !c.isClosed, windowTabs(of: c).count == 1 else {
            return false
        }
        let closingGroup = Set(group(of: c).map(ObjectIdentifier.init))
        if regularControllers.contains(where: { $0.window != nil && !closingGroup.contains(ObjectIdentifier($0)) }) {
            return false
        }
        let candidates = fallbackWorkspaceCandidates(excluding: oldID)
        guard !candidates.isEmpty else { return false }
        let removed = workspaces.filter { $0.id == oldID }
        workspaces.removeAll { $0.id == oldID }
        c.workspaceID = 0
        for next in candidates {
            switchWorkspace(in: c, to: next)
            if c.isClosed || c.workspaceID == next.id || controllerShowing(next) != nil {
                return true
            }
        }
        for ws in removed where !workspaces.contains(where: { $0.id == ws.id }) {
            workspaces.append(ws)
        }
        c.workspaceID = oldID
        return false
    }

    /// ⌘⇧O: pick a workspace by name.
    func showWorkspaceSwitcher() {
        let current = currentController?.workspaceID
        var items: [CommandPalette.Item] = workspacesByRecency.map { ws in
            let tabs = isShown(ws) ? (controllerShowing(ws).map { windowTabs(of: $0).count } ?? 0) : ws.hiddenTabs.count
            var detail = "\(tabs) \(tabs == 1 ? "tab" : "tabs")"
            if ws.isRemote {
                let phase = Remotes.shared.phaseLabel(ws.host)
                let hostLabel = Core.shared.isDirectHost(ws.host) ? "\(ws.host) (direct)" : ws.host
                detail = "\(hostLabel) · \(phase) · " + detail
            }
            if ws.id == current {
                detail += " · this window"
            } else if isShown(ws) {
                detail += " · open"
            } else {
                detail += " · \(Self.relative(ws.lastActive))"
            }
            let unread = unreadTabCount(in: ws)
            if unread > 0 {
                detail += " · \(unread) unread"
            }
            let rename = {
                SessionManager.shared.renameWorkspace(ws)
                SessionManager.shared.showWorkspaceSwitcher()
            }
            return CommandPalette.Item(title: ws.name, detail: detail, rename: rename) {
                if let c = SessionManager.shared.currentController {
                    SessionManager.shared.switchWorkspace(in: c, to: ws)
                } else {
                    SessionManager.shared.openWorkspaceInNewWindow(ws)
                }
            }
        }
        items.append(CommandPalette.Item(title: "New Workspace", detail: "", shortcut: "⌘N") {
            SessionManager.shared.newWorkspace()
        })
        for host in config.remoteNames {
            let phase = Remotes.shared.phaseLabel(host)
            let detail = Core.shared.isDirectHost(host) ? "direct · \(phase)" : phase
            items.append(CommandPalette.Item(title: "New Workspace on \(host)",
                                             detail: detail) {
                SessionManager.shared.newWorkspace(host: host)
            })
        }
        CommandPalette.shared.show(items: items, over: currentController?.window,
                                   placeholder: "Switch to workspace…", footer: "↩ switch   ⌘R rename")
    }

    private static func relative(_ date: Date) -> String {
        let f = RelativeDateTimeFormatter()
        f.unitsStyle = .abbreviated
        return f.localizedString(for: date, relativeTo: Date())
    }

    /// The workspace list plus actions for Window > Workspaces.
    func fillWorkspaceMenu(_ menu: NSMenu) {
        menu.removeAllItems()
        let current = currentController?.workspaceID
        for (i, ws) in workspacesByRecency.enumerated() {
            let item = BlockMenuItem(ws.name, key: i < 9 ? "\(i + 1)" : "", mods: [.command, .control]) {
                if let c = SessionManager.shared.currentController {
                    SessionManager.shared.switchWorkspace(in: c, to: ws)
                } else {
                    SessionManager.shared.openWorkspaceInNewWindow(ws)
                }
            }
            item.state = ws.id == current ? .on : .off
            menu.addItem(item)
        }
        menu.addItem(.separator())
        menu.addItem(BlockMenuItem("New Workspace", key: "n", mods: [.command]) {
            SessionManager.shared.newWorkspace()
        })
        menu.addItem(BlockMenuItem("Switch Workspace…", key: "o", mods: [.command, .shift]) {
            SessionManager.shared.showWorkspaceSwitcher()
        })
        if let ws = currentWorkspace {
            menu.addItem(BlockMenuItem("Rename Workspace…") { SessionManager.shared.renameWorkspace(ws) })
            menu.addItem(BlockMenuItem("Close Workspace…") { SessionManager.shared.closeWorkspace(ws) })
        }
    }

    // MARK: Layout

    /// One workspace per window: the group's selected tab decides; a window that has none, an
    /// unknown one, or one another window shows already (a tab dragged out into a new window)
    /// gets a new workspace. The larger window keeps a shared workspace.
    func normalizeWorkspaces(groups: [[TerminalWindowController]], selected: [TerminalWindowController]) {
        var owner: [UInt64: Int] = [:]
        let bySize = groups.indices.sorted { groups[$0].flatMap(\.tabs).count > groups[$1].flatMap(\.tabs).count }
        var assigned = [UInt64](repeating: 0, count: groups.count)
        for gi in bySize {
            var id = selected[gi].workspaceID
            if id == 0 || workspace(id) == nil || owner[id] != nil {
                id = makeWorkspace(host: selected[gi].host).id
            }
            owner[id] = gi
            assigned[gi] = id
        }
        for (gi, g) in groups.enumerated() {
            for c in g { c.workspaceID = assigned[gi] }
        }
    }

    func workspaceLayouts() -> [WorkspaceLayout] {
        let shown = Set(liveControllers.map(\.workspaceID))
        // Hidden workspaces lose panes that ended meanwhile, and go when none is left.
        for ws in workspaces where !shown.contains(ws.id) {
            // An offline host's panes are unknown until it is back: keep them.
            ws.retainHiddenPanes { key in
                panes[key] != nil || (key.isRemote && !Core.shared.isConnected(key.host))
            }
        }
        workspaces.removeAll { !shown.contains($0.id) && $0.hiddenTabs.isEmpty }
        return workspaces.map { ws in
            let hidden = !shown.contains(ws.id)
            return WorkspaceLayout(id: ws.id, name: ws.name, lastActive: UInt64(ws.lastActive.timeIntervalSince1970),
                                   tabs: hidden ? ws.hiddenTabs : [], selectedTab: hidden ? ws.hiddenSelectedTab : 0,
                                   host: ws.isRemote ? ws.host : nil)
        }
    }
}
