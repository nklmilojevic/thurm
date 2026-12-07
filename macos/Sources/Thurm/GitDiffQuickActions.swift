import AppKit
import QuickLookUI
import SwiftUI

// MARK: - Quick Actions (Neovim Split/Tab, Leaf, Quick Look, Copy Path)

enum NeovimOpenMode: Equatable, Sendable {
    case split
    case tab

    var menuTitle: String {
        switch self {
        case .split: return "Open in Neovim Split"
        case .tab: return "Open in Neovim Tab"
        }
    }

    var systemImage: String {
        switch self {
        case .split: return "rectangle.split.2x1"
        case .tab: return "plus.square.on.square"
        }
    }
}

@MainActor
enum GitDiffQuickActions {
    static func nvimSplitCommand(relativePath: String, line: Int?) throws -> [String] {
        let safeRelPath = try DiffPathSecurity.validateRelativePath(relativePath)
        if let line, line > 0 {
            return ["nvim", "+\(line)", "--", safeRelPath]
        }
        return ["nvim", "--", safeRelPath]
    }

    static func neovimOpenMode(for pane: PaneKey, in content: TabContentView?) -> NeovimOpenMode {
        guard let content, !content.isFloating(pane), content.root.contains(pane) else {
            return .tab
        }
        return .split
    }

    static func neovimOpenMode(for pane: PaneKey) -> NeovimOpenMode {
        neovimOpenMode(for: pane, in: SessionManager.shared.tab(for: pane)?.content)
    }

    static func canOpenInNeovim(
        file: GitDiffFile,
        pane: PaneKey,
        isConnected: (HostId) -> Bool = { Core.shared.isConnected($0) }
    ) -> Bool {
        guard file.status != .deleted, isConnected(pane.host) else { return false }
        return (try? DiffPathSecurity.validateRelativePath(file.path)) != nil
    }

    static func leafAction(
        file: GitDiffFile,
        diff: GitDiff,
        pane: PaneKey,
        paneCwd: String?,
        hasAction: ((String) -> Bool)? = nil
    ) -> LeafViewer.Action? {
        guard file.status != .deleted,
              let safeRel = try? DiffPathSecurity.validateRelativePath(file.path) else {
            return nil
        }
        let cwd = diff.root.isEmpty ? (paneCwd ?? "") : diff.root
        let fullPath = (try? DiffPathSecurity.joinRoot(cwd, relativePath: safeRel)) ?? safeRel
        let checker = hasAction ?? { Extensions.shared.hasAction($0, on: pane.host) }
        return LeafViewer.fileAction(path: fullPath, hasAction: checker)
    }

    static func leafMenuTitle(
        file: GitDiffFile,
        diff: GitDiff,
        pane: PaneKey,
        paneCwd: String?,
        hasAction: ((String) -> Bool)? = nil
    ) -> String? {
        guard leafAction(file: file, diff: diff, pane: pane, paneCwd: paneCwd, hasAction: hasAction) != nil else {
            return nil
        }
        return "Open in Leaf"
    }

    static func canQuickLook(
        file: GitDiffFile,
        diff: GitDiff,
        pane: PaneKey,
        paneCwd: String?,
        isConnected: (HostId) -> Bool = { Core.shared.isConnected($0) },
        canTransfer: (HostId) -> Bool = { Core.shared.canTransfer($0) }
    ) -> Bool {
        guard file.status != .deleted,
              (try? DiffPathSecurity.validateRelativePath(file.path)) != nil else {
            return false
        }
        if pane.isRemote {
            return isConnected(pane.host) && canTransfer(pane.host)
        }
        let cwd = diff.root.isEmpty ? (paneCwd ?? "") : diff.root
        return !cwd.isEmpty
    }

    @discardableResult
    static func copyRelativePath(
        file: GitDiffFile,
        writePasteboard: (String) -> Bool = { PasteboardCache.shared.writeString($0) }
    ) -> Bool {
        guard let safeRel = try? DiffPathSecurity.validateRelativePath(file.path) else {
            return false
        }
        return writePasteboard(safeRel)
    }

    @discardableResult
    static func copyFullPath(
        file: GitDiffFile,
        diff: GitDiff,
        paneCwd: String? = nil,
        writePasteboard: (String) -> Bool = { PasteboardCache.shared.writeString($0) }
    ) -> Bool {
        let cwd = diff.root.isEmpty ? (paneCwd ?? "") : diff.root
        guard let fullPath = try? DiffPathSecurity.joinRoot(cwd, relativePath: file.path) else {
            return false
        }
        return writePasteboard(fullPath)
    }

