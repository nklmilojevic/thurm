import Foundation
import CoreGraphics

/// A tab of a workspace no window shows: its `hiddenTabs[index]`.
struct HiddenTab: Equatable {
    let workspace: UInt64
    let index: Int
}

/// The list by host (`window.sidebar_by_host`): which hosts it shows, in what order, and what
/// each lists, before any row is made. Nothing in it depends on which workspace a window shows
/// (but for a host that is not connected), so switching tabs or workspaces moves only the
/// selection.
enum SidebarHosts {
    struct Section: Equatable {
        let host: HostId
        /// Its connection state while it is not connected (it then lists nothing).
        var state: String?
        /// Its workspaces, in the order they were made.
        var workspaces: [UInt64]
        /// Connected without a workspace: a row opens one.
        var offersNewWorkspace: Bool
    }

    static func title(_ host: HostId) -> String { host == localHost ? "This Mac" : host }

    /// This Mac, then the `[[remote]]` hosts in config order, then the hosts of workspaces
    /// whose remote is gone from the config.
    static func hosts(remotes: [HostId], workspaceHosts: [HostId]) -> [HostId] {
        var hosts = [localHost]
        for h in remotes + workspaceHosts where !hosts.contains(h) { hosts.append(h) }
        return hosts
    }

    /// The one host listed: `filter` when it is one of `hosts`, else every host (nil).
    static func effectiveFilter(_ filter: HostId?, hosts: [HostId]) -> HostId? {
        filter.flatMap { hosts.contains($0) ? $0 : nil }
    }

    /// `state` is nil for a connected host. A host that is not connected lists none of its
    /// workspaces but the one `shown`, so the selected tab stays in sight.
    static func sections(remotes: [HostId], workspaces: [(id: UInt64, host: HostId)], shown: UInt64?,
                         filter: HostId?, state: (HostId) -> String?) -> [Section] {
        var hosts = Self.hosts(remotes: remotes, workspaceHosts: workspaces.map(\.host))
        if let only = effectiveFilter(filter, hosts: hosts) { hosts = [only] }
        return hosts.map { h in
            let state = h == localHost ? nil : state(h)
            var ids = workspaces.filter { $0.host == h }.map(\.id)
            if state != nil { ids = ids.filter { $0 == shown } }
            return Section(host: h, state: state, workspaces: ids, offersNewWorkspace: state == nil && ids.isEmpty)
        }
    }
}

/// Pure drop-gap and drop-line calculations for floating card drops onto the sidebar.
enum SidebarDrop {
    static func gap(rows: [CGRect], keys: [String?], key: String?, at y: CGFloat) -> (index: Int, after: Bool)? {
        let nearest = rows.indices.filter { keys[$0] == key }.min { distance(y, rows[$0]) < distance(y, rows[$1]) }
        return nearest.map { ($0, y >= rows[$0].midY) }
    }

    static func newGroupEdge(keys: [String?], key: String?) -> (index: Int, after: Bool)? {
        guard !keys.isEmpty else { return nil }
        guard key != nil else { return (keys.count - 1, true) }
        return keys.lastIndex { $0 != nil }.map { ($0, true) } ?? (0, false)
    }

    static func dropLine(_ row: CGRect, after: Bool) -> CGRect {
        CGRect(x: row.minX + 8, y: (after ? row.maxY : row.minY) - 1, width: max(0, row.width - 16), height: 2)
    }

    private static func distance(_ y: CGFloat, _ rect: CGRect) -> CGFloat {
        y < rect.minY ? rect.minY - y : y >= rect.maxY ? y - rect.maxY : 0
    }
}

/// The Cmd+N of the tab at `index` (in display order): 1…8, and 9 for the last tab.
func tabShortcut(index: Int, count: Int) -> Int? {
    if index < 8 { return index + 1 }
    return index == count - 1 ? 9 : nil
}

/// "~/dev/personal/thurm" → "~/d/p/thurm".
func abbreviatePath(_ path: String, home: String = NSHomeDirectory()) -> String {
    var p = path
    if !home.isEmpty {
        if p == home { return "~" }
        if p.hasPrefix(home + "/") { p = "~" + p.dropFirst(home.count) }
    }
    var parts = p.split(separator: "/", omittingEmptySubsequences: false).map(String.init)
    guard parts.count > 2 else { return p }
    for i in 0..<(parts.count - 1) where parts[i].count > 1 && parts[i] != "~" {
        parts[i] = String(parts[i].prefix(parts[i].hasPrefix(".") ? 2 : 1))
    }
    return parts.joined(separator: "/")
}

