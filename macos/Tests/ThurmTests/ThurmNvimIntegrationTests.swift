import AppKit
import Metal
import XCTest
@testable import Thurm

@MainActor
final class ThurmNvimIntegrationTests: XCTestCase {
    private var manager: SessionManager { SessionManager.shared }

    private var savedSessionReady = false
    private var savedIsTerminating = false
    private var savedWorkspaces: [Workspace] = []
    private var savedPanes: [PaneKey: PaneInfo] = [:]
    private var savedTabHistory = TabHistory()
    private var savedLastLayoutJSON: String?
    private var savedLayoutRevision: UInt64 = 0
    private var savedConfig = AppConfig()
    private var savedNvimSplitRequester: SessionManager.NvimSplitRequester?
    private var savedNativeSplitFallback: (@MainActor (TerminalWindowController, PaneKey, SplitDirName) -> Void)?
    private var savedNvimOpenRequester: SessionManager.NvimOpenRequester?
    private var savedNvimSpawnHandler: (@MainActor (PaneKey, [String], String?, NeovimOpenMode) -> Void)?
    private var savedIsHostConnected: (@MainActor (HostId) -> Bool)?
    private var savedBundledThurmNvimPath: (@MainActor () -> String?)?
    private var savedOnLayoutSave: ((String, Bool, Bool) -> Void)?
    private var savedEditorDispatcher: (@MainActor (PaneKey, String, String) -> Void)!

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedSessionReady = manager.sessionReady
        savedIsTerminating = manager.isTerminating
        savedWorkspaces = manager.workspaces
        savedPanes = manager.panes
        savedTabHistory = manager.tabHistory
        savedLastLayoutJSON = manager.lastLayoutJSON
        savedLayoutRevision = manager.layoutRevision
        savedConfig = manager.config
        savedNvimSplitRequester = manager.nvimSplitRequesterForTesting
        savedNativeSplitFallback = manager.nativeSplitFallbackForTesting
        savedNvimOpenRequester = manager.nvimOpenRequesterForTesting
        savedNvimSpawnHandler = manager.nvimSpawnHandlerForTesting
        savedIsHostConnected = manager.isHostConnectedForTesting
        savedBundledThurmNvimPath = manager.bundledThurmNvimPathForTesting
        savedOnLayoutSave = manager.onLayoutSaveForTesting
        savedEditorDispatcher = AgentMacFileMenuBuilder.editorInputDispatcher

