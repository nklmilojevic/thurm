import AppKit
import QuartzCore

/// Isolated adapter for all private AppKit and QuartzCore SPIs used by `TerminalWindow` and
/// `TitlebarDoubleClick`.
///
/// Centralizing private selectors, KVC lookups, and internal view/layer class names here keeps
/// `TerminalWindow` and `TitlebarDoubleClick` purely on public APIs and ensures every private
/// hook is version-guarded, capability-checked (`responds(to:)`), and paired with a safe public
/// fallback if Apple changes AppKit or QuartzCore internals in a future macOS release.
@MainActor
enum AppKitSPI {
    /// Fallback window corner radius used when AppKit does not expose a valid `_cornerRadius`.
    nonisolated static let defaultCornerRadius: CGFloat = 18

    private enum SelectorName {
        /// Private `NSWindow` getter returning the rounded corner radius used by macOS chrome.
        static let cornerRadius = "_cornerRadius"
        /// Private `NSWindow` action introduced on macOS 15 (Sequoia) for Window > Fill.
        static let zoomFill = "_zoomFill:"
        /// Private `CAPortalLayer` setter controlling whether the source layer stays hidden.
        static let setHidesSourceLayer = "setHidesSourceLayer:"
    }

    private enum KeyName {
        static let hidesSourceLayer = "hidesSourceLayer"
    }

    private enum ClassName {
        static let nsView = "NSView"
        static let titlebarView = "NSTitlebarView"
        static let toolbarFullScreenWindow = "NSToolbarFullScreenWindow"
        static let titlebarBackgroundView = "NSTitlebarBackgroundView"
        static let tabBar = "NSTabBar"
        /// macOS 26 (Tahoe) wraps titlebar accessories in `NSTitlebarAccessoryClipView`.
        static let tabBarClipView = "NSTitlebarAccessoryClipView"
        /// macOS 27 wraps titlebar accessories in `NSTitlebarAccessoryContainerView`.
        static let tabBarContainerView = "NSTitlebarAccessoryContainerView"
        static let toolbarView = "NSToolbarView"
        static let toolbarItemViewer = "NSToolbarItemViewer"
        static let newTabButton = "NSTabBarNewTabButton"
        static let tabButton = "NSTabButton"
        static let glassEffectView = "NSGlassEffectView"
        static let coreHostingViewPrefix = "_NSCoreHostingView"
        static let portalLayerSuffix = "PortalLayer"
        static let backdropLayer = "CABackdropLayer"
        static let sdfToken = "SDF"
    }

    private enum IdentifierName {
        static let tabBarAccessibilityBorder = "_tabBarAccessibilityBorderView"
        static let tabBarTrackFilterHost = "NSTabBarTrackFilterHost"
        static let tabGlassCover = NSUserInterfaceItemIdentifier("thurmTabGlassCover")
    }

    // MARK: - Window Geometry & Actions

    /// Returns the window's corner radius, or `0` when full screen.
    ///
    /// - SPI: `NSWindow._cornerRadius` (private KVC getter on macOS 15–27+).
    /// - Why: AppKit draws rounded corners without exposing public geometry to match metal/chrome
    ///   overlays cleanly against the window frame.
    /// - Fallback: Returns `fallback` (`defaultCornerRadius`, 18 pt) whenever the selector is
    ///   unavailable or returns a non-numeric, non-finite, or non-positive value.
    static func windowCornerRadius(
        for window: NSWindow,
        selector: Selector = NSSelectorFromString(SelectorName.cornerRadius),
        fallback: CGFloat = defaultCornerRadius
    ) -> CGFloat {
        if window.styleMask.contains(.fullScreen) { return 0 }
        let key = NSStringFromSelector(selector)
        guard !key.isEmpty, !key.contains(":"), window.responds(to: selector) else {
            return fallback
        }
        let raw = window.value(forKey: key)
        let radius: CGFloat?
        if let number = raw as? NSNumber {
            // Reject CFBoolean (`true`/`false` bridges to NSNumber) so booleans are not read as 1.0.
            if CFGetTypeID(number) == CFBooleanGetTypeID() {
                radius = nil
            } else {
                radius = CGFloat(number.doubleValue)
            }
        } else if let value = raw as? CGFloat {
            radius = value
        } else {
            radius = nil
        }
        guard let radius, radius.isFinite, radius > 0, radius <= 1024 else {
            return fallback
        }
        return radius
    }

