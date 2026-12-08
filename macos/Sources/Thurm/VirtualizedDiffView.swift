import AppKit
import CoreText
import Observation
import SwiftUI

// MARK: - Synchronized Column Scroll Coordinator (Compare Arena)

@MainActor
@Observable
final class DiffScrollSyncCoordinator {
    @ObservationIgnored private let scrollViews = NSHashTable<DiffScrollView>.weakObjects()
    @ObservationIgnored private(set) var verticalOffset: CGFloat = 0
    @ObservationIgnored private var isSyncing = false

    func register(_ scrollView: DiffScrollView) {
        scrollView.syncCoordinator = self
        if !scrollViews.contains(scrollView) {
            scrollViews.add(scrollView)
        }
        guard !isSyncing else { return }
        isSyncing = true
        defer { isSyncing = false }
        applyVerticalOffset(verticalOffset, to: scrollView)
    }

    func unregister(_ scrollView: DiffScrollView) {
        scrollViews.remove(scrollView)
        if scrollView.syncCoordinator === self {
            scrollView.syncCoordinator = nil
        }
    }

    func scrollViewDidScroll(_ source: DiffScrollView) {
        guard !isSyncing else { return }
        isSyncing = true
        defer { isSyncing = false }

        let sourceY = max(0, source.contentView.bounds.origin.y)
        verticalOffset = sourceY
        for other in scrollViews.allObjects where other !== source {
            applyVerticalOffset(sourceY, to: other)
        }
    }

    func syncVerticalOffsetIfNeeded(for scrollView: DiffScrollView) {
        guard !isSyncing else { return }
        isSyncing = true
        defer { isSyncing = false }
        applyVerticalOffset(verticalOffset, to: scrollView)
    }

    func resetVerticalOffset() {
        guard !isSyncing else {
            verticalOffset = 0
            return
        }
        isSyncing = true
        defer { isSyncing = false }
        verticalOffset = 0
        for scrollView in scrollViews.allObjects {
            let clip = scrollView.contentView
            let currentX = clip.bounds.origin.x
            if abs(clip.bounds.origin.y) > 0.5 {
                clip.setBoundsOrigin(NSPoint(x: currentX, y: 0))
                scrollView.reflectScrolledClipView(clip)
                scrollView.diffContentView.handleVisibleRectChanged()
            }
        }
    }

    private func applyVerticalOffset(_ targetOffset: CGFloat, to scrollView: DiffScrollView) {
        let clip = scrollView.contentView
        let docHeight = scrollView.documentView?.bounds.height ?? 0
        let maxY = max(0, docHeight - clip.bounds.height)
        let clampedY = min(max(0, targetOffset), maxY)
        let current = clip.bounds.origin
        if abs(current.y - clampedY) > 0.5 {
            clip.setBoundsOrigin(NSPoint(x: current.x, y: clampedY))
            scrollView.reflectScrolledClipView(clip)
            scrollView.diffContentView.handleVisibleRectChanged()
        }
    }
}

// MARK: - Diff Terminal Font Specification

struct DiffFontSpec: FontSettings, Equatable, Sendable {
    var fontFamily: String
    var fontStyle: String?
    var fontFallback: [String]
    var fontFeatures: [String]
    var nerdFontSymbols: Bool
    var fontSize: CGFloat = 14

    var fontFamilyBold: String? { nil }
    var fontFamilyItalic: String? { nil }
    var fontFamilyBoldItalic: String? { nil }
    var lineHeight: CGFloat { 1 }
    var letterSpacing: CGFloat { 0 }
    var fontThicken: Bool { true }
    var thickenStrength: CGFloat { 1 }

    @MainActor
    static func current(
        config: AppConfig = SessionManager.shared.config,
        fontSize: CGFloat? = nil
    ) -> DiffFontSpec {
        let resolvedSize = fontSize
            ?? (config === SessionManager.shared.config ? SessionManager.shared.effectiveFontSize : config.fontSize)
        return DiffFontSpec(
            fontFamily: config.fontFamily,
            fontStyle: config.fontStyle,
            fontFallback: config.fontFallback,
            fontFeatures: config.fontFeatures,
            nerdFontSymbols: config.nerdFontSymbols,
            fontSize: resolvedSize
        )
    }
}

// MARK: - SwiftUI Wrapper

struct MacVirtualizedDiffView: NSViewRepresentable {
    let document: ParsedDiffDocument
    let filePath: String?
    let chrome: ChromePalette
    let chromeColors: ChromeColors
    var increaseContrast: Bool? = nil
    var fontSize: CGFloat = 16
    var fontSpec: DiffFontSpec? = nil
    var showLineNumbers: Bool = true
    var selectedLineIndices: ClosedRange<Int>? = nil
    var hasRangeAnchor: Bool = false
    var maxEmbeddedHeight: CGFloat? = nil
    var alwaysShowHorizontalScroller: Bool = false
    var scrollSyncCoordinator: DiffScrollSyncCoordinator? = nil
    var preservedScrollOffset: CGPoint? = nil
    var onScrollOffsetChange: ((CGPoint) -> Void)? = nil
    var onReviewHunk: ((DiffLine.HunkHeaderInfo) -> Void)? = nil
    var onTapLine: ((Int, Bool) -> Void)? = nil

    @MainActor
    final class Coordinator {
        weak var registeredCoordinator: DiffScrollSyncCoordinator?
        var lastDocumentFingerprint: UInt64?
        var lastPatchByteCount: Int?
        var lastLineCount: Int?
        var didApplyInitialScroll = false
    }

    func makeCoordinator() -> Coordinator {
        Coordinator()
    }

    func makeNSView(context: Context) -> DiffScrollView {
        let scrollView = DiffScrollView()
        scrollView.backgroundColor = chrome.canvas
        scrollView.maxEmbeddedHeight = maxEmbeddedHeight
        scrollView.alwaysShowHorizontalScroller = alwaysShowHorizontalScroller
        scrollView.onScrollOffsetChange = onScrollOffsetChange

        scrollView.diffContentView.configure(
            document: document,
            filePath: filePath,
            chrome: chrome,
            chromeColors: chromeColors,
            increaseContrast: increaseContrast,
            fontSize: fontSize,
            fontSpec: fontSpec,
            showLineNumbers: showLineNumbers,
            selectedLineIndices: selectedLineIndices,
            hasRangeAnchor: hasRangeAnchor,
            onReviewHunk: onReviewHunk,
            onTapLine: onTapLine
        )
        scrollView.updateVerticalScrollerVisibility(viewportWidth: 300)
        scrollView.diffContentView.syncFrameToClipView(scrollView.contentView.bounds.size)

        if let scrollSyncCoordinator {
            scrollSyncCoordinator.register(scrollView)
            context.coordinator.registeredCoordinator = scrollSyncCoordinator
        }
        context.coordinator.lastDocumentFingerprint = document.contentFingerprint
        context.coordinator.lastPatchByteCount = document.patchByteCount
        context.coordinator.lastLineCount = document.lines.count

        if let preservedScrollOffset {
            scrollView.applyPreservedScrollOffset(preservedScrollOffset)
        }
        context.coordinator.didApplyInitialScroll = true
        return scrollView
    }