/// Outcome of comparing a new sidebar snapshot against the previously rendered state.
enum SidebarReloadPlan: Equatable {
    case noChange
    case inPlaceUpdate
    case fullReload
}

/// Pure grouping, status, progress, sorting, drop-validation, and timer policies for `TabSidebarViewController`.
enum TabSidebarModel {
    static let pinnedKey = "pinned"

    /// The activity list's statuses, most urgent first, with their headings.
    static let activityStatuses: [(AgentStatus, String)] = [
        (.needsInput, "Needs input"),
        (.error, "Failed"),
        (.done, "Done"),
        (.working, "Working"),
    ]

    static func pinnedFirst<T>(_ items: [T], isPinned: (T) -> Bool) -> (pinned: [T], rest: [T]) {
        (items.filter(isPinned), items.filter { !isPinned($0) })
    }

    /// `items` grouped by `key`: the groups in the order of their first item, then the items
    /// without one.
    static func listingOrder<T>(_ items: [T], key: (T) -> String?) -> [T] {
        var keys: [String] = []
        var byKey: [String: [T]] = [:]
        var other: [T] = []
        for item in items {
            if let k = key(item) {
                if byKey[k] == nil { keys.append(k) }
                byKey[k, default: []].append(item)
            } else {
                other.append(item)
            }
        }
        return keys.flatMap { byKey[$0] ?? [] } + other
    }

    /// Whether the window's tabs are listed under their repository: every workspace's tabs are
    /// listed under the workspace instead.
    static func groupsByRepo(groupByRepo: Bool, allWorkspaces: Bool, byHost: Bool) -> Bool {
        groupByRepo && !allWorkspaces && !byHost
    }

    /// Whether a tab with these panes has something going on: an agent that isn't idle, or a
    /// program reporting progress. `window.sidebar_active_only` lists only these (and the
    /// selected tab).
    static func isActive(_ panes: [PaneKey], info: [PaneKey: PaneInfo], progress: ProgressReport?) -> Bool {
        progress != nil || panes.contains { info[$0]?.agent.map { $0.status != .idle } ?? false }
    }

    /// The progress a tab's row shows. One bar for the whole tab: the focused pane's, as that is
    /// the pane the tab is named after; else the first other pane (in split order) that reports
    /// one, so a build left running in a split still shows.
    static func progress(focused: PaneKey, panes: [PaneKey], info: [PaneKey: PaneInfo]) -> ProgressReport? {
        TerminalRenderPolicy.shownProgress(info[focused])
            ?? panes.lazy.compactMap { TerminalRenderPolicy.shownProgress(info[$0]) }.first
    }

    /// Progress shown on a tab's own row in the activity list, excluding panes that already have
    /// dedicated agent rows.
    static func activityTabProgress(focused: PaneKey, panes: [PaneKey], listedAgentPanes: Set<PaneKey>,
                                      info: [PaneKey: PaneInfo]) -> ProgressReport? {
        let rest = panes.filter { !listedAgentPanes.contains($0) }
        return (rest.contains(focused) ? TerminalRenderPolicy.shownProgress(info[focused]) : nil)
            ?? rest.lazy.compactMap { TerminalRenderPolicy.shownProgress(info[$0]) }.first
    }

    /// The status a tab shows: the most urgent of its panes' agents, among the states that
    /// mark tabs.
    static func status(_ panes: [PaneKey], info: [PaneKey: PaneInfo],
                       showsIndicator: (AgentState) -> Bool) -> AgentStatus? {
        var status: AgentStatus?
        for id in panes {
            if let a = info[id]?.agent, showsIndicator(a),
               status == nil || a.status.urgency > status!.urgency {
                status = a.status
            }
        }
        return status
    }

    /// Whether two listings hold the same tabs in the same groups and order, whatever they show.
    static func sameRows<ID: Equatable>(_ a: [[ID]], _ b: [[ID]]) -> Bool {
        a.count == b.count && zip(a, b).allSatisfy { x, y in
            x.count == y.count && zip(x, y).allSatisfy { $0 == $1 }
        }
    }

    /// Determines whether a sidebar reload can skip, update existing rows in place, or must rebuild.
    static func reloadPlan<ID: Equatable, Tab: Equatable>(
        previousNames: [[String]]?,
        newNames: [[String]],
        sameTheme: Bool,
        sameCompact: Bool,
        previousIDs: [[ID]]?,
        newIDs: [[ID]],
        previousTabs: [[Tab]]?,
        newTabs: [[Tab]]
    ) -> SidebarReloadPlan {
        guard let previousNames, let previousIDs, let previousTabs,
              previousNames == newNames, sameTheme, sameCompact,
              sameRows(previousIDs, newIDs)
        else {
            return .fullReload
        }
        return previousTabs == newTabs ? .noChange : .inPlaceUpdate
    }