    /// Invokes AppKit's private Window > Fill action when available, falling back to public zoom.
    ///
    /// - SPI: `NSWindow._zoomFill:` (macOS 15+ Sequoia and later, where System Settings offers
    ///   "Fill" as a titlebar double-click action without a public `NSWindow` method).
    /// - Fallback: Calls public `window.performZoom(nil)` and returns `false` if the selector is
    ///   absent.
    @discardableResult
    static func performZoomFill(
        on window: NSWindow,
        selector: Selector = NSSelectorFromString(SelectorName.zoomFill)
    ) -> Bool {
        if window.responds(to: selector) {
            _ = window.perform(selector, with: nil)
            return true
        }
        window.performZoom(nil)
        return false
    }

    // MARK: - Titlebar & NSTabBar Discovery / Layout

    /// Discovers the `NSTitlebarView` hosting the window's titlebar controls and toolbar.
    ///
    /// - SPI: `NSTitlebarView`, plus `NSToolbarFullScreenWindow` (macOS 14–27+): in full screen,
    ///   AppKit moves the titlebar out of the window's theme frame into an auxiliary
    ///   `NSToolbarFullScreenWindow` whose `parent` points back to the owning window.
    /// - Fallback: Returns `nil` when `NSTitlebarView` cannot be located (and safely handles a
    ///   `nil` `NSApp` in headless tests), leaving callers to skip titlebar customization.
    static func titlebarView(for window: NSWindow, windows: [NSWindow]? = nil) -> NSView? {
        if window.styleMask.contains(.fullScreen) {
            let candidateWindows = windows ?? (NSApp as NSApplication?)?.windows ?? []
            for candidate in candidateWindows
            where isClass(candidate, named: ClassName.toolbarFullScreenWindow) && candidate.parent === window {
                if let contentView = candidate.contentView,
                   let view = firstDescendant(in: rootView(of: contentView), className: ClassName.titlebarView) {
                    return view
                }
            }
        }
        guard let contentView = window.contentView else { return nil }
        return firstDescendant(in: rootView(of: contentView), className: ClassName.titlebarView)
    }

    /// Hides AppKit's `NSTitlebarBackgroundView` material layer so custom titlebar tinting shows.
    ///
    /// - SPI: `NSTitlebarBackgroundView` (macOS 14–27+).
    /// - Fallback: Returns `false` with no mutation if absent; the window retains stock titlebar
    ///   material.
    @discardableResult
    static func hideTitlebarBackground(in titlebarView: NSView) -> Bool {
        let searchRoot = titlebarView.superview ?? titlebarView
        guard let background = firstDescendant(in: searchRoot, className: ClassName.titlebarBackgroundView) else {
            return false
        }
        background.isHidden = true
        return true
    }

    /// Identifies whether an `NSTitlebarAccessoryViewController` hosts the native window tab bar.
    ///
    /// - SPI: `NSTabBar` class lookup inside the accessory view, plus AppKit's transient empty
    ///   `.bottom` `NSView` placeholder inserted when a window joins an existing tab group.
    /// - Fallback: Returns `false` for unrecognized accessories so non-tabbar accessories pass
    ///   through untouched.
    static func isTabBarAccessory(
        _ vc: NSTitlebarAccessoryViewController,
        identifier: NSUserInterfaceItemIdentifier
    ) -> Bool {
        if vc.identifier == identifier { return true }
        guard vc.identifier == nil else { return false }
        if isClass(vc.view, named: ClassName.tabBar)
            || firstDescendant(in: vc.view, className: ClassName.tabBar) != nil {
            return true
        }
        // A window joining an existing group first gets an empty placeholder view.
        return vc.layoutAttribute == .bottom
            && isClass(vc.view, named: ClassName.nsView)
            && vc.view.subviews.isEmpty
    }

