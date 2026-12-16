import AppKit

extension TabSidebarViewController {
    // MARK: NSOutlineViewDataSource

    func outlineView(_ outlineView: NSOutlineView, numberOfChildrenOfItem item: Any?) -> Int {
        if item == nil { return rootItems.count }
        if let g = item as? SidebarGroup { return g.children.count }
        return 0
    }

    func outlineView(_ outlineView: NSOutlineView, child index: Int, ofItem item: Any?) -> Any {
        if item == nil { return rootItems[index] }
        return (item as! SidebarGroup).children[index]
    }

    func outlineView(_ outlineView: NSOutlineView, isItemExpandable item: Any) -> Bool {
        item is SidebarGroup
    }

    // Collapsing a repository group sticks.
    func outlineViewItemDidCollapse(_ notification: Notification) {
        guard !restoringExpansion else { return }
        if let g = notification.userInfo?["NSObject"] as? SidebarGroup { Self.collapsed.insert(g.key) }
    }

    func outlineViewItemDidExpand(_ notification: Notification) {
        guard !restoringExpansion else { return }
        if let g = notification.userInfo?["NSObject"] as? SidebarGroup { Self.collapsed.remove(g.key) }
    }

    // MARK: Drag to reorder

    /// Whether `tab` is one of this window's tabs: the only ones a drag reorders. Another
    /// workspace's (listed with every workspace) would join this window.
    private func ownsTab(_ tab: TabItem) -> Bool {
        guard let controller else { return false }
        return SessionManager.shared.windowTabs(of: controller).contains { $0 === tab }
    }

    /// The rows follow the tab order, so a drag can reorder tabs: not in the activity list,
    /// whose rows go by status.
    private var reorders: Bool { !SessionManager.shared.config.sidebarActiveOnly }

    /// The tab a drag carries, when it is one of this window's.
    private func draggedTab(_ info: NSDraggingInfo) -> TabItem? {
        guard reorders, let t = Self.draggedTabItem(info), ownsTab(t) else { return nil }
        return t
    }

    static func draggedTabItem(_ info: NSDraggingInfo) -> TabItem? {
        guard let s = info.draggingPasteboard.string(forType: dragType) else { return nil }
        if s.hasPrefix("tab:"), let id = UInt64(s.dropFirst(4)) {
            return SessionManager.shared.liveTabs.first { $0.dragID == id }
        }
        if let number = Int(s),
           let c = NSApp.window(withWindowNumber: number)?.windowController as? TerminalWindowController {
            return c.selectedTab
        }
        return nil
    }

    static func draggedWindow(_ info: NSDraggingInfo) -> NSWindow? {
        draggedTabItem(info)?.windowController?.window
    }

    func outlineView(_ outlineView: NSOutlineView, pasteboardWriterForItem item: Any) -> NSPasteboardWriting? {
        guard reorders, let box = item as? TabBox, box.tab.pane == nil,
              let t = box.tab.tab ?? box.tab.controller?.selectedTab, ownsTab(t)
        else { return nil }
        let pb = NSPasteboardItem()
        pb.setString("tab:\(t.dragID)", forType: Self.dragType)
        return pb
    }

    func outlineView(_ outlineView: NSOutlineView, validateDrop info: NSDraggingInfo, proposedItem item: Any?,
                     proposedChildIndex index: Int) -> NSDragOperation {
        guard let moving = draggedTab(info) else { return [] }
        if let target = workspaceGroup(at: item) {
            guard moveTarget(moving, into: target) != nil
                || openWindowTarget(moving, into: target) != nil else { return [] }
            outlineView.setDropItem(target, dropChildIndex: NSOutlineViewDropOnItemIndex)
            return .move
        }
        // One of this window's tabs, dropped between rows (not onto one) among them.
        guard allowsDrop(moving, into: item, at: index) else { return [] }
        return .move
    }

    static func allowsDrop(into group: SidebarGroup?, at index: Int, pinned: Bool, ownPinnedRows: Int) -> Bool {
        TabSidebarModel.allowsDrop(
            groupKey: group?.key,
            groupElsewhere: group?.elsewhere == true,
            at: index,
            dropOnItemIndex: NSOutlineViewDropOnItemIndex,
            pinned: pinned,
            ownPinnedRows: ownPinnedRows
        )
    }

