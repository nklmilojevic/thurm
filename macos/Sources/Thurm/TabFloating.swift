import AppKit

typealias TabGap = (tab: TabItem, after: Bool)

extension SessionManager {
    func floatSources(into c: TerminalWindowController) -> [TerminalWindowController] {
        group(of: c).filter { canFloat($0, into: c) }
    }

    func floatTabSources(into dst: TabItem) -> [TabItem] {
        guard let c = dst.windowController else { return [] }
        return windowTabs(of: c).filter { canFloat($0, into: dst) }
    }

    func canFloat(_ src: TabItem, into dst: TabItem) -> Bool {
        guard let dstController = dst.windowController, let srcController = src.windowController else { return false }
        return src !== dst && canMoveCards(src) && canMoveCards(dst) && src.content.root.surfaces.count == 1
            && src.content.host == dst.content.host
            && windowTabs(of: dstController).contains { $0 === src }
            && (srcController === dstController || group(of: dstController).contains { $0 === srcController })
    }

    func canFloat(_ src: TerminalWindowController, into c: TerminalWindowController) -> Bool {
        canFloat(src.selectedTab, into: c.selectedTab)
    }

    func canMoveCards(_ tab: TabItem) -> Bool {
        guard let c = tab.windowController else { return false }
        return !c.isClosed && !tab.isClosed && !c.isQuick && tab.wall == nil && tab.handoffID == nil
            && !isWallOrigin(tab)
    }

    func canMoveCards(_ c: TerminalWindowController) -> Bool {
        canMoveCards(c.selectedTab)
    }

    func floatTab(_ src: TabItem, into dst: TabItem, at point: CGPoint? = nil) {
        guard canFloat(src, into: dst), let topSurface = src.content.root.surfaces.first,
              let srcController = src.windowController, let dstController = dst.windowController else { return }
        let frame = point.map { dst.content.centeredCardFrame(at: $0) }
            ?? FloatingGeometry.defaultFraction(index: dst.content.floating.count)
        let topCard: FloatingCard
        switch topSurface {
        case .pane(let pane):
            topCard = FloatingCard(pane: pane, frame: frame)
        case .browser(let bid):
            guard let spec = src.content.root.browsers.first(where: { $0.id == bid }) ?? BrowserManager.shared.specs[bid] else { return }
            topCard = FloatingCard(browser: spec, frame: frame)
        case .pluginBlock(let key):
            guard let spec = src.content.root.pluginBlocks.first(where: { $0.key == key }) else { return }
            topCard = FloatingCard(pluginBlock: spec, frame: frame)
        }
        let cards = src.content.floating + [topCard]
        for card in cards { src.content.removeSurface(card.surfaceKey, teardownBrowser: false) }
        dst.content.addFloatingCards(cards, hidden: false)
        if srcController === dstController && srcController.usesSingleWindowTabs {
            _ = srcController.removeTab(src, detach: true)
            dstController.selectTab(dst, focus: false)
        } else {
            srcController.closingWithoutConfirmation = true
            srcController.window?.close()
        }
        dstController.window?.makeKeyAndOrderFront(nil)
        dst.content.focusSurface(topSurface)
        dstController.updateTitle()
        focusChanged()
        scheduleLayoutSave()
    }

    func floatTab(_ src: TerminalWindowController, into c: TerminalWindowController, at point: CGPoint? = nil) {
        floatTab(src.selectedTab, into: c.selectedTab, at: point)
    }