    /// Hides or reveals the native `NSTabBar` container inside `titlebarView`.
    ///
    /// - SPI: `NSTabBar`, `NSTitlebarAccessoryClipView` (macOS 26), and
    ///   `NSTitlebarAccessoryContainerView` (macOS 27+).
    /// - Why: Once moved into the toolbar row, hiding only the accessory controller leaves its
    ///   re-anchored container visible.
    /// - Fallback: Returns `false` without mutating views if `NSTabBar` is absent.
    @discardableResult
    static func setTabBarHidden(_ hidden: Bool, in titlebarView: NSView) -> Bool {
        guard let tabBar = firstDescendant(in: titlebarView, className: ClassName.tabBar) else {
            return false
        }
        let container = firstAncestor(of: tabBar, className: ClassName.tabBarClipView)
            ?? firstAncestor(of: tabBar, className: ClassName.tabBarContainerView)
        (container ?? tabBar).isHidden = hidden
        return true
    }

    /// Discovers AppKit's `NSToolbarView` inside `titlebarView` when present.
    static func toolbarView(in titlebarView: NSView) -> NSView? {
        firstDescendant(in: titlebarView, className: ClassName.toolbarView)
    }

    /// Returns the enclosing `NSToolbarItemViewer` for `control` when present (macOS 26/27+
    /// Liquid Glass bounds the capsule slightly past the inner button/control).
    ///
    /// - SPI: `NSToolbarItemViewer` superview class check.
    /// - Fallback: Returns `nil` when `control` is not directly inside an `NSToolbarItemViewer`.
    static func toolbarItemViewer(for control: NSView) -> NSView? {
        guard let superview = control.superview,
              isClass(superview, named: ClassName.toolbarItemViewer)
        else { return nil }
        return superview
    }

    /// Re-anchors the native `NSTabBar` accessory container into `NSToolbarView` next to the
    /// traffic lights (macOS 26+ "tabs in the titlebar").
    ///
    /// - SPI: `NSTabBar`, `NSTitlebarAccessoryClipView` (macOS 26) /
    ///   `NSTitlebarAccessoryContainerView` (macOS 27+), `NSToolbarView`, and `NSTabBarNewTabButton`.
    /// - Fallback: Verifies every required view exists before mutating anything; if any view is
    ///   missing, returns `nil` cleanly so AppKit's stock tab bar below the titlebar remains intact.
    static func reparentTabBarIntoToolbar(in titlebarView: NSView) -> NSView? {
        guard let tabBar = firstDescendant(in: titlebarView, className: ClassName.tabBar),
              let clip = firstAncestor(of: tabBar, className: ClassName.tabBarClipView)
                  ?? firstAncestor(of: tabBar, className: ClassName.tabBarContainerView),
              let accessory = clip.subviews.first,
              let toolbarView = firstDescendant(in: titlebarView, className: ClassName.toolbarView),
              let newTabButton = firstDescendant(in: titlebarView, className: ClassName.newTabButton)
        else { return nil }

        tabBar.frame.size.height = newTabButton.frame.width
        clip.translatesAutoresizingMaskIntoConstraints = false
        accessory.translatesAutoresizingMaskIntoConstraints = false
        // 70pt clears the traffic lights.
        NSLayoutConstraint.activate([
            clip.leftAnchor.constraint(equalTo: toolbarView.leftAnchor, constant: 70),
            clip.rightAnchor.constraint(equalTo: toolbarView.rightAnchor),
            clip.topAnchor.constraint(equalTo: toolbarView.topAnchor, constant: 2),
            clip.heightAnchor.constraint(equalTo: toolbarView.heightAnchor),
            accessory.leftAnchor.constraint(equalTo: clip.leftAnchor),
            accessory.rightAnchor.constraint(equalTo: clip.rightAnchor),
            accessory.topAnchor.constraint(equalTo: clip.topAnchor),
            accessory.heightAnchor.constraint(equalTo: clip.heightAnchor),
        ])
        clip.needsLayout = true
        accessory.needsLayout = true
        return tabBar
    }

    // MARK: - macOS 27+ NSTabBar Glass & Portal Suppression

    /// Returns whether the running macOS version requires suppressing `NSTabBar` glass/filter
    /// material layers (macOS 27 and later).
    static func supportsTabBarGlassSuppression(
        osVersion: OperatingSystemVersion = ProcessInfo.processInfo.operatingSystemVersion
    ) -> Bool {
        osVersion.majorVersion >= 27
    }