    private func allowsDrop(_ moving: TabItem, into item: Any?, at index: Int) -> Bool {
        guard let (group, index) = dropTarget(item, at: index) else { return false }
        let own = group?.boxes.prefix {
            ($0.tab.tab ?? $0.tab.controller?.selectedTab).map(ownsTab) == true
        }.count ?? 0
        return Self.allowsDrop(into: group, at: index, pinned: moving.pinned, ownPinnedRows: own)
    }

    /// The group a drop between rows under `item` goes into, and where among its rows: the
    /// item itself, or the group whose rows are listed there without a header (nil: the one
    /// list without headers). A host's header lists workspaces, not tabs: no drop there.
    private func dropTarget(_ item: Any?, at index: Int) -> (group: SidebarGroup?, index: Int)? {
        if let g = item as? SidebarGroup, g.host == nil { return (g, index) }
        if item == nil, !showHeaders { return (nil, index) }
        guard index != NSOutlineViewDropOnItemIndex else { return nil }
        let items = (item as? SidebarGroup)?.children ?? rootItems
        let near = [index - 1, index].lazy.compactMap { items.indices.contains($0) ? items[$0] as? TabBox : nil }.first
        guard let g = near?.group, let start = items.firstIndex(where: { ($0 as? TabBox)?.group === g })
        else { return nil }
        return (g, index - start)
    }

    private func workspaceGroup(at item: Any?) -> SidebarGroup? {
        let group = item as? SidebarGroup ?? outline.parent(forItem: item) as? SidebarGroup
        return group?.elsewhere == true ? group : nil
    }

    private func moveTarget(_ moving: TabItem, into group: SidebarGroup) -> Workspace? {
        SessionManager.shared.moveTargets(for: moving).first { $0.id == group.workspace }
    }

    private func openWindowTarget(_ moving: TabItem, into group: SidebarGroup) -> TerminalWindowController? {
        guard let wsID = group.workspace else { return nil }
        return SessionManager.shared.openWindowMoveTargets(for: moving).first { $0.workspaceID == wsID }
    }

    func outlineView(_ outlineView: NSOutlineView, acceptDrop info: NSDraggingInfo, item: Any?,
                     childIndex index: Int) -> Bool {
        guard let moving = draggedTab(info) else { return false }
        if let target = workspaceGroup(at: item) {
            if let ws = moveTarget(moving, into: target) {
                DispatchQueue.main.async {
                    MainActor.assumeIsolated { SessionManager.shared.moveTab(moving, to: ws) }
                }
                return true
            }
            if let win = openWindowTarget(moving, into: target) {
                DispatchQueue.main.async {
                    MainActor.assumeIsolated { _ = SessionManager.shared.moveTab(moving, toWindow: win) }
                }
                return true
            }
            return false
        }
        guard allowsDrop(moving, into: item, at: index), let controller,
              let (target, index) = dropTarget(item, at: index) else { return false }
        // Rows of the drop's group in order, and the tab that ends up right after the dropped one.
        let rows: [TabBox] = target?.boxes ?? (showHeaders ? [] : groups.first?.boxes ?? [])
        let all = rows.compactMap { $0.tab.tab ?? $0.tab.controller?.selectedTab }.filter(ownsTab)
        if controller.usesSingleWindowTabs && SessionManager.shared.group(of: controller).count == 1 {
            guard let destIndex = TabSidebarModel.reorderDestinationIndex(
                moving: ObjectIdentifier(moving),
                groupRows: all.map(ObjectIdentifier.init),
                dropIndex: index,
                allTabs: controller.tabs.map(ObjectIdentifier.init)
            ) else { return false }
            controller.moveHostedTab(moving, toIndex: destIndex)
            controller.selectTab(moving, focus: true)
            controller.window?.makeKeyAndOrderFront(nil)
            SessionManager.shared.scheduleLayoutSave()
            SessionManager.shared.refreshSidebars()
            return true
        }
        let others = all.filter { $0 !== moving }
        // `index` counts the dragged row too when it comes from above the drop point.
        let from = all.firstIndex { $0 === moving }
        let adjusted = from.map { $0 < index ? index - 1 : index } ?? index
        let clamped = max(0, min(adjusted, others.count))

        guard let movingWindow = moving.windowController?.window, controller.window?.tabGroup != nil else { return false }
        let windows = others.compactMap { $0.windowController?.window }
        if clamped < windows.count {
            windows[clamped].addTabbedWindow(movingWindow, ordered: .below)
        } else if let last = windows.last {
            last.addTabbedWindow(movingWindow, ordered: .above)
        } else {
            return false
        }
        movingWindow.makeKeyAndOrderFront(nil)
        SessionManager.shared.scheduleLayoutSave()
        SessionManager.shared.refreshSidebars()
        return true
    }