    func updateNSView(_ nsView: DiffScrollView, context: Context) {
        nsView.backgroundColor = chrome.canvas
        nsView.maxEmbeddedHeight = maxEmbeddedHeight
        nsView.alwaysShowHorizontalScroller = alwaysShowHorizontalScroller
        nsView.onScrollOffsetChange = onScrollOffsetChange

        if context.coordinator.registeredCoordinator !== scrollSyncCoordinator {
            context.coordinator.registeredCoordinator?.unregister(nsView)
            scrollSyncCoordinator?.register(nsView)
            context.coordinator.registeredCoordinator = scrollSyncCoordinator
        }

        let documentChanged =
            context.coordinator.lastDocumentFingerprint != document.contentFingerprint
            || context.coordinator.lastPatchByteCount != document.patchByteCount
            || context.coordinator.lastLineCount != document.lines.count

        nsView.diffContentView.configure(
            document: document,
            filePath: filePath,
            chrome: chrome,
            chromeColors: chromeColors,
            increaseContrast: increaseContrast,
            fontSize: fontSize,
            fontSpec: fontSpec,
            showLineNumbers: showLineNumbers,
            selectedLineIndices: selectedLineIndices,
            hasRangeAnchor: hasRangeAnchor,
            onReviewHunk: onReviewHunk,
            onTapLine: onTapLine
        )

        let viewportWidth = nsView.bounds.width > 0 ? nsView.bounds.width : 300
        nsView.updateVerticalScrollerVisibility(viewportWidth: viewportWidth)
        nsView.diffContentView.syncFrameToClipView(nsView.contentView.bounds.size)
        scrollSyncCoordinator?.syncVerticalOffsetIfNeeded(for: nsView)

        if documentChanged || !context.coordinator.didApplyInitialScroll {
            context.coordinator.lastDocumentFingerprint = document.contentFingerprint
            context.coordinator.lastPatchByteCount = document.patchByteCount
            context.coordinator.lastLineCount = document.lines.count
            context.coordinator.didApplyInitialScroll = true
            if let preservedScrollOffset {
                nsView.applyPreservedScrollOffset(preservedScrollOffset)
            }
        }
    }

    static func dismantleNSView(_ nsView: DiffScrollView, coordinator: Coordinator) {
        coordinator.registeredCoordinator?.unregister(nsView)
        coordinator.registeredCoordinator = nil
        nsView.onScrollOffsetChange = nil
        nsView.diffContentView.cancelHighlighting()
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: DiffScrollView, context: Context) -> CGSize? {
        let proposedWidth: CGFloat = proposal.width.flatMap { $0.isFinite ? max(1, $0) : nil } ?? 300
        let contentWidth = nsView.diffContentView.contentWidth
        let contentHeight = nsView.diffContentView.contentHeight
        let needsHorizontalScroll = contentWidth > proposedWidth
        let legacyHScrollerHeight: CGFloat = (needsHorizontalScroll && nsView.scrollerStyle == .legacy)
            ? NSScroller.scrollerWidth(
                for: nsView.horizontalScroller?.controlSize ?? .regular,
                scrollerStyle: .legacy
            )
            : 0

        nsView.updateVerticalScrollerVisibility(
            viewportWidth: proposedWidth,
            legacyHScrollerHeight: legacyHScrollerHeight
        )

        if let maxEmbeddedHeight {
            let height = min(maxEmbeddedHeight, max(24, contentHeight + legacyHScrollerHeight))
            return CGSize(width: proposedWidth, height: height)
        }

        if let w = proposal.width, w.isFinite, let h = proposal.height, h.isFinite {
            return CGSize(width: max(1, w), height: max(24, h))
        }
        return nil
    }
}

// MARK: - AppKit Scroll Container

@MainActor
final class DiffScrollView: NSScrollView {
    let diffContentView: DiffContentView
    weak var syncCoordinator: DiffScrollSyncCoordinator?
    var maxEmbeddedHeight: CGFloat? = nil
    var alwaysShowHorizontalScroller: Bool = false
    var onScrollOffsetChange: ((CGPoint) -> Void)?

    private var suppressScrollNotifications = false
    private var didFlashHorizontalScroller = false
    private nonisolated(unsafe) var boundsObserver: NSObjectProtocol?
    private nonisolated(unsafe) var frameObserver: NSObjectProtocol?

    override init(frame frameRect: NSRect) {
        self.diffContentView = DiffContentView(frame: frameRect)
        super.init(frame: frameRect)

        drawsBackground = true
        borderType = .noBorder
        autohidesScrollers = true
        hasHorizontalScroller = true
        hasVerticalScroller = true
        contentView.copiesOnScroll = false
        contentView.postsBoundsChangedNotifications = true
        contentView.postsFrameChangedNotifications = true
        documentView = diffContentView

        boundsObserver = NotificationCenter.default.addObserver(
            forName: NSView.boundsDidChangeNotification,
            object: contentView,
            queue: nil
        ) { [weak self] _ in
            if Thread.isMainThread {
                MainActor.assumeIsolated {
                    self?.handleClipBoundsDidChange()
                }
            } else {
                DispatchQueue.main.async { [weak self] in
                    MainActor.assumeIsolated {
                        self?.handleClipBoundsDidChange()
                    }
                }
            }
        }

        frameObserver = NotificationCenter.default.addObserver(
            forName: NSView.frameDidChangeNotification,
            object: contentView,
            queue: nil
        ) { [weak self] _ in
            if Thread.isMainThread {
                MainActor.assumeIsolated {
                    self?.diffContentView.handleVisibleRectChanged()
                }
            } else {
                DispatchQueue.main.async { [weak self] in
                    MainActor.assumeIsolated {
                        self?.diffContentView.handleVisibleRectChanged()
                    }
                }
            }
        }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    deinit {
        if let boundsObserver {
            NotificationCenter.default.removeObserver(boundsObserver)
        }
        if let frameObserver {
            NotificationCenter.default.removeObserver(frameObserver)
        }
    }

    override func layout() {
        let wasSuppressing = suppressScrollNotifications
        suppressScrollNotifications = true
        defer { suppressScrollNotifications = wasSuppressing }

        diffContentView.syncFrameToClipView(bounds.size)
        super.layout()
        diffContentView.syncFrameToClipView(contentView.bounds.size)
        let width = contentView.bounds.width > 0 ? contentView.bounds.width : bounds.width
        updateVerticalScrollerVisibility(viewportWidth: width)
        syncCoordinator?.syncVerticalOffsetIfNeeded(for: self)
        diffContentView.handleVisibleRectChanged()
    }

    func updateVerticalScrollerVisibility(viewportWidth: CGFloat, legacyHScrollerHeight: CGFloat? = nil) {
        let effectiveWidth = max(1, viewportWidth)
        let needsHorizontalScroll = diffContentView.contentWidth > effectiveWidth + 0.5
        if hasHorizontalScroller != needsHorizontalScroll {
            hasHorizontalScroller = needsHorizontalScroll
        }
        let targetAutohides = !(alwaysShowHorizontalScroller && needsHorizontalScroll)
        if autohidesScrollers != targetAutohides {
            autohidesScrollers = targetAutohides
        }
        if alwaysShowHorizontalScroller && needsHorizontalScroll && !didFlashHorizontalScroller && window != nil {
            didFlashHorizontalScroller = true
            flashScrollers()
        } else if !needsHorizontalScroll {
            didFlashHorizontalScroller = false
        }

        let legacyHeight: CGFloat
        if let legacyHScrollerHeight {
            legacyHeight = legacyHScrollerHeight
        } else if needsHorizontalScroll && scrollerStyle == .legacy {
            legacyHeight = NSScroller.scrollerWidth(
                for: horizontalScroller?.controlSize ?? .regular,
                scrollerStyle: .legacy
            )
        } else {
            legacyHeight = 0
        }

        let shouldShowVertical: Bool
        if let maxEmbeddedHeight {
            shouldShowVertical = (diffContentView.contentHeight + legacyHeight) > maxEmbeddedHeight
        } else {
            shouldShowVertical = true
        }
        if hasVerticalScroller != shouldShowVertical {
            hasVerticalScroller = shouldShowVertical
        }
    }

    func applyPreservedScrollOffset(_ offset: CGPoint) {
        diffContentView.syncFrameToClipView(contentView.bounds.size)
        let docSize = diffContentView.bounds.size
        let clipSize = contentView.bounds.size
        let maxX = max(0, docSize.width - clipSize.width)
        let maxY = max(0, docSize.height - clipSize.height)
        let clamped = NSPoint(
            x: min(max(0, offset.x), maxX),
            y: min(max(0, offset.y), maxY)
        )
        guard abs(contentView.bounds.origin.x - clamped.x) > 0.5
                || abs(contentView.bounds.origin.y - clamped.y) > 0.5 else {
            return
        }
        suppressScrollNotifications = true
        defer { suppressScrollNotifications = false }
        contentView.setBoundsOrigin(clamped)
        reflectScrolledClipView(contentView)
        diffContentView.handleVisibleRectChanged()
    }

    override func scrollWheel(with event: NSEvent) {
        if !hasVerticalScroller,
           abs(event.scrollingDeltaY) > abs(event.scrollingDeltaX),
           let docView = documentView,
           docView.bounds.height <= contentView.bounds.height + 0.5 {
            nextResponder?.scrollWheel(with: event)
            return
        }
        super.scrollWheel(with: event)
    }

    private func handleClipBoundsDidChange() {
        diffContentView.handleVisibleRectChanged()
        guard !suppressScrollNotifications else { return }
        syncCoordinator?.scrollViewDidScroll(self)
        onScrollOffsetChange?(contentView.bounds.origin)
    }
}

// MARK: - Virtualized Flipped Document View

@MainActor
final class DiffContentView: NSView, NSUserInterfaceValidations {
    static let maxRenderedLineChars = 4_096
    static let maxCachedLines = 512
    static let viewportHighlightOverscanRows = 40
    static let horizontalPadding: CGFloat = 8
    static let verticalPadding: CGFloat = 4
    static let gutterGap: CGFloat = 3
    static let gutterCodeSpacing: CGFloat = 6
    static let reviewHunkPillSpacing: CGFloat = 8
    static let reviewHunkPillWidth: CGFloat = 96