    /// Suppresses macOS 27+ `NSTabBar` glass/filter layers and paints a flat selection pill matching
    /// `baseColor`.
    ///
    /// - SPI: macOS 27+ `_tabBarAccessibilityBorderView`, `NSTabBarTrackFilterHost` layer,
    ///   `NSTabButton`, `NSGlassEffectView`, `_NSCoreHostingView*`, `CABackdropLayer`, SDF layers,
    ///   and `CAPortalLayer.hidesSourceLayer`.
    /// - Why: On macOS 27 `NSTabBar` renders grey backdrop/SDF glass that ignores titlebar tinting,
    ///   and portals tab titles via `CAPortalLayer` whose `hidesSourceLayer` defaults to `true`.
    /// - Fallback: On macOS < 27 or when `NSTabBar` is absent, returns `false` without mutating any
    ///   view or layer.
    @discardableResult
    static func syncTabBarGlass(
        in titlebarView: NSView,
        baseColor: NSColor,
        selectedIndex: Int?,
        osVersion: OperatingSystemVersion = ProcessInfo.processInfo.operatingSystemVersion
    ) -> Bool {
        guard supportsTabBarGlassSuppression(osVersion: osVersion),
              let tabBar = firstDescendant(in: titlebarView, className: ClassName.tabBar)
        else { return false }

        // Raw CALayer changes animate implicitly: a 250ms grey fade on every rebuild.
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        defer { CATransaction.commit() }

        // AppKit can keep several tracks around while animating: walk the whole bar. The track
        // also carries a thin rim drawn by its accessibility border view.
        for border in allDescendants(of: tabBar)
        where border.identifier?.rawValue == IdentifierName.tabBarAccessibilityBorder {
            border.isHidden = true
        }
        if let root = tabBar.layer {
            forEachLayer(in: root) { layer in
                if layer.name == IdentifierName.tabBarTrackFilterHost {
                    layer.isHidden = true
                    layer.opacity = 0
                }
            }
        }

        let isLight = luminance(baseColor.rgb) >= 0.5
        let highlight = (isLight ? baseColor.shadow(withLevel: 0.06) : baseColor.highlight(withLevel: 0.08))?.cgColor
            ?? baseColor.cgColor

        let buttons = descendants(in: tabBar, className: ClassName.tabButton).sorted { $0.frame.minX < $1.frame.minX }
        for (index, button) in buttons.enumerated() {
            guard let glass = firstDescendant(in: button, className: ClassName.glassEffectView) else { continue }
            // The renderer also portals the tab content, so only its material layers go.
            for sub in glass.subviews where isCoreHostingView(sub) {
                if let layer = sub.layer {
                    hideGlassMaterial(in: layer)
                    releasePortalSources(in: layer)
                }
                sub.isHidden = true
                sub.alphaValue = 0
            }

            // Our own selection highlight, beneath the tab content.
            let cover: NSView
            if let existing = glass.subviews.first(where: { $0.identifier == IdentifierName.tabGlassCover }) {
                cover = existing
            } else {
                cover = NSView(frame: glass.bounds)
                cover.identifier = IdentifierName.tabGlassCover
                cover.wantsLayer = true
                cover.translatesAutoresizingMaskIntoConstraints = false
                glass.addSubview(cover, positioned: .below, relativeTo: glass.subviews.first)
                NSLayoutConstraint.activate([
                    cover.leadingAnchor.constraint(equalTo: glass.leadingAnchor),
                    cover.trailingAnchor.constraint(equalTo: glass.trailingAnchor),
                    cover.topAnchor.constraint(equalTo: glass.topAnchor),
                    cover.bottomAnchor.constraint(equalTo: glass.bottomAnchor),
                ])
            }
            if let coverLayer = cover.layer, let host = glass.layer, host.sublayers?.first !== coverLayer {
                coverLayer.removeFromSuperlayer()
                host.insertSublayer(coverLayer, at: 0)
            }
            cover.layer?.zPosition = -1
            cover.layer?.cornerRadius = glass.bounds.height / 2
            cover.layer?.backgroundColor = index == selectedIndex ? highlight : NSColor.clear.cgColor
        }
        return true
    }