    func moveSurfaceCardToNewTab(_ surface: SurfaceKey, from tab: TabItem, next: TabGap? = nil) {
        switch surface {
        case .pane(let pane):
            moveCardToNewTab(pane, from: tab, next: next)
        case .browser(let bid):
            guard canMoveCards(tab), tab.content.isFloatingSurface(surface),
                  let c = tab.windowController,
                  let spec = tab.content.floating.compactMap(\.browserSpec).first(where: { $0.id == bid })
                    ?? BrowserManager.shared.specs[bid] else { return }
            tab.content.removeSurface(surface, teardownBrowser: false)
            if tab.isSelected { c.updateTitle() } else { refreshSidebars() }
            let anchor = next?.tab ?? tab
            let after = next?.after ?? true
            if c.usesSingleWindowTabs && group(of: c).count == 1 {
                let newItem = TabItem(root: .browser(spec), focused: .local(0), zoomed: nil, focusedBrowser: bid)
                let anchorIdx = c.tabs.firstIndex { $0 === anchor } ?? c.selectedTabIndex
                let insertAt = after ? anchorIdx + 1 : anchorIdx
                c.insertTab(newItem, at: insertAt, select: true)
                c.window?.makeKeyAndOrderFront(nil)
                newItem.content.focusSurface(surface)
                focusChanged()
                scheduleLayoutSave()
                return
            }
            let targetController = anchor.windowController ?? c
            let nextController = makeController(root: .browser(spec), focused: .local(0), zoomed: nil,
                                                title: nil, frame: nil, focusedBrowser: bid)
            attachAsTab(nextController, to: targetController, ordered: after ? .above : .below)
            nextController.window?.makeKeyAndOrderFront(nil)
            nextController.content.focusSurface(surface)
            focusChanged()
            scheduleLayoutSave()
        case .pluginBlock(let key):
            guard canMoveCards(tab), tab.content.isFloatingSurface(surface),
                  let c = tab.windowController,
                  let spec = tab.content.floating.compactMap(\.pluginBlockSpec).first(where: { $0.key == key }) else { return }
            tab.content.removeSurface(surface, teardownBrowser: false)
            if tab.isSelected { c.updateTitle() } else { refreshSidebars() }
            let anchor = next?.tab ?? tab
            let after = next?.after ?? true
            if c.usesSingleWindowTabs && group(of: c).count == 1 {
                let newItem = TabItem(root: .pluginBlock(spec), focused: .local(0), zoomed: nil,
                                      focusedPluginBlock: spec.id, title: spec.title)
                let anchorIdx = c.tabs.firstIndex { $0 === anchor } ?? c.selectedTabIndex
                let insertAt = after ? anchorIdx + 1 : anchorIdx
                c.insertTab(newItem, at: insertAt, select: true)
                c.window?.makeKeyAndOrderFront(nil)
                newItem.content.focusSurface(surface)
                focusChanged()
                scheduleLayoutSave()
                return
            }
            let targetController = anchor.windowController ?? c
            let nextController = makeController(root: .pluginBlock(spec), focused: .local(0), zoomed: nil,
                                                title: spec.title, frame: nil, focusedPluginBlock: spec.id)
            attachAsTab(nextController, to: targetController, ordered: after ? .above : .below)
            nextController.window?.makeKeyAndOrderFront(nil)
            nextController.content.focusSurface(surface)
            focusChanged()
            scheduleLayoutSave()
        }
    }

    func moveCardToNewTab(_ pane: PaneKey, from tab: TabItem, next: TabGap? = nil) {
        guard canMoveCards(tab), tab.content.isFloating(pane), let c = tab.windowController else { return }
        tab.content.remove(pane: pane)
        if tab.isSelected { c.updateTitle() } else { refreshSidebars() }
        let anchor = next?.tab ?? tab
        let after = next?.after ?? true
        if c.usesSingleWindowTabs && group(of: c).count == 1 {
            let newItem = TabItem(root: .leaf(pane), focused: pane, zoomed: nil)
            let anchorIdx = c.tabs.firstIndex { $0 === anchor } ?? c.selectedTabIndex
            let insertAt = after ? anchorIdx + 1 : anchorIdx
            c.insertTab(newItem, at: insertAt, select: true)
            c.window?.makeKeyAndOrderFront(nil)
            newItem.content.focus(pane)
            focusChanged()
            scheduleLayoutSave()
            return
        }
        newTab(from: anchor.windowController ?? c, pane: pane, ordered: after ? .above : .below)
        self.tab(for: pane)?.content.focus(pane)
        focusChanged()
    }

    func moveCardToNewTab(_ pane: PaneKey, from c: TerminalWindowController,
                          next: (tab: TerminalWindowController, after: Bool)? = nil) {
        moveCardToNewTab(pane, from: c.selectedTab, next: next.map { ($0.tab.selectedTab, $0.after) })
    }
}
