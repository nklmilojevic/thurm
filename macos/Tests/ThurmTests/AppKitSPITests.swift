import AppKit
import CoreImage
import QuartzCore
import XCTest
@testable import Thurm

@MainActor
final class AppKitSPITests: XCTestCase {
    private static let macOS14 = OperatingSystemVersion(majorVersion: 14, minorVersion: 0, patchVersion: 0)
    private static let macOS15 = OperatingSystemVersion(majorVersion: 15, minorVersion: 2, patchVersion: 0)
    private static let macOS26 = OperatingSystemVersion(majorVersion: 26, minorVersion: 4, patchVersion: 0)
    private static let macOS27 = OperatingSystemVersion(majorVersion: 27, minorVersion: 0, patchVersion: 0)
    private static let macOS28 = OperatingSystemVersion(majorVersion: 28, minorVersion: 1, patchVersion: 0)

    // MARK: - Synthetic AppKit / QuartzCore Test Doubles

    private class ValidCornerRadiusWindow: NSWindow {
        @objc dynamic var testCornerRadius: CGFloat = 22
    }

    private final class FullScreenCornerRadiusWindow: ValidCornerRadiusWindow {
        override var styleMask: NSWindow.StyleMask {
            get { [.titled, .closable, .resizable, .fullScreen] }
            set {}
        }
    }

    private final class ObjectCornerRadiusWindow: NSWindow {
        @objc dynamic var testCornerRadius: AnyObject?
    }

    private final class NoCornerRadiusWindow: NSWindow {
        override func responds(to aSelector: Selector!) -> Bool {
            if aSelector == NSSelectorFromString("_cornerRadius") { return false }
            return super.responds(to: aSelector)
        }
    }

    private final class ZoomFillCapableWindow: NSWindow {
        var fillCallCount = 0
        var zoomCallCount = 0
        var customFillCallCount = 0

        override func responds(to aSelector: Selector!) -> Bool {
            if aSelector == NSSelectorFromString("_zoomFill:") { return true }
            return super.responds(to: aSelector)
        }

        @objc func _zoomFill(_ sender: Any?) {
            fillCallCount += 1
        }

        @objc func customZoomFill(_ sender: Any?) {
            customFillCallCount += 1
        }

        override func performZoom(_ sender: Any?) {
            zoomCallCount += 1
        }
    }

    private final class NoZoomFillWindow: NSWindow {
        var zoomCallCount = 0

        override func responds(to aSelector: Selector!) -> Bool {
            if aSelector == NSSelectorFromString("_zoomFill:") { return false }
            return super.responds(to: aSelector)
        }

        override func performZoom(_ sender: Any?) {
            zoomCallCount += 1
        }
    }

    private final class NSTitlebarView: NSView {}
    private final class NSTitlebarBackgroundView: NSView {}
    private final class NSToolbarView: NSView {}
    private final class NSTitlebarAccessoryClipView: NSView {}
    private final class NSTitlebarAccessoryContainerView: NSView {}
    private final class NSTabBar: NSView {}
    private final class NSTabBarNewTabButton: NSView {}
    private final class NSTabButton: NSView {}
    private final class NSGlassEffectView: NSView {}

    private final class NSToolbarFullScreenWindow: NSWindow {}

    private final class FullScreenStyleWindow: NSWindow {
        override var styleMask: NSWindow.StyleMask {
            get { [.borderless, .fullScreen] }
            set {}
        }
    }

    @objc(_NSCoreHostingViewTestStub)
    private final class CoreHostingViewStub: NSView {}

    @objc(ThurmTestPortalLayer)
    private final class PortalLayerWithSetter: CALayer {
        @objc var hidesSourceLayer: Bool = true
    }

    @objc(ThurmTestSetterOnlyPortalLayer)
    private final class PortalLayerSetterOnly: CALayer {
        var recordedHidesSourceLayer: Bool?

        @objc func setHidesSourceLayer(_ hides: Bool) {
            recordedHidesSourceLayer = hides
        }
    }

    @objc(ThurmTestReadonlyPortalLayer)
    private final class PortalLayerWithoutSetter: CALayer {}