    // MARK: NSOutlineViewDelegate

    func outlineView(_ outlineView: NSOutlineView, isGroupItem item: Any) -> Bool {
        item is SidebarGroup
    }

    /// A tab, or the new-workspace row, so the keyboard reaches it (Return opens it).
    func outlineView(_ outlineView: NSOutlineView, shouldSelectItem item: Any) -> Bool {
        item is TabBox || item is NewWorkspaceBox
    }

    func outlineView(_ outlineView: NSOutlineView, rowViewForItem item: Any) -> NSTableRowView? {
        item is TabBox || item is NewWorkspaceBox ? SidebarRowView() : nil
    }

    func outlineView(_ outlineView: NSOutlineView, heightOfRowByItem item: Any) -> CGFloat {
        if let g = item as? SidebarGroup { return g.host != nil ? SidebarHeadingView.hostHeight : SidebarHeadingView.height }
        if item is NewWorkspaceBox { return NewWorkspaceRowView.height }
        return SessionManager.shared.config.sidebarCompact ? TabRowView.compactHeight : TabRowView.normalHeight
    }

    func outlineView(_ outlineView: NSOutlineView, viewFor tableColumn: NSTableColumn?, item: Any) -> NSView? {
        if let g = item as? SidebarGroup {
            guard let host = g.host else { return SidebarHeadingView(g.name) }
            return SidebarHeadingView(g.name, symbol: SessionManager.shared.config.hostSymbol(for: host),
                                      detail: g.state, host: host)
        }
        if let box = item as? NewWorkspaceBox {
            let view = NewWorkspaceRowView(box.title)
            view.press = { SessionManager.shared.newWorkspace(host: box.host) }
            return view
        }
        guard let box = item as? TabBox else { return nil }
        let cell = outlineView.makeView(withIdentifier: TabRowView.identifier, owner: nil) as? TabRowView
            ?? TabRowView()
        // A tab's card previews the tab, not an agent's pane.
        cell.showsHoverCard = box.tab.pane == nil && box.tab.controller != nil
        cell.configure(box.tab, compact: SessionManager.shared.config.sidebarCompact, truncateTail: box.tab.pane != nil)
        return cell
    }

    // MARK: Actions

    /// Returns keyboard focus to the active terminal pane if AppKit's `NSTableView.mouseDown`
    /// left or reclaimed first responder on the sidebar (common for non-draggable rows such as
    /// tabs in another/remote workspace). Keyboard navigation into the sidebar does not run
    /// through `mouseDown` and stays untouched.
    func restoreTerminalFocusAfterClick() {
        guard let controller, let window = controller.window,
              let terminal = controller.content.focusedView,
              window.attachedSheet == nil else { return }
        let responder = window.firstResponder
        let inSidebar = (responder as? NSView)?.isDescendant(of: view) == true
        guard inSidebar || responder === window || responder == nil else { return }
        window.makeFirstResponder(terminal)
        terminal.reportFocus()
    }

    @objc func rowClicked(_ sender: Any?) {
        activate(row: outline.clickedRow >= 0 ? outline.clickedRow : outline.selectedRow)
    }

    /// A row clicked, or chosen with the keyboard: its tab, agent or new workspace comes forward.
    func activate(row: Int) {
        TabHoverCard.shared.dismiss()
        if row >= 0, let box = outline.item(atRow: row) as? NewWorkspaceBox {
            SessionManager.shared.newWorkspace(host: box.host)
            return
        }
        guard row >= 0, let box = outline.item(atRow: row) as? TabBox else { return }
        if let pane = box.tab.pane {
            focusAgent(pane)
            return
        }
        if let hidden = box.tab.hidden {
            SessionManager.shared.showHiddenTab(hidden, from: controller)
            return
        }
        if let target = box.tab.tab, let host = target.windowController,
           host.usesSingleWindowTabs && SessionManager.shared.group(of: host).count == 1 {
            host.selectTab(target, focus: true)
            host.window?.makeKeyAndOrderFront(nil)
            return
        }
        guard let w = box.tab.controller?.window else { return }
        w.makeKeyAndOrderFront(nil)
        if let view = box.tab.controller?.content.focusedView {
            w.makeFirstResponder(view)
        }
    }