    static func remoteQuickLookReference(
        relativePath: String,
        root: String,
        paneCwd: String?
    ) throws -> (reference: TerminalFileReference, cwd: String?) {
        let safeRel = try DiffPathSecurity.validateRelativePath(relativePath)
        let effectiveRoot = root.isEmpty ? (paneCwd ?? "") : root
        if effectiveRoot.hasPrefix("/") || effectiveRoot.hasPrefix("~/") {
            let fullPath = try DiffPathSecurity.joinRoot(effectiveRoot, relativePath: safeRel)
            return (.path(fullPath), effectiveRoot)
        }
        return (.path(safeRel), effectiveRoot.isEmpty ? nil : effectiveRoot)
    }

    static func openInNeovim(
        file: GitDiffFile,
        diff: GitDiff,
        pane: PaneKey,
        paneInfo: PaneInfo?,
        onError: @escaping @MainActor (String) -> Void
    ) {
        guard file.status != .deleted else {
            onError("Deleted files cannot be opened in Neovim.")
            return
        }
        guard Core.shared.isConnected(pane.host) else {
            onError("\(pane.host) is not connected.")
            return
        }
        let lines = DiffLineCache.shared.lines(for: file.patch)
        let firstLine = DiffLine.firstChangedLine(in: lines)
        let command: [String]
        do {
            command = try nvimSplitCommand(relativePath: file.path, line: firstLine)
        } catch {
            onError(error.localizedDescription)
            return
        }

        let cwd = diff.root.isEmpty ? (paneInfo?.cwd ?? "") : diff.root
        let session = SessionManager.shared
        let owningTab = session.tab(for: pane)
        let owningContent = owningTab?.content
        let mode = neovimOpenMode(for: pane, in: owningContent)

        let basePoints: NSSize
        switch mode {
        case .split:
            basePoints = session.view(for: pane)?.frame.size ?? owningContent?.bounds.size ?? session.defaultContentSize()
        case .tab:
            basePoints = owningContent?.bounds.size ?? session.currentController?.content.bounds.size ?? session.defaultContentSize()
        }
        let baseGrid = session.gridSize(forPoints: basePoints)
        let targetGrid = mode == .split
            ? SessionReconnectPolicy.splitChildGridSize(cols: baseGrid.cols, rows: baseGrid.rows, direction: .right)
            : baseGrid

        session.createPaneAsync(
            cols: targetGrid.cols,
            rows: targetGrid.rows,
            inheritFrom: pane,
            cwd: cwd.isEmpty ? nil : cwd,
            command: command,
            hold: false
        ) { result in
            switch result {
            case .failure(let error):
                onError(error.localizedDescription)
            case .success(let newId):
                let currentTab = session.tab(for: pane)
                let currentContent = currentTab?.content
                if mode == .split,
                   let content = currentContent,
                   !content.isFloating(pane),
                   content.root.contains(pane) {
                    content.split(target: pane, newPane: newId, direction: .right)
                    session.scheduleLayoutSave()
                } else {
                    let hostController = currentTab?.windowController ?? session.currentController
                    session.newTab(from: hostController, pane: newId, reveal: true)
                }

                let watchTargetPane = pane
                session.watchEarlyPaneExit(newId, timeout: 1.5) {
                    let message = "Could not launch nvim on \(watchTargetPane.host) — verify nvim is installed"
                    if let toastTarget = session.view(for: watchTargetPane) ?? session.currentController?.content.focusedView {
                        toastTarget.showToast(message, duration: 5)
                    } else {
                        onError(message)
                    }
                }
            }
        }
    }

    static func openInLeaf(
        file: GitDiffFile,
        diff: GitDiff,
        pane: PaneKey,
        paneInfo: PaneInfo?,
        onError: @escaping @MainActor (String) -> Void
    ) {
        guard let action = leafAction(file: file, diff: diff, pane: pane, paneCwd: paneInfo?.cwd) else {
            onError("Leaf viewer is unavailable for this file.")
            return
        }
        SessionManager.shared.runLeafAction(action, on: pane)
    }
}

// MARK: - Window-Safe Quick Look Coordinator