    struct TextPosition: Comparable, Equatable {
        let row: Int
        let utf16Offset: Int

        static func < (lhs: TextPosition, rhs: TextPosition) -> Bool {
            if lhs.row != rhs.row {
                return lhs.row < rhs.row
            }
            return lhs.utf16Offset < rhs.utf16Offset
        }
    }

    private struct CachedLineRender {
        let ctLine: CTLine
        let attribution: SyntaxHighlighter.RenderedLineAttribution
        let width: CGFloat
    }

    @MainActor
    private struct ThemeStyle {
        var canvas: NSColor
        var contentPrimary: NSColor
        var contentTertiary: NSColor
        var accent: NSColor
        var success: NSColor
        var danger: NSColor
        var info: NSColor
        var isDark: Bool
        var increaseContrast: Bool
        var chromeColors: ChromeColors
        var syntaxPalette: SyntaxHighlighter.NSColorPalette

        init(chrome: ChromePalette, chromeColors: ChromeColors, increaseContrast: Bool) {
            self.canvas = chrome.canvas
            self.contentPrimary = chrome.contentPrimary
            self.contentTertiary = chrome.contentTertiary
            self.accent = chrome.accent
            self.success = chrome.success
            self.danger = chrome.danger
            self.info = chrome.info
            self.isDark = chrome.isDark
            self.increaseContrast = increaseContrast
            self.chromeColors = chromeColors
            self.syntaxPalette = SyntaxHighlighter.NSColorPalette(
                chrome: chromeColors,
                background: chromeColors.canvas,
                increasedContrast: increaseContrast
            )
        }
    }

    override var isFlipped: Bool { true }
    override var isOpaque: Bool { true }
    override var acceptsFirstResponder: Bool { true }
    override class var isCompatibleWithResponsiveScrolling: Bool { true }

    private(set) var document: ParsedDiffDocument = .empty
    private(set) var filePath: String?
    private(set) var language: SyntaxHighlighter.Language = .plain
    private(set) var fontSize: CGFloat = 16
    private(set) var fontSpec: DiffFontSpec? = nil
    private(set) var showLineNumbers: Bool = true
    private(set) var selectedLineIndices: ClosedRange<Int>? = nil
    private(set) var hasRangeAnchor: Bool = false
    private var onReviewHunk: ((DiffLine.HunkHeaderInfo) -> Void)?
    private var onTapLine: ((Int, Bool) -> Void)?

    private var theme: ThemeStyle?
    var syntaxPaletteForTesting: SyntaxHighlighter.NSColorPalette? { theme?.syntaxPalette }
    private(set) var codeFont: NSFont = FontShaper.terminalFont(config: SessionManager.shared.config, size: 14)
    private var gutterFont: NSFont = NSFont.monospacedDigitSystemFont(ofSize: 12.5, weight: .regular)
    private var pillFont: NSFont = NSFont.systemFont(ofSize: 12, weight: .semibold)
    private(set) var rowHeight: CGFloat = 18
    private var baselineOffset: CGFloat = 13
    private var charAdvance: CGFloat = 6.6
    private var singleGutterWidth: CGFloat = 18
    private var totalGutterWidth: CGFloat = 0
    private(set) var codeStartX: CGFloat = 8
    private(set) var contentWidth: CGFloat = 300
    private(set) var contentHeight: CGFloat = 24
    private var pillHeight: CGFloat = 16
    private var pillWidth: CGFloat = DiffContentView.reviewHunkPillWidth
    private var lastRenderedViewportX: CGFloat = .nan
    private var lastRenderedViewportWidth: CGFloat = .nan

    private var tokenCache: [Int: [SyntaxHighlighter.Token]] = [:]
    private var ctLineCache: [Int: CachedLineRender] = [:]
    private nonisolated(unsafe) var highlightTask: Task<Void, Never>?

    private var textSelection: (anchor: TextPosition, head: TextPosition)?
    private var isDraggingSelection = false
    private var mouseDownPoint: NSPoint = .zero
    private var mouseDownRow: Int?
    private var mouseDownShift = false
    private var didDragBeyondThreshold = false
    private var hoveredHunkRow: Int?
    private var pressedHunkRow: Int?
    private var trackingArea: NSTrackingArea?

    // Testing diagnostics
    private(set) var lastVisibleRowRangeForTesting: ClosedRange<Int>?
    private(set) var lastDrawnRowCountForTesting: Int = 0
    private(set) var lastInvalidatedRectForTesting: NSRect = .zero
    private(set) var configureCallCountForTesting: Int = 0
    var tokenCacheCountForTesting: Int { tokenCache.count }
    var ctLineCacheCountForTesting: Int { ctLineCache.count }

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        layerContentsRedrawPolicy = .onSetNeedsDisplay
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    deinit {
        highlightTask?.cancel()
    }

    func cancelHighlighting() {
        highlightTask?.cancel()
        highlightTask = nil
    }

    func configure(
        document: ParsedDiffDocument,
        filePath: String?,
        chrome: ChromePalette,
        chromeColors: ChromeColors,
        increaseContrast: Bool? = nil,
        fontSize: CGFloat = 16,
        fontSpec: DiffFontSpec? = nil,
        showLineNumbers: Bool = true,
        selectedLineIndices: ClosedRange<Int>? = nil,
        hasRangeAnchor: Bool = false,
        onReviewHunk: ((DiffLine.HunkHeaderInfo) -> Void)? = nil,
        onTapLine: ((Int, Bool) -> Void)? = nil
    ) {
        configureCallCountForTesting += 1
        let resolvedIncreaseContrast = increaseContrast ?? DisplayAccessibilityPreferences.current.increaseContrast
        let newLanguage = filePath.map(SyntaxHighlighter.Language.detect(forPath:)) ?? .plain
        var resolvedFontSpec = fontSpec ?? DiffFontSpec.current(config: SessionManager.shared.config, fontSize: fontSize)
        resolvedFontSpec.fontSize = fontSize
        let docChanged =
            self.document.contentFingerprint != document.contentFingerprint
            || self.document.patchByteCount != document.patchByteCount
            || self.document.lines.count != document.lines.count
            || self.document.totalCodeBytes != document.totalCodeBytes
        let languageChanged = self.language != newLanguage
        let fontChanged = abs(self.fontSize - fontSize) > 0.01
            || self.fontSpec != resolvedFontSpec
            || self.theme == nil
        let themeChanged = self.theme?.chromeColors != chromeColors
            || self.theme?.isDark != chrome.isDark
            || self.theme?.increaseContrast != resolvedIncreaseContrast
        let gutterVisibilityChanged = self.showLineNumbers != showLineNumbers
        let reviewHunkPresenceChanged = (self.onReviewHunk == nil) != (onReviewHunk == nil)
        let oldSelection = self.selectedLineIndices

        self.document = document
        self.filePath = filePath
        self.language = newLanguage
        self.fontSize = fontSize
        self.fontSpec = resolvedFontSpec
        self.showLineNumbers = showLineNumbers
        self.selectedLineIndices = selectedLineIndices
        self.hasRangeAnchor = hasRangeAnchor
        self.onReviewHunk = onReviewHunk
        self.onTapLine = onTapLine

        if themeChanged || self.theme == nil {
            self.theme = ThemeStyle(
                chrome: chrome,
                chromeColors: chromeColors,
                increaseContrast: resolvedIncreaseContrast
            )
        }

        if docChanged || languageChanged {
            cancelHighlighting()
            tokenCache.removeAll()
            ctLineCache.removeAll()
            if docChanged {
                textSelection = nil
                hoveredHunkRow = nil
                pressedHunkRow = nil
                isDraggingSelection = false
                lastRenderedViewportX = .nan
                lastRenderedViewportWidth = .nan
            }
        } else if fontChanged || themeChanged {
            ctLineCache.removeAll()
        }

        if docChanged || fontChanged || gutterVisibilityChanged || reviewHunkPresenceChanged {
            recomputeMetrics()
        }

        if docChanged || languageChanged || fontChanged || themeChanged || gutterVisibilityChanged || reviewHunkPresenceChanged {
            invalidateVisibleRect()
            scheduleViewportHighlightIfNeeded()
        } else if oldSelection != selectedLineIndices {
            invalidateChangedSelectionRows(from: oldSelection, to: selectedLineIndices)
        }
    }