    /// Clears `hidesSourceLayer` on `CAPortalLayer` sublayers so tab titles stay visible when
    /// their hosting glass renderer is hidden.
    ///
    /// - SPI: `CAPortalLayer` (`*PortalLayer` suffix) and `setHidesSourceLayer:`.
    /// - Safety: Guards both class suffix and `responds(to:)` before KVC mutation so missing
    ///   selectors never raise `NSUndefinedKeyException`.
    static func releasePortalSources(in layer: CALayer) {
        let setter = NSSelectorFromString(SelectorName.setHidesSourceLayer)
        if isPortalLayer(layer), layer.responds(to: setter) {
            layer.setValue(false, forKey: KeyName.hidesSourceLayer)
        }
        for sub in layer.sublayers ?? [] {
            releasePortalSources(in: sub)
        }
    }

    /// Hides backdrop, SDF, and filtered material layers under a glass renderer while preserving
    /// any subtree containing a portal layer. Returns `true` if `layer` or a descendant is a
    /// portal layer.
    @discardableResult
    static func hideGlassMaterial(in layer: CALayer) -> Bool {
        if isPortalLayer(layer) { return true }
        var hasPortal = false
        for sub in layer.sublayers ?? [] {
            if hideGlassMaterial(in: sub) {
                hasPortal = true
            }
        }
        if hasPortal { return true }
        let objcName = NSStringFromClass(type(of: layer))
        let swiftName = String(describing: type(of: layer))
        let isBackdrop = objcName == ClassName.backdropLayer || swiftName == ClassName.backdropLayer
        let isSDF = objcName.contains(ClassName.sdfToken) || swiftName.contains(ClassName.sdfToken)
        let hasFilters = !(layer.filters ?? []).isEmpty
        if isBackdrop || hasFilters || isSDF {
            layer.isHidden = true
            layer.opacity = 0
        }
        return false
    }

    // MARK: - Private Hierarchy Helpers

    private static func isPortalLayer(_ layer: CALayer) -> Bool {
        NSStringFromClass(type(of: layer)).hasSuffix(ClassName.portalLayerSuffix)
            || String(describing: type(of: layer)).hasSuffix(ClassName.portalLayerSuffix)
    }

    private static func isCoreHostingView(_ view: NSView) -> Bool {
        NSStringFromClass(type(of: view)).hasPrefix(ClassName.coreHostingViewPrefix)
            || String(describing: type(of: view)).hasPrefix(ClassName.coreHostingViewPrefix)
    }

    /// Also matches private Swift classes, whose `NSStringFromClass` is mangled
    /// (`_TtC6AppKit…24NSSubduedGlassEffectView`).
    private static func isClass(_ object: AnyObject, named name: String) -> Bool {
        NSStringFromClass(type(of: object)) == name || String(describing: type(of: object)) == name
    }

    /// The top of this view's hierarchy (the window's theme frame).
    private static func rootView(of view: NSView) -> NSView {
        var current = view
        while let parent = current.superview {
            current = parent
        }
        return current
    }

    private static func firstDescendant(in view: NSView, className name: String) -> NSView? {
        for sub in view.subviews {
            if isClass(sub, named: name) { return sub }
            if let found = firstDescendant(in: sub, className: name) { return found }
        }
        return nil
    }

    private static func descendants(in view: NSView, className name: String) -> [NSView] {
        var out: [NSView] = []
        for sub in view.subviews {
            if isClass(sub, named: name) { out.append(sub) }
            out += descendants(in: sub, className: name)
        }
        return out
    }

    private static func allDescendants(of view: NSView) -> [NSView] {
        var out: [NSView] = []
        for sub in view.subviews {
            out.append(sub)
            out += allDescendants(of: sub)
        }
        return out
    }

    private static func firstAncestor(of view: NSView, className name: String) -> NSView? {
        var current = view.superview
        while let ancestor = current {
            if isClass(ancestor, named: name) { return ancestor }
            current = ancestor.superview
        }
        return nil
    }

    private static func forEachLayer(in layer: CALayer, _ body: (CALayer) -> Void) {
        body(layer)
        for sub in layer.sublayers ?? [] {
            forEachLayer(in: sub, body)
        }
    }
}