    private final class NonPortalLayerWithSetter: CALayer {
        @objc var hidesSourceLayer: Bool = true
    }

    private final class CABackdropLayer: CALayer {}

    @objc(ThurmTestSDFLayer)
    private final class SDFLayerStub: CALayer {}

    // MARK: - Helpers

    private func makeWindow<T: NSWindow>(
        _ type: T.Type = T.self,
        styleMask: NSWindow.StyleMask = [.titled, .closable, .resizable]
    ) -> T {
        T(contentRect: NSRect(x: 0, y: 0, width: 480, height: 320),
          styleMask: styleMask,
          backing: .buffered,
          defer: false)
    }

    private struct SyntheticTabBarHierarchy {
        let titlebar: NSTitlebarView
        let toolbarView: NSToolbarView
        let clip: NSView
        let accessory: NSView
        let tabBar: NSTabBar
        let newTabButton: NSTabBarNewTabButton
    }

    private func makeSyntheticTabBarHierarchy(useContainer: Bool = false) -> SyntheticTabBarHierarchy {
        let titlebar = NSTitlebarView(frame: NSRect(x: 0, y: 0, width: 600, height: 38))
        let toolbarView = NSToolbarView(frame: NSRect(x: 0, y: 0, width: 600, height: 38))
        let clip: NSView = useContainer
            ? NSTitlebarAccessoryContainerView(frame: NSRect(x: 0, y: 0, width: 400, height: 30))
            : NSTitlebarAccessoryClipView(frame: NSRect(x: 0, y: 0, width: 400, height: 30))
        let accessory = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 30))
        let tabBar = NSTabBar(frame: NSRect(x: 0, y: 0, width: 400, height: 24))
        let newTabButton = NSTabBarNewTabButton(frame: NSRect(x: 560, y: 4, width: 28, height: 28))

        accessory.addSubview(tabBar)
        clip.addSubview(accessory)
        titlebar.addSubview(toolbarView)
        titlebar.addSubview(clip)
        titlebar.addSubview(newTabButton)

        return SyntheticTabBarHierarchy(
            titlebar: titlebar,
            toolbarView: toolbarView,
            clip: clip,
            accessory: accessory,
            tabBar: tabBar,
            newTabButton: newTabButton
        )
    }

    private struct SyntheticGlassHierarchy {
        let titlebar: NSTitlebarView
        let tabBar: NSTabBar
        let borderView: NSView
        let trackFilterLayer: CALayer
        let hostingViews: [CoreHostingViewStub]
        let portalLayers: [PortalLayerWithSetter]
        let backdropLayers: [CABackdropLayer]
        let sdfLayers: [SDFLayerStub]
        let glassViews: [NSGlassEffectView]
    }

    private func makeSyntheticGlassHierarchy() -> SyntheticGlassHierarchy {
        let titlebar = NSTitlebarView(frame: NSRect(x: 0, y: 0, width: 600, height: 38))
        let tabBar = NSTabBar(frame: NSRect(x: 0, y: 0, width: 500, height: 28))
        tabBar.wantsLayer = true
        titlebar.addSubview(tabBar)

        let borderView = NSView(frame: NSRect(x: 0, y: 0, width: 500, height: 1))
        borderView.identifier = NSUserInterfaceItemIdentifier("_tabBarAccessibilityBorderView")
        tabBar.addSubview(borderView)

        let trackFilterLayer = CALayer()
        trackFilterLayer.name = "NSTabBarTrackFilterHost"
        tabBar.layer?.addSublayer(trackFilterLayer)

        var hostingViews: [CoreHostingViewStub] = []
        var portalLayers: [PortalLayerWithSetter] = []
        var backdropLayers: [CABackdropLayer] = []
        var sdfLayers: [SDFLayerStub] = []
        var glassViews: [NSGlassEffectView] = []

        for idx in 0..<2 {
            let button = NSTabButton(frame: NSRect(x: CGFloat(idx * 150), y: 0, width: 140, height: 28))
            let glass = NSGlassEffectView(frame: NSRect(x: 0, y: 0, width: 140, height: 28))
            glass.wantsLayer = true

            let host = CoreHostingViewStub(frame: glass.bounds)
            host.wantsLayer = true

            let portal = PortalLayerWithSetter()
            portal.hidesSourceLayer = true
            let backdrop = CABackdropLayer()
            let sdf = SDFLayerStub()

            host.layer?.addSublayer(portal)
            host.layer?.addSublayer(backdrop)
            host.layer?.addSublayer(sdf)

            let titlePlaceholder = NSView(frame: glass.bounds)
            glass.addSubview(host)
            glass.addSubview(titlePlaceholder)
            button.addSubview(glass)
            tabBar.addSubview(button)

            hostingViews.append(host)
            portalLayers.append(portal)
            backdropLayers.append(backdrop)
            sdfLayers.append(sdf)
            glassViews.append(glass)
        }

        return SyntheticGlassHierarchy(
            titlebar: titlebar,
            tabBar: tabBar,
            borderView: borderView,
            trackFilterLayer: trackFilterLayer,
            hostingViews: hostingViews,
            portalLayers: portalLayers,
            backdropLayers: backdropLayers,
            sdfLayers: sdfLayers,
            glassViews: glassViews
        )
    }

    // MARK: - Version Gating Tests

    func testSupportsTabBarGlassSuppressionVersions() {
        XCTAssertFalse(AppKitSPI.supportsTabBarGlassSuppression(osVersion: Self.macOS14))
        XCTAssertFalse(AppKitSPI.supportsTabBarGlassSuppression(osVersion: Self.macOS15))
        XCTAssertFalse(AppKitSPI.supportsTabBarGlassSuppression(osVersion: Self.macOS26))
        XCTAssertTrue(AppKitSPI.supportsTabBarGlassSuppression(osVersion: Self.macOS27))
        XCTAssertTrue(AppKitSPI.supportsTabBarGlassSuppression(osVersion: Self.macOS28))
    }

    func testSyncTabBarGlassIsNoOpBelowMacOS27() {
        let glass = makeSyntheticGlassHierarchy()
        let result = AppKitSPI.syncTabBarGlass(
            in: glass.titlebar,
            baseColor: .black,
            selectedIndex: 0,
            osVersion: Self.macOS26
        )

        XCTAssertFalse(result)
        XCTAssertFalse(glass.borderView.isHidden)
        XCTAssertFalse(glass.trackFilterLayer.isHidden)
        XCTAssertEqual(glass.trackFilterLayer.opacity, 1)
        for host in glass.hostingViews {
            XCTAssertFalse(host.isHidden)
            XCTAssertEqual(host.alphaValue, 1)
        }
        for portal in glass.portalLayers {
            XCTAssertTrue(portal.hidesSourceLayer)
        }
        for backdrop in glass.backdropLayers {
            XCTAssertFalse(backdrop.isHidden)
            XCTAssertEqual(backdrop.opacity, 1)
        }
        for sdf in glass.sdfLayers {
            XCTAssertFalse(sdf.isHidden)
            XCTAssertEqual(sdf.opacity, 1)
        }
        for gv in glass.glassViews {
            XCTAssertFalse(gv.subviews.contains { $0.identifier?.rawValue == "thurmTabGlassCover" })
        }
    }

    // MARK: - Corner Radius Tests

    func testWindowCornerRadiusReturnsZeroInFullScreen() {
        let win = makeWindow(FullScreenCornerRadiusWindow.self)
        win.testCornerRadius = 24
        let selector = #selector(getter: FullScreenCornerRadiusWindow.testCornerRadius)
        XCTAssertEqual(AppKitSPI.windowCornerRadius(for: win, selector: selector, fallback: 18), 0)
    }

    func testWindowCornerRadiusReadsPositiveCGFloatAndNSNumber() {
        let defaultWin = makeWindow(NSWindow.self)
        let defaultResult = AppKitSPI.windowCornerRadius(for: defaultWin)
        XCTAssertTrue(defaultResult.isFinite && defaultResult > 0 && defaultResult <= 1024)

        let cgWin = makeWindow(ValidCornerRadiusWindow.self)
        cgWin.testCornerRadius = 22
        XCTAssertEqual(
            AppKitSPI.windowCornerRadius(
                for: cgWin,
                selector: #selector(getter: ValidCornerRadiusWindow.testCornerRadius),
                fallback: 12
            ),
            22
        )

        let numWin = makeWindow(ObjectCornerRadiusWindow.self)
        numWin.testCornerRadius = NSNumber(value: 14.5)
        XCTAssertEqual(
            AppKitSPI.windowCornerRadius(
                for: numWin,
                selector: #selector(getter: ObjectCornerRadiusWindow.testCornerRadius),
                fallback: 12
            ),
            14.5
        )
    }

    func testWindowCornerRadiusRejectsInvalidValuesAndFallsBack() {
        let objWin = makeWindow(ObjectCornerRadiusWindow.self)
        let selector = #selector(getter: ObjectCornerRadiusWindow.testCornerRadius)

        let invalidValues: [AnyObject?] = [
            NSNumber(value: 0.0),
            NSNumber(value: -4.0),
            NSNumber(value: Double.nan),
            NSNumber(value: Double.infinity),
            NSNumber(value: -Double.infinity),
            NSNumber(value: 2048.0),
            NSNumber(value: true),
            "18" as NSString,
            nil,
        ]
        for value in invalidValues {
            objWin.testCornerRadius = value
            XCTAssertEqual(AppKitSPI.windowCornerRadius(for: objWin, selector: selector, fallback: 15), 15)
        }

        let noRespWin = makeWindow(NoCornerRadiusWindow.self)
        XCTAssertEqual(AppKitSPI.windowCornerRadius(for: noRespWin), AppKitSPI.defaultCornerRadius)

        let colonSelector = NSSelectorFromString("setTitle:")
        XCTAssertEqual(AppKitSPI.windowCornerRadius(for: objWin, selector: colonSelector, fallback: 11), 11)
    }

    // MARK: - Zoom-Fill Tests

    func testPerformZoomFillInvokesPrivateSelectorWithoutPerformZoom() {
        let win = makeWindow(ZoomFillCapableWindow.self)
        let usedPrivate = AppKitSPI.performZoomFill(on: win)

        XCTAssertTrue(usedPrivate)
        XCTAssertEqual(win.fillCallCount, 1)
        XCTAssertEqual(win.zoomCallCount, 0)

        let usedCustom = AppKitSPI.performZoomFill(
            on: win,
            selector: #selector(ZoomFillCapableWindow.customZoomFill(_:))
        )
        XCTAssertTrue(usedCustom)
        XCTAssertEqual(win.customFillCallCount, 1)
        XCTAssertEqual(win.zoomCallCount, 0)
    }

    func testPerformZoomFillFallsBackToPerformZoomWhenSelectorUnavailable() {
        let win = makeWindow(NoZoomFillWindow.self)
        let usedPrivate = AppKitSPI.performZoomFill(on: win)

        XCTAssertFalse(usedPrivate)
        XCTAssertEqual(win.zoomCallCount, 1)
    }

    func testTitlebarDoubleClickFillRoutesThroughAppKitSPI() {
        let capable = makeWindow(ZoomFillCapableWindow.self)
        TitlebarDoubleClick.fill.perform(on: capable)
        XCTAssertEqual(capable.fillCallCount, 1)
        XCTAssertEqual(capable.zoomCallCount, 0)

        let fallback = makeWindow(NoZoomFillWindow.self)
        TitlebarDoubleClick.fill.perform(on: fallback)
        XCTAssertEqual(fallback.zoomCallCount, 1)
    }

    // MARK: - Titlebar & TabBar Discovery / Reparenting Tests

    func testTitlebarViewDiscoveryStandardFullScreenAndNoAppWindows() {
        // Real titled NSWindow exposes AppKit's own NSTitlebarView.
        let titledWin = makeWindow(NSWindow.self)
        XCTAssertNotNil(AppKitSPI.titlebarView(for: titledWin, windows: []))

        // Borderless window without NSTitlebarView returns nil until one is installed.
        let borderlessWin = makeWindow(NSWindow.self, styleMask: [.borderless])
        let root = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
        borderlessWin.contentView = root
        XCTAssertNil(AppKitSPI.titlebarView(for: borderlessWin, windows: []))

        let syntheticTitlebar = NSTitlebarView(frame: NSRect(x: 0, y: 260, width: 400, height: 40))
        root.addSubview(syntheticTitlebar)
        XCTAssertTrue(AppKitSPI.titlebarView(for: borderlessWin, windows: []) === syntheticTitlebar)

        // Fullscreen window safely handles nil/empty windows list and matches NSToolbarFullScreenWindow by parent.
        let fsOwner = makeWindow(FullScreenStyleWindow.self, styleMask: [.borderless])
        fsOwner.contentView = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
        XCTAssertNil(AppKitSPI.titlebarView(for: fsOwner, windows: []))
        XCTAssertNil(AppKitSPI.titlebarView(for: fsOwner, windows: nil))

        let otherOwner = makeWindow(NSWindow.self, styleMask: [.borderless])
        let unrelatedFS = makeWindow(NSToolbarFullScreenWindow.self, styleMask: [.borderless])
        unrelatedFS.parent = otherOwner
        let unrelatedTitlebar = NSTitlebarView(frame: .zero)
        unrelatedFS.contentView?.addSubview(unrelatedTitlebar)

        let matchingFS = makeWindow(NSToolbarFullScreenWindow.self, styleMask: [.borderless])
        matchingFS.parent = fsOwner
        let matchingTitlebar = NSTitlebarView(frame: .zero)
        matchingFS.contentView?.addSubview(matchingTitlebar)

        let resolved = AppKitSPI.titlebarView(for: fsOwner, windows: [unrelatedFS, matchingFS])
        XCTAssertTrue(resolved === matchingTitlebar)
    }

    func testHideTitlebarBackgroundFindsAndHidesOrFailsSoft() {
        let container = NSView(frame: NSRect(x: 0, y: 0, width: 300, height: 40))
        let titlebar = NSTitlebarView(frame: container.bounds)
        container.addSubview(titlebar)
        XCTAssertFalse(AppKitSPI.hideTitlebarBackground(in: titlebar))

        let bg = NSTitlebarBackgroundView(frame: container.bounds)
        container.addSubview(bg)
        XCTAssertFalse(bg.isHidden)
        XCTAssertTrue(AppKitSPI.hideTitlebarBackground(in: titlebar))
        XCTAssertTrue(bg.isHidden)

        // Also works when titlebarView has no superview and holds the background directly.
        let standalone = NSTitlebarView(frame: container.bounds)
        let standaloneBg = NSTitlebarBackgroundView(frame: container.bounds)
        standalone.addSubview(standaloneBg)
        XCTAssertTrue(AppKitSPI.hideTitlebarBackground(in: standalone))
        XCTAssertTrue(standaloneBg.isHidden)
    }

    func testIsTabBarAccessoryDetection() {
        let id = NSUserInterfaceItemIdentifier("thurmTabBar")

        let tagged = NSTitlebarAccessoryViewController()
        tagged.identifier = id
        XCTAssertTrue(AppKitSPI.isTabBarAccessory(tagged, identifier: id))

        let otherTagged = NSTitlebarAccessoryViewController()
        otherTagged.identifier = NSUserInterfaceItemIdentifier("other")
        otherTagged.view = NSTabBar(frame: .zero)
        XCTAssertFalse(AppKitSPI.isTabBarAccessory(otherTagged, identifier: id))

        let withTabBar = NSTitlebarAccessoryViewController()
        let host = NSView(frame: .zero)
        host.addSubview(NSTabBar(frame: .zero))
        withTabBar.view = host
        XCTAssertTrue(AppKitSPI.isTabBarAccessory(withTabBar, identifier: id))

        let joiningPlaceholder = NSTitlebarAccessoryViewController()
        joiningPlaceholder.layoutAttribute = .bottom
        joiningPlaceholder.view = NSView(frame: .zero)
        XCTAssertTrue(AppKitSPI.isTabBarAccessory(joiningPlaceholder, identifier: id))

        let nonPlaceholder = NSTitlebarAccessoryViewController()
        nonPlaceholder.layoutAttribute = .top
        nonPlaceholder.view = NSView(frame: .zero)
        XCTAssertFalse(AppKitSPI.isTabBarAccessory(nonPlaceholder, identifier: id))
    }

    func testSetTabBarHiddenFailsSoftAndHidesClipOrContainerOrTabBar() {
        let emptyTitlebar = NSTitlebarView(frame: .zero)
        XCTAssertFalse(AppKitSPI.setTabBarHidden(true, in: emptyTitlebar))

        let clipTree = makeSyntheticTabBarHierarchy(useContainer: false)
        XCTAssertTrue(AppKitSPI.setTabBarHidden(true, in: clipTree.titlebar))
        XCTAssertTrue(clipTree.clip.isHidden)
        XCTAssertTrue(AppKitSPI.setTabBarHidden(false, in: clipTree.titlebar))
        XCTAssertFalse(clipTree.clip.isHidden)

        let containerTree = makeSyntheticTabBarHierarchy(useContainer: true)
        XCTAssertTrue(AppKitSPI.setTabBarHidden(true, in: containerTree.titlebar))
        XCTAssertTrue(containerTree.clip.isHidden)

        let orphanTitlebar = NSTitlebarView(frame: .zero)
        let orphanTabBar = NSTabBar(frame: .zero)
        orphanTitlebar.addSubview(orphanTabBar)
        XCTAssertTrue(AppKitSPI.setTabBarHidden(true, in: orphanTitlebar))
        XCTAssertTrue(orphanTabBar.isHidden)
    }

    func testReparentTabBarIntoToolbarFailsSoftWhenAnyViewMissing() {
        // 1. Missing NSTabBar
        let noTabBar = makeSyntheticTabBarHierarchy()
        noTabBar.tabBar.removeFromSuperview()
        XCTAssertNil(AppKitSPI.reparentTabBarIntoToolbar(in: noTabBar.titlebar))
        XCTAssertTrue(noTabBar.clip.translatesAutoresizingMaskIntoConstraints)
        XCTAssertTrue(noTabBar.accessory.translatesAutoresizingMaskIntoConstraints)
        XCTAssertTrue(noTabBar.titlebar.constraints.isEmpty)

        // 2. Missing clip / container ancestor
        let noClip = makeSyntheticTabBarHierarchy()
        noClip.tabBar.removeFromSuperview()
        noClip.titlebar.addSubview(noClip.tabBar)
        XCTAssertNil(AppKitSPI.reparentTabBarIntoToolbar(in: noClip.titlebar))
        XCTAssertEqual(noClip.tabBar.frame.size.height, 24)
        XCTAssertTrue(noClip.titlebar.constraints.isEmpty)

        // 3. Missing NSToolbarView
        let noToolbar = makeSyntheticTabBarHierarchy()
        noToolbar.toolbarView.removeFromSuperview()
        XCTAssertNil(AppKitSPI.reparentTabBarIntoToolbar(in: noToolbar.titlebar))
        XCTAssertTrue(noToolbar.clip.translatesAutoresizingMaskIntoConstraints)
        XCTAssertEqual(noToolbar.tabBar.frame.size.height, 24)
        XCTAssertTrue(noToolbar.titlebar.constraints.isEmpty)

        // 4. Missing NSTabBarNewTabButton
        let noNewTabButton = makeSyntheticTabBarHierarchy()
        noNewTabButton.newTabButton.removeFromSuperview()
        XCTAssertNil(AppKitSPI.reparentTabBarIntoToolbar(in: noNewTabButton.titlebar))
        XCTAssertTrue(noNewTabButton.clip.translatesAutoresizingMaskIntoConstraints)
        XCTAssertEqual(noNewTabButton.tabBar.frame.size.height, 24)
        XCTAssertTrue(noNewTabButton.titlebar.constraints.isEmpty)
    }

    func testReparentTabBarIntoToolbarSucceedsWithClipAndContainer() {
        for useContainer in [false, true] {
            let tree = makeSyntheticTabBarHierarchy(useContainer: useContainer)
            let reparented = AppKitSPI.reparentTabBarIntoToolbar(in: tree.titlebar)

            XCTAssertTrue(reparented === tree.tabBar)
            XCTAssertEqual(tree.tabBar.frame.size.height, tree.newTabButton.frame.width)
            XCTAssertFalse(tree.clip.translatesAutoresizingMaskIntoConstraints)
            XCTAssertFalse(tree.accessory.translatesAutoresizingMaskIntoConstraints)

            let activeClipConstraints = tree.titlebar.constraints.filter {
                $0.isActive && ($0.firstItem === tree.clip || $0.secondItem === tree.clip)
            }
            let activeAccessoryConstraints = tree.clip.constraints.filter {
                $0.isActive && ($0.firstItem === tree.accessory || $0.secondItem === tree.accessory)
            }
            XCTAssertEqual(activeClipConstraints.count, 4)
            XCTAssertEqual(activeAccessoryConstraints.count, 4)
        }
    }

    // MARK: - macOS 27 Glass Suppression & CAPortalLayer Safety Tests

    func testSyncTabBarGlassSuppressesLayersAndInstallsSelectionCoverOnMacOS27() {
        let glass = makeSyntheticGlassHierarchy()
        let baseColor = NSColor(srgbRed: 0.1, green: 0.12, blue: 0.16, alpha: 1.0)

        let applied = AppKitSPI.syncTabBarGlass(
            in: glass.titlebar,
            baseColor: baseColor,
            selectedIndex: 1,
            osVersion: Self.macOS27
        )
        XCTAssertTrue(applied)

        XCTAssertTrue(glass.borderView.isHidden)
        XCTAssertTrue(glass.trackFilterLayer.isHidden)
        XCTAssertEqual(glass.trackFilterLayer.opacity, 0)

        for host in glass.hostingViews {
            XCTAssertTrue(host.isHidden)
            XCTAssertEqual(host.alphaValue, 0)
        }
        for portal in glass.portalLayers {
            XCTAssertFalse(portal.hidesSourceLayer)
        }
        for backdrop in glass.backdropLayers {
            XCTAssertTrue(backdrop.isHidden)
            XCTAssertEqual(backdrop.opacity, 0)
        }
        for sdf in glass.sdfLayers {
            XCTAssertTrue(sdf.isHidden)
            XCTAssertEqual(sdf.opacity, 0)
        }

        let cover0 = glass.glassViews[0].subviews.first { $0.identifier?.rawValue == "thurmTabGlassCover" }
        let cover1 = glass.glassViews[1].subviews.first { $0.identifier?.rawValue == "thurmTabGlassCover" }
        XCTAssertNotNil(cover0)
        XCTAssertNotNil(cover1)
        XCTAssertEqual(cover0?.layer?.zPosition, -1)
        XCTAssertEqual(cover0?.layer?.cornerRadius, glass.glassViews[0].bounds.height / 2)
        XCTAssertEqual(cover0?.layer?.backgroundColor, NSColor.clear.cgColor)
        XCTAssertNotEqual(cover1?.layer?.backgroundColor, NSColor.clear.cgColor)
        XCTAssertTrue(glass.glassViews[0].layer?.sublayers?.first === cover0?.layer)

        // Calling again updates the existing cover in place without duplicating it.
        XCTAssertTrue(AppKitSPI.syncTabBarGlass(
            in: glass.titlebar,
            baseColor: baseColor,
            selectedIndex: 0,
            osVersion: Self.macOS27
        ))
        XCTAssertEqual(
            glass.glassViews[0].subviews.filter { $0.identifier?.rawValue == "thurmTabGlassCover" }.count,
            1
        )
        XCTAssertNotEqual(cover0?.layer?.backgroundColor, NSColor.clear.cgColor)
        XCTAssertEqual(cover1?.layer?.backgroundColor, NSColor.clear.cgColor)

        // Light base color with no selected tab clears all covers and uses shadow highlight when selected.
        let lightColor = NSColor(srgbRed: 0.92, green: 0.93, blue: 0.95, alpha: 1.0)
        XCTAssertTrue(AppKitSPI.syncTabBarGlass(
            in: glass.titlebar,
            baseColor: lightColor,
            selectedIndex: nil,
            osVersion: Self.macOS27
        ))
        XCTAssertEqual(cover0?.layer?.backgroundColor, NSColor.clear.cgColor)
        XCTAssertEqual(cover1?.layer?.backgroundColor, NSColor.clear.cgColor)

        XCTAssertTrue(AppKitSPI.syncTabBarGlass(
            in: glass.titlebar,
            baseColor: lightColor,
            selectedIndex: 0,
            osVersion: Self.macOS27
        ))
        XCTAssertNotEqual(cover0?.layer?.backgroundColor, NSColor.clear.cgColor)

        // Returns false when NSTabBar is absent.
        let bareTitlebar = NSTitlebarView(frame: .zero)
        XCTAssertFalse(AppKitSPI.syncTabBarGlass(
            in: bareTitlebar,
            baseColor: baseColor,
            selectedIndex: 0,
            osVersion: Self.macOS27
        ))
    }

    func testReleasePortalSourcesHandlesSetterAndMissingSetterSafely() {
        let root = CALayer()
        let portalWithSetter = PortalLayerWithSetter()
        portalWithSetter.hidesSourceLayer = true
        let portalSetterOnly = PortalLayerSetterOnly()
        let portalWithoutSetter = PortalLayerWithoutSetter()
        let nonPortalWithSetter = NonPortalLayerWithSetter()
        nonPortalWithSetter.hidesSourceLayer = true

        root.addSublayer(portalWithSetter)
        root.addSublayer(portalSetterOnly)
        root.addSublayer(portalWithoutSetter)
        root.addSublayer(nonPortalWithSetter)

        AppKitSPI.releasePortalSources(in: root)

        XCTAssertFalse(portalWithSetter.hidesSourceLayer)
        XCTAssertEqual(portalSetterOnly.recordedHidesSourceLayer, false)
        XCTAssertTrue(nonPortalWithSetter.hidesSourceLayer)
    }

    func testHideGlassMaterialHidesMaterialsAndPreservesPortalSubtrees() throws {
        let backdrop = CABackdropLayer()
        XCTAssertFalse(AppKitSPI.hideGlassMaterial(in: backdrop))
        XCTAssertTrue(backdrop.isHidden)
        XCTAssertEqual(backdrop.opacity, 0)

        let sdf = SDFLayerStub()
        XCTAssertFalse(AppKitSPI.hideGlassMaterial(in: sdf))
        XCTAssertTrue(sdf.isHidden)
        XCTAssertEqual(sdf.opacity, 0)

        let filtered = CALayer()
        let blur = try XCTUnwrap(CIFilter(name: "CIGaussianBlur"))
        filtered.filters = [blur]
        XCTAssertFalse(AppKitSPI.hideGlassMaterial(in: filtered))
        XCTAssertTrue(filtered.isHidden)
        XCTAssertEqual(filtered.opacity, 0)

        let plain = CALayer()
        XCTAssertFalse(AppKitSPI.hideGlassMaterial(in: plain))
        XCTAssertFalse(plain.isHidden)
        XCTAssertEqual(plain.opacity, 1)

        // Subtree containing a portal must remain visible while sibling material layers are hidden.
        let container = SDFLayerStub()
        let portalBranch = CALayer()
        let portal = PortalLayerWithSetter()
        portalBranch.addSublayer(portal)
        let siblingBackdrop = CABackdropLayer()
        container.addSublayer(portalBranch)
        container.addSublayer(siblingBackdrop)

        XCTAssertTrue(AppKitSPI.hideGlassMaterial(in: container))
        XCTAssertFalse(container.isHidden)
        XCTAssertEqual(container.opacity, 1)
        XCTAssertFalse(portalBranch.isHidden)
        XCTAssertEqual(portalBranch.opacity, 1)
        XCTAssertFalse(portal.isHidden)
        XCTAssertTrue(siblingBackdrop.isHidden)
        XCTAssertEqual(siblingBackdrop.opacity, 0)
    }
}