    override func setNeedsDisplay(_ invalidRect: NSRect) {
        lastInvalidatedRectForTesting = lastInvalidatedRectForTesting.isEmpty
            ? invalidRect
            : lastInvalidatedRectForTesting.union(invalidRect)
        super.setNeedsDisplay(invalidRect)
    }

    func resetInvalidatedRectForTesting() {
        lastInvalidatedRectForTesting = .zero
        needsDisplay = false
    }

    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        handleVisibleRectChanged()
    }

    func syncFrameToClipView(_ clipSize: NSSize) {
        let targetWidth = max(clipSize.width, contentWidth)
        let targetHeight = max(clipSize.height, contentHeight)
        if abs(frame.size.width - targetWidth) > 0.5 || abs(frame.size.height - targetHeight) > 0.5 {
            setFrameSize(NSSize(width: targetWidth, height: targetHeight))
        }
    }

    func handleVisibleRectChanged() {
        let vis = visibleRect
        if !vis.isEmpty {
            let xChanged = lastRenderedViewportX.isNaN || abs(vis.minX - lastRenderedViewportX) > 0.5
            let widthChanged = lastRenderedViewportWidth.isNaN || abs(vis.width - lastRenderedViewportWidth) > 0.5
            if xChanged || widthChanged {
                lastRenderedViewportX = vis.minX
                lastRenderedViewportWidth = vis.width
                invalidateVisibleRect()
            }
        }
        scheduleViewportHighlightIfNeeded()
    }

    // MARK: - Metrics (O(1) per configure)

    private func recomputeMetrics() {
        let codeSize = min(max(fontSize, 10), 28)
        let gutterSize = max(9, codeSize - 1.5)
        let pillSize = max(9.5, min(12.5, codeSize - 1.5))

        let activeSettings: any FontSettings = fontSpec ?? SessionManager.shared.config
        codeFont = FontShaper.terminalFont(config: activeSettings, size: codeSize)
        gutterFont = NSFont.monospacedDigitSystemFont(ofSize: gutterSize, weight: .regular)
        pillFont = NSFont.systemFont(ofSize: pillSize, weight: .semibold)

        let ascent = CTFontGetAscent(codeFont as CTFont)
        let descent = CTFontGetDescent(codeFont as CTFont)
        let leading = CTFontGetLeading(codeFont as CTFont)
        rowHeight = max(16, ceil(ascent + descent + leading) + 4)
        baselineOffset = ceil((rowHeight - (ascent + descent)) * 0.5 + ascent)
        pillHeight = min(rowHeight - 2, max(15, round(rowHeight * 0.84)))

        let pillAttr = NSAttributedString(string: "Review Hunk", attributes: [.font: pillFont])
        let pillTextWidth = ceil(CTLineGetTypographicBounds(CTLineCreateWithAttributedString(pillAttr), nil, nil, nil))
        pillWidth = max(Self.reviewHunkPillWidth, pillTextWidth + 16)

        let mLine = CTLineCreateWithAttributedString(NSAttributedString(string: "M", attributes: [.font: codeFont]))
        charAdvance = max(4, CGFloat(CTLineGetTypographicBounds(mLine, nil, nil, nil)))

        let gLine = CTLineCreateWithAttributedString(NSAttributedString(string: "8", attributes: [.font: gutterFont]))
        let gutterAdvance = max(4, CGFloat(CTLineGetTypographicBounds(gLine, nil, nil, nil)))

        if showLineNumbers && document.hasLineNumbers {
            singleGutterWidth = ceil(CGFloat(document.gutterDigits) * gutterAdvance) + 4
            totalGutterWidth = singleGutterWidth * 2 + Self.gutterGap + Self.gutterCodeSpacing
        } else {
            singleGutterWidth = 0
            totalGutterWidth = 0
        }
        codeStartX = Self.horizontalPadding + totalGutterWidth

        var measuredLongestWidth: CGFloat = 0
        if let longestIdx = document.longestLineIndex, document.lines.indices.contains(longestIdx), let theme {
            let longestLine = document.lines[longestIdx]
            let attr = SyntaxHighlighter.nsAttributedString(
                marker: longestLine.text,
                markerColor: theme.contentPrimary,
                tokens: [],
                palette: theme.syntaxPalette,
                font: codeFont,
                maxChars: Self.maxRenderedLineChars
            )
            let ctLine = CTLineCreateWithAttributedString(attr)
            measuredLongestWidth = ceil(CTLineGetTypographicBounds(ctLine, nil, nil, nil))
        }
        let estimatedMaxColsWidth = ceil(
            CGFloat(min(document.maxExpandedColumns, Self.maxRenderedLineChars)) * charAdvance
        )
        let codeWidth = max(measuredLongestWidth, estimatedMaxColsWidth)
        let pillReserve: CGFloat = (onReviewHunk != nil && !document.hunkHeaderIndices.isEmpty)
            ? (Self.reviewHunkPillSpacing + pillWidth)
            : 0

        contentWidth = Self.horizontalPadding + totalGutterWidth + codeWidth + pillReserve + Self.horizontalPadding
        contentHeight = CGFloat(document.lines.count) * rowHeight + Self.verticalPadding * 2
    }

    // MARK: - O(visible) Drawing