/// AppKit responder view anchored inside `GitDiffInspectorView` so Quick Look can present
/// local or cached remote files without stealing first responder onto a hidden `TerminalView`
/// or interfering with `AgentChatPaneController` Quick Look ownership.
@MainActor
final class DiffQuickLookAnchorView: NSView {
    weak var coordinator: DiffQuickLookCoordinator?

    override var acceptsFirstResponder: Bool {
        coordinator?.previewURL != nil && window != nil
    }

    override func acceptsPreviewPanelControl(_ panel: QLPreviewPanel!) -> Bool {
        MainActor.assumeIsolated {
            coordinator?.previewURL != nil && window != nil
        }
    }

    override func beginPreviewPanelControl(_ panel: QLPreviewPanel!) {
        MainActor.assumeIsolated {
            panel.dataSource = coordinator
            panel.delegate = coordinator
        }
    }

    override func endPreviewPanelControl(_ panel: QLPreviewPanel!) {
        MainActor.assumeIsolated {
            panel.dataSource = nil
            panel.delegate = nil
            coordinator?.quickLookDidEnd()
        }
    }
}

@MainActor
final class DiffQuickLookCoordinator: NSObject, @preconcurrency QLPreviewPanelDataSource, QLPreviewPanelDelegate {
    weak var anchorView: DiffQuickLookAnchorView?
    private(set) var previewURL: URL?
    private var heldCache: RemoteFileCache?
    private var heldURL: URL?
    var openPreviewForTesting: ((URL) -> Void)?

    @discardableResult
    func present(url: URL, cache: RemoteFileCache? = nil) -> Bool {
        let previousCache = heldCache
        let previousURL = heldURL

        if let cache {
            if let previousCache, previousCache !== cache, let previousURL {
                previousCache.release(previousURL)
            }
            cache.switchHeld(from: (previousCache === cache ? previousURL : nil), to: url)
            heldCache = cache
            heldURL = url
        } else {
            releaseHeldURL()
        }

        if let openPreviewForTesting {
            previewURL = url
            openPreviewForTesting(url)
            return true
        }
        guard let anchor = anchorView,
              let window = anchor.window,
              let panel = QLPreviewPanel.shared() else {
            releaseHeldURL()
            return false
        }
        previewURL = url
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(anchor)
        panel.makeKeyAndOrderFront(nil)
        panel.updateController()
        guard panel.currentController as AnyObject? === anchor else {
            previewURL = nil
            releaseHeldURL()
            if panel.currentController == nil {
                panel.orderOut(nil)
            }
            return false
        }
        panel.reloadData()
        return true
    }

    func releaseHeldURL() {
        if let url = heldURL {
            heldCache?.release(url)
        }
        heldURL = nil
        heldCache = nil
    }

    func quickLookDidEnd() {
        previewURL = nil
        releaseHeldURL()
    }

    func teardown() {
        if QLPreviewPanel.sharedPreviewPanelExists(),
           let panel = QLPreviewPanel.shared(),
           let anchor = anchorView,
           panel.currentController as AnyObject? === anchor {
            previewURL = nil
            panel.orderOut(nil)
            panel.updateController()
        } else {
            previewURL = nil
        }
        releaseHeldURL()
    }

    func numberOfPreviewItems(in panel: QLPreviewPanel!) -> Int {
        previewURL == nil ? 0 : 1
    }

    func previewPanel(_ panel: QLPreviewPanel!, previewItemAt index: Int) -> (any QLPreviewItem)! {
        guard index == 0 else { return nil }
        return previewURL as NSURL?
    }
}

struct DiffQuickLookAnchorRepresentable: NSViewRepresentable {
    let coordinator: DiffQuickLookCoordinator

    func makeNSView(context: Context) -> DiffQuickLookAnchorView {
        let view = DiffQuickLookAnchorView(frame: .zero)
        view.coordinator = coordinator
        coordinator.anchorView = view
        return view
    }

    func updateNSView(_ nsView: DiffQuickLookAnchorView, context: Context) {
        nsView.coordinator = coordinator
        coordinator.anchorView = nsView
    }
}

// MARK: - Inline Diff-to-Agent Review Coordinator