    /// Brings an agent's pane forward: its window and tab, its split, its workspace.
    private func focusAgent(_ pane: PaneKey) {
        let sm = SessionManager.shared
        guard let a = sm.agentPanes(first: controller).first(where: { $0.pane == pane }) else { return }
        sm.focusAgent(a, from: controller)
        // Its tab came forward with another split focused: the list there selects this agent
        // before it is drawn, not a refresh later.
        sm.controller(for: pane)?.sidebar?.reload()
    }

    private func clickedRemoteHost() -> HostId? {
        let row = outline.clickedRow
        guard row >= 0, let group = outline.item(atRow: row) as? SidebarGroup,
              let host = group.host, host != localHost,
              SessionManager.shared.config.remoteNames.contains(host) else { return nil }
        return host
    }

    private func fillHostMenu(_ menu: NSMenu, for host: HostId) {
        menu.removeAllItems()
        let iconMenu = NSMenu(title: "Icon")
        let activePreset = RemoteIcon.presetId(for: SessionManager.shared.config.remoteIcons[host])
        for preset in RemoteIcon.presets {
            let item = BlockMenuItem(preset.label) {
                RemoteHosts.shared.set(host, "icon", preset.id)
            }
            item.image = NSImage(systemSymbolName: preset.symbol, accessibilityDescription: preset.label)
            item.state = activePreset == preset.id ? .on : .off
            iconMenu.addItem(item)
        }
        let iconItem = NSMenuItem(title: "Icon", action: nil, keyEquivalent: "")
        iconItem.submenu = iconMenu
        menu.addItem(iconItem)
        menu.addItem(BlockMenuItem("Host Details\u{2026}") {
            RemoteHosts.shared.show()
            RemoteHosts.shared.showDetails(host)
        })
    }