    override func draw(_ dirtyRect: NSRect) {
        let viewport = !preparedContentRect.isEmpty ? preparedContentRect : visibleRect
        let effectiveRect = viewport.isEmpty ? dirtyRect : dirtyRect.intersection(viewport)
        guard !effectiveRect.isEmpty else {
            lastDrawnRowCountForTesting = 0
            return
        }

        let visibleBounds = visibleRect.isEmpty ? effectiveRect : visibleRect
        if !visibleBounds.isEmpty {
            lastRenderedViewportX = visibleBounds.minX
            lastRenderedViewportWidth = visibleBounds.width
        }
        if !document.lines.isEmpty {
            let visFirst = max(0, Int(floor((visibleBounds.minY - Self.verticalPadding) / rowHeight)))
            let visLast = min(
                document.lines.count - 1,
                Int(floor((max(visibleBounds.minY, visibleBounds.maxY - 0.001) - Self.verticalPadding) / rowHeight))
            )
            lastVisibleRowRangeForTesting = visFirst <= visLast ? (visFirst...visLast) : nil
        } else {
            lastVisibleRowRangeForTesting = nil
        }

        guard let theme else {
            lastDrawnRowCountForTesting = 0
            return
        }

        let cgContext = NSGraphicsContext.current?.cgContext
        if cgContext != nil {
            theme.canvas.setFill()
            effectiveRect.fill()
        }

        guard !document.lines.isEmpty else {
            lastDrawnRowCountForTesting = 0
            return
        }

        let firstRow = max(0, Int(floor((effectiveRect.minY - Self.verticalPadding) / rowHeight)))
        let lastRow = min(
            document.lines.count - 1,
            Int(floor((max(effectiveRect.minY, effectiveRect.maxY - 0.001) - Self.verticalPadding) / rowHeight))
        )
        guard lastRow >= firstRow else {
            lastDrawnRowCountForTesting = 0
            return
        }

        lastDrawnRowCountForTesting = lastRow - firstRow + 1

        let rowFillWidth = max(bounds.width, visibleBounds.maxX)
        let selectionRange = normalizedTextSelection()
        let isLargeHighlight = document.totalCodeBytes > SyntaxHighlighter.asyncHighlightThresholdBytes
        var needsAsyncViewportHighlight = false

        let rightOverflowFadeWidth: CGFloat = 14
        let rightOverflowFadeX = max(visibleBounds.minX, visibleBounds.maxX - rightOverflowFadeWidth)
        let rightOverflowFadeWidthEffective = min(rightOverflowFadeWidth, visibleBounds.width)
        let shouldDrawRightOverflowFade = (cgContext != nil)
            && visibleBounds.maxX < contentWidth - 2
            && rightOverflowFadeWidthEffective > 0
            && (rightOverflowFadeX < effectiveRect.maxX && (rightOverflowFadeX + rightOverflowFadeWidthEffective) > effectiveRect.minX)
        let rightOverflowGradient: NSGradient?
        if shouldDrawRightOverflowFade {
            let canvasRGB = theme.canvas.usingColorSpace(.sRGB) ?? theme.canvas
            rightOverflowGradient = NSGradient(
                starting: canvasRGB.withAlphaComponent(0),
                ending: canvasRGB.withAlphaComponent(0.75)
            )
        } else {
            rightOverflowGradient = nil
        }

        for row in firstRow...lastRow {
            let line = document.lines[row]
            let rowY = Self.verticalPadding + CGFloat(row) * rowHeight
            let rowRect = NSRect(x: 0, y: rowY, width: rowFillWidth, height: rowHeight)

            // 1. Row background
            if let bgColor = rowBackgroundColor(for: line, row: row, theme: theme) {
                if cgContext != nil {
                    bgColor.setFill()
                    rowRect.intersection(effectiveRect).fill()
                }
            }

            if isLargeHighlight && language != .plain && line.isSelectable && tokenCache[row] == nil {
                needsAsyncViewportHighlight = true
            }
            let rendered = cachedLineRender(forRow: row, theme: theme)

            // 2. Text selection highlight
            if let sel = selectionRange, sel.start != sel.end, row >= sel.start.row && row <= sel.end.row {
                let rawStart = (row == sel.start.row) ? sel.start.utf16Offset : 0
                let rawEnd = (row == sel.end.row) ? sel.end.utf16Offset : line.text.utf16.count
                let renderedStart = rendered.attribution.renderedOffset(forRawUTF16: rawStart)
                let renderedEnd = rendered.attribution.renderedOffset(forRawUTF16: rawEnd)
                let startX = codeStartX + CGFloat(CTLineGetOffsetForStringIndex(rendered.ctLine, renderedStart, nil))
                let rawEndX = codeStartX + CGFloat(CTLineGetOffsetForStringIndex(rendered.ctLine, renderedEnd, nil))
                let highlightEndX = (row < sel.end.row)
                    ? max(rawEndX, codeStartX + rendered.width + charAdvance)
                    : rawEndX
                let selWidth = max(0, abs(highlightEndX - startX))
                if selWidth > 0, cgContext != nil {
                    let selRect = NSRect(
                        x: min(startX, highlightEndX),
                        y: rowY,
                        width: selWidth,
                        height: rowHeight
                    ).intersection(effectiveRect)
                    if !selRect.isEmpty {
                        NSColor.selectedTextBackgroundColor
                            .withAlphaComponent(theme.isDark ? 0.45 : 0.65)
                            .setFill()
                        selRect.fill()
                    }
                }
            }

            guard let cgContext else { continue }

            let baselineY = rowY + baselineOffset

            // 3. Gutter line numbers
            if showLineNumbers && document.hasLineNumbers {
                drawGutterNumbers(for: line, baselineY: baselineY, theme: theme, in: cgContext)
            }

            // 4. Code / diff line via CoreText
            cgContext.saveGState()
            cgContext.textMatrix = CGAffineTransform(scaleX: 1, y: -1)
            cgContext.textPosition = CGPoint(x: codeStartX, y: baselineY)
            CTLineDraw(rendered.ctLine, cgContext)
            cgContext.restoreGState()

            // 5. "Review Hunk" pill pinned inside visible viewport, or right-edge overflow fade
            if line.kind == .hunk, onReviewHunk != nil {
                let naturalX = codeStartX + rendered.width + Self.reviewHunkPillSpacing
                let pillRect = makeHunkPillRect(rowY: rowY, textWidth: rendered.width)
                let fadeWidth: CGFloat = pillRect.minX < naturalX ? 18 : 0
                let rightEdgeX = max(pillRect.maxX + Self.horizontalPadding, visibleBounds.maxX)
                let backdropRect = NSRect(
                    x: pillRect.minX - fadeWidth - 4,
                    y: rowY,
                    width: max(0, rightEdgeX - (pillRect.minX - fadeWidth - 4)),
                    height: rowHeight
                )
                if backdropRect.intersects(effectiveRect) {
                    if pillRect.minX < naturalX {
                        drawReviewHunkPillBackdrop(
                            rowY: rowY,
                            pillRect: pillRect,
                            fadeWidth: fadeWidth,
                            rightEdgeX: rightEdgeX,
                            theme: theme
                        )
                    }
                    if pillRect.intersects(effectiveRect) {
                        drawReviewHunkPill(in: pillRect, isHovered: hoveredHunkRow == row, theme: theme, cgContext: cgContext)
                    }
                }
            } else if let rightOverflowGradient {
                let rowFadeRect = NSRect(
                    x: rightOverflowFadeX,
                    y: rowY,
                    width: rightOverflowFadeWidthEffective,
                    height: rowHeight
                ).intersection(effectiveRect)
                if !rowFadeRect.isEmpty {
                    rightOverflowGradient.draw(in: rowFadeRect, angle: 0)
                }
            }
        }

        let centerRow = (firstRow + lastRow) / 2
        evictFarthest(from: &ctLineCache, centerRow: centerRow, limit: Self.maxCachedLines)

        if needsAsyncViewportHighlight {
            scheduleViewportHighlightIfNeeded()
        }
    }

    private func rowBackgroundColor(for line: DiffLine, row: Int, theme: ThemeStyle) -> NSColor? {
        if line.isSelectable, selectedLineIndices?.contains(row) == true {
            return theme.accent.withAlphaComponent(theme.isDark ? 0.24 : 0.16)
        }
        switch line.kind {
        case .added:
            return theme.success.withAlphaComponent(0.12)
        case .removed:
            return theme.danger.withAlphaComponent(0.12)
        case .hunk:
            return theme.info.withAlphaComponent(0.08)
        case .meta, .context:
            return nil
        }
    }

    private func foregroundColor(for kind: DiffLine.Kind, theme: ThemeStyle) -> NSColor {
        switch kind {
        case .added: return theme.success
        case .removed: return theme.danger
        case .hunk: return theme.info
        case .meta: return theme.contentTertiary
        case .context: return theme.contentPrimary
        }
    }

    private func drawGutterNumbers(
        for line: DiffLine,
        baselineY: CGFloat,
        theme: ThemeStyle,
        in cgContext: CGContext
    ) {
        let attrs: [NSAttributedString.Key: Any] = [
            .font: gutterFont,
            .foregroundColor: theme.contentTertiary,
        ]
        if let oldLine = line.oldLine {
            let ct = CTLineCreateWithAttributedString(NSAttributedString(string: String(oldLine), attributes: attrs))
            let w = CGFloat(CTLineGetTypographicBounds(ct, nil, nil, nil))
            let x = Self.horizontalPadding + max(0, singleGutterWidth - w)
            cgContext.saveGState()
            cgContext.textMatrix = CGAffineTransform(scaleX: 1, y: -1)
            cgContext.textPosition = CGPoint(x: x, y: baselineY)
            CTLineDraw(ct, cgContext)
            cgContext.restoreGState()
        }
        if let newLine = line.newLine {
            let ct = CTLineCreateWithAttributedString(NSAttributedString(string: String(newLine), attributes: attrs))
            let w = CGFloat(CTLineGetTypographicBounds(ct, nil, nil, nil))
            let x = Self.horizontalPadding + singleGutterWidth + Self.gutterGap + max(0, singleGutterWidth - w)
            cgContext.saveGState()
            cgContext.textMatrix = CGAffineTransform(scaleX: 1, y: -1)
            cgContext.textPosition = CGPoint(x: x, y: baselineY)
            CTLineDraw(ct, cgContext)
            cgContext.restoreGState()
        }
    }