@MainActor
final class GitDiffReviewCoordinator: ObservableObject {
    @Published var activeTarget: DiffReviewTarget? = nil
    @Published var selectedFilePath: String? = nil
    @Published var selectionAnchorIndex: Int? = nil
    @Published var selectedLineIndices: ClosedRange<Int>? = nil
    @Published var commentDraft: String = ""
    @Published var composerFocusToken: Int = 0
    @Published var composerError: String? = nil
    @Published private(set) var isSubmitting: Bool = false
    @Published var transferProgressText: String? = nil
    @Published var actionError: String? = nil

    let quickLookCoordinator = DiffQuickLookCoordinator()
    private var activeRemoteCancel: (() -> Void)? = nil
    private var remoteFetchGeneration: UInt64 = 0
    private var submitGeneration: UInt64 = 0
    private var noticeClearTask: Task<Void, Never>? = nil

    func resetSelection(clearDraft: Bool = true) {
        submitGeneration &+= 1
        isSubmitting = false
        activeTarget = nil
        selectedFilePath = nil
        selectionAnchorIndex = nil
        selectedLineIndices = nil
        composerError = nil
        if clearDraft {
            commentDraft = ""
        }
    }

    func beginFileReview(file: GitDiffFile, diffState: GitDiffInspectorState? = nil) {
        if let diffState, !diffState.expandedFiles.contains(file.id) {
            diffState.toggleFileExpanded(file.id)
        }
        selectedFilePath = file.path
        selectionAnchorIndex = nil
        selectedLineIndices = nil
        activeTarget = .file(path: file.path)
        composerError = nil
        composerFocusToken &+= 1
    }

    func beginHunkReview(file: GitDiffFile, hunk: DiffLine.HunkHeaderInfo) {
        selectedFilePath = file.path
        selectionAnchorIndex = nil
        selectedLineIndices = nil
        activeTarget = .hunk(
            path: file.path,
            oldRange: hunk.oldRange,
            newRange: hunk.newRange,
            header: hunk.header,
            patchSlice: hunk.patchSlice
        )
        composerError = nil
        composerFocusToken &+= 1
    }

    func tapLine(file: GitDiffFile, lines: [DiffLine], index: Int, extendRange: Bool) {
        guard lines.indices.contains(index), lines[index].isSelectable else { return }
        let range: ClosedRange<Int>
        if extendRange,
           selectedFilePath == file.path,
           let anchor = selectionAnchorIndex,
           lines.indices.contains(anchor) {
            let lo = min(anchor, index)
            let hi = max(anchor, index)
            range = lo...hi
        } else {
            selectionAnchorIndex = index
            range = index...index
        }
        selectedFilePath = file.path
        selectedLineIndices = range
        if let target = DiffReviewFormatter.lineRangeTarget(
            path: file.path,
            lines: lines,
            startIndex: range.lowerBound,
            endIndex: range.upperBound
        ) {
            activeTarget = target
            composerError = nil
            composerFocusToken &+= 1
        }
    }

    func selectRangeStart(file: GitDiffFile, lines: [DiffLine], index: Int) {
        tapLine(file: file, lines: lines, index: index, extendRange: false)
    }

    func selectRangeEnd(file: GitDiffFile, lines: [DiffLine], index: Int) {
        tapLine(file: file, lines: lines, index: index, extendRange: true)
    }

    func reconcileWithDiff(_ diff: GitDiff?) {
        guard let target = activeTarget else { return }
        guard let diff else {
            resetSelection(clearDraft: false)
            return
        }
        if !diff.files.contains(where: { $0.path == target.path }) {
            resetSelection(clearDraft: true)
        }
    }

    func submitReview(
        pane: PaneKey,
        agentName: String?,
        promptQueue: AgentPromptQueue = .shared,
        diffState: GitDiffInspectorState
    ) {
        guard !isSubmitting, let target = activeTarget else { return }
        composerError = nil
        isSubmitting = true
        submitGeneration &+= 1
        let gen = submitGeneration

        let prompt = DiffReviewFormatter.format(target: target, comment: commentDraft)
        let fallback = DiffReviewFormatter.formatSingleLine(target: target, comment: commentDraft)
        let displayAgent = (agentName?.isEmpty == false) ? agentName! : "agent"

        promptQueue.enqueueOrSend(
            pane: pane,
            locationLabel: target.locationLabel,
            promptText: prompt,
            singleLineFallback: fallback
        ) { [weak self, weak diffState] result in
            guard let self, self.submitGeneration == gen else { return }
            self.isSubmitting = false
            switch result {
            case .sent:
                self.resetSelection(clearDraft: true)
                self.showTemporaryNotice("Sent to \(displayAgent)", on: diffState)
            case .queued(let position):
                self.resetSelection(clearDraft: true)
                self.showTemporaryNotice("Queued (#\(position)) for \(displayAgent)", on: diffState)
            case .rejected(let reason):
                if promptQueue.state(for: pane).failedPrompt == nil {
                    self.composerError = reason
                }
            }
        }
    }