        manager.sessionReady = true
        manager.isTerminating = false
        manager.config = AppConfig()
        manager.config.sidebarTabs = true
        manager.config.autoBalance = false
        manager.workspaces = []
        manager.panes = [:]
        manager.tabHistory = TabHistory()
        manager.nvimSplitRequesterForTesting = nil
        manager.nativeSplitFallbackForTesting = nil
        manager.nvimOpenRequesterForTesting = nil
        manager.nvimSpawnHandlerForTesting = nil
        manager.isHostConnectedForTesting = nil
        manager.bundledThurmNvimPathForTesting = nil
        manager.onLayoutSaveForTesting = nil
    }

    override func tearDown() async throws {
        manager.nvimSplitRequesterForTesting = savedNvimSplitRequester
        manager.nativeSplitFallbackForTesting = savedNativeSplitFallback
        manager.nvimOpenRequesterForTesting = savedNvimOpenRequester
        manager.nvimSpawnHandlerForTesting = savedNvimSpawnHandler
        manager.isHostConnectedForTesting = savedIsHostConnected
        manager.bundledThurmNvimPathForTesting = savedBundledThurmNvimPath
        manager.onLayoutSaveForTesting = savedOnLayoutSave
        AgentMacFileMenuBuilder.editorInputDispatcher = savedEditorDispatcher

        for c in manager.liveControllers {
            c.closingWithoutConfirmation = true
            c.window?.close()
        }
        manager.workspaces = savedWorkspaces
        manager.panes = savedPanes
        manager.tabHistory = savedTabHistory
        manager.sessionReady = savedSessionReady
        manager.isTerminating = savedIsTerminating
        manager.lastLayoutJSON = savedLastLayoutJSON
        manager.layoutRevision = savedLayoutRevision
        manager.config = savedConfig
        try await super.tearDown()
    }

    private func requireMetal() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        _ = try XCTUnwrap(MetalContext.shared, "Metal pipeline initialization failed")
    }

    private func makePaneInfo(
        host: HostId = localHost,
        id: UInt64,
        alive: Bool = true,
        foreground: String? = nil,
        programId: String? = nil,
        programIcon: String? = nil,
        cwd: String? = "/tmp/repo"
    ) -> PaneInfo {
        var json: [String: Any] = [
            "id": id,
            "title": "Pane \(id)",
            "alive": alive,
        ]
        if let cwd { json["cwd"] = cwd }
        if let foreground {
            json["foreground"] = ["pid": 123, "name": foreground, "argv": [foreground]]
        }
        if let programId {
            json["program"] = [
                "id": programId,
                "name": programId,
                "icon": programIcon ?? "neovim",
            ]
        }
        return PaneInfo(json: json, host: host)!
    }

    // MARK: 1. Config & Executable Normalization

    func testConfigDecodesNvimSplitDelegationAndNormalizedExecutableName() {
        let cfg = AppConfig()
        XCTAssertTrue(cfg.nvimSplitDelegation, "programs.nvim_split_delegation must default to true")

        cfg.apply(["config": ["programs": ["nvim_split_delegation": false]]])
        XCTAssertFalse(cfg.nvimSplitDelegation)

        cfg.apply(["config": ["programs": ["nvim_split_delegation": true]]])
        XCTAssertTrue(cfg.nvimSplitDelegation)

        XCTAssertNil(PaneInfo.normalizedExecutableName(nil))
        XCTAssertNil(PaneInfo.normalizedExecutableName(""))
        XCTAssertNil(PaneInfo.normalizedExecutableName("-"))
        XCTAssertEqual(PaneInfo.normalizedExecutableName("-zsh"), "zsh")
        XCTAssertEqual(PaneInfo.normalizedExecutableName("-/bin/zsh"), "zsh")
        XCTAssertEqual(PaneInfo.normalizedExecutableName("/bin/-bash"), "bash")
        XCTAssertEqual(PaneInfo.normalizedExecutableName("/Applications/Thurm.app/Contents/Helpers/thurm-nvim"), "thurm-nvim")
        XCTAssertEqual(PaneInfo.normalizedExecutableName("thurm-nvim"), "thurm-nvim")
    }

    // MARK: 2. SplitNode Resizing, SettingPaneShare & TabContentView.resizePane

    func testSplitNodeResizingAndMaximizeAncestors() throws {
        let p1 = PaneKey.local(1)
        let p2 = PaneKey.local(2)
        let p3 = PaneKey.local(3)
        let p4 = PaneKey.local(4)

        // (p1 | p2) | p3
        let nested = SplitNode.split(
            axis: .horizontal,
            ratio: 0.5,
            first: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            second: .leaf(p3)
        )

        // Growing p1 (first child) increases inner ratio.
        let (growFirst, d1) = nested.resizingPane(p1, axis: .horizontal, deltaFraction: 0.15)
        XCTAssertTrue(d1)
        guard case .split(_, let outerR1, let inner1, _) = growFirst,
              case .split(_, let innerR1, _, _) = inner1 else {
            return XCTFail("expected split")
        }
        XCTAssertEqual(outerR1, 0.5, accuracy: 0.0001)
        XCTAssertEqual(innerR1, 0.65, accuracy: 0.0001)

        // Growing p2 (second child) decreases inner ratio (so p2 gets more space), and clamps to [0.05, 0.95].
        let (growSecond, d2) = nested.resizingPane(p2, axis: .horizontal, deltaFraction: 0.15)
        XCTAssertTrue(d2)
        guard case .split(_, _, let inner2, _) = growSecond,
              case .split(_, let innerR2, _, _) = inner2 else {
            return XCTFail("expected split")
        }
        XCTAssertEqual(innerR2, 0.35, accuracy: 0.0001)

        let (clampedLow, _) = nested.resizingPane(p2, axis: .horizontal, deltaFraction: 2.0)
        guard case .split(_, _, let innerClamped, _) = clampedLow,
              case .split(_, let innerRClamped, _, _) = innerClamped else {
            return XCTFail("expected split")
        }
        XCTAssertEqual(innerRClamped, 0.05, accuracy: 0.0001)

        // Growing p3 (second child of outer) decreases outer ratio.
        let (growThird, d3) = nested.resizingPane(p3, axis: .horizontal, deltaFraction: 0.2)
        XCTAssertTrue(d3)
        guard case .split(_, let outerR3, _, _) = growThird else { return XCTFail("expected split") }
        XCTAssertEqual(outerR3, 0.3, accuracy: 0.0001)

        // settingPaneShare(..., maximizeAncestors: true) maximizes ALL enclosing splits along axis,
        // while preserving perpendicular split ratios.
        let mixed = SplitNode.split(
            axis: .horizontal,
            ratio: 0.5,
            first: .split(axis: .vertical, ratio: 0.4, first: .leaf(p1), second: .leaf(p2)),
            second: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p3), second: .leaf(p4))
        )
        let (maxP3, okMax) = mixed.settingPaneShare(p3, axis: .horizontal, targetFraction: 0.95, maximizeAncestors: true)
        XCTAssertTrue(okMax)
        guard case .split(.horizontal, let maxOuter, _, let rightSub) = maxP3,
              case .split(.horizontal, let maxInner, _, _) = rightSub else {
            return XCTFail("expected nested horizontal split")
        }
        // p3 is in outer.second -> outer ratio = 0.05; p3 is in rightSub.first -> inner ratio = 0.95.
        XCTAssertEqual(maxOuter, 0.05, accuracy: 0.0001)
        XCTAssertEqual(maxInner, 0.95, accuracy: 0.0001)

        // Non-maximized settingPaneShare only adjusts the nearest enclosing split of that axis.
        let (targetP4, okTarget) = mixed.settingPaneShare(p4, axis: .horizontal, targetFraction: 0.7, maximizeAncestors: false)
        XCTAssertTrue(okTarget)
        guard case .split(.horizontal, let untouchedOuter, _, let targetRight) = targetP4,
              case .split(.horizontal, let updatedInner, _, _) = targetRight else {
            return XCTFail("expected nested horizontal split")
        }
        XCTAssertEqual(untouchedOuter, 0.5, accuracy: 0.0001)
        XCTAssertEqual(updatedInner, 0.3, accuracy: 0.0001, "second child 0.7 share -> first gets 0.3")
    }

    func testTabContentViewResizePaneConvertsCellsAndClamps() throws {
        try requireMetal()
        let p1 = PaneKey.local(11)
        let p2 = PaneKey.local(12)
        let content = TabContentView(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        content.frame = CGRect(x: 0, y: 0, width: 1000, height: 600)
        content.layoutPanes()
        defer { content.detachAll() }

        content.resizePane(p1, dir: .right, deltaCells: 10, targetCells: nil)
        guard case .split(_, let rAfterGrow, _, _) = content.root else { return XCTFail("expected split") }
        XCTAssertGreaterThan(rAfterGrow, 0.5)
        XCTAssertLessThanOrEqual(rAfterGrow, 0.95)

        // targetCells == UInt16.max maximizes p2 across horizontal axis -> ratio becomes 0.05.
        content.resizePane(p2, dir: .right, deltaCells: 0, targetCells: Int(UInt16.max))
        guard case .split(_, let rAfterMax, _, _) = content.root else { return XCTFail("expected split") }
        XCTAssertEqual(rAfterMax, 0.05, accuracy: 0.0001)

        // targetCells == 0 also maximizes p1 -> ratio becomes 0.95.
        content.resizePane(p1, dir: .left, deltaCells: 0, targetCells: 0)
        guard case .split(_, let rAfterZeroMax, _, _) = content.root else { return XCTFail("expected split") }
        XCTAssertEqual(rAfterZeroMax, 0.95, accuracy: 0.0001)
    }

    // MARK: 3. SessionEventRouter MoveToNewTab, ResizeSplit, MovePaneToEdge

    func testSessionEventRouterMoveToNewTabTargetEqualsPaneAndSolePaneNoOp() throws {
        try requireMetal()
        let p1 = PaneKey.local(101)
        let p2 = PaneKey.local(102)
        manager.panes[p1] = makePaneInfo(id: 101)
        manager.panes[p2] = makePaneInfo(id: 102)

        let ws = Workspace(id: 1, name: "Main")
        manager.workspaces = [ws]

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        let wc = manager.makeController(tabs: [tab], selectedIndex: 0, frame: nil)
        wc.workspaceID = ws.id
        defer { wc.closingWithoutConfirmation = true; wc.window?.close() }

        var saves = 0
        manager.onLayoutSaveForTesting = { _, _, _ in saves += 1 }

        // <C-w>T commonly sends target == pane. Must resolve controller before removing p1.
        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["MoveToNewTab": [
                "pane": NSNumber(value: 101),
                "target": NSNumber(value: 101),
                "background": false,
            ]],
            host: localHost
        )
        XCTAssertEqual(wc.tabs.count, 2, "p1 must move into a new tab in the same window")
        XCTAssertEqual(wc.tabs[0].content.paneIds, [p2])
        XCTAssertEqual(wc.tabs[1].content.paneIds, [p1])
        XCTAssertEqual(saves, 1)

        // Calling MoveToNewTab on a sole-pane tab must focus without removing or duplicating tabs.
        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["MoveToNewTab": [
                "pane": NSNumber(value: 101),
                "target": NSNumber(value: 101),
                "background": false,
            ]],
            host: localHost
        )
        XCTAssertEqual(wc.tabs.count, 2, "sole-pane MoveToNewTab must not duplicate or remove tab")
        XCTAssertEqual(wc.tabs[1].content.paneIds, [p1])
        XCTAssertTrue(wc.selectedTab === wc.tabs[1], "sole-pane MoveToNewTab with background=false must focus")
        XCTAssertEqual(saves, 1, "no-op sole-pane MoveToNewTab must not rewrite unchanged layout")
    }

    func testSessionEventRouterResizeSplitAndMovePaneToEdgeLiveAndHidden() throws {
        try requireMetal()
        let p1 = PaneKey.local(201)
        let p2 = PaneKey.local(202)
        let p3 = PaneKey.local(203)
        let p4 = PaneKey.local(204)
        for id: UInt64 in [201, 202, 203, 204] {
            manager.panes[PaneKey.local(id)] = makePaneInfo(id: id)
        }

        let wsLive = Workspace(id: 1, name: "Live")
        let wsHidden = Workspace(id: 2, name: "Hidden")
        wsHidden.hiddenTabs = [
            TabLayout(
                title: nil,
                root: .split(dir: .right, ratio: 0.5, first: .pane(p3), second: .pane(p4)),
                focused: 203,
                zoomed: nil
            ),
        ]
        manager.workspaces = [wsLive, wsHidden]

        let liveTab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(p1), second: .leaf(p2)),
            focused: p1,
            zoomed: nil
        )
        let wc = manager.makeController(tabs: [liveTab], selectedIndex: 0, frame: NSRect(x: 0, y: 0, width: 1000, height: 600))
        wc.workspaceID = wsLive.id
        defer { wc.closingWithoutConfirmation = true; wc.window?.close() }

        var saves = 0
        manager.onLayoutSaveForTesting = { _, _, _ in saves += 1 }

        // Live ResizeSplit
        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["ResizeSplit": [
                "pane": NSNumber(value: 201),
                "dir": "right",
                "delta_cells": 15,
                "target_cells": NSNull(),
            ]],
            host: localHost
        )
        guard case .split(.horizontal, let liveRatio, _, _) = liveTab.content.root else {
            return XCTFail("expected horizontal split")
        }
        XCTAssertGreaterThan(liveRatio, 0.5)
        XCTAssertEqual(saves, 1)

        // Live MovePaneToEdge
        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["MovePaneToEdge": ["pane": NSNumber(value: 201), "dir": "down"]],
            host: localHost
        )
        guard case .split(.vertical, _, .leaf(p2), .leaf(p1)) = liveTab.content.root else {
            return XCTFail("expected p1 moved to bottom edge")
        }
        XCTAssertEqual(saves, 2)

        // Hidden ResizeSplit & MovePaneToEdge & MoveToNewTab
        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["ResizeSplit": [
                "pane": NSNumber(value: 203),
                "dir": "right",
                "delta_cells": 0,
                "target_cells": NSNumber(value: Int(UInt16.max)),
            ]],
            host: localHost
        )
        guard case .split(_, let hiddenRatio, _, _) = wsHidden.hiddenTabs[0].root else {
            return XCTFail("expected split in hidden tab")
        }
        XCTAssertEqual(hiddenRatio, 0.95, accuracy: 0.0001)

        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["MovePaneToEdge": ["pane": NSNumber(value: 203), "dir": "up"]],
            host: localHost
        )
        guard case .split(.down, _, .pane(p3), .pane(p4)) = wsHidden.hiddenTabs[0].root else {
            return XCTFail("expected p3 moved to top edge in hidden tab")
        }

        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["MoveToNewTab": [
                "pane": NSNumber(value: 203),
                "target": NSNumber(value: 203),
                "background": true,
            ]],
            host: localHost
        )
        XCTAssertEqual(wsHidden.hiddenTabs.count, 2)
        XCTAssertEqual(wsHidden.hiddenTabs[0].panes, [p4])
        XCTAssertEqual(wsHidden.hiddenTabs[1].panes, [p3])
    }

    // MARK: 4. Split Delegation in SessionManager.splitFocused

    func testSplitFocusedDelegationGatingAndFallbackSafety() throws {
        try requireMetal()
        let pThurmNvim = PaneKey.local(301)
        let pPlainNvim = PaneKey.local(302)
        let pFloating = PaneKey.local(303)

        manager.panes[pThurmNvim] = makePaneInfo(id: 301, foreground: "thurm-nvim", programId: "thurm-nvim")
        manager.panes[pPlainNvim] = makePaneInfo(id: 302, foreground: "nvim", programId: "neovim")
        manager.panes[pFloating] = makePaneInfo(id: 303, foreground: "-/usr/local/bin/thurm-nvim")

        XCTAssertTrue(manager.isThurmNvimPane(pThurmNvim))
        XCTAssertFalse(manager.isThurmNvimPane(pPlainNvim))
        XCTAssertTrue(manager.isThurmNvimPane(pFloating))

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pThurmNvim), second: .leaf(pPlainNvim)),
            focused: pThurmNvim,
            zoomed: nil,
            floating: [FloatingPane(pane: pFloating, frame: [0.1, 0.1, 0.5, 0.5])]
        )
        let wc = manager.makeController(tabs: [tab], selectedIndex: 0, frame: nil)
        defer { wc.closingWithoutConfirmation = true; wc.window?.close() }

        var delegated: [(PaneKey, SplitDirName)] = []
        var pendingCompletion: (@MainActor @Sendable (Any?) -> Void)?
        var nativeFallbacks: [(PaneKey, SplitDirName)] = []

        manager.nvimSplitRequesterForTesting = { pane, dir, completion in
            delegated.append((pane, dir))
            pendingCompletion = completion
        }
        manager.nativeSplitFallbackForTesting = { _, target, dir in
            nativeFallbacks.append((target, dir))
        }

        // 1. Tiled thurm-nvim pane delegates to NvimSplit and does NOT trigger native fallback on Ok.
        manager.splitFocused(in: wc, direction: .right)
        XCTAssertEqual(delegated.count, 1)
        XCTAssertEqual(delegated[0].0, pThurmNvim)
        XCTAssertEqual(delegated[0].1, .right)
        pendingCompletion?("Ok")
        XCTAssertTrue(nativeFallbacks.isEmpty)

        // 2. When NvimSplit fails and pane is still in window/tab, falls back to native split.
        manager.splitFocused(in: wc, direction: .down)
        XCTAssertEqual(delegated.count, 2)
        pendingCompletion?(["error": "no active thurm-nvim session for pane"])
        XCTAssertEqual(nativeFallbacks.count, 1)
        XCTAssertEqual(nativeFallbacks[0].0, pThurmNvim)
        XCTAssertEqual(nativeFallbacks[0].1, .down)

        // 3. When NvimSplit fails AFTER controller closed, fallback MUST NOT run.
        nativeFallbacks.removeAll()
        manager.splitFocused(in: wc, direction: .right)
        let staleCompletion = pendingCompletion
        wc.closingWithoutConfirmation = true
        wc.window?.close()
        staleCompletion?(["error": "timeout"])
        XCTAssertTrue(nativeFallbacks.isEmpty, "closed window must suppress async fallback split")

        // Re-open fresh controller for skip-delegation tests.
        let tab2 = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pThurmNvim), second: .leaf(pPlainNvim)),
            focused: pThurmNvim,
            zoomed: nil,
            floating: [FloatingPane(pane: pFloating, frame: [0.1, 0.1, 0.5, 0.5])]
        )
        let wc2 = manager.makeController(tabs: [tab2], selectedIndex: 0, frame: nil)
        defer { wc2.closingWithoutConfirmation = true; wc2.window?.close() }

        delegated.removeAll()
        nativeFallbacks.removeAll()

        // 4. Skips delegation when nvimSplitDelegation == false
        manager.config.nvimSplitDelegation = false
        manager.splitFocused(in: wc2, direction: .right)
        XCTAssertTrue(delegated.isEmpty)
        XCTAssertEqual(nativeFallbacks.count, 1)
        manager.config.nvimSplitDelegation = true

        // 5. Skips delegation when preset != nil, fork == true, or cwd != nil
        nativeFallbacks.removeAll()
        manager.splitFocused(in: wc2, direction: .right, preset: "claude")
        manager.splitFocused(in: wc2, direction: .right, fork: true)
        manager.splitFocused(in: wc2, direction: .right, cwd: "/tmp")
        XCTAssertTrue(delegated.isEmpty)
        XCTAssertEqual(nativeFallbacks.count, 3)

        // 6. Skips delegation for plain nvim
        nativeFallbacks.removeAll()
        tab2.content.focus(pPlainNvim)
        manager.splitFocused(in: wc2, direction: .right)
        XCTAssertTrue(delegated.isEmpty)
        XCTAssertEqual(nativeFallbacks.count, 1)

        // 7. Skips delegation for floating thurm-nvim pane
        nativeFallbacks.removeAll()
        tab2.content.focus(pFloating)
        manager.splitFocused(in: wc2, direction: .right)
        XCTAssertTrue(delegated.isEmpty)
        XCTAssertEqual(nativeFallbacks.count, 1)

        // 8. Skips delegation when pane is in copy mode
        nativeFallbacks.removeAll()
        tab2.content.focus(pThurmNvim)
        tab2.content.views[pThurmNvim]?.copyModeState = CopyModeState(active: true)
        manager.splitFocused(in: wc2, direction: .right)
        XCTAssertTrue(delegated.isEmpty)
        XCTAssertEqual(nativeFallbacks.count, 1)
        tab2.content.views[pThurmNvim]?.copyModeState = nil
    }

    // MARK: 5. Deep-Linking & Scalar Security (SessionManager.openInNeovimSplit + Call Sites)

    func testOpenInNeovimSplitValidationRoutingAndRemoteBundleSafety() throws {
        try requireMetal()
        let pSource = PaneKey.local(401)
        let pNvim = PaneKey.local(402)
        let pRemote = PaneKey("devbox", 501)

        manager.panes[pSource] = makePaneInfo(id: 401, foreground: "zsh", cwd: "/work/repo")
        manager.panes[pNvim] = makePaneInfo(id: 402, foreground: "thurm-nvim", programId: "thurm-nvim", cwd: "/work/repo")
        manager.panes[pRemote] = makePaneInfo(host: "devbox", id: 501, foreground: "bash", cwd: "/home/dev/repo")

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pSource), second: .leaf(pNvim)),
            focused: pSource,
            zoomed: nil
        )
        let wc = manager.makeController(tabs: [tab], selectedIndex: 0, frame: nil)
        defer { wc.closingWithoutConfirmation = true; wc.window?.close() }

        var openCalls: [(PaneKey, String, Int?, SplitDirName, String?)] = []
        var openCompletion: (@MainActor @Sendable (Any?) -> Void)?
        var spawnCalls: [(PaneKey, [String], String?, NeovimOpenMode)] = []
        var errors: [String] = []

        manager.isHostConnectedForTesting = { _ in true }
        manager.bundledThurmNvimPathForTesting = { "/Applications/Thurm.app/Contents/Helpers/thurm-nvim" }
        manager.nvimOpenRequesterForTesting = { pane, path, line, dir, cwd, completion in
            openCalls.append((pane, path, line, dir, cwd))
            openCompletion = completion
        }
        manager.nvimSpawnHandlerForTesting = { pane, cmd, cwd, mode in
            spawnCalls.append((pane, cmd, cwd, mode))
        }

        // 1. Rejects NUL, control, format, and Unicode line/paragraph separator scalars.
        for bad in ["", "a\0b.rs", "a\nb.rs", "a\u{0600}b.rs", "a\u{202E}b.rs", "a\u{2028}b.rs", "a\u{2029}b.rs"] {
            errors.removeAll()
            manager.openInNeovimSplit(path: bad, line: 10, relativeTo: "/work/repo", pane: pSource) {
                errors.append($0)
            }
            XCTAssertEqual(errors.count, 1, "Unsafe path \(bad.debugDescription) must be rejected")
            XCTAssertTrue(openCalls.isEmpty)
            XCTAssertTrue(spawnCalls.isEmpty)
        }

        // 2. Routes to active thurm-nvim pane in same tab via NvimOpen.
        errors.removeAll()
        manager.openInNeovimSplit(path: "-weird.rs", line: 42, relativeTo: "/work/repo", pane: pSource) {
            errors.append($0)
        }
        XCTAssertEqual(openCalls.count, 1)
        XCTAssertEqual(openCalls[0].0, pNvim)
        XCTAssertEqual(openCalls[0].1, "-weird.rs")
        XCTAssertEqual(openCalls[0].2, 42)
        XCTAssertEqual(openCalls[0].3, .right)
        XCTAssertEqual(openCalls[0].4, "/work/repo")
        openCompletion?("Ok")
        XCTAssertTrue(spawnCalls.isEmpty)
        XCTAssertTrue(errors.isEmpty)

        // 3. When NvimOpen fails, falls back to spawning bundled thurm-nvim locally with `--`.
        manager.openInNeovimSplit(path: "-weird.rs", line: 12, relativeTo: "/work/repo", pane: pSource) {
            errors.append($0)
        }
        openCompletion?(["error": "no active session"])
        XCTAssertEqual(spawnCalls.count, 1)
        XCTAssertEqual(spawnCalls[0].0, pSource)
        XCTAssertEqual(spawnCalls[0].1, ["/Applications/Thurm.app/Contents/Helpers/thurm-nvim", "+12", "--", "-weird.rs"])
        XCTAssertEqual(spawnCalls[0].3, .split)

        // 4. Remote host NEVER uses macOS Bundle.main path — always spawns `nvim` on remote PATH!
        spawnCalls.removeAll()
        manager.openInNeovimSplit(path: "src/app.rs", line: 7, relativeTo: "/home/dev/repo", pane: pRemote) {
            errors.append($0)
        }
        XCTAssertEqual(spawnCalls.count, 1)
        XCTAssertEqual(spawnCalls[0].0, pRemote)
        XCTAssertEqual(spawnCalls[0].1, ["nvim", "+7", "--", "src/app.rs"])
        XCTAssertFalse(spawnCalls[0].1[0].contains("Thurm.app"))
    }

    func testTerminalContextMenuAndAgentFileMenuDeepLinksAndExEscaping() throws {
        try requireMetal()
        let pTerm = PaneKey.local(601)
        let pNvim = PaneKey.local(602)
        let pRemoteUnconnected = PaneKey("offline-box", 701)

        manager.panes[pTerm] = makePaneInfo(id: 601, foreground: "zsh", cwd: "/tmp")
        manager.panes[pNvim] = makePaneInfo(id: 602, foreground: "thurm-nvim", programId: "thurm-nvim", cwd: "/tmp")

        let tab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pTerm), second: .leaf(pNvim)),
            focused: pTerm,
            zoomed: nil
        )
        let wc = manager.makeController(tabs: [tab], selectedIndex: 0, frame: nil)
        defer { wc.closingWithoutConfirmation = true; wc.window?.close() }

        // TerminalView context menu includes "Open in Neovim Split" after "Quick Look", extracts :line,
        // and omits unsafe or remote-unconnected targets.
        let view = try XCTUnwrap(tab.content.views[pTerm])
        let menu = view.contextMenu(link: nil, file: .path("src/main.rs:88:4"))
        let qlIdx = try XCTUnwrap(menu.items.firstIndex { $0.title == "Quick Look" })
        let nvimIdx = try XCTUnwrap(menu.items.firstIndex { $0.title == "Open in Neovim Split" })
        XCTAssertGreaterThan(nvimIdx, qlIdx)
        let target = try XCTUnwrap(menu.items[nvimIdx].representedObject as? NeovimFileOpenTarget)
        XCTAssertEqual(target.path, "src/main.rs")
        XCTAssertEqual(target.line, 88)

        let badMenu = view.contextMenu(link: nil, file: .path("src/bad\u{0600}.rs:10"))
        XCTAssertNil(badMenu.items.first { $0.title == "Open in Neovim Split" })

        let remoteView = TerminalView(pane: pRemoteUnconnected)
        manager.isHostConnectedForTesting = { _ in false }
        let offlineMenu = remoteView.contextMenu(link: nil, file: .path("src/main.rs:10"))
        XCTAssertNil(offlineMenu.items.first { $0.title == "Open in Neovim Split" })

        // AgentMacFileMenuBuilder routes to "Open in Neovim Split" when thurm-nvim pane exists in tab.
        let agentMenu = AgentMacFileMenuBuilder.buildMenu(pane: pTerm, path: "src/lib.rs:25", onQuickLook: {})
        XCTAssertNotNil(agentMenu.items.first { $0.title == "Open in Neovim Split" })
        XCTAssertNil(agentMenu.items.first { $0.title == "Open in Editor Split" })

        // When only plain vim/nvim exists, shows "Open in Editor Split" with Ex-safe escaping.
        manager.panes[pNvim] = makePaneInfo(id: 602, foreground: "nvim", programId: "neovim", cwd: "/tmp")
        let plainMenu = AgentMacFileMenuBuilder.buildMenu(pane: pTerm, path: "src/lib.rs:25", onQuickLook: {})
        XCTAssertNotNil(plainMenu.items.first { $0.title == "Open in Editor Split" })

        var dispatched: [(PaneKey, String, String)] = []
        AgentMacFileMenuBuilder.editorInputDispatcher = { pane, esc, cmd in
            dispatched.append((pane, esc, cmd))
        }
        AgentMacFileMenuBuilder.openInEditorSplit(editorPane: pNvim, path: "+!id%#|<>a.rs", line: 3)
        XCTAssertEqual(dispatched.count, 1)
        XCTAssertEqual(dispatched[0].2, ":e +3 \\+\\!id\\%\\#\\|\\<\\>a.rs\r")

        // Non-positive line numbers and control/format scalars are rejected.
        AgentMacFileMenuBuilder.openInEditorSplit(editorPane: pNvim, path: "src/ok.rs", line: 0)
        AgentMacFileMenuBuilder.openInEditorSplit(editorPane: pNvim, path: "src/ok.rs", line: -1)
        AgentMacFileMenuBuilder.openInEditorSplit(editorPane: pNvim, path: "src/\u{202E}evil.rs", line: 1)
        XCTAssertEqual(dispatched.count, 1)
    }

    func testOpenInNeovimSplitFallbackLifecycleGuardsRemoteMenuAndHiddenTabFloatingPreservation() throws {
        try requireMetal()
        let pSource = PaneKey.local(801)
        let pNvim = PaneKey.local(802)
        manager.panes[pSource] = makePaneInfo(id: 801, foreground: "zsh", cwd: "/work/repo")
        manager.panes[pNvim] = makePaneInfo(id: 802, foreground: "thurm-nvim", programId: "thurm-nvim", cwd: "/work/repo")

        manager.isHostConnectedForTesting = { _ in true }
        var openCompletions: [@MainActor (Any?) -> Void] = []
        manager.nvimOpenRequesterForTesting = { _, _, _, _, _, completion in
            openCompletions.append(completion)
        }
        var spawnCalls = 0
        manager.nvimSpawnHandlerForTesting = { _, _, _, _ in
            spawnCalls += 1
        }
        manager.bundledThurmNvimPathForTesting = { "/Applications/Thurm.app/Contents/Helpers/thurm-nvim" }

        // 1. Closed origin window suppresses NvimOpen async fallback (even when mode == .tab).
        let tab1 = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pSource), second: .leaf(pNvim)),
            focused: pSource,
            zoomed: nil
        )
        let wc1 = manager.makeController(tabs: [tab1], selectedIndex: 0, frame: nil)
        manager.openInNeovimSplit(path: "src/main.rs", line: 1, relativeTo: "/work/repo", pane: pSource, mode: .tab) { _ in }
        let completion1 = try XCTUnwrap(openCompletions.first)
        openCompletions.removeAll()
        wc1.closingWithoutConfirmation = true
        wc1.window?.close()
        completion1(["error": "failed"])
        XCTAssertEqual(spawnCalls, 0, "closed origin window must suppress NvimOpen fallback spawn")

        // 2. Terminating app and closed origin pane (mode == nil) suppress NvimOpen async fallback.
        let tab2 = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pSource), second: .leaf(pNvim)),
            focused: pSource,
            zoomed: nil
        )
        let wc2 = manager.makeController(tabs: [tab2], selectedIndex: 0, frame: nil)
        defer { wc2.closingWithoutConfirmation = true; wc2.window?.close() }
        manager.openInNeovimSplit(path: "src/main.rs", line: 2, relativeTo: "/work/repo", pane: pSource, mode: nil) { _ in }
        let completion2 = try XCTUnwrap(openCompletions.first)
        openCompletions.removeAll()
        manager.isTerminating = true
        completion2(["error": "failed"])
        manager.isTerminating = false
        XCTAssertEqual(spawnCalls, 0, "terminating manager must suppress NvimOpen fallback spawn")

        manager.openInNeovimSplit(path: "src/main.rs", line: 3, relativeTo: "/work/repo", pane: pSource, mode: nil) { _ in }
        let completion3 = try XCTUnwrap(openCompletions.first)
        openCompletions.removeAll()
        _ = tab2.content.remove(pane: pSource)
        completion3(["error": "failed"])
        XCTAssertEqual(spawnCalls, 0, "closed origin pane with mode == nil must suppress NvimOpen fallback spawn")

        // 3. Disconnected remote host omits "Open in Neovim Split" even when activeThurmNvimPane exists.
        let rTerm = PaneKey("offline-dev", 901)
        let rNvim = PaneKey("offline-dev", 902)
        manager.panes[rTerm] = makePaneInfo(host: "offline-dev", id: 901, foreground: "zsh", cwd: "/srv/repo")
        manager.panes[rNvim] = makePaneInfo(host: "offline-dev", id: 902, foreground: "thurm-nvim", programId: "thurm-nvim", cwd: "/srv/repo")
        let remoteTab = TabItem(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(rTerm), second: .leaf(rNvim)),
            focused: rTerm,
            zoomed: nil
        )
        let wcRemote = manager.makeController(tabs: [remoteTab], selectedIndex: 0, frame: nil)
        defer { wcRemote.closingWithoutConfirmation = true; wcRemote.window?.close() }
        manager.isHostConnectedForTesting = { $0 != "offline-dev" }
        let offlineAgentMenu = AgentMacFileMenuBuilder.buildMenu(pane: rTerm, path: "src/lib.rs:5", onQuickLook: {})
        XCTAssertNil(offlineAgentMenu.items.first { $0.title == "Open in Neovim Split" })

        // 4. moveHiddenTabPaneToNewTab on a browser+pane hidden tab preserves floating panes.
        let pTiled = PaneKey.local(951)
        let pFloat = PaneKey.local(952)
        manager.panes[pTiled] = makePaneInfo(id: 951)
        manager.panes[pFloat] = makePaneInfo(id: 952)
        let browserSpec = BrowserSurfaceSpec(id: "b1", url: "https://example.com")
        let ws = Workspace(id: 77, name: "HiddenBrowser")
        ws.hiddenTabs = [
            TabLayout(
                title: nil,
                root: .split(dir: .right, ratio: 0.5, first: .pane(pTiled), second: .browser(browserSpec)),
                focused: pTiled.id,
                zoomed: nil,
                floating: [FloatingPane(pane: pFloat, frame: [0.1, 0.1, 0.4, 0.4])]
            )
        ]
        manager.workspaces = [ws]
        manager.coreDidReceiveEvent(
            "Ui",
            payload: ["MoveToNewTab": ["pane": NSNumber(value: 951), "background": true]],
            host: localHost
        )
        XCTAssertEqual(ws.hiddenTabs.count, 2)
        XCTAssertEqual(ws.hiddenTabs[0].root, .browser(browserSpec))
        XCTAssertEqual(ws.hiddenTabs[0].floating?.map(\.pane), [pFloat])
        XCTAssertEqual(ws.hiddenTabs[1].panes, [pTiled])
    }
}