    private func makeHunkPillRect(rowY: CGFloat, textWidth: CGFloat) -> NSRect {
        let naturalX = codeStartX + textWidth + Self.reviewHunkPillSpacing
        let pillY = rowY + (rowHeight - pillHeight) * 0.5
        let viewport = visibleRect.isEmpty ? bounds : visibleRect
        guard !viewport.isEmpty else {
            return NSRect(x: naturalX, y: pillY, width: pillWidth, height: pillHeight)
        }
        let minAllowedX = viewport.minX + Self.horizontalPadding
        let maxAllowedX = max(minAllowedX, viewport.maxX - pillWidth - Self.horizontalPadding)
        let pillX = min(naturalX, maxAllowedX)
        return NSRect(x: pillX, y: pillY, width: pillWidth, height: pillHeight)
    }

    private func drawReviewHunkPillBackdrop(
        rowY: CGFloat,
        pillRect: NSRect,
        fadeWidth: CGFloat,
        rightEdgeX: CGFloat,
        theme: ThemeStyle
    ) {
        let solidStartX = pillRect.minX - 4
        let solidRect = NSRect(
            x: solidStartX,
            y: rowY,
            width: max(0, rightEdgeX - solidStartX),
            height: rowHeight
        )
        if !solidRect.isEmpty {
            theme.canvas.setFill()
            solidRect.fill()
            theme.info.withAlphaComponent(0.08).setFill()
            solidRect.fill()
        }

        if fadeWidth > 0 {
            let fadeRect = NSRect(x: solidStartX - fadeWidth, y: rowY, width: fadeWidth, height: rowHeight)
            let base = theme.canvas.usingColorSpace(.sRGB) ?? theme.canvas
            let tint = theme.info.usingColorSpace(.sRGB) ?? theme.info
            let opaqueHunk = base.blended(withFraction: 0.08, of: tint) ?? base
            if let gradient = NSGradient(starting: opaqueHunk.withAlphaComponent(0), ending: opaqueHunk) {
                gradient.draw(in: fadeRect, angle: 0)
            }
        }
    }

    private func drawReviewHunkPill(
        in rect: NSRect,
        isHovered: Bool,
        theme: ThemeStyle,
        cgContext: CGContext
    ) {
        let radius = rect.height * 0.5
        let path = NSBezierPath(roundedRect: rect, xRadius: radius, yRadius: radius)
        theme.accent.withAlphaComponent(isHovered ? 0.26 : 0.14).setFill()
        path.fill()
        if isHovered {
            theme.accent.withAlphaComponent(0.55).setStroke()
            path.lineWidth = 0.75
            path.stroke()
        }

        let label = NSAttributedString(string: "Review Hunk", attributes: [
            .font: pillFont,
            .foregroundColor: theme.accent,
        ])
        let ct = CTLineCreateWithAttributedString(label)
        var ascent: CGFloat = 0
        var descent: CGFloat = 0
        let width = CGFloat(CTLineGetTypographicBounds(ct, &ascent, &descent, nil))
        let textX = rect.minX + max(6, (rect.width - width) * 0.5)
        let textBaseline = rect.minY + (rect.height - (ascent + descent)) * 0.5 + ascent

        cgContext.saveGState()
        cgContext.textMatrix = CGAffineTransform(scaleX: 1, y: -1)
        cgContext.textPosition = CGPoint(x: textX, y: textBaseline)
        CTLineDraw(ct, cgContext)
        cgContext.restoreGState()
    }

    // MARK: - Line Cache & Lazy Viewport Syntax Highlighting

    private func cachedLineRender(forRow row: Int, theme: ThemeStyle) -> CachedLineRender {
        if let cached = ctLineCache[row] {
            return cached
        }
        let line = document.lines[row]
        let tokens = resolvedTokensForDraw(line: line, row: row)
        let attribution: SyntaxHighlighter.RenderedLineAttribution
        if let tokens {
            let split = line.splitMarkerAndCode
            attribution = SyntaxHighlighter.nsAttributedStringWithMapping(
                marker: split.marker,
                markerColor: foregroundColor(for: line.kind, theme: theme),
                tokens: tokens,
                palette: theme.syntaxPalette,
                font: codeFont,
                maxChars: Self.maxRenderedLineChars
            )
        } else {
            attribution = SyntaxHighlighter.nsAttributedStringWithMapping(
                marker: line.text,
                markerColor: foregroundColor(for: line.kind, theme: theme),
                tokens: [],
                palette: theme.syntaxPalette,
                font: codeFont,
                maxChars: Self.maxRenderedLineChars
            )
        }
        let ctLine = CTLineCreateWithAttributedString(attribution.attributedString)
        let width = ceil(CTLineGetTypographicBounds(ctLine, nil, nil, nil))
        let entry = CachedLineRender(ctLine: ctLine, attribution: attribution, width: width)
        ctLineCache[row] = entry
        return entry
    }

    private func resolvedTokensForDraw(line: DiffLine, row: Int) -> [SyntaxHighlighter.Token]? {
        guard language != .plain, line.isSelectable else {
            return nil
        }
        if let cached = tokenCache[row] {
            return cached
        }
        let isLarge = document.totalCodeBytes > SyntaxHighlighter.asyncHighlightThresholdBytes
        guard !isLarge else {
            return nil
        }
        let code = line.splitMarkerAndCode.code
        guard !code.isEmpty else {
            return nil
        }
        let tokens = SyntaxHighlightCache.shared.tokens(for: code, language: language)
        tokenCache[row] = tokens
        return tokens
    }

    private func scheduleViewportHighlightIfNeeded() {
        guard language != .plain,
              document.totalCodeBytes > SyntaxHighlighter.asyncHighlightThresholdBytes,
              !document.lines.isEmpty,
              highlightTask == nil else {
            return
        }

        let vis = visibleRect
        guard !vis.isEmpty else { return }
        let firstVis = max(0, Int(floor((vis.minY - Self.verticalPadding) / rowHeight)))
        let lastVis = min(
            document.lines.count - 1,
            Int(floor((max(vis.minY, vis.maxY - 0.001) - Self.verticalPadding) / rowHeight))
        )
        guard lastVis >= firstVis else { return }

        let batchStart = max(0, firstVis - Self.viewportHighlightOverscanRows)
        let batchEnd = min(document.lines.count - 1, lastVis + Self.viewportHighlightOverscanRows)

        var rowsToHighlight: [(Int, String)] = []
        rowsToHighlight.reserveCapacity(batchEnd - batchStart + 1)
        for row in batchStart...batchEnd {
            guard tokenCache[row] == nil else { continue }
            let line = document.lines[row]
            guard line.isSelectable else { continue }
            let code = line.splitMarkerAndCode.code
            guard !code.isEmpty else { continue }
            rowsToHighlight.append((row, code))
        }
        guard !rowsToHighlight.isEmpty else { return }

        let targetFingerprint = document.contentFingerprint
        let targetByteCount = document.patchByteCount
        let targetLineCount = document.lines.count
        let targetLanguage = language
        let batch = rowsToHighlight

        highlightTask = Task { @MainActor [weak self] in
            let computed = await Task.detached(priority: .utility) { () -> [(Int, [SyntaxHighlighter.Token])] in
                var out: [(Int, [SyntaxHighlighter.Token])] = []
                out.reserveCapacity(batch.count)
                for (row, code) in batch {
                    if Task.isCancelled { break }
                    let tokens = SyntaxHighlightCache.shared.tokens(for: code, language: targetLanguage)
                    out.append((row, tokens))
                }
                return out
            }.value

            guard let self, !Task.isCancelled else { return }
            self.highlightTask = nil
            guard self.document.contentFingerprint == targetFingerprint,
                  self.document.patchByteCount == targetByteCount,
                  self.document.lines.count == targetLineCount,
                  self.language == targetLanguage else {
                return
            }

            var minUpdated: Int?
            var maxUpdated: Int?
            for (row, tokens) in computed {
                self.tokenCache[row] = tokens
                self.ctLineCache.removeValue(forKey: row)
                minUpdated = minUpdated.map { min($0, row) } ?? row
                maxUpdated = maxUpdated.map { max($0, row) } ?? row
            }

            let centerRow = self.currentCenterVisibleRow()
            self.evictFarthest(from: &self.tokenCache, centerRow: centerRow, limit: Self.maxCachedLines)
            self.evictFarthest(from: &self.ctLineCache, centerRow: centerRow, limit: Self.maxCachedLines)

            if let lo = minUpdated, let hi = maxUpdated {
                let dirty = self.rectForRows(lo...hi).intersection(self.visibleRect)
                if !dirty.isEmpty {
                    self.setNeedsDisplay(dirty)
                }
            }

            self.scheduleViewportHighlightIfNeeded()
        }
    }