    func showTemporaryNotice(_ text: String, on diffState: GitDiffInspectorState?) {
        guard let diffState else { return }
        noticeClearTask?.cancel()
        diffState.statusNotice = text
        noticeClearTask = Task { @MainActor [weak diffState] in
            try? await Task.sleep(nanoseconds: 3_000_000_000)
            guard !Task.isCancelled else { return }
            if diffState?.statusNotice == text {
                diffState?.statusNotice = nil
            }
        }
    }

    func openInNeovim(file: GitDiffFile, diff: GitDiff, pane: PaneKey, paneInfo: PaneInfo?) {
        actionError = nil
        GitDiffQuickActions.openInNeovim(file: file, diff: diff, pane: pane, paneInfo: paneInfo) { [weak self] message in
            self?.actionError = message
        }
    }

    func openInLeaf(file: GitDiffFile, diff: GitDiff, pane: PaneKey, paneInfo: PaneInfo?) {
        actionError = nil
        GitDiffQuickActions.openInLeaf(file: file, diff: diff, pane: pane, paneInfo: paneInfo) { [weak self] message in
            self?.actionError = message
        }
    }

    func cancelRemoteTransfer() {
        remoteFetchGeneration &+= 1
        activeRemoteCancel?()
        activeRemoteCancel = nil
        transferProgressText = nil
    }

    func quickLook(
        file: GitDiffFile,
        diff: GitDiff,
        pane: PaneKey,
        paneInfo: PaneInfo?,
        remoteCache: RemoteFileCache = .shared
    ) {
        actionError = nil
        guard file.status != .deleted else {
            actionError = "Deleted files cannot be previewed with Quick Look."
            return
        }
        let safeRel: String
        do {
            safeRel = try DiffPathSecurity.validateRelativePath(file.path)
        } catch {
            actionError = error.localizedDescription
            return
        }
        let cwd = diff.root.isEmpty ? (paneInfo?.cwd ?? "") : diff.root
        if pane.isRemote {
            guard Core.shared.isConnected(pane.host), Core.shared.canTransfer(pane.host) else {
                actionError = "Quick Look requires file transfer support on \(pane.host)."
                return
            }
            let target: (reference: TerminalFileReference, cwd: String?)
            do {
                target = try GitDiffQuickActions.remoteQuickLookReference(
                    relativePath: safeRel,
                    root: diff.root,
                    paneCwd: paneInfo?.cwd
                )
            } catch {
                actionError = error.localizedDescription
                return
            }
            cancelRemoteTransfer()
            remoteFetchGeneration &+= 1
            let gen = remoteFetchGeneration
            let name = file.filename
            transferProgressText = "Fetching \(name) from \(pane.host)…"
            activeRemoteCancel = remoteCache.fetch(
                target.reference,
                pane: pane,
                cwd: target.cwd,
                progress: { [weak self] progress in
                    guard let self, self.remoteFetchGeneration == gen else { return }
                    self.transferProgressText = "Fetching \(name) from \(pane.host)… \(Int(progress.fraction * 100))%"
                },
                completion: { [weak self] result in
                    guard let self, self.remoteFetchGeneration == gen else { return }
                    self.activeRemoteCancel = nil
                    self.transferProgressText = nil
                    switch result {
                    case .success(let localURL):
                        if !self.quickLookCoordinator.present(url: localURL, cache: remoteCache) {
                            self.actionError = "Quick Look could not open \(name)."
                        }
                    case .failure(let error as RemoteFileError) where error == .cancelled:
                        break
                    case .failure(let error):
                        self.actionError = error.localizedDescription
                    }
                }
            )
            return
        }

        do {
            let localURL = try DiffPathSecurity.resolveLocalFile(root: cwd, relativePath: safeRel)
            if !quickLookCoordinator.present(url: localURL, cache: nil) {
                actionError = "Quick Look could not open \(file.filename)."
            }
        } catch {
            actionError = error.localizedDescription
        }
    }

