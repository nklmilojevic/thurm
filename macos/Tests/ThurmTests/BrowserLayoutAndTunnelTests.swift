import AppKit
import Metal
import XCTest
@testable import Thurm

@MainActor
final class BrowserLayoutAndTunnelTests: XCTestCase {
    private func pane(_ id: UInt64, host: HostId = localHost) -> PaneKey { PaneKey(host, id) }

    private func requireMetal() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        _ = try XCTUnwrap(MetalContext.shared, "Metal pipeline initialization failed")
    }

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        BrowserManager.shared.resetAllForTesting()
    }

    override func tearDown() async throws {
        BrowserManager.shared.resetAllForTesting()
        try await super.tearDown()
    }

    // MARK: - 1. Models.swift JSON Round-Trip, Backward Compatibility & Sanitization

    func testModelsJSONRoundTripAndBackwardCompatibility() throws {
        let spec = BrowserSurfaceSpec(
            id: "preview-1",
            url: "http://localhost:5173/app",
            title: "Vite App",
            host: "devbox",
            pane: 42,
            hideAddressBar: true
        )
        let floating = FloatingBrowser(
            id: "float-b1",
            url: "http://127.0.0.1:3000/docs",
            title: "Docs",
            host: nil,
            pane: 7,
            hideAddressBar: true,
            frame: [0.15, 0.2, 0.5, 0.5],
            zoomed: false,
            minimized: true,
            chip: [0.25, 0.75]
        )
        let tab = TabLayout(
            title: "Dev",
            root: .split(dir: .right, ratio: 0.4, first: .pane(pane(7)), second: .browser(spec)),
            focused: 7,
            zoomed: nil,
            floatingBrowsers: [floating],
            focusedBrowser: "float-b1",
            zoomedBrowser: nil
        )
        let layout = Layout(
            windows: [WindowLayout(frame: [0, 0, 1200, 800], tabs: [tab], selectedTab: 0, fullscreen: false)],
            workspaces: [WorkspaceLayout(id: 1, name: "Work", lastActive: 100, tabs: [tab], selectedTab: 0)],
            quick: nil
        )

        let json = try XCTUnwrap(layout.jsonString())
        let decoded = try XCTUnwrap(Layout.from(json: json))
        XCTAssertEqual(decoded, layout)
        XCTAssertEqual(decoded.windows[0].tabs[0].allBrowsers, [spec, floating.spec])
        XCTAssertEqual(decoded.windows[0].tabs[0].browserIDs, ["preview-1", "float-b1"])
        XCTAssertEqual(decoded.windows[0].tabs[0].focusedSurface, .browser("float-b1"))

        // Backward compatibility: older JSON without browser fields decodes cleanly; plain tab omits browser keys.
        let legacyJSON = """
        {"windows":[{"frame":[0,0,800,600],"tabs":[{"root":{"type":"pane","id":1},"focused":1,"zoomed":null}],"selected_tab":0,"fullscreen":false}]}
        """
        let legacy = try XCTUnwrap(Layout.from(json: legacyJSON))
        XCTAssertNil(legacy.windows[0].tabs[0].floatingBrowsers)
        XCTAssertNil(legacy.windows[0].tabs[0].focusedBrowser)
        XCTAssertNil(legacy.windows[0].tabs[0].zoomedBrowser)
        let reencoded = try XCTUnwrap(legacy.jsonString())
        XCTAssertFalse(reencoded.contains("floating_browsers"))
        XCTAssertFalse(reencoded.contains("focused_browser"))
        XCTAssertFalse(reencoded.contains("zoomed_browser"))

        // Legacy browser node without hide_address_bar decodes to false and omits the key when re-encoded.
        let legacyBrowserJSON = """
        {"windows":[{"frame":[0,0,800,600],"tabs":[{"root":{"type":"browser","id":"b-old","url":"https://example.com"},"focused":0,"zoomed":null}],"selected_tab":0,"fullscreen":false}]}
        """
        let legacyBrowser = try XCTUnwrap(Layout.from(json: legacyBrowserJSON))
        XCTAssertEqual(legacyBrowser.windows[0].tabs[0].allBrowsers.first?.hideAddressBar, false)
        let legacyBrowserReencoded = try XCTUnwrap(legacyBrowser.jsonString())
        XCTAssertFalse(legacyBrowserReencoded.contains("hide_address_bar"))
    }

    func testLayoutSanitizeBrowsersStripsUnsafeURLsAndBadIDs() throws {
        let badSplit = TabLayout(
            title: nil,
            root: .split(
                dir: .right,
                ratio: 0.5,
                first: .browser(BrowserSurfaceSpec(id: "bad_js", url: "javascript:alert(1)")),
                second: .browser(BrowserSurfaceSpec(id: "good-1", url: "HTTPS://example.com/ok"))
            ),
            focused: 0,
            zoomed: nil,
            floatingBrowsers: [
                FloatingBrowser(id: "bad/id", url: "http://localhost:3000", frame: [0.1, 0.1, 0.4, 0.4]),
                FloatingBrowser(id: "bad-file", url: "file:///etc/passwd", frame: [0.1, 0.1, 0.4, 0.4]),
                FloatingBrowser(id: "good-float", url: "http://localhost:3000/", frame: [0.2, 0.2, 0.4, 0.4]),
            ],
            focusedBrowser: "bad_js",
            zoomedBrowser: "bad_js"
        )
        var layout = Layout(windows: [WindowLayout(frame: nil, tabs: [badSplit], selectedTab: 0, fullscreen: false)])
        layout.sanitizeBrowsers()

        XCTAssertEqual(layout.windows.count, 1)
        let sanitizedTab = layout.windows[0].tabs[0]
        XCTAssertEqual(sanitizedTab.root, .browser(BrowserSurfaceSpec(id: "good-1", url: "https://example.com/ok")))
        XCTAssertEqual(sanitizedTab.floatingBrowsers?.map(\.id), ["good-float"])
        XCTAssertNil(sanitizedTab.focusedBrowser)
        XCTAssertNil(sanitizedTab.zoomedBrowser)

        // A tab whose only browser has an unsafe URL is dropped cleanly.
        let onlyBad = TabLayout(
            title: nil,
            root: .browser(BrowserSurfaceSpec(id: "x", url: "data:text/html,evil")),
            focused: 0,
            zoomed: nil
        )
        var dropped = Layout(windows: [WindowLayout(frame: nil, tabs: [onlyBad], selectedTab: 0, fullscreen: false)])
        dropped.sanitizeBrowsers()
        XCTAssertTrue(dropped.windows.isEmpty)
    }

    // MARK: - 2. retainTabs Browser-Only Tab Preservation & Promotion

    func testRetainTabsPreservesBrowserOnlyTabsAndPromotesFloatingBrowser() {
        let tiledBrowser = BrowserSurfaceSpec(id: "b-tiled", url: "http://localhost:5173/")
        let floatBrowser = FloatingBrowser(
            id: "b-float",
            url: "http://localhost:8080/",
            frame: [0.1, 0.1, 0.5, 0.5],
            minimized: true
        )

        // Browser-only tab (zero panes) must survive retainTabs even when keep returns false for all panes!
        let browserOnlyTab = TabLayout(
            title: "Docs",
            root: .browser(tiledBrowser),
            focused: 0,
            zoomed: nil,
            floatingBrowsers: [floatBrowser],
            floatingHidden: true,
            focusedBrowser: "b-float",
            zoomedBrowser: "b-tiled"
        )
        let keptBrowserOnly = retainTabs([browserOnlyTab]) { _ in false }
        XCTAssertEqual(keptBrowserOnly.count, 1)
        XCTAssertEqual(keptBrowserOnly[0].root, .browser(tiledBrowser))
        XCTAssertEqual(keptBrowserOnly[0].focused, 0)
        XCTAssertEqual(keptBrowserOnly[0].focusedBrowser, "b-float")
        XCTAssertEqual(keptBrowserOnly[0].zoomedBrowser, "b-tiled")
        XCTAssertEqual(keptBrowserOnly[0].floatingHidden, true)

        // Pane root drops -> floating browser promotes to root when no floating pane exists.
        let mixedWithFloatingBrowser = TabLayout(
            title: nil,
            root: .pane(pane(1)),
            focused: 1,
            zoomed: 1,
            floatingBrowsers: [floatBrowser],
            floatingHidden: true,
            focusedBrowser: "b-float"
        )
        let promoted = retainTabs([mixedWithFloatingBrowser]) { $0 != pane(1) }
        XCTAssertEqual(promoted.count, 1)
        XCTAssertEqual(promoted[0].root, .browser(floatBrowser.spec))
        XCTAssertEqual(promoted[0].focused, 0)
        XCTAssertNil(promoted[0].zoomed)
        XCTAssertNil(promoted[0].floatingBrowsers)
        XCTAssertNil(promoted[0].floatingHidden)
        XCTAssertEqual(promoted[0].focusedBrowser, "b-float")

        // Stale focusedBrowser / zoomedBrowser cleared when browser is filtered out.
        let pruned = retainTabs([browserOnlyTab], retainingBrowsers: { $0 == "b-tiled" }) { _ in true }
        XCTAssertEqual(pruned.count, 1)
        XCTAssertNil(pruned[0].floatingBrowsers)
        XCTAssertNil(pruned[0].focusedBrowser)
        XCTAssertNil(pruned[0].floatingHidden)
        XCTAssertEqual(pruned[0].zoomedBrowser, "b-tiled")
    }

    // MARK: - 3. SplitNode Operations with Browser Leaves & SurfaceKey

    func testSplitNodeOperationsWithBrowserLeaves() {
        let p1 = pane(1)
        let b1 = BrowserSurfaceSpec(id: "b1", url: "http://localhost:5173/")
        let b2 = BrowserSurfaceSpec(id: "b2", url: "https://example.com/")

        var tree: SplitNode = .leaf(p1)
        tree = tree.insertingSurface(.browser(b1), at: .pane(p1), direction: .right, share: 0.5)
        tree = tree.insertingSurface(.browser(b2), at: .browser("b1"), direction: .down, share: 0.5)

        XCTAssertEqual(tree.panes, [p1])
        XCTAssertEqual(tree.browsers, [b1, b2])
        XCTAssertEqual(tree.surfaces, [.pane(p1), .browser("b1"), .browser("b2")])
        XCTAssertTrue(tree.containsBrowser("b1"))
        XCTAssertTrue(tree.containsSurface(.browser("b2")))

        // Equalize weights across mixed pane + browser leaves.
        let eq = tree.equalized()
        let area = CGRect(x: 0, y: 0, width: 1000, height: 600)
        let frames = Dictionary(eq.surfaceFrames(in: area, gap: 0), uniquingKeysWith: { a, _ in a })
        XCTAssertEqual(frames[.pane(p1)]?.width ?? 0, 500, accuracy: 1)
        XCTAssertEqual(frames[.browser("b1")]?.height ?? 0, 300, accuracy: 1)
        XCTAssertEqual(frames[.browser("b2")]?.height ?? 0, 300, accuracy: 1)

        // Swap surfaces between pane and browser leaf.
        let swapped = eq.swappingSurfaces(.pane(p1), .browser("b2"))
        XCTAssertEqual(swapped.surfaces, [.browser("b2"), .browser("b1"), .pane(p1)])

        // Resize along axis containing browser leaf.
        let (resized, didResize) = eq.resizingSurface(.browser("b1"), axis: .horizontal, delta: 0.1)
        XCTAssertTrue(didResize)
        let resizedFrames = Dictionary(resized.surfaceFrames(in: area, gap: 0), uniquingKeysWith: { a, _ in a })
        XCTAssertGreaterThan(resizedFrames[.pane(p1)]?.width ?? 0, 500)

        // Remove browser leaf -> tree collapses cleanly.
        let afterRemove = eq.removingSurface(.browser("b1"))?.removingSurface(.pane(p1))
        XCTAssertEqual(afterRemove?.surfaces, [.browser("b2")])
        XCTAssertNil(afterRemove?.removingSurface(.browser("b2")))

        // LayoutNode <-> SplitNode round-trip preserves browser specs.
        let roundTripped = SplitNode(layout: eq.layoutNode)
        XCTAssertEqual(roundTripped.layoutNode, eq.layoutNode)
    }

    // MARK: - 4. FloatingBrowser Minimize, Restore & Chip Geometry

    func testFloatingBrowserMinimizeRestoreAndChipGeometry() throws {
        try requireMetal()

        let b1 = BrowserSurfaceSpec(id: "preview-card", url: "http://localhost:5173/app", title: "Preview", host: "devbox")
        let b2 = BrowserSurfaceSpec(id: "docs-card", url: "https://example.com/docs", title: "Docs")
        let floatB1 = FloatingBrowser(
            id: b1.id,
            url: b1.url,
            title: b1.title,
            host: b1.host,
            frame: [0.2, 0.2, 0.5, 0.5],
            minimized: true,
            chip: [0.25, 0.5]
        )
        let floatB2 = FloatingBrowser(
            id: b2.id,
            url: b2.url,
            title: b2.title,
            frame: [0.3, 0.3, 0.4, 0.4],
            minimized: true
        )

        // FloatingCard(FloatingBrowser) round-trip
        let card = FloatingCard(floatB1)
        XCTAssertEqual(card.surfaceKey, .browser(b1.id))
        XCTAssertEqual(card.savedBrowser, floatB1)
        XCTAssertNil(card.savedPane)

        // MinimizedCardChip title formatting for local & remote browser surfaces
        XCTAssertEqual(MinimizedCardChip.title(for: .browser(b1.id)), "Browser")
        _ = BrowserManager.shared.ensureController(for: b1)
        XCTAssertEqual(MinimizedCardChip.title(for: .browser(b1.id)), "devbox · Preview")
        _ = BrowserManager.shared.ensureController(for: b2)
        XCTAssertEqual(MinimizedCardChip.title(for: .browser(b2.id)), "Docs")

        // TabContentView hosting browser-only root + floating minimized browsers (row chip + placed chip)
        let rootBrowser = BrowserSurfaceSpec(id: "root-browser", url: "http://localhost:3000", title: "Root")
        let content = TabContentView(
            root: .browser(rootBrowser),
            focused: pane(0),
            zoomed: nil,
            floating: [],
            floatingBrowsers: [floatB1, floatB2],
            focusedBrowser: "root-browser"
        )
        defer { content.detachAll() }
        content.frame = CGRect(x: 0, y: 0, width: 1000, height: 600)
        content.layoutPanes()

        XCTAssertEqual(content.focusedSurface, .browser("root-browser"))
        XCTAssertTrue(content.isMinimizedSurface(.browser(b1.id)))
        XCTAssertTrue(content.isMinimizedSurface(.browser(b2.id)))
        XCTAssertEqual(content.minimizedBar.surfaces, [.browser(b2.id)])
        XCTAssertFalse(content.minimizedBar.isHidden)

        // Placed chip geometry stays within paneArea
        let placedChip = try XCTUnwrap(content.placedSurfaceChips[.browser(b1.id)])
        XCTAssertEqual(placedChip.frame.minX, content.paneArea.minX + 0.25 * content.paneArea.width, accuracy: 1)
        XCTAssertEqual(placedChip.frame.minY, content.paneArea.minY + 0.5 * content.paneArea.height, accuracy: 1)
        XCTAssertTrue(content.paneArea.contains(placedChip.frame))

        // Restoring b1 via focusSurface un-minimizes it, clears its placed chip, and focuses it
        content.focusSurface(.browser(b1.id))
        content.layoutPanes()
        XCTAssertFalse(content.isMinimizedSurface(.browser(b1.id)))
        XCTAssertEqual(content.focusedSurface, .browser(b1.id))
        XCTAssertNil(content.placedSurfaceChips[.browser(b1.id)])
        XCTAssertEqual(content.minimizedBar.surfaces, [.browser(b2.id)])

        // Re-minimizing b1 returns focus to root-browser and restores chip to bar
        content.setMinimizedSurface(.browser(b1.id), true)
        content.layoutPanes()
        XCTAssertTrue(content.isMinimizedSurface(.browser(b1.id)))
        XCTAssertEqual(content.focusedSurface, .browser("root-browser"))
        XCTAssertEqual(Set(content.minimizedBar.surfaces), [.browser(b2.id)])

        // Removing root-browser promotes a floating browser cleanly without crashing on empty panes
        XCTAssertFalse(content.removeSurface(.browser("root-browser"), teardownBrowser: true))
        XCTAssertFalse(content.isEmpty)
        XCTAssertEqual(content.browserIds.count, 2)
    }

    // MARK: - 5. BrowserForwardLease Refcounting, Release on Navigate, Reconcile & URL Mapping

    func testBrowserForwardLeaseRefcountingReconcileAndLogicalHostMapping() throws {
        var lease = BrowserForwardLease()

        let fwd5173 = ForwardInfo(json: [
            "id": 101, "host": "devbox", "remote_port": 5173, "local_port": 54001, "url": "http://localhost:54001/",
        ])!
        let fwd8080 = ForwardInfo(json: [
            "id": 102, "host": "devbox", "remote_port": 8080, "local_port": 54002, "url": "http://localhost:54002/",
        ])!
        let preExisting = ForwardInfo(json: [
            "id": 103, "host": "devbox", "remote_port": 9000, "local_port": 54003, "url": "http://localhost:54003/",
        ])!

        // Two surfaces share fwd5173 (created by browser).
        XCTAssertEqual(lease.acquire(surfaceID: "s1", forward: fwd5173, createdByBrowser: true, logicalHost: "127.0.0.1"), [])
        XCTAssertEqual(lease.acquire(surfaceID: "s2", forward: fwd5173, createdByBrowser: false, logicalHost: "[::1]"), [])
        XCTAssertEqual(lease.record(for: 101)?.refCount, 2)
        XCTAssertEqual(lease.record(for: 101)?.createdByBrowser, true)

        // Releasing s1 leaves refCount == 1 -> must NOT close fwd 101.
        XCTAssertNil(lease.release(surfaceID: "s1"))
        XCTAssertEqual(lease.record(for: 101)?.refCount, 1)

        // s2 navigates to fwd8080 -> releasing s2 drops fwd 101 refCount to 0 -> returns 101 to close!
        let closedOnNavigate = lease.acquire(surfaceID: "s2", forward: fwd8080, createdByBrowser: true, logicalHost: "app.localhost")
        XCTAssertEqual(closedOnNavigate, [101])
        XCTAssertNil(lease.record(for: 101))
        XCTAssertEqual(lease.lease(for: "s2")?.forwardId, 102)

        // Pre-existing forward (createdByBrowser == false) is NEVER closed when released.
        XCTAssertEqual(lease.acquire(surfaceID: "s3", forward: preExisting, createdByBrowser: false, logicalHost: "localhost"), [])
        XCTAssertNil(lease.release(surfaceID: "s3"))
        XCTAssertNil(lease.record(for: 103))

        // reconcile drops vanished or port-moved forwards, keeps matching live forwards.
        let moved8080 = ForwardInfo(json: [
            "id": 102, "host": "devbox", "remote_port": 8080, "local_port": 59999, "url": "http://localhost:59999/",
        ])!
        XCTAssertEqual(lease.reconcile(activeForwards: [moved8080]), ["s2"])
        XCTAssertNil(lease.lease(for: "s2"))

        // BrowserManager lease integration + closeForward callback
        let mgr = BrowserManager.shared
        let savedClose = mgr.closeForward
        defer { mgr.closeForward = savedClose }
        var closedIDs: [UInt64] = []
        mgr.closeForward = { fid in closedIDs.append(fid) }

        let spec = BrowserSurfaceSpec(id: "tunnel-s", url: "http://127.0.0.1:5173/app", host: "devbox")
        let ctrl = mgr.ensureController(for: spec)
        mgr.acquireForwardLease(surfaceID: spec.id, forward: fwd5173, createdByBrowser: true, logicalHost: "127.0.0.1")
        XCTAssertEqual(mgr.forwardLease.lease(for: spec.id)?.forwardId, 101)
        mgr.releaseForwardLease(surfaceID: spec.id)
        XCTAssertEqual(closedIDs, [101])
        ctrl.teardown()

        // logicalHost-preserving URL mapping (IPv4 127.0.0.1, IPv6 [::1], subdomain app.localhost, localhost)
        for (logicalHost, remotePort, localPort) in [
            ("127.0.0.1", 5173, 54001),
            ("[::1]", 3000, 54002),
            ("app.localhost", 8080, 54003),
            ("localhost", 80, 54004),
        ] {
            let portSuffix = (remotePort == 80) ? "" : ":\(remotePort)"
            let logical = try XCTUnwrap(URL(string: "http://\(logicalHost)\(portSuffix)/dash?tab=1#sec"))
            let forwarded = try XCTUnwrap(BrowserForwardLease.logicalToForwardedURL(logical, localPort: localPort))
            XCTAssertEqual(forwarded.absoluteString, "http://localhost:\(localPort)/dash?tab=1#sec")

            let restored = try XCTUnwrap(BrowserForwardLease.forwardedToLogicalURL(
                forwarded,
                logicalHost: logicalHost,
                remotePort: remotePort,
                localPort: localPort
            ))
            XCTAssertEqual(restored.absoluteString, logical.absoluteString)
        }
    }

    // MARK: - 6. BrowserRingBuffer FIFO Bounds

    func testBrowserRingBufferFIFOBoundsAndClear() {
        var ring = BrowserRingBuffer<Int>(capacity: 3)
        XCTAssertTrue(ring.isEmpty)
        for i in 1...5 {
            ring.append(i)
        }
        XCTAssertEqual(ring.count, 3)
        XCTAssertEqual(ring.snapshot(), [3, 4, 5])
        XCTAssertEqual(ring.snapshot(limit: 2), [4, 5])
        XCTAssertEqual(ring.snapshot(limit: 0), [])
        XCTAssertEqual(ring.snapshot(limit: 10), [3, 4, 5])
        ring.clear()
        XCTAssertTrue(ring.isEmpty)
        XCTAssertEqual(ring.snapshot(), [])
    }

    // MARK: - 7. placedSurfaceChips Restack/Refresh/ApplyConfig, Workspace Browser Pruning & Mid-Flight Forward Cleanup

    func testPlacedSurfaceChipsRestackRefreshHeadersAndApplyConfig() throws {
        try requireMetal()

        let bSpec = BrowserSurfaceSpec(id: "chip-b", url: "http://localhost:5173/", title: nil)
        _ = BrowserManager.shared.ensureController(for: bSpec)
        let floatingBrowser = FloatingBrowser(
            id: bSpec.id,
            url: bSpec.url,
            title: bSpec.title,
            frame: [0.2, 0.2, 0.5, 0.5],
            minimized: true,
            chip: [0.25, 0.5]
        )

        let content = TabContentView(
            root: .leaf(pane(1)),
            focused: pane(1),
            zoomed: nil,
            floating: [],
            floatingBrowsers: [floatingBrowser]
        )
        defer { content.detachAll() }
        content.frame = CGRect(x: 0, y: 0, width: 1000, height: 600)
        content.layoutPanes()

        let chip = try XCTUnwrap(content.placedSurfaceChips[.browser(bSpec.id)])
        let barIdx = try XCTUnwrap(content.subviews.firstIndex(of: content.minimizedBar))
        let chipIdx = try XCTUnwrap(content.subviews.firstIndex(of: chip))
        XCTAssertGreaterThan(chipIdx, barIdx, "placedSurfaceChips must restack above minimizedBar")
        XCTAssertEqual(chip.accessibilityLabel(), "Restore localhost")

        BrowserManager.shared.updateSpec(id: bSpec.id) { $0.title = "Updated Chip" }
        content.refreshHeaders()
        XCTAssertEqual(chip.accessibilityLabel(), "Restore Updated Chip")

        BrowserManager.shared.updateSpec(id: bSpec.id) { $0.title = "Config Chip" }
        content.applyConfig()
        XCTAssertEqual(chip.accessibilityLabel(), "Restore Config Chip")
    }

    func testWorkspaceInvalidateCachedTabsAndDeinitPruneClosedBrowsers() throws {
        try requireMetal()

        let mgr = BrowserManager.shared
        let savedWorkspaces = SessionManager.shared.workspaces
        let savedOnClose = mgr.onCloseSurface
        defer {
            SessionManager.shared.workspaces = savedWorkspaces
            mgr.onCloseSurface = savedOnClose
            mgr.resetAllForTesting()
        }

        var closedSurfaceIDs: [String] = []
        mgr.onCloseSurface = { closedSurfaceIDs.append($0) }

        // Case A: Workspace.invalidateCachedTabs() prunes orphaned browser controller & spec.
        let specA = BrowserSurfaceSpec(id: "ws-b1", url: "http://localhost:5173/", host: "devbox")
        let ctrlA = mgr.ensureController(for: specA)

        let contentA = TabContentView(root: .browser(specA), focused: pane(0), zoomed: nil, focusedBrowser: specA.id)
        let tabA = TabItem(content: contentA)
        let wsA = Workspace(id: 901, name: "WS-A")
        SessionManager.shared.workspaces = [wsA]
        wsA.parkTabs([tabA], selected: 0)
        XCTAssertNotNil(mgr.controllers[specA.id])
        XCTAssertFalse(ctrlA.isClosed)

        wsA.hiddenTabs = [] // triggers didSet -> invalidateCachedTabs()
        XCTAssertNil(mgr.controllers[specA.id])
        XCTAssertNil(mgr.specs[specA.id])
        XCTAssertTrue(ctrlA.isClosed)
        XCTAssertEqual(closedSurfaceIDs, [specA.id])
        SessionManager.shared.workspaces = []

        // Case B: Workspace.deinit prunes parked browser controllers when dropped.
        let specB = BrowserSurfaceSpec(id: "ws-b2", url: "http://localhost:8080/", host: "devbox")
        let ctrlB = mgr.ensureController(for: specB)

        do {
            let contentB = TabContentView(root: .browser(specB), focused: pane(0), zoomed: nil, focusedBrowser: specB.id)
            let tabB = TabItem(content: contentB)
            let wsB = Workspace(id: 902, name: "WS-B")
            wsB.parkTabs([tabB], selected: 0)
            XCTAssertNotNil(mgr.controllers[specB.id])
        }
        // Pump main queue for deinit's async pruneClosedBrowsers call.
        let deadline = Date().addingTimeInterval(2)
        while mgr.controllers[specB.id] != nil, Date() < deadline {
            RunLoop.main.run(until: Date().addingTimeInterval(0.02))
        }
        XCTAssertNil(mgr.controllers[specB.id])
        XCTAssertNil(mgr.specs[specB.id])
        XCTAssertTrue(ctrlB.isClosed)
        XCTAssertEqual(closedSurfaceIDs, [specA.id, specB.id])
    }

    func testSupersededOrClosedMidFlightForwardOpenDoesNotLeakOrOverwrite() {
        let mgr = BrowserManager.shared
        let savedClose = mgr.closeForward
        defer { mgr.closeForward = savedClose }
        var closedForwards: [UInt64] = []
        mgr.closeForward = { closedForwards.append($0) }

        let spec1 = BrowserSurfaceSpec(id: "flight-1", url: "http://localhost:5173/", host: "devbox")
        let ctrl1 = mgr.ensureController(for: spec1)
        let spec2 = BrowserSurfaceSpec(id: "flight-2", url: "http://localhost:5174/", host: "devbox")
        let ctrl2 = mgr.ensureController(for: spec2)

        // Hold forwardCloses so both forward_open tasks block mid-flight off main thread.
        Extensions.shared.forwardCloses.begin("devbox")
        ctrl1.load(logicalURL: "http://localhost:5173/", host: "devbox")
        ctrl2.load(logicalURL: "http://localhost:5174/", host: "devbox")

        // Supersede ctrl1 by navigating to a public URL, and close ctrl2 mid-flight.
        ctrl1.load(logicalURL: "https://example.com/clean", host: localHost)
        mgr.closeSurface(id: spec2.id)

        // Release mid-flight forward_open tasks and drain main queue.
        Extensions.shared.forwardCloses.end("devbox")
        RunLoop.main.run(until: Date().addingTimeInterval(0.25))

        XCTAssertNil(ctrl1.tunnelErrorMessage, "superseded forward_open must not overwrite current navigation")
        XCTAssertNil(ctrl1.activeForward)
        XCTAssertEqual(ctrl1.logicalURLString, "https://example.com/clean")
        XCTAssertTrue(ctrl2.isClosed)
        XCTAssertNil(ctrl2.activeForward)
        ctrl1.teardown()
    }

    // MARK: - 8. Regression Tests for Browser Card Identity, Palette Order & Pick Target

    func testFloatingBrowserHasNoPaneZeroIdentityAndUndoCaptureSkipsIt() throws {
        try requireMetal()

        let b1 = BrowserSurfaceSpec(id: "float-only", url: "http://localhost:5173/", title: "Preview")
        let fb = FloatingBrowser(id: b1.id, url: b1.url, title: b1.title, frame: [0.1, 0.1, 0.5, 0.5])
        let card = FloatingCard(fb)
        XCTAssertNil(card.pane)
        XCTAssertNil(card.saved)
        XCTAssertNil(card.savedPane)

        let chip = MinimizedCardChip(surface: .browser(b1.id))
        XCTAssertNil(chip.pane)
        let header = PaneHeader(surface: .browser(b1.id))
        XCTAssertNil(header.pane)

        let content = TabContentView(
            root: .leaf(pane(1)),
            focused: pane(1),
            zoomed: nil,
            floating: [],
            floatingBrowsers: [fb]
        )
        defer { content.detachAll() }

        let captured = UndoPanePlacement.capture(pane: pane(0), in: content)
        XCTAssertFalse(captured.wasFloating)
        XCTAssertNil(captured.floatingCard)
    }

    func testCommandPaletteAndWindowPickTargetUseDeterministicBrowserOrder() throws {
        try requireMetal()

        let b1 = BrowserSurfaceSpec(id: "browser-a", url: "http://localhost:5173/", title: "Alpha")
        let b2 = BrowserSurfaceSpec(id: "browser-b", url: "http://localhost:8080/", title: "Beta")
        let root: SplitNode = .split(
            axis: .horizontal,
            ratio: 0.5,
            first: .leaf(pane(1)),
            second: .split(axis: .vertical, ratio: 0.5, first: .browser(b1), second: .browser(b2))
        )
        let content = TabContentView(root: root, focused: pane(1), zoomed: nil)
        let tab = TabItem(content: content)
        let wc = TerminalWindowController(tabs: [tab], selectedIndex: 0, contentSize: NSSize(width: 900, height: 600))
        defer {
            wc.closingWithoutConfirmation = true
            wc.window?.close()
        }

        // Pane 1 is focused: palette exposes deterministic browserIds order with distinguishing labels,
        // and WindowController pickTargetBrowser deterministically chooses first browser in browserIds.
        let unfocusedItems = SessionManager.browserPaletteItems(in: content)
        XCTAssertEqual(
            unfocusedItems.map(\.title),
            [
                "Browser (browser-a): Reload",
                "Browser (browser-a): Hard Reload",
                "Browser (browser-a): Focus Address Bar",
                "Browser (browser-a): Hide Address Bar",
                "Browser (browser-a): Toggle Console & Network",
                "Browser (browser-a): Close Preview",
                "Browser (browser-b): Reload",
                "Browser (browser-b): Hard Reload",
                "Browser (browser-b): Focus Address Bar",
                "Browser (browser-b): Hide Address Bar",
                "Browser (browser-b): Toggle Console & Network",
                "Browser (browser-b): Close Preview",
            ]
        )
        XCTAssertTrue(wc.pickTargetBrowser?.surfaceID == "browser-a")

        let pickMenuItem = NSMenuItem(title: "Pick Browser Element", action: #selector(TerminalWindowController.pickBrowserElement(_:)), keyEquivalent: "")
        XCTAssertTrue(wc.validateMenuItem(pickMenuItem))
        XCTAssertEqual(pickMenuItem.title, "Pick Browser Element")

        wc.pickBrowserElement(nil)
        XCTAssertEqual(content.browserControllers["browser-a"]?.isPickingElement, true)
        XCTAssertEqual(content.browserControllers["browser-b"]?.isPickingElement, false)
        XCTAssertTrue(wc.validateMenuItem(pickMenuItem))
        XCTAssertEqual(pickMenuItem.title, "Stop Picking Element")
        wc.pickBrowserElement(nil)
        XCTAssertEqual(content.browserControllers["browser-a"]?.isPickingElement, false)

        let addrBarMenuItem = NSMenuItem(title: "Hide Browser Address Bar", action: #selector(TerminalWindowController.toggleBrowserAddressBar(_:)), keyEquivalent: "")
        XCTAssertTrue(wc.validateMenuItem(addrBarMenuItem))
        XCTAssertEqual(addrBarMenuItem.title, "Hide Browser Address Bar")

        wc.toggleBrowserAddressBar(nil)
        XCTAssertEqual(content.browserControllers["browser-a"]?.isAddressBarHidden, true)
        XCTAssertEqual(content.browserControllers["browser-b"]?.isAddressBarHidden, false)
        XCTAssertTrue(wc.validateMenuItem(addrBarMenuItem))
        XCTAssertEqual(addrBarMenuItem.title, "Show Browser Address Bar")
        wc.toggleBrowserAddressBar(nil)
        XCTAssertEqual(content.browserControllers["browser-a"]?.isAddressBarHidden, false)

        // When browser-b is focused, both palette and pickTargetBrowser target browser-b exclusively.
        content.focusSurface(.browser("browser-b"))
        let focusedItems = SessionManager.browserPaletteItems(in: content)
        XCTAssertEqual(focusedItems.count, 6)
        XCTAssertEqual(focusedItems.first?.title, "Browser: Reload")
        XCTAssertEqual(focusedItems.first?.detail, "http://localhost:8080/")
        XCTAssertTrue(wc.pickTargetBrowser?.surfaceID == "browser-b")
        wc.pickBrowserElement(nil)
        XCTAssertEqual(content.browserControllers["browser-b"]?.isPickingElement, true)
        XCTAssertEqual(content.browserControllers["browser-a"]?.isPickingElement, false)
        wc.toggleBrowserAddressBar(nil)
        XCTAssertEqual(content.browserControllers["browser-b"]?.isAddressBarHidden, true)
        XCTAssertEqual(content.browserControllers["browser-a"]?.isAddressBarHidden, false)
        let focusedHiddenItems = SessionManager.browserPaletteItems(in: content)
        XCTAssertTrue(focusedHiddenItems.contains { $0.title == "Browser: Show Address Bar" })

        // PaneHeader hides the visual URL subtitle when hideAddressBar is true, keeping URL in accessibilityValue and toolTip.
        let header = PaneHeader(surface: .browser("browser-b"))
        header.update(focused: true)
        XCTAssertTrue(header.isStatusLabelHiddenForTesting)
        XCTAssertEqual(header.accessibilityValue() as? String, "http://localhost:8080/")
        XCTAssertEqual(header.toolTip?.contains("http://localhost:8080/"), true)

        wc.toggleBrowserAddressBar(nil)
        header.update(focused: true)
        XCTAssertFalse(header.isStatusLabelHiddenForTesting)
        XCTAssertEqual(header.accessibilityValue() as? String, "http://localhost:8080/")
    }

    func testPaletteToggleAddressBarDoesNotUnminimizeFloatingBrowserOrClearZoom() throws {
        try requireMetal()

        let floatSpec = BrowserSurfaceSpec(id: "min-browser", url: "http://localhost:5173/", title: "Preview")
        let floating = FloatingBrowser(
            id: floatSpec.id,
            url: floatSpec.url,
            title: floatSpec.title,
            frame: [0.2, 0.2, 0.4, 0.4],
            minimized: true
        )
        let root: SplitNode = .split(axis: .horizontal, ratio: 0.5, first: .leaf(pane(1)), second: .leaf(pane(2)))
        let content = TabContentView(
            root: root,
            focused: pane(1),
            zoomed: pane(1),
            floatingBrowsers: [floating]
        )
        defer { content.detachAll() }

        let items = SessionManager.browserPaletteItems(in: content)
        let toggleItem = try XCTUnwrap(items.first { $0.title == "Browser: Hide Address Bar" })
        toggleItem.action()

        XCTAssertEqual(content.browserControllers["min-browser"]?.isAddressBarHidden, true)
        XCTAssertTrue(content.isMinimizedSurface(.browser("min-browser")))
        XCTAssertEqual(content.zoomedSurface, .pane(pane(1)))
        XCTAssertEqual(content.focusedSurface, .pane(pane(1)))
    }

    func testApplyLayoutReconcilesRetainedBrowserAddressBarVisibilityWithoutEchoSave() throws {
        try requireMetal()

        let mgr = BrowserManager.shared
        let savedUpdated = mgr.onSurfaceUpdated
        defer { mgr.onSurfaceUpdated = savedUpdated }
        var echoSaves = 0
        mgr.onSurfaceUpdated = { _ in echoSaves += 1 }

        let tiled = BrowserSurfaceSpec(id: "sync-tiled", url: "http://localhost:5173/", title: "Tiled")
        let floatSpec = BrowserSurfaceSpec(id: "sync-float", url: "http://localhost:8080/", title: "Float")
        let floating = FloatingBrowser(
            id: floatSpec.id,
            url: floatSpec.url,
            title: floatSpec.title,
            frame: [0.15, 0.15, 0.4, 0.4]
        )
        let content = TabContentView(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pane(1)), second: .browser(tiled)),
            focused: pane(1),
            zoomed: nil,
            floatingBrowsers: [floating]
        )
        let win = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 900, height: 600),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        win.isReleasedWhenClosed = false
        win.contentView = content
        content.frame = NSRect(x: 0, y: 0, width: 900, height: 600)
        content.layoutSubtreeIfNeeded()
        defer {
            content.detachAll()
            win.close()
        }

        let retainedTiled = try XCTUnwrap(content.browserControllers["sync-tiled"])
        let retainedFloat = try XCTUnwrap(content.browserControllers["sync-float"])
        XCTAssertFalse(retainedTiled.isAddressBarHidden)
        XCTAssertFalse(retainedFloat.isAddressBarHidden)
        echoSaves = 0

        // External layout flips both tiled and floating browsers to hide_address_bar = true.
        var hiddenTiled = tiled
        hiddenTiled.hideAddressBar = true
        var hiddenFloating = floating
        hiddenFloating.hideAddressBar = true
        let hiddenLayout = TabLayout(
            title: nil,
            root: .split(dir: .right, ratio: 0.5, first: .pane(pane(1)), second: .browser(hiddenTiled)),
            focused: 1,
            zoomed: nil,
            floatingBrowsers: [hiddenFloating]
        )
        content.applyLayout(hiddenLayout)
        content.layoutSubtreeIfNeeded()

        XCTAssertTrue(content.browserControllers["sync-tiled"] === retainedTiled)
        XCTAssertTrue(content.browserControllers["sync-float"] === retainedFloat)
        XCTAssertEqual(echoSaves, 0)
        XCTAssertTrue(retainedTiled.isAddressBarHidden)
        XCTAssertTrue(retainedTiled.isToolbarHiddenForTesting)
        XCTAssertTrue(retainedFloat.isAddressBarHidden)
        XCTAssertTrue(retainedFloat.isToolbarHiddenForTesting)
        XCTAssertEqual(jsonBool(mgr.surfaceInfoJSON(id: "sync-tiled")["hide_address_bar"]), true)
        XCTAssertEqual(jsonBool(mgr.surfaceInfoJSON(id: "sync-float")["hide_address_bar"]), true)

        // External layout flips both back to hide_address_bar = false.
        let shownLayout = TabLayout(
            title: nil,
            root: .split(dir: .right, ratio: 0.5, first: .pane(pane(1)), second: .browser(tiled)),
            focused: 1,
            zoomed: nil,
            floatingBrowsers: [floating]
        )
        content.applyLayout(shownLayout)
        content.layoutSubtreeIfNeeded()

        XCTAssertEqual(echoSaves, 0)
        XCTAssertFalse(retainedTiled.isAddressBarHidden)
        XCTAssertFalse(retainedTiled.isToolbarHiddenForTesting)
        XCTAssertFalse(retainedFloat.isAddressBarHidden)
        XCTAssertFalse(retainedFloat.isToolbarHiddenForTesting)
        XCTAssertEqual(jsonBool(mgr.surfaceInfoJSON(id: "sync-tiled")["hide_address_bar"]), false)
        XCTAssertEqual(jsonBool(mgr.surfaceInfoJSON(id: "sync-float")["hide_address_bar"]), false)
    }

    func testParkedWorkspacePersistsBackgroundBrowserVisibilityChanges() throws {
        try requireMetal()

        let mgr = BrowserManager.shared
        let sm = SessionManager.shared
        let savedWorkspaces = sm.workspaces
        let savedOnSurfaceUpdated = mgr.onSurfaceUpdated
        let savedOnOpen = mgr.onOpenSurface
        defer {
            sm.workspaces = savedWorkspaces
            mgr.onSurfaceUpdated = savedOnSurfaceUpdated
            mgr.onOpenSurface = savedOnOpen
            mgr.resetAllForTesting()
        }

        mgr.onSurfaceUpdated = { spec in
            sm.updateBrowserSpecInUI(spec)
        }
        mgr.onOpenSurface = { _, _ in true }

        let tiledSpec = BrowserSurfaceSpec(id: "parked-tiled", url: "http://localhost:5173/tiled", title: "Tiled")
        let floatSpec = BrowserSurfaceSpec(id: "parked-float", url: "http://localhost:5173/float", title: "Float")
        let floating = FloatingBrowser(
            id: floatSpec.id,
            url: floatSpec.url,
            title: floatSpec.title,
            frame: [0.1, 0.1, 0.4, 0.4]
        )
        let content = TabContentView(
            root: .browser(tiledSpec),
            focused: pane(0),
            zoomed: nil,
            floatingBrowsers: [floating],
            focusedBrowser: tiledSpec.id
        )
        let parkedTab = TabItem(content: content)
        let ws = Workspace(id: 950, name: "Parked")
        sm.workspaces = [ws]
        ws.parkTabs([parkedTab], selected: 0)
        XCTAssertNotNil(ws.cachedTabs)

        func call(_ req: [String: Any]) -> (result: Any?, error: String?) {
            var out: (Any?, String?) = (nil, "not called")
            mgr.handleExtRequest(req, sourceHost: localHost) { res, err in
                out = (res, err)
            }
            return out
        }

        // Background reuse with explicit hide_address_bar = true on both tiled and floating parked browsers.
        let tiledRes = call([
            "kind": "browser_open",
            "id": tiledSpec.id,
            "url": tiledSpec.url,
            "reuse": true,
            "background": true,
            "hide_address_bar": true,
        ])
        XCTAssertNil(tiledRes.error)
        let floatRes = call([
            "kind": "browser_open",
            "id": floatSpec.id,
            "url": floatSpec.url,
            "reuse": true,
            "background": true,
            "hide_address_bar": true,
        ])
        XCTAssertNil(floatRes.error)

        // Cache remains warm and serialized workspace layout reflects hide_address_bar = true for both.
        XCTAssertNotNil(ws.cachedTabs)
        let savedWS = try XCTUnwrap(sm.workspaceLayouts().first { $0.id == 950 })
        let savedTab = try XCTUnwrap(savedWS.tabs.first)
        XCTAssertEqual(savedTab.root.browsers.first?.hideAddressBar, true)
        XCTAssertEqual(savedTab.floatingBrowsers?.first?.hideAddressBar, true)

        // Background reuse toggling tiled back to false persists without invalidating cache.
        let showRes = call([
            "kind": "browser_open",
            "id": tiledSpec.id,
            "url": tiledSpec.url,
            "reuse": true,
            "background": true,
            "hide_address_bar": false,
        ])
        XCTAssertNil(showRes.error)
        XCTAssertNotNil(ws.cachedTabs)
        let savedWS2 = try XCTUnwrap(sm.workspaceLayouts().first { $0.id == 950 })
        XCTAssertEqual(savedWS2.tabs.first?.root.browsers.first?.hideAddressBar, false)
        XCTAssertEqual(savedWS2.tabs.first?.floatingBrowsers?.first?.hideAddressBar, true)
    }

    func testApplyLayoutDoesNotMutateLocalBrowserOnSameIDRemoteLayout() throws {
        try requireMetal()

        let mgr = BrowserManager.shared
        let localSpec = BrowserSurfaceSpec(
            id: "shared-id",
            url: "http://localhost:3000/local",
            title: "Local",
            host: nil,
            hideAddressBar: false
        )
        let localCtrl = mgr.ensureController(for: localSpec)
        _ = localCtrl.view
        XCTAssertFalse(localCtrl.isAddressBarHidden)

        // Direct reconciliation and live remote TabContentView.applyLayout with the same browser ID
        // on another host must leave the local preview's spec, controller, and RPC status unchanged.
        let remoteSpec = BrowserSurfaceSpec(
            id: "shared-id",
            url: "http://localhost:5173/remote",
            title: "Remote",
            host: "devbox",
            hideAddressBar: true
        )
        mgr.reconcileSpecFromLayout(remoteSpec)
        XCTAssertEqual(mgr.specs["shared-id"]?.hideAddressBar, false)
        XCTAssertFalse(localCtrl.isAddressBarHidden)
        XCTAssertEqual(jsonBool(mgr.surfaceInfoJSON(id: "shared-id")["hide_address_bar"]), false)

        let remoteContent = TabContentView(
            root: .leaf(pane(9, host: "devbox")),
            focused: pane(9, host: "devbox"),
            zoomed: nil
        )
        defer { remoteContent.detachAll() }
        let incomingRemoteTab = TabLayout(
            title: nil,
            root: .split(
                dir: .right,
                ratio: 0.5,
                first: .pane(pane(9, host: "devbox")),
                second: .browser(remoteSpec)
            ),
            focused: 9,
            zoomed: nil
        )
        remoteContent.applyLayout(incomingRemoteTab)

        XCTAssertEqual(mgr.specs["shared-id"]?.effectiveHost, localHost)
        XCTAssertEqual(mgr.specs["shared-id"]?.hideAddressBar, false)
        XCTAssertFalse(localCtrl.isAddressBarHidden)
        XCTAssertEqual(jsonBool(mgr.surfaceInfoJSON(id: "shared-id")["hide_address_bar"]), false)
    }

    func testExternalAndRemoteLayoutUpdatesOnParkedWorkspacesReconcileRetainedBrowsersOnReopen() throws {
        try requireMetal()

        let mgr = BrowserManager.shared
        let sm = SessionManager.shared
        let savedWorkspaces = sm.workspaces
        let savedRemoteStates = sm.remoteLayoutStates
        let savedOnSurfaceUpdated = mgr.onSurfaceUpdated
        defer {
            sm.workspaces = savedWorkspaces
            sm.remoteLayoutStates = savedRemoteStates
            mgr.onSurfaceUpdated = savedOnSurfaceUpdated
            mgr.resetAllForTesting()
        }

        var echoSaves = 0
        mgr.onSurfaceUpdated = { _ in echoSaves += 1 }

        // 1. Local parked workspace: park -> external layout flips hide_address_bar = true -> reopen.
        let localSpec = BrowserSurfaceSpec(
            id: "parked-ext-local",
            url: "http://localhost:5173/app",
            title: "Local App",
            hideAddressBar: false
        )
        let localTabContent = TabContentView(
            root: .browser(localSpec),
            focused: pane(0),
            zoomed: nil,
            focusedBrowser: localSpec.id
        )
        let retainedLocalCtrl = try XCTUnwrap(localTabContent.browserControllers[localSpec.id])
        _ = retainedLocalCtrl.view
        let localWS = Workspace(id: 961, name: "Local Parked")
        localWS.parkTabs([TabItem(content: localTabContent)], selected: 0)
        sm.workspaces = [localWS]
        echoSaves = 0

        var hiddenLocalSpec = localSpec
        hiddenLocalSpec.hideAddressBar = true
        let incomingLocalLayout = Layout(
            windows: [],
            workspaces: [
                WorkspaceLayout(
                    id: 961,
                    name: "Local Parked",
                    lastActive: 200,
                    tabs: [
                        TabLayout(
                            title: nil,
                            root: .browser(hiddenLocalSpec),
                            focused: 0,
                            zoomed: nil,
                            focusedBrowser: localSpec.id
                        ),
                    ],
                    selectedTab: 0
                ),
            ],
            quick: nil
        )
        sm.reconcileExternalLayout(incomingLocalLayout, revision: nil)

        XCTAssertEqual(echoSaves, 0)
        XCTAssertNil(localWS.cachedTabs)
        XCTAssertEqual(mgr.specs[localSpec.id]?.hideAddressBar, true)
        XCTAssertTrue(retainedLocalCtrl.isAddressBarHidden)
        XCTAssertEqual(jsonBool(mgr.surfaceInfoJSON(id: localSpec.id)["hide_address_bar"]), true)

        let reopenedLocal = TabItem(layout: try XCTUnwrap(localWS.hiddenTabs.first))
        defer { reopenedLocal.content.detachAll() }
        XCTAssertTrue(reopenedLocal.content.browserControllers[localSpec.id] === retainedLocalCtrl)
        XCTAssertTrue(retainedLocalCtrl.isAddressBarHidden)
        XCTAssertTrue(retainedLocalCtrl.isToolbarHiddenForTesting)

        // 2. Remote parked workspace: park -> remote layout flips hide_address_bar = true -> reopen.
        let remoteSpec = BrowserSurfaceSpec(
            id: "parked-ext-remote",
            url: "http://localhost:8080/remote",
            title: "Remote App",
            host: "devbox",
            hideAddressBar: false
        )
        let remoteTabContent = TabContentView(
            root: .browser(remoteSpec),
            focused: pane(0, host: "devbox"),
            zoomed: nil,
            focusedBrowser: remoteSpec.id
        )
        let retainedRemoteCtrl = try XCTUnwrap(remoteTabContent.browserControllers[remoteSpec.id])
        _ = retainedRemoteCtrl.view
        let remoteWS = Workspace(id: 962, name: "Devbox Parked", host: "devbox", remoteWorkspaceID: 77)
        remoteWS.parkTabs([TabItem(content: remoteTabContent)], selected: 0)
        sm.workspaces.append(remoteWS)
        echoSaves = 0

        let incomingRemoteLayout = Layout(
            windows: [],
            workspaces: [
                WorkspaceLayout(
                    id: 77,
                    name: "Devbox Parked",
                    lastActive: 250,
                    tabs: [
                        TabLayout(
                            title: nil,
                            root: .browser(
                                BrowserSurfaceSpec(
                                    id: remoteSpec.id,
                                    url: remoteSpec.url,
                                    title: remoteSpec.title,
                                    host: nil,
                                    hideAddressBar: true
                                )
                            ),
                            focused: 0,
                            zoomed: nil,
                            focusedBrowser: remoteSpec.id
                        ),
                    ],
                    selectedTab: 0
                ),
            ],
            quick: nil
        )
        sm.reconcileRemoteLayout(incomingRemoteLayout, revision: nil, host: "devbox")

        XCTAssertEqual(echoSaves, 0)
        XCTAssertEqual(mgr.specs[remoteSpec.id]?.hideAddressBar, true)
        XCTAssertTrue(retainedRemoteCtrl.isAddressBarHidden)
        XCTAssertEqual(jsonBool(mgr.surfaceInfoJSON(id: remoteSpec.id)["hide_address_bar"]), true)

        let reopenedRemote = TabItem(layout: try XCTUnwrap(remoteWS.hiddenTabs.first))
        defer { reopenedRemote.content.detachAll() }
        XCTAssertTrue(reopenedRemote.content.browserControllers[remoteSpec.id] === retainedRemoteCtrl)
        XCTAssertTrue(retainedRemoteCtrl.isAddressBarHidden)
        XCTAssertTrue(retainedRemoteCtrl.isToolbarHiddenForTesting)
    }

    func testTogglingLocalBrowserDoesNotOverwriteParkedRemoteBrowserWithSameID() throws {
        try requireMetal()

        let mgr = BrowserManager.shared
        let sm = SessionManager.shared
        let savedWorkspaces = sm.workspaces
        let savedOnSurfaceUpdated = mgr.onSurfaceUpdated
        defer {
            sm.workspaces = savedWorkspaces
            mgr.onSurfaceUpdated = savedOnSurfaceUpdated
            mgr.resetAllForTesting()
        }

        mgr.onSurfaceUpdated = { spec in
            sm.updateBrowserSpecInUI(spec)
        }

        // Local browsers registered in BrowserManager.
        let localTiledSpec = BrowserSurfaceSpec(
            id: "shared-tiled",
            url: "http://localhost:3000/local-tiled",
            title: "Local Tiled",
            host: nil,
            pane: 1,
            hideAddressBar: false
        )
        let localFloatSpec = BrowserSurfaceSpec(
            id: "shared-float",
            url: "http://localhost:3000/local-float",
            title: "Local Float",
            host: nil,
            pane: 2,
            hideAddressBar: false
        )
        let localTiledCtrl = mgr.ensureController(for: localTiledSpec)
        let localFloatCtrl = mgr.ensureController(for: localFloatSpec)
        _ = localTiledCtrl.view
        _ = localFloatCtrl.view

        // Parked remote workspace with tiled and floating browsers sharing the same IDs on "devbox".
        let remoteTiledSpec = BrowserSurfaceSpec(
            id: "shared-tiled",
            url: "http://localhost:5173/remote-tiled",
            title: "Remote Tiled",
            host: "devbox",
            pane: 9,
            hideAddressBar: false
        )
        let remoteFloat = FloatingBrowser(
            id: "shared-float",
            url: "http://localhost:5174/remote-float",
            title: "Remote Float",
            host: "devbox",
            pane: 10,
            hideAddressBar: false,
            frame: [0.1, 0.1, 0.4, 0.4]
        )
        let remoteContent = TabContentView(
            root: .browser(remoteTiledSpec),
            focused: pane(0, host: "devbox"),
            zoomed: nil,
            floatingBrowsers: [remoteFloat],
            focusedBrowser: "shared-tiled"
        )
        let remoteWS = Workspace(id: 970, name: "Devbox", host: "devbox", remoteWorkspaceID: 1)
        remoteWS.parkTabs([TabItem(content: remoteContent)], selected: 0)
        sm.workspaces = [remoteWS]

        // Toggle both local browsers' address bars -> triggers SessionManager.updateBrowserSpecInUI.
        localTiledCtrl.setAddressBarHidden(true)
        localFloatCtrl.setAddressBarHidden(true)

        XCTAssertEqual(mgr.specs["shared-tiled"]?.hideAddressBar, true)
        XCTAssertEqual(mgr.specs["shared-float"]?.hideAddressBar, true)
        XCTAssertTrue(localTiledCtrl.isAddressBarHidden)
        XCTAssertTrue(localFloatCtrl.isAddressBarHidden)

        // Parked remote workspace cached tab and hiddenTabs keep their remote URL, host, pane, and visibility.
        let parkedTab = try XCTUnwrap(remoteWS.hiddenTabs.first)
        let parkedTiled = try XCTUnwrap(parkedTab.root.browsers.first)
        XCTAssertEqual(parkedTiled.url, "http://localhost:5173/remote-tiled")
        XCTAssertEqual(parkedTiled.host, "devbox")
        XCTAssertEqual(parkedTiled.pane, 9)
        XCTAssertFalse(parkedTiled.hideAddressBar)

        let parkedFloat = try XCTUnwrap(parkedTab.floatingBrowsers?.first)
        XCTAssertEqual(parkedFloat.url, "http://localhost:5174/remote-float")
        XCTAssertEqual(parkedFloat.host, "devbox")
        XCTAssertEqual(parkedFloat.pane, 10)
        XCTAssertFalse(parkedFloat.hideAddressBar)

        let cachedTab = try XCTUnwrap(remoteWS.cachedTabs?.first)
        XCTAssertEqual(cachedTab.content.root.browsers.first?.host, "devbox")
        XCTAssertEqual(cachedTab.content.root.browsers.first?.hideAddressBar, false)

        // Exporting remote layout for "devbox" retains both remote browsers intact.
        let exported = try XCTUnwrap(
            RemoteLayoutTransform.exportLayout(
                host: "devbox",
                snapshots: [
                    RemoteLayoutTransform.ExportWorkspaceSnapshot(
                        remoteID: 1,
                        name: "Devbox",
                        lastActive: Date(),
                        tabs: remoteWS.hiddenTabs,
                        selectedTab: 0
                    ),
                ],
                base: nil
            )
        )
        let exportedTab = try XCTUnwrap(exported.workspaces.first?.tabs.first)
        XCTAssertEqual(exportedTab.root.browsers.first?.url, "http://localhost:5173/remote-tiled")
        XCTAssertEqual(exportedTab.root.browsers.first?.hideAddressBar, false)
        XCTAssertEqual(exportedTab.floatingBrowsers?.first?.url, "http://localhost:5174/remote-float")
        XCTAssertEqual(exportedTab.floatingBrowsers?.first?.hideAddressBar, false)
    }

    func testMountingRetainedBrowserInNewTabAppliesSavedVisibilityWithoutEchoSave() throws {
        try requireMetal()

        let mgr = BrowserManager.shared
        let sm = SessionManager.shared
        let savedOnSurfaceUpdated = mgr.onSurfaceUpdated
        defer {
            mgr.onSurfaceUpdated = savedOnSurfaceUpdated
            mgr.resetAllForTesting()
        }

        var echoSaves = 0
        mgr.onSurfaceUpdated = { _ in echoSaves += 1 }

        let initialSpec = BrowserSurfaceSpec(
            id: "moved-b",
            url: "http://localhost:5173/panel",
            title: "Panel",
            hideAddressBar: false
        )
        let tab1 = TabItem(content: TabContentView(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pane(1)), second: .browser(initialSpec)),
            focused: pane(1),
            zoomed: nil
        ))
        let wc = TerminalWindowController(tabs: [tab1], selectedIndex: 0, contentSize: NSSize(width: 900, height: 600))
        defer {
            wc.closingWithoutConfirmation = true
            wc.window?.close()
        }

        let retainedCtrl = try XCTUnwrap(tab1.content.browserControllers["moved-b"])
        _ = retainedCtrl.view
        XCTAssertFalse(retainedCtrl.isAddressBarHidden)
        echoSaves = 0

        // Reconcile into a layout where pane 1 stays in tab 1 and `moved-b` mounts in a brand-new tab 2
        // with `hideAddressBar = true`.
        var hiddenSpec = initialSpec
        hiddenSpec.hideAddressBar = true
        let incomingWindow = WindowLayout(
            frame: nil,
            tabs: [
                TabLayout(title: nil, root: .pane(pane(1)), focused: 1, zoomed: nil),
                TabLayout(
                    title: nil,
                    root: .browser(hiddenSpec),
                    focused: 0,
                    zoomed: nil,
                    focusedBrowser: "moved-b"
                ),
            ],
            selectedTab: 1,
            fullscreen: false,
            workspace: wc.workspaceID
        )
        sm.reconcileSidebarController(wc, with: incomingWindow)

        XCTAssertEqual(wc.tabs.count, 2)
        XCTAssertTrue(wc.tabs[1].content.browserControllers["moved-b"] === retainedCtrl)
        XCTAssertEqual(echoSaves, 0)
        XCTAssertTrue(retainedCtrl.isAddressBarHidden)
        XCTAssertTrue(retainedCtrl.isToolbarHiddenForTesting)
        XCTAssertEqual(mgr.specs["moved-b"]?.hideAddressBar, true)
        XCTAssertEqual(jsonBool(mgr.surfaceInfoJSON(id: "moved-b")["hide_address_bar"]), true)
    }

    func testLegacyLocalBrowserOpenRetargetingHostUpdatesSerializedTabHostAndURL() throws {
        try requireMetal()

        let mgr = BrowserManager.shared
        let sm = SessionManager.shared
        let savedHooks = (mgr.onOpenSurface, mgr.onRetargetSurface, mgr.onSurfaceUpdated)
        defer {
            mgr.onOpenSurface = savedHooks.0
            mgr.onRetargetSurface = savedHooks.1
            mgr.onSurfaceUpdated = savedHooks.2
            mgr.resetAllForTesting()
        }

        mgr.onOpenSurface = { spec, placement in
            sm.openBrowserSurface(spec, placement: placement)
        }
        mgr.onRetargetSurface = { spec, previousHost in
            sm.retargetBrowserSpecInUI(spec, fromHost: previousHost)
        }
        mgr.onSurfaceUpdated = { spec in
            sm.updateBrowserSpecInUI(spec)
        }

        let tiledSpec = BrowserSurfaceSpec(
            id: "legacy-retarget",
            url: "http://localhost:3000/old",
            title: "Old",
            host: nil,
            hideAddressBar: true
        )
        let floatSpec = FloatingBrowser(
            id: "legacy-retarget-float",
            url: "http://localhost:3001/old-f",
            title: "Old Float",
            host: nil,
            hideAddressBar: true,
            frame: [0.1, 0.1, 0.4, 0.4]
        )
        let content = TabContentView(
            root: .split(axis: .horizontal, ratio: 0.5, first: .leaf(pane(1)), second: .browser(tiledSpec)),
            focused: pane(1),
            zoomed: nil,
            floatingBrowsers: [floatSpec]
        )
        let tab = TabItem(content: content)
        let wc = sm.makeController(tabs: [tab], selectedIndex: 0, frame: nil)
        defer {
            wc.closingWithoutConfirmation = true
            wc.window?.close()
        }

        // Local daemon sends legacy UiCommand::BrowserOpen reusing existing live IDs on a new host.
        mgr.handleUiCommand(
            "BrowserOpen",
            payload: [
                "id": "legacy-retarget",
                "url": "http://localhost:5173/new",
                "host": "devbox",
                "background": true,
            ],
            sourceHost: localHost
        )
        mgr.handleUiCommand(
            "BrowserOpen",
            payload: [
                "id": "legacy-retarget-float",
                "url": "http://localhost:5174/new-f",
                "host": "devbox",
                "background": true,
            ],
            sourceHost: localHost
        )

        let savedTab = tab.tabLayout()
        let savedTiled = try XCTUnwrap(savedTab.root.browsers.first)
        XCTAssertEqual(savedTiled.host, "devbox")
        XCTAssertEqual(savedTiled.url, "http://localhost:5173/new")
        XCTAssertTrue(savedTiled.hideAddressBar)

        let savedFloat = try XCTUnwrap(savedTab.floatingBrowsers?.first)
        XCTAssertEqual(savedFloat.host, "devbox")
        XCTAssertEqual(savedFloat.url, "http://localhost:5174/new-f")
        XCTAssertTrue(savedFloat.hideAddressBar)
    }

    func testLegacyReopenOfParkedBrowserDoesNotDuplicateLiveSameIDBrowserOnOtherHost() throws {
        try requireMetal()

        let mgr = BrowserManager.shared
        let sm = SessionManager.shared
        let savedWorkspaces = sm.workspaces
        let savedHooks = (mgr.canOpenSurface, mgr.onOpenSurface, mgr.onRetargetSurface, mgr.onSurfaceUpdated)
        defer {
            sm.workspaces = savedWorkspaces
            mgr.canOpenSurface = savedHooks.0
            mgr.onOpenSurface = savedHooks.1
            mgr.onRetargetSurface = savedHooks.2
            mgr.onSurfaceUpdated = savedHooks.3
            mgr.resetAllForTesting()
        }

        mgr.canOpenSurface = { spec, previousHost in
            sm.canOpenBrowserSurface(spec, replacingHost: previousHost)
        }
        mgr.onOpenSurface = { spec, placement in
            sm.openBrowserSurface(spec, placement: placement)
        }
        mgr.onRetargetSurface = { spec, previousHost in
            sm.retargetBrowserSpecInUI(spec, fromHost: previousHost)
        }
        mgr.onSurfaceUpdated = { spec in
            sm.updateBrowserSpecInUI(spec)
        }

        // Registered local browser parked in a hidden workspace.
        let parkedLocalSpec = BrowserSurfaceSpec(
            id: "dup-id",
            url: "http://localhost:3000/parked-local",
            title: "Parked Local",
            host: nil,
            hideAddressBar: true
        )
        let parkedContent = TabContentView(
            root: .browser(parkedLocalSpec),
            focused: pane(0),
            zoomed: nil,
            focusedBrowser: "dup-id"
        )
        let parkedWS = Workspace(id: 980, name: "Parked Local")
        parkedWS.parkTabs([TabItem(content: parkedContent)], selected: 0)
        sm.workspaces = [parkedWS]

        // Live selected tab displays a same-ID browser owned by another host ("devbox").
        let liveRemoteSpec = BrowserSurfaceSpec(
            id: "dup-id",
            url: "http://localhost:5173/live-remote",
            title: "Live Remote",
            host: "devbox",
            pane: 9,
            hideAddressBar: false
        )
        let liveTab = TabItem(content: TabContentView(
            root: .split(
                axis: .horizontal,
                ratio: 0.5,
                first: .leaf(pane(9, host: "devbox")),
                second: .browser(liveRemoteSpec)
            ),
            focused: pane(9, host: "devbox"),
            zoomed: nil
        ))
        let wc = sm.makeController(tabs: [liveTab], selectedIndex: 0, frame: nil)
        defer {
            wc.closingWithoutConfirmation = true
            wc.window?.close()
        }

        let mountedCtrl = try XCTUnwrap(liveTab.content.browserControllers["dup-id"])
        let urlBefore = mountedCtrl.logicalURLString
        let hostBefore = mountedCtrl.host
        let hiddenBefore = mountedCtrl.isAddressBarHidden

        // Legacy local BrowserOpen reopens the registered parked local preview with a new URL and visibility.
        mgr.handleUiCommand(
            "BrowserOpen",
            payload: [
                "id": "dup-id",
                "url": "http://localhost:3000/parked-local-next",
                "hide_address_bar": false,
                "background": true,
            ],
            sourceHost: localHost
        )

        // Both the live mounted controller and the saved live tab must remain completely unchanged.
        XCTAssertEqual(mountedCtrl.logicalURLString, urlBefore)
        XCTAssertEqual(mountedCtrl.host, hostBefore)
        XCTAssertEqual(mountedCtrl.isAddressBarHidden, hiddenBefore)

        let savedLiveTab = liveTab.tabLayout()
        let liveBrowsers = savedLiveTab.allBrowsers
        XCTAssertEqual(liveBrowsers.count, 1)
        XCTAssertEqual(liveBrowsers.first?.id, "dup-id")
        XCTAssertEqual(liveBrowsers.first?.host, "devbox")
        XCTAssertEqual(liveBrowsers.first?.url, "http://localhost:5173/live-remote")
        XCTAssertEqual(liveBrowsers.first?.pane, 9)
        XCTAssertEqual(liveBrowsers.first?.hideAddressBar, false)
    }
}