    private func currentCenterVisibleRow() -> Int {
        guard !document.lines.isEmpty else { return 0 }
        let vis = visibleRect
        guard !vis.isEmpty else { return 0 }
        let first = max(0, Int(floor((vis.minY - Self.verticalPadding) / rowHeight)))
        let last = min(
            document.lines.count - 1,
            Int(floor((max(vis.minY, vis.maxY - 0.001) - Self.verticalPadding) / rowHeight))
        )
        return (first + last) / 2
    }

    private func evictFarthest<T>(from cache: inout [Int: T], centerRow: Int, limit: Int) {
        guard cache.count > limit else { return }
        let excess = cache.count - limit
        let sortedKeys = cache.keys.sorted { abs($0 - centerRow) > abs($1 - centerRow) }
        for key in sortedKeys.prefix(excess) {
            cache.removeValue(forKey: key)
        }
    }

    // MARK: - Invalidation Helpers (Strictly Viewport-Bounded)

    private func rectForRows(_ rows: ClosedRange<Int>) -> NSRect {
        guard !document.lines.isEmpty else { return .zero }
        let lo = max(0, rows.lowerBound)
        let hi = min(document.lines.count - 1, rows.upperBound)
        guard lo <= hi else { return .zero }
        let y = Self.verticalPadding + CGFloat(lo) * rowHeight
        let height = CGFloat(hi - lo + 1) * rowHeight
        return NSRect(x: 0, y: y, width: max(bounds.width, visibleRect.maxX), height: height)
    }

    private func invalidateVisibleRect() {
        let dirty = visibleRect
        if !dirty.isEmpty {
            setNeedsDisplay(dirty)
        }
    }

    private func invalidateRowsInVisibleRect(_ rows: ClosedRange<Int>) {
        let dirty = rectForRows(rows).intersection(visibleRect)
        if !dirty.isEmpty {
            setNeedsDisplay(dirty)
        }
    }

    private func invalidateChangedSelectionRows(from old: ClosedRange<Int>?, to new: ClosedRange<Int>?) {
        switch (old, new) {
        case (nil, nil):
            return
        case (let a?, nil):
            invalidateRowsInVisibleRect(a)
        case (nil, let b?):
            invalidateRowsInVisibleRect(b)
        case (let a?, let b?):
            let lo = min(a.lowerBound, b.lowerBound)
            let hi = max(a.upperBound, b.upperBound)
            invalidateRowsInVisibleRect(lo...hi)
        }
    }

    // MARK: - Coordinate & Hit-Testing Helpers

    func hunkPillRectForTesting(row: Int) -> NSRect? {
        hunkPillRect(forRow: row)
    }

    private func hunkPillRect(forRow row: Int) -> NSRect? {
        guard onReviewHunk != nil,
              document.lines.indices.contains(row),
              document.lines[row].kind == .hunk,
              let theme else {
            return nil
        }
        let rendered = cachedLineRender(forRow: row, theme: theme)
        let rowY = Self.verticalPadding + CGFloat(row) * rowHeight
        return makeHunkPillRect(rowY: rowY, textWidth: rendered.width)
    }

    private func rowIndex(atY y: CGFloat) -> Int? {
        guard !document.lines.isEmpty else { return nil }
        let raw = Int(floor((y - Self.verticalPadding) / rowHeight))
        return document.lines.indices.contains(raw) ? raw : nil
    }

    private func clampedRowIndex(atY y: CGFloat) -> Int? {
        guard !document.lines.isEmpty else { return nil }
        let raw = Int(floor((y - Self.verticalPadding) / rowHeight))
        return min(document.lines.count - 1, max(0, raw))
    }

    private func textPosition(at point: NSPoint, row: Int) -> TextPosition {
        guard document.lines.indices.contains(row) else {
            return TextPosition(row: max(0, row), utf16Offset: 0)
        }
        let fullUTF16 = document.lines[row].text.utf16.count
        let localX = point.x - codeStartX
        if localX <= 0 {
            return TextPosition(row: row, utf16Offset: 0)
        }
        guard let theme else {
            return TextPosition(row: row, utf16Offset: 0)
        }
        let rendered = cachedLineRender(forRow: row, theme: theme)
        let renderedIdx = CTLineGetStringIndexForPosition(rendered.ctLine, CGPoint(x: localX, y: 0))
        if renderedIdx == kCFNotFound {
            return TextPosition(row: row, utf16Offset: fullUTF16)
        }
        let rawOffset = rendered.attribution.rawOffset(
            forRenderedUTF16: renderedIdx,
            fullRawUTF16Length: fullUTF16
        )
        return TextPosition(row: row, utf16Offset: rawOffset)
    }