    func teardown() {
        submitGeneration &+= 1
        isSubmitting = false
        noticeClearTask?.cancel()
        noticeClearTask = nil
        cancelRemoteTransfer()
        quickLookCoordinator.teardown()
    }
}

// MARK: - Inline Review Composer Bar & NSTextView

enum DiffReviewComposerKeyPolicy: Sendable {
    enum Action: Equatable, Sendable {
        case submit
        case insertNewline
        case cancel
        case passToAppKit
    }

    static func action(keyCode: UInt16, modifiers: NSEvent.ModifierFlags, hasMarkedText: Bool) -> Action {
        guard !hasMarkedText else { return .passToAppKit }
        if keyCode == 53 { // Escape
            return .cancel
        }
        if keyCode == 36 || keyCode == 76 { // Return / Keypad Enter
            if modifiers.contains(.shift) {
                return .insertNewline
            }
            if modifiers.intersection([.command, .control, .option]).isEmpty {
                return .submit
            }
        }
        return .passToAppKit
    }
}

struct DiffReviewCommentTextView: NSViewRepresentable {
    @Binding var text: String
    @Binding var measuredHeight: CGFloat
    let focusToken: Int
    let chrome: ChromePalette
    let onSubmit: @MainActor () -> Void
    let onCancel: @MainActor () -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(parent: self)
    }

    func makeNSView(context: Context) -> NSScrollView {
        let scroll = NSScrollView()
        scroll.hasVerticalScroller = true
        scroll.hasHorizontalScroller = false
        scroll.autohidesScrollers = true
        scroll.drawsBackground = false

        let tv = ReviewNSTextView()
        tv.isEditable = true
        tv.isSelectable = true
        tv.isRichText = false
        tv.allowsUndo = true
        tv.drawsBackground = false
        tv.font = .systemFont(ofSize: 12)
        tv.textColor = chrome.contentPrimary
        tv.insertionPointColor = chrome.accent
        tv.textContainerInset = NSSize(width: 0, height: 3)
        tv.textContainer?.lineFragmentPadding = 0
        tv.textContainer?.widthTracksTextView = true
        tv.isVerticallyResizable = true
        tv.isHorizontallyResizable = false
        tv.delegate = context.coordinator

        let coordinator = context.coordinator
        tv.onSubmit = { coordinator.parent.onSubmit() }
        tv.onCancel = { coordinator.parent.onCancel() }

        scroll.documentView = tv
        context.coordinator.textView = tv
        return scroll
    }

    func updateNSView(_ nsView: NSScrollView, context: Context) {
        context.coordinator.parent = self
        guard let tv = context.coordinator.textView else { return }
        tv.textColor = chrome.contentPrimary
        tv.insertionPointColor = chrome.accent
        if tv.string != text && !tv.hasMarkedText() {
            context.coordinator.suppressTextChange = true
            tv.string = text
            context.coordinator.suppressTextChange = false
            context.coordinator.updateHeight()
        }
        if context.coordinator.lastFocusToken != focusToken {
            context.coordinator.lastFocusToken = focusToken
            DispatchQueue.main.async { [weak tv] in
                guard let tv, let window = tv.window else { return }
                if window.firstResponder !== tv {
                    window.makeFirstResponder(tv)
                }
            }
        }
    }

    @MainActor
    final class ReviewNSTextView: NSTextView {
        var onSubmit: (() -> Void)?
        var onCancel: (() -> Void)?

        override func keyDown(with event: NSEvent) {
            switch DiffReviewComposerKeyPolicy.action(
                keyCode: event.keyCode,
                modifiers: event.modifierFlags,
                hasMarkedText: hasMarkedText()
            ) {
            case .submit:
                onSubmit?()
            case .insertNewline:
                insertNewline(nil)
            case .cancel:
                onCancel?()
            case .passToAppKit:
                super.keyDown(with: event)
            }
        }
    }

    @MainActor
    final class Coordinator: NSObject, NSTextViewDelegate {
        var parent: DiffReviewCommentTextView
        weak var textView: ReviewNSTextView?
        var suppressTextChange = false
        var lastFocusToken: Int = 0

        init(parent: DiffReviewCommentTextView) {
            self.parent = parent
            self.lastFocusToken = parent.focusToken
        }

        func textDidChange(_ notification: Notification) {
            guard !suppressTextChange, let tv = textView else { return }
            let val = tv.string
            if parent.text != val {
                parent.text = val
            }
            updateHeight()
        }

        func updateHeight() {
            guard let tv = textView,
                  let layoutManager = tv.layoutManager,
                  let textContainer = tv.textContainer else { return }
            layoutManager.ensureLayout(for: textContainer)
            let rect = layoutManager.usedRect(for: textContainer)
            let clamped = min(110, max(28, ceil(rect.height) + 8))
            if abs(parent.measuredHeight - clamped) > 0.5 {
                parent.measuredHeight = clamped
            }
        }
    }
}