    private func fillTabMenu(_ menu: NSMenu) {
        menu.removeAllItems()
        let close = NSMenuItem(title: "Close Tab", action: #selector(closeClicked(_:)), keyEquivalent: "")
        close.target = self
        menu.addItem(close)
        let moveWindow = NSMenuItem(title: "Move Tab to New Window", action: #selector(moveToNewWindowClicked(_:)),
                                    keyEquivalent: "")
        moveWindow.target = self
        menu.addItem(moveWindow)
        let move = NSMenuItem(title: "Move Tab to New Workspace", action: #selector(moveClicked(_:)), keyEquivalent: "")
        move.target = self
        menu.addItem(move)
        let moveTo = NSMenuItem(title: "Move Tab to Workspace", action: nil, keyEquivalent: "")
        moveTo.submenu = NSMenu(title: "Move Tab to Workspace")
        moveTo.submenu?.delegate = self
        menu.addItem(moveTo)
        let moveToWin = NSMenuItem(title: "Move Tab to Window", action: nil, keyEquivalent: "")
        moveToWin.submenu = NSMenu(title: "Move Tab to Window")
        moveToWin.submenu?.delegate = self
        menu.addItem(moveToWin)
        menu.addItem(.separator())
        let mute = NSMenuItem(title: "Mute Tab", action: #selector(muteClicked(_:)), keyEquivalent: "")
        mute.target = self
        menu.addItem(mute)
        let unread = NSMenuItem(title: "Mark Tab as Unread", action: #selector(unreadClicked(_:)), keyEquivalent: "")
        unread.target = self
        menu.addItem(unread)
        let pin = NSMenuItem(title: "Pin Tab", action: #selector(pinClicked(_:)), keyEquivalent: "")
        pin.target = self
        menu.addItem(pin)
        let float = NSMenuItem(title: "Float Tab Here", action: #selector(floatClicked(_:)), keyEquivalent: "")
        float.target = self
        menu.addItem(float)
        menu.addItem(.separator())
        let copyLink = NSMenuItem(title: "Copy Session Link", action: #selector(copySessionLinkClicked(_:)),
                                  keyEquivalent: "")
        copyLink.target = self
        menu.addItem(copyLink)
    }

    func rowMenu() -> NSMenu {
        let menu = NSMenu()
        fillTabMenu(menu)
        menu.delegate = self
        return menu
    }

    private func clickedRow() -> SidebarTab? {
        let row = clickedRowOverrideForTesting ?? outline.clickedRow
        guard row >= 0, let box = outline.item(atRow: row) as? TabBox else { return nil }
        return box.tab
    }

    private func clickedTabItem() -> TabItem? {
        guard let row = clickedRow(), row.hidden == nil else { return nil }
        return row.tab ?? row.controller?.selectedTab
    }

    private func clickedRowPinned() -> Bool? {
        guard let tab = clickedRow() else { return nil }
        if let t = clickedTabItem() { return t.pinned }
        return tab.hidden.map(SessionManager.shared.isPinned)
    }

    private func clickedRowMuted() -> Bool? {
        guard let tab = clickedRow() else { return nil }
        if let t = clickedTabItem() { return t.muted }
        return tab.hidden.map(SessionManager.shared.isMuted)
    }

    private func clickedRowUnread() -> Bool? {
        guard let tab = clickedRow() else { return nil }
        if let t = clickedTabItem() { return t.unread }
        return tab.hidden.map(SessionManager.shared.isUnread)
    }

    @objc private func pinClicked(_ sender: Any?) {
        guard let tab = clickedRow() else { return }
        if let t = clickedTabItem() {
            SessionManager.shared.togglePin(t)
        } else if let hidden = tab.hidden {
            SessionManager.shared.togglePin(hidden)
        }
    }

    @objc private func muteClicked(_ sender: Any?) {
        guard let tab = clickedRow() else { return }
        if let t = clickedTabItem() {
            SessionManager.shared.toggleMute(t)
        } else if let hidden = tab.hidden {
            SessionManager.shared.toggleMute(hidden)
        }
    }

    @objc private func unreadClicked(_ sender: Any?) {
        guard let tab = clickedRow() else { return }
        if let t = clickedTabItem() {
            SessionManager.shared.toggleUnread(t)
        } else if let hidden = tab.hidden {
            SessionManager.shared.toggleUnread(hidden)
        }
    }

    @objc private func closeClicked(_ sender: Any?) {
        guard let t = clickedTabItem() else { return }
        SessionManager.shared.closeTab(t)
    }

    @objc private func moveToNewWindowClicked(_ sender: Any?) {
        guard let t = clickedTabItem() else { return }
        SessionManager.shared.tearOffTabToNewWindow(t)
    }

    @objc private func moveClicked(_ sender: Any?) {
        guard let t = clickedTabItem() else { return }
        SessionManager.shared.moveTabToNewWorkspace(t)
    }

    private func clickedSessionPane() -> PaneKey? {
        guard let row = clickedRow() else { return nil }
        if let pane = row.pane {
            return ExternalRoute.sessionURL(for: pane) != nil ? pane : nil
        }
        if let tab = clickedTabItem() {
            return tab.sessionLinkPane
        }
        if let hidden = row.hidden,
           let ws = SessionManager.shared.workspace(hidden.workspace),
           ws.hiddenTabs.indices.contains(hidden.index) {
            let layout = ws.hiddenTabs[hidden.index]
            let pane = layout.focusedKey
            guard layout.panes.contains(pane),
                  ExternalRoute.sessionURL(for: pane) != nil else { return nil }
            return pane
        }
        return nil
    }

    @objc private func floatClicked(_ sender: Any?) {
        guard let src = clickedTabItem(), let dst = controller?.selectedTab else { return }
        SessionManager.shared.floatTab(src, into: dst)
    }

    @objc func copySessionLinkClicked(_ sender: Any?) {
        guard let pane = clickedSessionPane() else { return }
        if let writer = sessionLinkPasteboardWriterForTesting {
            SessionManager.shared.copySessionLink(
                for: pane,
                toastIn: controller?.content.focusedView,
                pasteboardWriter: writer
            )
        } else {
            SessionManager.shared.copySessionLink(for: pane, toastIn: controller?.content.focusedView)
        }
    }

    func cardDrop(at windowPoint: NSPoint, for pane: PaneKey) -> (gap: TabGap, line: CGRect)? {
        guard reorders, !view.isHiddenOrHasHiddenAncestor, view.window != nil else { return nil }
        let p = outline.convert(windowPoint, from: nil)
        guard outline.visibleRect.contains(p), !overOtherTabs(outline.row(at: p)) else { return nil }
        let rows = cardDropRows()
        let grouped = Self.groupsByRepo(SessionManager.shared.config)
        let keys = rows.map { grouped ? Self.group(for: $0.tab)?.key : "" }
        let key = grouped ? Self.group(for: pane)?.key : ""
        if let gap = SidebarDrop.gap(rows: rows.map(\.rect), keys: keys, key: key, at: p.y) {
            return ((rows[gap.index].tab, gap.after), SidebarDrop.dropLine(rows[gap.index].rect, after: gap.after))
        }
        guard let edge = SidebarDrop.newGroupEdge(keys: keys, key: key),
              let controller, let last = SessionManager.shared.windowTabs(of: controller).last
        else { return nil }
        return ((last, true), SidebarDrop.dropLine(rows[edge.index].rect, after: edge.after))
    }

    func showCardDrop(_ line: CGRect?) {
        guard let line else {
            dropLine.isHidden = true
            return
        }
        if dropLine.superview !== outline { outline.addSubview(dropLine) }
        dropLine.frame = line
        dropLine.layer?.backgroundColor = SessionManager.shared.config.chrome.accent.cgColor
        dropLine.isHidden = false
    }

    private func overOtherTabs(_ row: Int) -> Bool {
        guard row >= 0, let item = outline.item(atRow: row) else { return false }
        if let group = item as? SidebarGroup { return group.elsewhere }
        return ownedTab(row: row) == nil
    }

    private func ownedTab(row: Int) -> TabItem? {
        guard let box = outline.item(atRow: row) as? TabBox, box.tab.hidden == nil,
              let t = box.tab.tab ?? box.tab.controller?.selectedTab,
              ownsTab(t), (outline.parent(forItem: box) as? SidebarGroup)?.elsewhere != true else { return nil }
        return t
    }

    private func cardDropRows() -> [(tab: TabItem, rect: CGRect)] {
        (0..<outline.numberOfRows).compactMap { row in ownedTab(row: row).map { ($0, outline.rect(ofRow: row)) } }
    }
}

extension TabSidebarViewController: NSMenuDelegate {
    func menuNeedsUpdate(_ menu: NSMenu) {
        if menu === outline.menu {
            if let host = clickedRemoteHost() {
                fillHostMenu(menu, for: host)
            } else {
                fillTabMenu(menu)
                let clicked = clickedTabItem()
                menu.items.first { $0.title == "Move Tab to Workspace" }?.isHidden = clicked == nil
                let hasWinTargets = clicked.map { !SessionManager.shared.openWindowMoveTargets(for: $0).isEmpty } ?? false
                menu.items.first { $0.title == "Move Tab to Window" }?.isHidden = !hasWinTargets
            }
        } else if menu.title == "Move Tab to Window" {
            SessionManager.shared.fillMoveToWindowMenu(menu, forTab: clickedTabItem())
        } else {
            SessionManager.shared.fillMoveTabMenu(menu, forTab: clickedTabItem())
        }
    }
}

extension TabSidebarViewController: NSMenuItemValidation {
    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        if menuItem.action == #selector(floatClicked(_:)) { return validateFloatItem(menuItem, forTab: clickedTabItem()) }
        if menuItem.action == #selector(moveToNewWindowClicked(_:)) || menuItem.action == #selector(moveClicked(_:)) {
            return clickedTabItem().map(SessionManager.shared.canTearOffTab) ?? false
        }
        if menuItem.action == #selector(copySessionLinkClicked(_:)) {
            return clickedSessionPane() != nil
        }
        if menuItem.action == #selector(muteClicked(_:)) {
            guard let muted = clickedRowMuted() else { return false }
            menuItem.title = muted ? "Unmute Tab" : "Mute Tab"
            return clickedTabItem()?.isQuick != true
        }
        if menuItem.action == #selector(unreadClicked(_:)) {
            guard let unread = clickedRowUnread() else { return false }
            menuItem.title = unread ? "Mark Tab as Read" : "Mark Tab as Unread"
            return clickedTabItem()?.isQuick != true
        }
        guard menuItem.action == #selector(pinClicked(_:)) else { return clickedTabItem() != nil }
        guard let pinned = clickedRowPinned() else { return false }
        menuItem.title = pinned ? "Unpin Tab" : "Pin Tab"
        return clickedTabItem()?.isQuick != true
    }

    func validateFloatItem(_ item: NSMenuItem, forTab src: TabItem?) -> Bool {
        let can = src.flatMap { src in controller.map { SessionManager.shared.canFloat(src, into: $0.selectedTab) } } ?? false
        item.isHidden = !can
        return can
    }

    func validateFloatItem(_ item: NSMenuItem, for src: TerminalWindowController?) -> Bool {
        validateFloatItem(item, forTab: src?.selectedTab)
    }
}