    private func wordRange(in text: String, aroundUTF16Offset offset: Int) -> (start: Int, end: Int) {
        let ns = text as NSString
        let length = ns.length
        guard length > 0 else { return (0, 0) }
        let clamped = min(max(0, offset), length - 1)
        let wordChars = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "_"))

        func isWordUnit(at index: Int) -> Bool {
            let unit = ns.character(at: index)
            guard let scalar = UnicodeScalar(unit) else { return false }
            return wordChars.contains(scalar)
        }

        let targetIsWord = isWordUnit(at: clamped)
        var lo = clamped
        while lo > 0 && isWordUnit(at: lo - 1) == targetIsWord {
            lo -= 1
        }
        var hi = clamped + 1
        while hi < length && isWordUnit(at: hi) == targetIsWord {
            hi += 1
        }
        return (lo, hi)
    }

    private func normalizedTextSelection() -> (start: TextPosition, end: TextPosition)? {
        guard let textSelection else { return nil }
        if textSelection.anchor <= textSelection.head {
            return (textSelection.anchor, textSelection.head)
        }
        return (textSelection.head, textSelection.anchor)
    }

    func setTextSelectionForTesting(startRow: Int, startUTF16: Int, endRow: Int, endUTF16: Int) {
        guard !document.lines.isEmpty else {
            textSelection = nil
            return
        }
        let r0 = min(document.lines.count - 1, max(0, startRow))
        let r1 = min(document.lines.count - 1, max(0, endRow))
        let u0 = min(document.lines[r0].text.utf16.count, max(0, startUTF16))
        let u1 = min(document.lines[r1].text.utf16.count, max(0, endUTF16))
        textSelection = (TextPosition(row: r0, utf16Offset: u0), TextPosition(row: r1, utf16Offset: u1))
        invalidateVisibleRect()
    }

    func selectedTextForCopy() -> String? {
        guard let range = normalizedTextSelection(),
              range.start != range.end,
              !document.lines.isEmpty else {
            return nil
        }
        let startRow = max(0, min(document.lines.count - 1, range.start.row))
        let endRow = max(0, min(document.lines.count - 1, range.end.row))
        guard startRow <= endRow else { return nil }

        var parts: [String] = []
        parts.reserveCapacity(endRow - startRow + 1)
        for row in startRow...endRow {
            let nsText = document.lines[row].text as NSString
            let length = nsText.length
            let lo = (row == startRow) ? min(max(0, range.start.utf16Offset), length) : 0
            let hi = (row == endRow) ? min(max(0, range.end.utf16Offset), length) : length
            if lo <= hi {
                parts.append(nsText.substring(with: NSRange(location: lo, length: hi - lo)))
            }
        }
        let joined = parts.joined(separator: "\n")
        return joined.isEmpty ? nil : joined
    }

    // MARK: - Tracking Areas & Cursor / Hover

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let trackingArea {
            removeTrackingArea(trackingArea)
        }
        let area = NSTrackingArea(
            rect: .zero,
            options: [.mouseMoved, .mouseEnteredAndExited, .activeInKeyWindow, .inVisibleRect],
            owner: self,
            userInfo: nil
        )
        addTrackingArea(area)
        trackingArea = area
    }

    override func mouseMoved(with event: NSEvent) {
        let point = convert(event.locationInWindow, from: nil)
        updateHoverAndCursor(at: point)
    }

    override func mouseExited(with event: NSEvent) {
        if let oldRow = hoveredHunkRow {
            hoveredHunkRow = nil
            invalidateRowsInVisibleRect(oldRow...oldRow)
        }
        NSCursor.arrow.set()
    }

    override func cursorUpdate(with event: NSEvent) {
        let point = convert(event.locationInWindow, from: nil)
        updateHoverAndCursor(at: point)
    }

    private func updateHoverAndCursor(at point: NSPoint) {
        let row = rowIndex(atY: point.y)
        var newHovered: Int? = nil
        if let row, let pillRect = hunkPillRect(forRow: row), pillRect.contains(point) {
            newHovered = row
        }
        if newHovered != hoveredHunkRow {
            let oldHovered = hoveredHunkRow
            hoveredHunkRow = newHovered
            if let oldHovered {
                invalidateRowsInVisibleRect(oldHovered...oldHovered)
            }
            if let newHovered {
                invalidateRowsInVisibleRect(newHovered...newHovered)
            }
        }

        if newHovered != nil {
            NSCursor.pointingHand.set()
        } else if let row,
                  point.x < codeStartX,
                  onTapLine != nil,
                  document.lines[row].isSelectable {
            NSCursor.pointingHand.set()
        } else if point.x >= codeStartX {
            NSCursor.iBeam.set()
        } else {
            NSCursor.arrow.set()
        }
    }

    // MARK: - Mouse Selection, Line Tap & Hunk Review

    override func mouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        let point = convert(event.locationInWindow, from: nil)
        let previousSelection = normalizedTextSelection()

        guard let row = rowIndex(atY: point.y) else {
            if previousSelection != nil {
                textSelection = nil
                invalidateVisibleRect()
            }
            return
        }

        let line = document.lines[row]
        if line.kind == .hunk, let pillRect = hunkPillRect(forRow: row), pillRect.contains(point) {
            pressedHunkRow = row
            isDraggingSelection = false
            return
        }

        let shiftHeld = event.modifierFlags.contains(.shift)
        if point.x < codeStartX {
            if line.isSelectable {
                if previousSelection != nil {
                    textSelection = nil
                    invalidateVisibleRect()
                }
                onTapLine?(row, shiftHeld)
            }
            return
        }

        let pos = textPosition(at: point, row: row)
        if event.clickCount == 2 {
            let word = wordRange(in: line.text, aroundUTF16Offset: pos.utf16Offset)
            textSelection = (
                anchor: TextPosition(row: row, utf16Offset: word.start),
                head: TextPosition(row: row, utf16Offset: word.end)
            )
            isDraggingSelection = false
            invalidateVisibleRect()
        } else if event.clickCount >= 3 {
            textSelection = (
                anchor: TextPosition(row: row, utf16Offset: 0),
                head: TextPosition(row: row, utf16Offset: line.text.utf16.count)
            )
            isDraggingSelection = false
            invalidateVisibleRect()
        } else if shiftHeld, onTapLine == nil, let existing = textSelection {
            mouseDownPoint = point
            mouseDownRow = row
            mouseDownShift = shiftHeld
            didDragBeyondThreshold = true
            isDraggingSelection = true
            textSelection = (anchor: existing.anchor, head: pos)
            invalidateVisibleRect()
        } else {
            mouseDownPoint = point
            mouseDownRow = row
            mouseDownShift = shiftHeld
            didDragBeyondThreshold = false
            isDraggingSelection = true
            textSelection = (anchor: pos, head: pos)
            if previousSelection != nil {
                invalidateVisibleRect()
            }
        }
    }

    override func mouseDragged(with event: NSEvent) {
        guard isDraggingSelection else { return }
        let point = convert(event.locationInWindow, from: nil)
        autoscroll(with: event)

        if !didDragBeyondThreshold {
            let dist = hypot(point.x - mouseDownPoint.x, point.y - mouseDownPoint.y)
            if dist >= 3.0 {
                didDragBeyondThreshold = true
            }
        }

        guard didDragBeyondThreshold, let row = clampedRowIndex(atY: point.y) else { return }
        let previousHeadRow = textSelection?.head.row ?? row
        let pos = textPosition(at: point, row: row)
        textSelection?.head = pos
        let lo = min(previousHeadRow, row)
        let hi = max(previousHeadRow, row)
        invalidateRowsInVisibleRect(lo...hi)
    }

    override func mouseUp(with event: NSEvent) {
        let point = convert(event.locationInWindow, from: nil)
        if let pressed = pressedHunkRow {
            pressedHunkRow = nil
            if let upRow = rowIndex(atY: point.y),
               upRow == pressed,
               let pillRect = hunkPillRect(forRow: pressed),
               pillRect.contains(point),
               let info = DiffLine.hunkInfo(in: document.lines, startingAt: pressed) {
                onReviewHunk?(info)
            }
            return
        }

        guard isDraggingSelection else { return }
        isDraggingSelection = false

        if !didDragBeyondThreshold,
           let tappedRow = mouseDownRow,
           document.lines.indices.contains(tappedRow),
           document.lines[tappedRow].isSelectable,
           let onTapLine {
            textSelection = nil
            invalidateRowsInVisibleRect(tappedRow...tappedRow)
            onTapLine(tappedRow, mouseDownShift)
        }
    }

    // MARK: - Copy, Select All & Context Menu

    @objc func copy(_ sender: Any?) {
        guard let text = selectedTextForCopy() else { return }
        PasteboardCache.shared.writeString(text)
    }

    @objc override func selectAll(_ sender: Any?) {
        guard !document.lines.isEmpty else { return }
        let lastRow = document.lines.count - 1
        let endUTF16 = document.lines[lastRow].text.utf16.count
        textSelection = (
            anchor: TextPosition(row: 0, utf16Offset: 0),
            head: TextPosition(row: lastRow, utf16Offset: endUTF16)
        )
        invalidateVisibleRect()
    }

    @objc func validateUserInterfaceItem(_ item: any NSValidatedUserInterfaceItem) -> Bool {
        if item.action == #selector(copy(_:)) {
            return selectedTextForCopy() != nil
        }
        if item.action == #selector(selectAll(_:)) {
            return !document.lines.isEmpty
        }
        return false
    }

    override func menu(for event: NSEvent) -> NSMenu? {
        let point = convert(event.locationInWindow, from: nil)
        let menu = NSMenu()

        if selectedTextForCopy() != nil {
            let copyItem = NSMenuItem(title: "Copy", action: #selector(copy(_:)), keyEquivalent: "")
            copyItem.target = self
            menu.addItem(copyItem)
        }

        if onTapLine != nil, let row = rowIndex(atY: point.y), document.lines[row].isSelectable {
            if !menu.items.isEmpty {
                menu.addItem(.separator())
            }
            let selectLine = NSMenuItem(
                title: "Select Line for Review",
                action: #selector(contextSelectLineForReview(_:)),
                keyEquivalent: ""
            )
            selectLine.target = self
            selectLine.representedObject = row
            menu.addItem(selectLine)

            if hasRangeAnchor {
                let rangeEnd = NSMenuItem(
                    title: "Select Range End",
                    action: #selector(contextSelectRangeEnd(_:)),
                    keyEquivalent: ""
                )
                rangeEnd.target = self
                rangeEnd.representedObject = row
                menu.addItem(rangeEnd)
            }
        }

        return menu.items.isEmpty ? nil : menu
    }

    @objc private func contextSelectLineForReview(_ sender: NSMenuItem) {
        guard let row = sender.representedObject as? Int else { return }
        onTapLine?(row, false)
    }

    @objc private func contextSelectRangeEnd(_ sender: NSMenuItem) {
        guard let row = sender.representedObject as? Int else { return }
        onTapLine?(row, true)
    }
}