struct DiffInlineReviewComposer: View {
    let target: DiffReviewTarget
    @Binding var commentDraft: String
    let focusToken: Int
    let agent: AgentState?
    let queueState: AgentPromptQueue.PaneQueueState
    let isSubmitting: Bool
    let composerError: String?
    let chrome: ChromePalette
    let onSubmit: () -> Void
    let onCancel: () -> Void

    @State private var measuredHeight: CGFloat = 34

    private var shouldQueue: Bool {
        guard let agent else { return false }
        return agent.status == .working
            || agent.status == .needsInput
            || agent.permission != nil
            || queueState.isSending
            || !queueState.queued.isEmpty
    }

    private var isSubmitDisabled: Bool {
        agent == nil || isSubmitting
    }

    private var submitTitle: String {
        if isSubmitting { return "Sending…" }
        return shouldQueue ? "Queue Review" : "Send Review"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            HStack(spacing: 6) {
                HStack(spacing: 4) {
                    Image(systemName: "text.bubble")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.accent))
                    Text(target.locationLabel)
                        .font(.system(size: 10.5, weight: .semibold, design: .monospaced))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                .padding(.horizontal, 7)
                .padding(.vertical, 3)
                .background(
                    RoundedRectangle(cornerRadius: 5, style: .continuous)
                        .fill(Color(nsColor: chrome.control))
                )

                Spacer(minLength: 4)

                Button {
                    onCancel()
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 10, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        .frame(width: 18, height: 18)
                }
                .buttonStyle(.plain)
                .help("Clear Selection (Esc)")
            }

            if let composerError {
                Text(composerError)
                    .font(.system(size: 10.5))
                    .foregroundStyle(Color(nsColor: chrome.danger))
                    .fixedSize(horizontal: false, vertical: true)
            }

            ZStack(alignment: .topLeading) {
                if commentDraft.isEmpty {
                    Text("Add review comment… (Return to send, Shift+Return for newline)")
                        .font(.system(size: 11.5))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 6)
                        .allowsHitTesting(false)
                }
                DiffReviewCommentTextView(
                    text: $commentDraft,
                    measuredHeight: $measuredHeight,
                    focusToken: focusToken,
                    chrome: chrome,
                    onSubmit: {
                        guard !isSubmitDisabled else { return }
                        onSubmit()
                    },
                    onCancel: onCancel
                )
                .frame(height: measuredHeight)
                .padding(.horizontal, 6)
                .padding(.vertical, 2)
            }
            .background(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .fill(Color(nsColor: chrome.canvas))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.75)
            )

            HStack(spacing: 8) {
                if let agent {
                    Text(shouldQueue ? "Agent busy — will queue for \(agent.name)" : "Target: \(agent.name)")
                        .font(.system(size: 10.5))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .lineLimit(1)
                        .truncationMode(.tail)
                } else {
                    Text("Start a coding agent in this pane to send review comments")
                        .font(.system(size: 10.5))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        .lineLimit(1)
                        .truncationMode(.tail)
                }

                Spacer(minLength: 4)

                Button(submitTitle) {
                    onSubmit()
                }
                .font(.system(size: 11, weight: .semibold))
                .padding(.horizontal, 10)
                .padding(.vertical, 4)
                .background(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .fill(Color(nsColor: isSubmitDisabled ? chrome.control : chrome.accent))
                )
                .foregroundStyle(Color(nsColor: isSubmitDisabled ? chrome.contentDisabled : chrome.surface))
                .buttonStyle(.plain)
                .disabled(isSubmitDisabled)
                .help(agent == nil ? "Start a coding agent in this pane to send review comments" : submitTitle)
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 8)
        .background(Color(nsColor: chrome.surfaceRaised))
    }
}