    /// A workspace's header, the same whether this window shows it or not: its name, and a
    /// remote workspace's host.
    static func workspaceHeading(name: String, host: HostId, isRemote: Bool) -> String {
        isRemote ? "\(name) (\(host))" : name
    }

    /// A workspace's name under its host's header: without the host's name in front, which
    /// names the workspaces made on a remote host after its first ("devbox-quiet-otter").
    static func workspaceNameUnderHost(name: String, host: HostId, isRemote: Bool) -> String {
        guard isRemote, name.hasPrefix(host + "-"), name.count > host.count + 1 else { return name }
        return String(name.dropFirst(host.count + 1))
    }

    /// The repository group `(key, name)` for `pane`, or nil when outside a git repo.
    static func repoGroup(for pane: PaneKey, gitRoot: String?) -> (key: String, name: String)? {
        guard let root = gitRoot else { return nil }
        let name = (root as NSString).lastPathComponent
        return pane.host == localHost ? (root, name) : ("\(pane.host):\(root)", "\(pane.host) · \(name)")
    }

    static func allowsDrop(groupKey: String?, groupElsewhere: Bool, at index: Int,
                           dropOnItemIndex: Int, pinned: Bool, ownPinnedRows: Int) -> Bool {
        guard index != dropOnItemIndex else { return false }
        if groupKey == pinnedKey { return pinned && index <= ownPinnedRows }
        return !pinned && !groupElsewhere
    }

    /// Computes the destination index in `controller.tabs` (after removing `moving`) for a
    /// single-window hosted tab reorder drop within `groupRows`.
    static func reorderDestinationIndex<ID: Equatable>(moving: ID, groupRows: [ID],
                                                       dropIndex: Int, allTabs: [ID]) -> Int? {
        let others = groupRows.filter { $0 != moving }
        // `dropIndex` counts the dragged row too when it comes from above the drop point.
        let from = groupRows.firstIndex(of: moving)
        let adjusted = from.map { $0 < dropIndex ? dropIndex - 1 : dropIndex } ?? dropIndex
        let clamped = max(0, min(adjusted, others.count))
        let remaining = allTabs.filter { $0 != moving }
        if clamped < others.count, let beforeIdx = remaining.firstIndex(of: others[clamped]) {
            return beforeIdx
        }
        if let last = others.last, let afterIdx = remaining.firstIndex(of: last) {
            return afterIdx + 1
        }
        return nil
    }

    static func shouldRunAgeTimer(viewLoaded: Bool, windowClosing: Bool, activeOnly: Bool,
                                  windowVisible: Bool, viewHidden: Bool, sidebarCollapsed: Bool) -> Bool {
        viewLoaded && !windowClosing && activeOnly && windowVisible && !viewHidden && !sidebarCollapsed
    }

    static func shouldShowHeaders(activeOnly: Bool, allWorkspaces: Bool, byHost: Bool,
                                  groupCount: Int, firstGroupKey: String?) -> Bool {
        activeOnly || allWorkspaces || byHost || groupCount > 1 || firstGroupKey == pinnedKey
    }

    static func shouldRebuildForProgressUpdate(activeOnly: Bool, oldProgress: ProgressReport?,
                                               newProgress: ProgressReport?, oldActive: Bool,
                                               newActive: Bool) -> Bool {
        activeOnly && ((oldProgress != nil) != (newProgress != nil) || oldActive != newActive)
    }

    /// Stable ordering of active agent panes by host (when `byHost`) and workspace order.
    static func sortActivityAgents<T>(_ agents: [T], byHost: Bool, hostOrder: [HostId],
                                      workspaceOrder: [UInt64], hostOf: (T) -> HostId,
                                      workspaceOf: (T) -> UInt64?) -> [T] {
        let hosts = byHost ? hostOrder : []
        func rank(_ agent: T) -> (Int, Int) {
            let hostRank = hosts.firstIndex(of: hostOf(agent)) ?? (byHost ? hosts.count : 0)
            let wsRank = workspaceOf(agent).flatMap { workspaceOrder.firstIndex(of: $0) } ?? workspaceOrder.count
            return (hostRank, wsRank)
        }
        return agents.enumerated()
            .sorted {
                let x = rank($0.element), y = rank($1.element)
                return (x.0, x.1, $0.offset) < (y.0, y.1, $1.offset)
            }
            .map(\.element)
    }
}
