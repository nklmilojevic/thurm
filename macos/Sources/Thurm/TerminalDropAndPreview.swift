import AppKit
import Darwin
import PhotosUI
import QuickLookUI
import UniformTypeIdentifiers

/// A transfer a pane's toast shows: what it says, progress fraction, and what Cancel does.
@MainActor
final class PaneTransfer {
    var text: String
    var fraction: Double = 0
    var revealed: Bool
    var cancel: () -> Void = {}

    init(text: String, revealed: Bool = true) {
        self.text = text
        self.revealed = revealed
    }
}

private final class PhotoExportCollector: @unchecked Sendable {
    private let lock = NSLock()
    private var urls: [URL?]
    private var failures = 0

    init(count: Int) {
        urls = Array(repeating: nil, count: count)
    }

    func set(_ url: URL?, at index: Int) {
        lock.lock()
        if let url {
            urls[index] = url
        } else {
            failures += 1
        }
        lock.unlock()
    }

    func finish() -> ([URL], Int) {
        lock.lock()
        defer { lock.unlock() }
        return (urls.compactMap { $0 }, failures)
    }
}

@MainActor
final class PhotoPickerCoordinator: NSObject, PHPickerViewControllerDelegate {
    private weak var hostWindow: NSWindow?
    private weak var sheetWindow: NSWindow?
    private let completion: @MainActor @Sendable ([URL], Int) -> Void

    init(hostWindow: NSWindow?, sheetWindow: NSWindow?,
         completion: @escaping @MainActor @Sendable ([URL], Int) -> Void) {
        self.hostWindow = hostWindow
        self.sheetWindow = sheetWindow
        self.completion = completion
    }

    func picker(_ picker: PHPickerViewController, didFinishPicking results: [PHPickerResult]) {
        if let hostWindow, let sheetWindow {
            hostWindow.endSheet(sheetWindow)
        } else {
            picker.dismiss(nil)
        }
        guard !results.isEmpty else {
            completion([], 0)
            return
        }
        let collector = PhotoExportCollector(count: results.count)
        let group = DispatchGroup()
        for (index, result) in results.enumerated() {
            group.enter()
            let provider = result.itemProvider
            let typeID = provider.hasItemConformingToTypeIdentifier(UTType.image.identifier)
                ? UTType.image.identifier
                : (provider.registeredTypeIdentifiers.first ?? UTType.image.identifier)
            provider.loadFileRepresentation(forTypeIdentifier: typeID) { srcURL, _ in
                defer { group.leave() }
                let dest = srcURL.flatMap { TerminalView.exportPhotoFile(from: $0) }
                collector.set(dest, at: index)
            }
        }
        let done = completion
        group.notify(queue: .main) {
            let (urls, failures) = collector.finish()
            MainActor.assumeIsolated {
                done(urls, failures)
            }
        }
    }
}

/// Keep the directory from the time the context menu opened.
struct FilePreviewRequest: Sendable {
    let reference: TerminalFileReference
    let cwd: String?
    let isRemote: Bool
}

struct NeovimFileOpenTarget: Equatable, Sendable {
    let path: String
    let line: Int?
    let cwd: String?
}

extension TerminalView {
    // MARK: Edit actions

    func hasNativeSelection() -> Bool {
        if let override = hasSelectionForTesting { return override() }
        return !isDetached && Core.shared.hasSelection(pane)
    }

    /// The selected text, or nil without a selection.
    func selectedText() -> String? {
        // Local panes answer from the app's own copy; a remote host gets a moment, not forever.
        guard let resp = Core.shared.request(object: ["CopySelection": ["pane": pane.number]], host: pane.host,
                                             timeout: 2),
              let v = JSON.variant(resp), v.name == "Text",
              let text = v.payload as? String, !text.isEmpty
        else { return nil }
        return text
    }

    /// Where the mouse pointer is now, in this view, or nil when it is not over the view. Read
    /// from the window rather than the hover events, which stop while the window is not key.
    func pointerLocation() -> NSPoint? {
        guard let window else { return nil }
        let point = convert(window.mouseLocationOutsideOfEventStream, from: nil)
        return bounds.contains(point) ? point : nil
    }

    /// The file the mouse pointer is over, as the context menu's Quick Look finds it: a path as
    /// written there, or a `file://` link's path. Nil when the pointer is not over this pane.
    func pointedFile() -> String? {
        guard let point = pointerLocation() else { return nil }
        let p = cellPosition(point)
        guard p.inGrid else { return nil }
        let (text, columns) = renderer.snapshot.rowText(p.row)
        switch TerminalFileReference.at(text: text, columns: columns, column: p.col,
                                        link: linkURL(col: p.col, row: p.row)) {
        case .path(let path)?: return path
        case .fileURL(let url)?: return url.path
        case nil: return nil
        }
    }

    @objc func copy(_ sender: Any?) {
        if isInCopyMode {
            guard let state = copyModeState, state.pending == .none, state.selectionKind != nil else {
                return
            }
            dispatchCopyModeKeyJSON(CopyModeKeyTranslator.charKeyEventJSON("y"))
            return
        }
        clearTransientCopyPulseSpans()
        guard let text = selectedText() else { return }
        PasteboardCache.shared.writeString(text)
        triggerCopyPulse()
    }

    @objc func insertPath(_ sender: Any?) {
        closeCompletion()
        InsertPathPicker.shared.show(for: self)
    }

    @discardableResult
    func insertPickedPath(_ path: String, cwd: String) -> Bool {
        guard !isOffline, window != nil, let info = SessionManager.shared.panes[pane],
              info.alive, !info.passwordInput, info.cwd == cwd,
              !["ssh", "mosh", "mosh-client"].contains(info.foregroundName ?? ""),
              let text = InsertPathPicker.shellText(path) else {
            showToast("The terminal changed. Open Insert Path again.")
            return false
        }
        window?.makeFirstResponder(self)
        type(text)
        return true
    }

    @objc func paste(_ sender: Any?) {
        if isInCopyMode { return }
        closeCompletion()
        SessionManager.shared.paneDidReceiveUserInteraction(pane)
        paste(from: NSPasteboard.general)
    }

    /// Types `text` into the pane as a paste.
    func type(_ text: String) {
        SessionManager.shared.paneDidReceiveUserInteraction(pane)
        if pendingFallbackTab != nil {
            completionQuery &+= 1
            flushPendingFallbackTab()
        }
        if let pasteText { return pasteText(text) }
        Core.shared.paste(pane, text: text)
    }

    var hostTakesFiles: Bool {
        pane.isRemote && (transfersFiles ?? Core.shared.canTransfer(pane.host))
    }

    var hostTakesCwdUploads: Bool {
        pane.isRemote && (transfersCwd ?? Core.shared.canTransferCwd(pane.host))
    }

    enum UploadItemKind: Equatable {
        case file(UInt64)
        case folder
    }

    /// Classifies a local file URL via `lstat` without following symlinks: accepts regular files
    /// and folders, rejecting symlinks, FIFOs, sockets, and device nodes.
    static func uploadableItemKind(_ url: URL) -> UploadItemKind? {
        guard url.isFileURL else { return nil }
        var st = stat()
        guard lstat(url.path, &st) == 0 else { return nil }
        switch st.st_mode & S_IFMT {
        case S_IFREG:
            return .file(UInt64(max(0, st.st_size)))
        case S_IFDIR:
            return .folder
        default:
            return nil
        }
    }

    static func regularFileSize(_ url: URL) -> UInt64? {
        guard case .file(let size)? = uploadableItemKind(url) else { return nil }
        return size
    }

    func paste(from pb: NSPasteboard) {
        if isOffline || isInCopyMode { return }
        if hostTakesFiles {
            switch Self.uploadPlan(pb, pasting: true) {
            case .none: break
            case .files(let urls):
                let hasFolders = urls.contains { Self.uploadableItemKind($0) == .folder }
                if hasFolders {
                    guard hostTakesCwdUploads else {
                        showToast("Update thurmd on \(pane.host) to upload folders.", duration: 5)
                        return
                    }
                    guard confirmCwdPasteAllowed(urls) else { return }
                    startUpload(.files(urls), from: pb, destination: .paneCwd)
                } else {
                    // Ordinary Finder file paste stays in private Drops so pasting into a shared
                    // directory never silently widens file visibility with source permission bits.
                    startUpload(.files(urls), from: pb, destination: .drops)
                }
                return
            case let plan:
                startUpload(plan, from: pb)
                return
            }
        }
        if pane.isRemote {
            if !hostTakesFiles, !Self.hasCopiedFiles(pb),
               PasteboardCache.shared.string(pb) == nil,
               PasteboardCache.shared.hasImage(pb) {
                guard let png = Self.pngData(pb) else { return }
                uploadRemoteTempImage(png)
                return
            }
        } else if PasteboardCache.shared.string(pb) == nil, PasteboardCache.shared.hasImage(pb) {
            if let path = Self.saveDroppedImage(pb), let escaped = Self.shellEscape(path) {
                type(escaped + " ")
            }
            return
        }
        guard let text = PasteboardCache.shared.string(pb), !text.isEmpty, pasteConfirmed(text) else { return }
        type(text)
    }

    /// `confirm_multiline_paste`: several lines into a program without bracketed paste would
    /// run one by one as they arrive, or text containing `\x1b[201~` could break out of bracketed
    /// paste; ask first. For pastes and drops alike.
    func pasteConfirmed(_ text: String) -> Bool {
        let bracketed = (snapshotModes & TermMode.bracketedPaste) != 0
        guard let kind = TerminalTextInputLogic.pasteConfirmation(
            text, confirmEnabled: config.confirmMultilinePaste, bracketedPaste: bracketed
        ) else { return true }
        let alert = NSAlert()
        switch kind {
        case .multiline(let lines):
            alert.messageText = lines == 1 ? "Paste 1 line?" : "Paste \(lines) lines?"
            alert.informativeText = "The program in this pane did not enable bracketed paste, so every line "
                + "may run as a separate command as soon as it is pasted."
        case .unsafeSequence:
            alert.messageText = "Paste text containing terminal escape sequences?"
            alert.informativeText = "The text contains a bracketed-paste end sequence that could break out "
                + "of paste mode and run commands in this pane."
        }
        alert.alertStyle = .warning
        alert.addButton(withTitle: "Paste")
        alert.addButton(withTitle: "Cancel")
        return alert.runModal() == .alertFirstButtonReturn
    }

    // MARK: Drag and drop

    override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation {
        if isOffline || isInCopyMode { return [] }
        let pb = sender.draggingPasteboard
        if pane.isRemote {
            if hostTakesFiles {
                switch Self.uploadPlan(pb, pasting: false) {
                case .files, .invalidFile, .image: return .copy
                case .none: break
                }
            } else if Self.hasCopiedFiles(pb) {
                return []
            } else if PasteboardCache.shared.hasImage(pb) {
                return .copy
            }
        }
        return dropText(pb) == nil ? [] : .copy
    }

    override func draggingUpdated(_ sender: NSDraggingInfo) -> NSDragOperation {
        draggingEntered(sender)
    }

    override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
        if isOffline || isInCopyMode { return false }
        let pb = sender.draggingPasteboard
        if hostTakesFiles {
            switch Self.uploadPlan(pb, pasting: false) {
            case .none: break
            case let plan:
                window?.makeKeyAndOrderFront(nil)
                window?.makeFirstResponder(self)
                startUpload(plan, from: pb)
                return true
            }
        }
        if pane.isRemote {
            if Self.hasCopiedFiles(pb) { return false }
            if PasteboardCache.shared.hasImage(pb), let png = Self.pngData(pb) {
                window?.makeKeyAndOrderFront(nil)
                window?.makeFirstResponder(self)
                uploadRemoteTempImage(png)
                return true
            }
        }
        guard let text = dropText(pb, materialize: true) else { return false }
        window?.makeKeyAndOrderFront(nil)
        window?.makeFirstResponder(self)
        guard pasteConfirmed(text) else { return false }
        type(text)
        return true
    }

    /// What a drop inserts: shell-escaped paths for local files, the URL for links, image data saved to
    /// a temporary PNG (e.g. an image dragged out of a browser), or plain text. `materialize`
    /// writes that PNG; without it only the kind of content is checked.
    func dropText(_ pb: NSPasteboard, materialize: Bool = false) -> String? {
        let urls = PasteboardCache.shared.fileURLs(pb)
        if !urls.isEmpty {
            if pane.isRemote {
                return hostTakesFiles ? "" : nil
            }
            let paths = urls.compactMap { Self.shellEscape($0.path) }
            return paths.isEmpty ? "" : paths.joined(separator: " ") + " "
        }
        if PasteboardCache.shared.hasImage(pb) {
            guard materialize else { return "" }
            if !pane.isRemote, let path = Self.saveDroppedImage(pb), let escaped = Self.shellEscape(path) {
                return escaped + " "
            }
        }
        if let url = pb.readObjects(forClasses: [NSURL.self], options: nil)?.first as? URL {
            return url.absoluteString
        }
        if let text = PasteboardCache.shared.string(pb), !text.isEmpty { return text }
        return nil
    }

    /// Informative warning shown before pasting Finder selections containing folders directly into
    /// the pane's working directory instead of Private Drops.
    static func cwdPasteConfirmationInformativeText(host: String) -> String {
        "All selected items, including regular files, are uploaded directly into the pane's working directory rather than Private Drops. Their source permissions apply, so other users with access to that directory on \(host) may be able to read them."
    }

    /// Confirms pasting Finder folders directly into the pane's working directory, explaining that
    /// CWD uploads inherit directory/source permissions rather than private Drops isolation.
    private func confirmCwdPasteAllowed(_ urls: [URL]) -> Bool {
        if let confirmCwdPaste {
            return confirmCwdPaste(urls, pane.host)
        }
        let alert = NSAlert()
        alert.messageText = urls.count == 1
            ? "Upload folder to \(pane.host)'s working directory?"
            : "Upload \(urls.count) items to \(pane.host)'s working directory?"
        alert.informativeText = Self.cwdPasteConfirmationInformativeText(host: pane.host)
        alert.alertStyle = .informational
        alert.addButton(withTitle: "Upload to Working Directory")
        alert.addButton(withTitle: "Cancel")
        return alert.runModal() == .alertFirstButtonReturn
    }

    /// What `pb` sends to a remote pane's host. Files and folders copied with Finder's filename
    /// text or dropped directly upload; explicit non-filename text pastes as text.
    static func uploadPlan(_ pb: NSPasteboard, pasting: Bool) -> UploadPlan {
        TerminalTextInputLogic.uploadPlan(
            fileURLs: PasteboardCache.shared.fileURLs(pb),
            hasImage: PasteboardCache.shared.hasImage(pb),
            stringValue: PasteboardCache.shared.string(pb),
            pasting: pasting,
            isUploadableItem: { uploadableItemKind($0) != nil }
        )
    }

    /// **Send Copied Files**: the files/folders on the pasteboard go to the pane's working directory.
    @objc func sendCopiedFiles(_ sender: Any?) {
        sendCopiedFiles(from: NSPasteboard.general)
    }

    func sendCopiedFiles(from pb: NSPasteboard) {
        guard !isOffline, hostTakesFiles else { return }
        switch Self.uploadPlan(pb, pasting: false) {
        case .files(let urls):
            startUpload(.files(urls), from: pb, destination: .paneCwd)
        case .invalidFile(let name):
            startUpload(.invalidFile(name), from: pb)
        case .image, .none:
            showToast("No files were copied.")
        }
    }

    /// **Send Copied Files to Private Drops**: sends copied regular files to the daemon's private
    /// Drops directory (useful when the shell's working directory is read-only or shared).
    @objc func sendCopiedFilesPrivately(_ sender: Any?) {
        sendCopiedFilesPrivately(from: NSPasteboard.general)
    }

    func sendCopiedFilesPrivately(from pb: NSPasteboard) {
        guard !isOffline, hostTakesFiles else { return }
        switch Self.uploadPlan(pb, pasting: false) {
        case .files(let urls):
            startUpload(.files(urls), from: pb, destination: .drops)
        case .invalidFile(let name):
            startUpload(.invalidFile(name), from: pb)
        case .image, .none:
            showToast("No files were copied.")
        }
    }

    /// Whether `pb` has files to send to the host (for **Send Copied Files**).
    static func hasCopiedFiles(_ pb: NSPasteboard) -> Bool {
        !PasteboardCache.shared.fileURLs(pb).isEmpty
    }

    /// Builds a persistent, non-clipped warning alert showing the daemon's partial-publication
    /// details so the user can inspect (and copy) every entry that already landed in the remote
    /// working directory before retrying.
    @MainActor
    static func makePartialPublishAlert(host: HostId, message: String) -> NSAlert {
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = "Upload partially completed on \(host)"
        alert.addButton(withTitle: "OK")
        alert.addButton(withTitle: "Copy Details")
        if message.count > 200 {
            alert.informativeText =
                "Some entries were already placed in the working directory before the upload failed. Review the details returned by the host below; long lists may omit names, so inspect the destination directory before retrying."
            let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 380, height: 120))
            scroll.hasVerticalScroller = true
            scroll.borderType = .bezelBorder
            let textView = NSTextView(frame: NSRect(x: 0, y: 0, width: 364, height: 120))
            textView.isEditable = false
            textView.isSelectable = true
            textView.drawsBackground = false
            textView.font = NSFont.monospacedSystemFont(ofSize: 11, weight: .regular)
            textView.textContainer?.widthTracksTextView = true
            textView.string = message
            scroll.documentView = textView
            alert.accessoryView = scroll
        } else {
            alert.informativeText = message
        }
        return alert
    }

    @MainActor
    static func presentPartialPublishError(
        host: HostId,
        message: String,
        preferredWindow: NSWindow?,
        presenter: (@MainActor (NSAlert, NSWindow?) -> Void)? = nil
    ) {
        let alert = makePartialPublishAlert(host: host, message: message)
        let eligibleWindow: NSWindow? = {
            if let preferredWindow,
               FilePanelService.WindowSheetEligibility(window: preferredWindow).canHostSheet {
                return preferredWindow
            }
            let candidates = [NSApp.keyWindow, NSApp.mainWindow].compactMap { $0 } + NSApp.windows
            return candidates.first {
                FilePanelService.WindowSheetEligibility(window: $0).canHostSheet
            }
        }()
        if let presenter {
            presenter(alert, eligibleWindow)
            return
        }
        let handleResponse: (NSApplication.ModalResponse) -> Void = { response in
            if response == .alertSecondButtonReturn {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(message, forType: .string)
            }
        }
        if let eligibleWindow {
            alert.beginSheetModal(for: eligibleWindow, completionHandler: handleResponse)
        } else {
            handleResponse(alert.runModal())
        }
    }

    static func uploadErrorMessage(_ outcome: TransferOutcome, host: HostId) -> String? {
        if let e = outcome.error, !e.isEmpty, outcome.partialPublish {
            return "Could not upload to \(host): \(e)"
        }
        if let kind = outcome.errorKind {
            switch kind {
            case .fileChanged:
                return "Could not upload to \(host): a file was modified during upload."
            case .noSpace:
                return "Could not upload to \(host): not enough free space on the host."
            case .disconnected:
                return "Could not upload to \(host): connection interrupted."
            case .terminalClosed:
                return "Could not upload: this terminal has closed."
            }
        }
        guard let e = outcome.error else { return nil }
        return "Could not upload to \(host): \(e)"
    }

    /// Sends what `plan` names to the pane's host as one batch, with a toast and pane header
    /// indicator showing progress and allowing cancellation.
    func startUpload(_ plan: UploadPlan, from pb: NSPasteboard, owned ownedURLs: [URL] = [],
                     destination overrideDestination: UploadDestination? = nil) {
        let cleanup = {
            for url in ownedURLs { try? FileManager.default.removeItem(at: url) }
        }
        var files: [(path: String, name: String?)] = []
        var totalBytes: UInt64 = 0
        var owned = ownedURLs
        var hasFolders = false
        var destination: UploadDestination = overrideDestination ?? .paneCwd
        var allowFolders = false
        var displayTitle = "Upload"
        switch plan {
        case .none:
            cleanup()
            return
        case .invalidFile(let name):
            cleanup()
            showToast("\"\(name)\" can't be uploaded. Select regular files or folders.", duration: 5)
            return
        case .files(let urls):
            for url in urls {
                switch Self.uploadableItemKind(url) {
                case .file(let size)?:
                    let (sum, overflow) = totalBytes.addingReportingOverflow(size)
                    totalBytes = overflow ? .max : sum
                case .folder?:
                    hasFolders = true
                case nil:
                    cleanup()
                    let name = url.lastPathComponent.isEmpty ? url.path : url.lastPathComponent
                    showToast("\"\(name)\" can't be uploaded. Select regular files or folders.", duration: 5)
                    return
                }
            }
            if destination == .drops && hasFolders {
                cleanup()
                showToast("Only regular files can be sent to Private Drops, not folders.", duration: 5)
                return
            }
            if destination == .paneCwd && hasFolders && !hostTakesCwdUploads {
                cleanup()
                showToast("Update thurmd on \(pane.host) to upload folders.", duration: 5)
                return
            }
            files = urls.map { ($0.path, nil) }
            allowFolders = (destination == .paneCwd)
            displayTitle = TerminalTextInputLogic.uploadItemTitle(urls: urls)
        case .image:
            guard let path = Self.saveDroppedImage(pb) else {
                cleanup()
                showToast("Could not read the image.", duration: 5)
                return
            }
            let url = URL(fileURLWithPath: path)
            totalBytes = Self.regularFileSize(url) ?? 0
            files = [(path, url.lastPathComponent)]
            owned = [url] + ownedURLs
            destination = .drops
            allowFolders = false
            displayTitle = url.lastPathComponent
        }
        let uploadID = UUID()
        let item = PaneTransfer(
            text: TerminalTextInputLogic.uploadToastTitle(
                fileCount: files.count, totalBytes: totalBytes, hasFolders: hasFolders
            ),
            revealed: false
        )
        let queued = uploading
        uploadQueue.append((
            id: uploadID,
            files: files,
            totalBytes: totalBytes,
            hasFolders: hasFolders,
            destination: destination,
            allowFolders: allowFolders,
            item: item,
            owned: owned
        ))
        let store = uploadStore
        let targetPane = pane
        let cancelQueued: () -> Void = { [weak self] in
            store.remove(id: uploadID, pane: targetPane)
            guard let self else { return }
            if let idx = self.uploadQueue.firstIndex(where: { $0.id == uploadID }) {
                let removed = self.uploadQueue.remove(at: idx)
                for url in removed.owned { try? FileManager.default.removeItem(at: url) }
                self.endTransfer(removed.item)
            }
        }
        item.cancel = cancelQueued
        store.add(
            PaneUploadItem(
                id: uploadID,
                pane: targetPane,
                title: displayTitle,
                isFolder: hasFolders,
                itemCount: files.count,
                doneBytes: 0,
                totalBytes: totalBytes,
                queued: queued,
                totalKnown: false
            ),
            cancel: cancelQueued
        )
        beginTransfer(item, revealDelay: transferRevealDelay)
        sendNextUpload()
    }

    /// Starts the first waiting batch, unless one is being sent.
    func sendNextUpload() {
        guard !uploading, !uploadQueue.isEmpty else { return }
        let store = uploadStore
        let targetPane = pane
        if isDetached || isOffline || !hostTakesFiles || SessionManager.shared.panes[pane]?.alive == false {
            let closed = isDetached || SessionManager.shared.panes[pane]?.alive == false
            let host = pane.host
            let remaining = uploadQueue
            uploadQueue.removeAll()
            for batch in remaining {
                for url in batch.owned { try? FileManager.default.removeItem(at: url) }
                store.remove(id: batch.id, pane: targetPane)
                endTransfer(batch.item)
            }
            if !isDetached {
                showToast(closed ? "This terminal has closed." : "Not connected to \(host).", duration: 5)
            }
            return
        }
        let batch = uploadQueue.removeFirst()
        let host = pane.host
        let partialPresenter = partialPublishPresenter
        let capturedWindow = window
        uploading = true
        var finished = false
        var cancelledLocally = false
        store.update(
            id: batch.id,
            pane: targetPane,
            doneBytes: 0,
            totalBytes: batch.totalBytes,
            queued: false,
            totalKnown: false
        )
        updateTransfer(
            batch.item,
            TerminalTextInputLogic.uploadToastTitle(
                fileCount: batch.files.count, totalBytes: batch.totalBytes, hasFolders: batch.hasFolders
            )
        )
        let rawCancel = uploader(pane, batch.files, batch.destination, batch.allowFolders, { [weak self] p in
            guard !finished, !cancelledLocally else { return }
            let shownTotal = p.total > 0 ? p.total : batch.totalBytes
            // Keep zero-byte batches indeterminate while active so the toast never shows 100%
            // before the daemon confirms completion.
            let activeFraction: Double? = shownTotal > 0
                ? min(1, max(0, Double(p.done) / Double(shownTotal)))
                : nil
            store.update(
                id: batch.id,
                pane: targetPane,
                doneBytes: p.done,
                totalBytes: shownTotal,
                queued: false,
                totalKnown: true
            )
            self?.updateTransfer(
                batch.item,
                TerminalTextInputLogic.uploadToastTitle(
                    fileCount: batch.files.count,
                    totalBytes: shownTotal,
                    fraction: activeFraction,
                    hasFolders: batch.hasFolders
                ),
                fraction: activeFraction
            )
        }, { [weak self, weak hostWindow = capturedWindow] outcome in
            finished = true
            store.remove(id: batch.id, pane: targetPane)
            for url in batch.owned { try? FileManager.default.removeItem(at: url) }
            if !outcome.cancelled,
               outcome.partialPublish,
               let msg = Self.uploadErrorMessage(outcome, host: host) {
                self?.endTransfer(batch.item)
                let preferredWindow = self?.window ?? hostWindow
                Self.presentPartialPublishError(
                    host: host,
                    message: msg,
                    preferredWindow: preferredWindow,
                    presenter: self?.partialPublishPresenter ?? partialPresenter
                )
                if let self {
                    self.uploading = false
                    self.sendNextUpload()
                }
                return
            }
            guard let self else { return }
            self.endTransfer(batch.item)
            if outcome.cancelled {
                // Silent cancel: dismiss progress notice with no error toast.
            } else if outcome.folder {
                self.showToast("Only files are sent to \(host), not folders.", duration: 5)
            } else if let msg = Self.uploadErrorMessage(outcome, host: host) {
                self.showToast(msg, duration: 6)
            }
            self.uploading = false
            self.sendNextUpload()
        })
        let cancelActive: () -> Void = {
            guard !cancelledLocally else { return }
            cancelledLocally = true
            rawCancel?()
            store.remove(id: batch.id, pane: targetPane)
        }
        batch.item.cancel = cancelActive
        store.setCancel(id: batch.id, pane: targetPane, cancel: cancelActive)
    }

    /// Downloads the file at `path` on this pane's host into `dir` (`~/Downloads`) under a
    /// free name, with progress and Cancel in the toast. Shows the file in Finder when done.
    func download(remotePath path: String, into dir: URL,
                  start: Core.FolderDownloadStarter = Core.startFolderDownload,
                  reveal: @escaping (URL) -> Void = { NSWorkspace.shared.activateFileViewerSelecting([$0]) }) {
        let name = (path as NSString).lastPathComponent
        let host = pane.host
        let item = PaneTransfer(text: "Downloading \(name) from \(host)…", revealed: true)
        beginTransfer(item)
        var finished = false
        let cancel = start(pane, path, dir, name.isEmpty ? "file" : name, { [weak self] p in
            guard !finished else { return }
            self?.updateTransfer(item, "Downloading \(name) from \(host)… \(Int(p.fraction * 100))%",
                                 fraction: p.fraction)
        }, { [weak self] outcome in
            finished = true
            self?.endTransfer(item)
            if outcome.cancelled {
                self?.showToast("Download of \(name) cancelled")
                return
            }
            guard outcome.error == nil, let saved = outcome.savedTo else {
                self?.showToast("Could not download \(name): \(outcome.error ?? "nothing was saved")", duration: 6)
                return
            }
            let dest = URL(fileURLWithPath: saved)
            self?.showToast("Downloaded \(dest.lastPathComponent) to \(dir.lastPathComponent)")
            reveal(dest)
        })
        item.cancel = cancel ?? {}
    }

    /// The pane's view is going: transfers under way are cancelled (their ends clean up after
    /// them), and batches still waiting are dropped with the images made for them.
    func endTransfers() {
        transferRevealWork?.cancel()
        transferRevealWork = nil
        for waiting in uploadQueue {
            for url in waiting.owned { try? FileManager.default.removeItem(at: url) }
        }
        uploadQueue.removeAll()
        for transfer in transfers { transfer.cancel() }
        uploadStore.removeAll(for: pane)
    }

    // MARK: Transfer toast

    func beginTransfer(_ item: PaneTransfer, revealDelay: TimeInterval = 0) {
        transfers.append(item)
        if revealDelay <= 0 {
            item.revealed = true
            refreshTransferToast()
            return
        }
        if transferRevealWork == nil {
            let work = DispatchWorkItem { [weak self] in
                MainActor.assumeIsolated {
                    guard let self else { return }
                    self.transferRevealWork = nil
                    var any = false
                    for transfer in self.transfers where !transfer.revealed {
                        transfer.revealed = true
                        any = true
                    }
                    if any { self.refreshTransferToast() }
                }
            }
            transferRevealWork = work
            DispatchQueue.main.asyncAfter(deadline: .now() + revealDelay, execute: work)
        }
    }

    func updateTransfer(_ item: PaneTransfer, _ text: String, fraction: Double? = nil) {
        item.text = text
        if let fraction { item.fraction = fraction }
        if item.revealed, transfers.first(where: \.revealed) === item {
            refreshTransferToast()
        }
    }

    func endTransfer(_ item: PaneTransfer) {
        transfers.removeAll { $0 === item }
        if transfers.isEmpty {
            transferRevealWork?.cancel()
            transferRevealWork = nil
        }
        refreshTransferToast()
    }

    /// The first revealed transfer, and how many more, or no toast once none is left. A message shown
    /// meanwhile (an error, a result) stays its time: the transfer comes back once it is gone
    /// (`removeToast`).
    func refreshTransferToast() {
        let revealed = transfers.filter(\.revealed)
        guard let first = revealed.first else { return hideTransferToast() }
        if let shown = toastView, shown !== transferToast?.box {
            transferToast?.label.stringValue = first.text
            return
        }
        let more = revealed.count - 1
        let text = more > 0 ? "\(first.text) (\(more) more)" : first.text
        showTransferToast(text, fraction: first.fraction)
    }

    /// The message a toast shows now, other than the transfer toast's.
    var shownMessage: String? {
        guard let shown = toastView, shown !== transferToast?.box else { return nil }
        return shown.subviews.compactMap { ($0 as? NSTextField)?.stringValue }.first
    }

    /// Whether the transfer toast, with its Cancel, is showing, and what it says.
    var shownTransfer: String? {
        guard let t = transferToast, t.box === toastView, t.box.superview === self, t.box.alphaValue > 0
        else { return nil }
        return t.label.stringValue
    }

    /// The transfer toast, made or updated: stays until the transfers end. A transient toast
    /// shown meanwhile must not take it down with its fade.
    func showTransferToast(_ text: String, fraction: Double = 0) {
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(fadeToast), object: nil)
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(removeToast), object: nil)
        let clamped = min(1, max(0, fraction))
        if let t = transferToast, t.box === toastView {
            t.box.alphaValue = 1
            t.label.stringValue = text
            t.label.sizeToFit()
            t.box.frame.size.width = t.label.frame.width + 90
            CATransaction.begin()
            CATransaction.setDisableActions(true)
            t.progressBar.frame = CGRect(x: 0, y: 0, width: t.box.frame.width * CGFloat(clamped), height: 2)
            CATransaction.commit()
            layoutOverlays()
            return
        }
        toastView?.removeFromSuperview()
        let chrome = SessionManager.shared.config.chrome
        let label = NSTextField(labelWithString: text)
        label.font = NSFont.systemFont(ofSize: 11, weight: .medium)
        label.textColor = chrome.contentPrimary
        label.sizeToFit()
        let cancel = NSButton(title: "Cancel", target: self, action: #selector(cancelShownTransfer(_:)))
        cancel.bezelStyle = .inline
        cancel.controlSize = .small
        cancel.font = NSFont.systemFont(ofSize: 11)
        cancel.sizeToFit()
        let height = max(label.frame.height, cancel.frame.height) + 8
        let box = NSView(frame: NSRect(x: 0, y: 0, width: label.frame.width + 90, height: height))
        box.wantsLayer = true
        box.layer?.backgroundColor = chrome.surfaceRaised.withAlphaComponent(0.92).cgColor
        box.layer?.cornerRadius = ChromeRadius.control
        box.layer?.masksToBounds = true
        let bar = CALayer()
        bar.backgroundColor = chrome.accent.cgColor
        bar.frame = CGRect(x: 0, y: 0, width: box.frame.width * CGFloat(clamped), height: 2)
        box.layer?.addSublayer(bar)
        label.frame.origin = NSPoint(x: 10, y: (height - label.frame.height) / 2)
        label.autoresizingMask = [.maxXMargin]
        cancel.frame.origin = NSPoint(x: box.frame.width - cancel.frame.width - 8,
                                      y: (height - cancel.frame.height) / 2)
        cancel.autoresizingMask = [.minXMargin]
        box.addSubview(label)
        box.addSubview(cancel)
        addSubview(box)
        toastView = box
        transferToast = (box, label, bar)
        layoutOverlays()
    }

    func hideTransferToast() {
        if let t = transferToast, t.box === toastView {
            toastView?.removeFromSuperview()
            toastView = nil
        }
        transferToast = nil
    }

    /// The toast's Cancel: stops the transfer it shows.
    @objc func cancelShownTransfer(_ sender: Any?) {
        transfers.first(where: \.revealed)?.cancel() ?? transfers.first?.cancel()
    }

    /// The pasteboard's image as PNG.
    static func pngData(_ pb: NSPasteboard) -> Data? {
        PasteboardCache.shared.pngData(pb)
    }

    /// Uploads a pasted or dropped image to a private file on a remote pane's host
    /// asynchronously, inserting its escaped remote path once written.
    func uploadRemoteTempImage(_ png: Data) {
        let targetPane = pane
        let host = pane.host
        let epoch = currentConnectionEpoch(host)
        tempFileWriter(host, "paste.png", png) { [weak self] written in
            guard let self, !self.isDetached, !self.isOffline,
                  self.pane == targetPane, self.currentConnectionEpoch(host) == epoch
            else { return }
            if let error = written.error {
                self.showToast("Could not copy the image to \(host): \(error)", duration: 5)
                return
            }
            guard let path = written.path, let escaped = Self.shellEscape(path) else { return }
            let text = escaped + " "
            guard self.pasteConfirmed(text) else { return }
            self.type(text)
        }
    }

    nonisolated private static func ensurePrivateDropsDir() -> URL? {
        let fm = FileManager.default
        let dir = fm.temporaryDirectory.appendingPathComponent("thurm-drops", isDirectory: true)
        if let attrs = try? fm.attributesOfItem(atPath: dir.path) {
            guard (attrs[.type] as? FileAttributeType) == .typeDirectory else { return nil }
        } else {
            do {
                try fm.createDirectory(at: dir, withIntermediateDirectories: true,
                                       attributes: [.posixPermissions: 0o700])
            } catch {
                return nil
            }
        }
        var st = stat()
        guard lstat(dir.path, &st) == 0,
              (st.st_mode & S_IFMT) == S_IFDIR,
              st.st_uid == getuid() else { return nil }
        _ = chmod(dir.path, 0o700)
        return dir
    }

    nonisolated private static func writePrivateDropFile(in dir: URL, filename: String, data: Data) -> URL? {
        let file = dir.appendingPathComponent(filename)
        let fd = Darwin.open(file.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard fd >= 0 else { return nil }
        let ok = data.withUnsafeBytes { buf -> Bool in
            guard let base = buf.baseAddress else { return true }
            var written = 0
            while written < buf.count {
                let n = Darwin.write(fd, base.advanced(by: written), buf.count - written)
                if n > 0 {
                    written += n
                } else if n < 0 && errno == EINTR {
                    continue
                } else {
                    return false
                }
            }
            return true
        }
        Darwin.close(fd)
        guard ok else {
            Darwin.unlink(file.path)
            return nil
        }
        return file
    }

    nonisolated static func exportPhotoFile(from srcURL: URL) -> URL? {
        guard srcURL.isFileURL else { return nil }
        var st = stat()
        guard lstat(srcURL.path, &st) == 0,
              (st.st_mode & S_IFMT) == S_IFREG
        else { return nil }

        let srcFD = Darwin.open(srcURL.path, O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC)
        guard srcFD >= 0 else { return nil }
        defer { _ = Darwin.close(srcFD) }

        var fdStat = stat()
        guard fstat(srcFD, &fdStat) == 0,
              (fdStat.st_mode & S_IFMT) == S_IFREG
        else { return nil }

        guard let dir = ensurePrivateDropsDir() else { return nil }
        let rawExt = srcURL.pathExtension.lowercased().filter { $0.isASCII && ($0.isLetter || $0.isNumber) }
        let ext = rawExt.isEmpty ? "png" : String(rawExt.prefix(10))
        let file = dir.appendingPathComponent("photo-\(UUID().uuidString.prefix(8)).\(ext)")
        let dstFD = Darwin.open(file.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard dstFD >= 0 else { return nil }

        var ok = true
        var buffer = [UInt8](repeating: 0, count: 64 * 1024)
        while true {
            let n = buffer.withUnsafeMutableBytes { raw in
                Darwin.read(srcFD, raw.baseAddress, raw.count)
            }
            if n > 0 {
                var written = 0
                let writeOK = buffer.withUnsafeBytes { raw -> Bool in
                    guard let base = raw.baseAddress else { return false }
                    while written < n {
                        let w = Darwin.write(dstFD, base.advanced(by: written), n - written)
                        if w > 0 {
                            written += w
                        } else if w < 0 && errno == EINTR {
                            continue
                        } else {
                            return false
                        }
                    }
                    return true
                }
                if !writeOK {
                    ok = false
                    break
                }
            } else if n == 0 {
                break
            } else if errno == EINTR {
                continue
            } else {
                ok = false
                break
            }
        }
        _ = Darwin.close(dstFD)
        guard ok else {
            _ = Darwin.unlink(file.path)
            return nil
        }
        return file
    }

    static func saveDroppedImage(_ pb: NSPasteboard) -> String? {
        guard let png = pngData(pb), let dir = ensurePrivateDropsDir() else { return nil }
        pruneOldFiles(in: dir)
        return writePrivateDropFile(in: dir, filename: "image-\(UUID().uuidString.prefix(8)).png", data: png)?.path
    }

    /// Dropped images are used by path for a moment, then never again: forget old ones.
    static func pruneOldFiles(in dir: URL, olderThan age: TimeInterval = 24 * 60 * 60) {
        let fm = FileManager.default
        guard let files = try? fm.contentsOfDirectory(
            at: dir,
            includingPropertiesForKeys: [.contentModificationDateKey, .isSymbolicLinkKey]
        ) else { return }
        for file in files {
            guard let values = try? file.resourceValues(forKeys: [.contentModificationDateKey, .isSymbolicLinkKey]),
                  values.isSymbolicLink != true,
                  let date = values.contentModificationDate,
                  Date().timeIntervalSince(date) > age else { continue }
            try? fm.removeItem(at: file)
        }
    }

    static let insertFilesOpenOptions = FilePanelService.OpenOptions(
        prompt: "Insert",
        allowsMultipleSelection: true,
        canChooseFiles: true,
        canChooseDirectories: true,
        resolvesAliases: false
    )

    @objc func insertFiles(_ sender: Any?) {
        closeCompletion()
        guard !isDetached, !isOffline, (!pane.isRemote || hostTakesFiles),
              SessionManager.shared.panes[pane]?.alive != false
        else { return }
        let handle: @MainActor ([URL]) -> Void = { [weak self] urls in
            self?.handlePickedFiles(urls)
        }
        if let pickFiles {
            pickFiles(handle)
            return
        }
        FilePanelService.shared.open(options: Self.insertFilesOpenOptions, window: window) { urls in
            guard let urls, !urls.isEmpty else { return }
            handle(urls)
        }
    }

    func handlePickedFiles(_ urls: [URL]) {
        guard !urls.isEmpty else { return }
        guard !isDetached, !isOffline, SessionManager.shared.panes[pane]?.alive != false else {
            showToast("This terminal has closed.", duration: 5)
            return
        }
        if pane.isRemote {
            guard hostTakesFiles else {
                showToast("Not connected to \(pane.host).", duration: 5)
                return
            }
            for url in urls where Self.uploadableItemKind(url) == nil {
                let name = url.lastPathComponent.isEmpty ? url.path : url.lastPathComponent
                showToast("\"\(name)\" can't be uploaded. Select regular files or folders.", duration: 5)
                return
            }
            startUpload(.files(urls), from: NSPasteboard.general, destination: .paneCwd)
            return
        }
        let escaped = urls.compactMap { Self.shellEscape($0.path) }
        guard escaped.count == urls.count else {
            showToast("Selected file path cannot be safely inserted.", duration: 5)
            return
        }
        let text = escaped.joined(separator: " ") + " "
        guard pasteConfirmed(text) else { return }
        type(text)
    }

    @objc func insertPhotos(_ sender: Any?) {
        closeCompletion()
        guard !isDetached, !isOffline, (!pane.isRemote || hostTakesFiles),
              SessionManager.shared.panes[pane]?.alive != false
        else { return }
        if let pickPhotos {
            pickPhotos { [weak self] urls in
                self?.handlePickedPhotos(urls, failures: 0)
            }
            return
        }
        guard let window else {
            showToast("Open a window to choose photos.", duration: 5)
            return
        }
        var config = PHPickerConfiguration()
        config.filter = .images
        config.selectionLimit = 0
        let picker = PHPickerViewController(configuration: config)
        let sheet = NSWindow(contentViewController: picker)
        sheet.setContentSize(NSSize(width: 640, height: 480))
        let coordinator = PhotoPickerCoordinator(hostWindow: window, sheetWindow: sheet) { [weak self] urls, failures in
            guard let self else {
                for url in urls { try? FileManager.default.removeItem(at: url) }
                return
            }
            self.photoPickerCoordinator = nil
            self.handlePickedPhotos(urls, failures: failures)
        }
        photoPickerCoordinator = coordinator
        picker.delegate = coordinator
        window.beginSheet(sheet)
    }

    func handlePickedPhotos(_ urls: [URL], failures: Int) {
        let cleanup = {
            for url in urls { try? FileManager.default.removeItem(at: url) }
        }
        if urls.isEmpty {
            if failures > 0 {
                showToast("Could not read the selected photos.", duration: 5)
            }
            return
        }
        guard !isDetached, !isOffline, SessionManager.shared.panes[pane]?.alive != false else {
            cleanup()
            if !isDetached {
                let closed = SessionManager.shared.panes[pane]?.alive == false
                showToast(closed ? "This terminal has closed." : "Not connected to \(pane.host).", duration: 5)
            }
            return
        }
        if pane.isRemote {
            guard hostTakesFiles else {
                cleanup()
                showToast("Not connected to \(pane.host).", duration: 5)
                return
            }
            for url in urls where Self.regularFileSize(url) == nil {
                cleanup()
                let name = url.lastPathComponent.isEmpty ? url.path : url.lastPathComponent
                showToast("\"\(name)\" can't be uploaded. Select regular files.", duration: 5)
                return
            }
            startUpload(.files(urls), from: NSPasteboard.general, owned: urls, destination: .drops)
            return
        }
        let escaped = urls.compactMap { Self.shellEscape($0.path) }
        guard escaped.count == urls.count else {
            cleanup()
            showToast("Selected photo path cannot be safely inserted.", duration: 5)
            return
        }
        let text = escaped.joined(separator: " ") + " "
        guard pasteConfirmed(text) else {
            cleanup()
            return
        }
        type(text)
    }

    @objc override func selectAll(_ sender: Any?) {
        if isInCopyMode { return }
        Core.shared.send(object: ["Selection": ["pane": pane.number, "op": "SelectAll"]], host: pane.host)
    }

    /// Cmd+K: clear the screen and scrollback, keeping the prompt at the top.
    @objc func clearScreen(_ sender: Any?) {
        closeCompletion()
        Core.shared.send(object: ["ClearScreen": ["pane": pane.number]], host: pane.host)
        needsRender = true
    }

    @objc func clearScrollback(_ sender: Any?) {
        closeCompletion()
        Core.shared.send(object: ["ClearScrollback": ["pane": pane.number]], host: pane.host)
        needsRender = true
    }

    /// Asks the on-device model (`ai.explain`) what happened in the last command, and shows it.
    @objc func explainLastCommand(_ sender: Any?) {
        // Asynchronous, and the connection is resolved here on the main thread (the library
        // keeps it alive for the request even if the host disconnects meanwhile).
        Core.shared.requestAsync(object: ["Explain": ["pane": pane.number]], host: pane.host,
                                 timeout: 120) { [weak self] response in
            guard let self, let window = self.window else { return }
            let resp = response as? [String: Any]
            let alert = NSAlert()
            if let text = jsonString(resp?["Text"]) {
                alert.messageText = "Last Command"
                alert.informativeText = text
            } else {
                alert.alertStyle = .warning
                alert.messageText = "Could Not Explain the Last Command"
                alert.informativeText = jsonString(resp?["error"]) ?? "The session daemon is not connected."
            }
            alert.beginSheetModal(for: window)
        }
    }

    /// Exports this pane's bounded, secret-redacted session replay as an asciicast v2 `.cast` file.
    @objc func exportSessionReplay(_ sender: Any?) {
        guard !isDetached, !isOffline else { return }
        let targetPane = pane
        Core.shared.requestAsync(
            object: ["ExportReplay": ["pane": targetPane.number]],
            host: targetPane.host,
            timeout: 15
        ) { [weak self] response in
            guard let self else { return }
            switch ReplayExportHelper.decode(response: response) {
            case .failure(let error):
                self.presentReplayExportError(error.localizedDescription)
            case .success(let payload):
                self.promptAndSaveReplay(payload, defaultName: ReplayExportHelper.defaultFilename(paneNumber: targetPane.id))
            }
        }
    }

    private func presentReplayExportError(_ message: String) {
        if let window {
            let alert = NSAlert()
            alert.alertStyle = .warning
            alert.messageText = "Could Not Export Session Replay"
            alert.informativeText = message
            alert.beginSheetModal(for: window)
        } else {
            showToast(message, duration: 5)
        }
    }

    static func replaySaveOptions(defaultName: String) -> FilePanelService.SaveOptions {
        let castType = UTType(filenameExtension: "cast")
        return FilePanelService.SaveOptions(
            allowedContentTypes: castType.map { [$0] },
            allowsOtherFileTypes: true,
            canCreateDirectories: true,
            nameFieldStringValue: defaultName,
            isExtensionHidden: false
        )
    }

    func promptAndSaveReplay(_ payload: ReplayCastPayload, defaultName: String) {
        let handleURL: @MainActor (URL) -> Void = { [weak self] destURL in
            Task.detached(priority: .userInitiated) {
                let result: Result<Void, Error> = Result {
                    try ReplayExportHelper.writeSafely(cast: payload.cast, to: destURL)
                }
                await MainActor.run { [weak self] in
                    guard let self else { return }
                    switch result {
                    case .success:
                        let msg = payload.truncated
                            ? "Exported truncated replay to \(destURL.lastPathComponent)"
                            : "Exported replay to \(destURL.lastPathComponent)"
                        self.showToast(msg, duration: 4)
                    case .failure(let error):
                        self.presentReplayExportError(error.localizedDescription)
                    }
                }
            }
        }

        FilePanelService.shared.save(
            options: Self.replaySaveOptions(defaultName: defaultName),
            window: window
        ) { destURL in
            guard let destURL else { return }
            handleURL(destURL)
        }
    }

    // MARK: Command Block Actions

    func targetedCommandBlock(preferFailure: Bool = false) -> CommandBlockInfo? {
        guard (snapshotModes & TermMode.altScreen) == 0 else { return nil }
        if let hovered = hoveredBlockId,
           let block = commandBlocks.first(where: { $0.id == hovered }) {
            if !preferFailure || (block.exitCode ?? 0) != 0 {
                return block
            }
        }
        if let point = pointerLocation() {
            let p = cellPosition(point)
            if p.inGrid,
               let hovered = CommandBlockUIState.blockAt(viewportRow: p.row, in: commandBlocks) {
                if !preferFailure || (hovered.exitCode ?? 0) != 0 {
                    return hovered
                }
            }
        }
        return CommandBlockUIState.latestActionableBlock(in: commandBlocks, preferFailure: preferFailure)
    }

    private func blockForMenuSender(_ sender: Any?, preferFailure: Bool = false) -> CommandBlockInfo? {
        if let item = sender as? NSMenuItem,
           let id = item.representedObject as? UInt64,
           let found = commandBlocks.first(where: { $0.id == id }) {
            return found
        }
        return targetedCommandBlock(preferFailure: preferFailure)
    }

    func sendFailureToAgent(for block: CommandBlockInfo, anchorView: NSView? = nil) {
        let currentTabPanes = container?.paneIds ?? [pane]
        let currentWorkspacePanes: [PaneKey]
        if let wc = window?.windowController as? TerminalWindowController {
            currentWorkspacePanes = wc.tabs.flatMap { $0.content.paneIds }
        } else {
            currentWorkspacePanes = currentTabPanes
        }
        commandBlockActionRouter.sendFailureToAgent(
            pane: pane,
            block: block,
            currentTabPanes: currentTabPanes,
            currentWorkspacePanes: currentWorkspacePanes,
            allPanes: SessionManager.shared.panes,
            anchorView: anchorView,
            in: self
        )
    }

    @objc func jumpPreviousCommandBlock(_ sender: Any?) {
        guard !isDetached, !isOffline, !isInCopyMode,
              (snapshotModes & TermMode.altScreen) == 0 else { return }
        Core.shared.send(object: ["Scroll": ["pane": pane.number, "scroll": "PrevPrompt"]], host: pane.host)
    }

    @objc func jumpNextCommandBlock(_ sender: Any?) {
        guard !isDetached, !isOffline, !isInCopyMode,
              (snapshotModes & TermMode.altScreen) == 0 else { return }
        Core.shared.send(object: ["Scroll": ["pane": pane.number, "scroll": "NextPrompt"]], host: pane.host)
    }

    @objc func copyTargetedCommandOutput(_ sender: Any?) {
        copyCommandBlockOutput(sender)
    }

    @objc func toggleFoldTargetedCommandBlock(_ sender: Any?) {
        toggleFoldCommandBlock(sender)
    }

    @objc func pinTargetedCommandOutput(_ sender: Any?) {
        pinCommandBlockOutput(sender)
    }

    @objc func sendTargetedFailureToAgent(_ sender: Any?) {
        sendCommandBlockFailureToAgent(sender)
    }

    @objc func copyCommandBlockOutput(_ sender: Any?) {
        guard !isDetached, !isOffline, !isInCopyMode,
              let block = blockForMenuSender(sender) else { return }
        _ = commandBlockActionRouter.copyOutput(pane: pane, block: block, in: self)
    }

    @objc func toggleFoldCommandBlock(_ sender: Any?) {
        guard !isDetached, !isOffline, !isInCopyMode,
              let block = blockForMenuSender(sender),
              block.phase == .finished && (block.totalOutputLines > 0 || block.folded) else { return }
        _ = commandBlockActionRouter.toggleFold(pane: pane, blockId: block.id, in: self)
    }

    @objc func pinCommandBlockOutput(_ sender: Any?) {
        guard !isDetached, !isOffline, !isInCopyMode,
              let block = blockForMenuSender(sender) else { return }
        _ = commandBlockActionRouter.pinOutput(pane: pane, block: block, in: self)
    }

    @objc func sendCommandBlockFailureToAgent(_ sender: Any?) {
        guard !isDetached, !isOffline, !isInCopyMode,
              let block = blockForMenuSender(sender, preferFailure: true) else { return }
        sendFailureToAgent(for: block, anchorView: nil)
    }

    @objc func jumpToCommandBlockTop(_ sender: Any?) {
        guard !isDetached, !isOffline, !isInCopyMode,
              let block = blockForMenuSender(sender) else { return }
        commandBlockActionRouter.jumpToTop(
            pane: pane,
            block: block,
            displayOffset: renderer.snapshot.info.display_offset
        )
    }

    private func addCommandBlockMenuItems(for block: CommandBlockInfo, to menu: NSMenu) {
        if block.phase == .finished,
           let daemonId = block.daemonId,
           Extensions.shared.lensView(for: pane, blockId: daemonId) != nil {
            let lensItem = menu.addItem(withTitle: "Show Native View",
                                        action: #selector(showCommandBlockLens(_:)),
                                        keyEquivalent: "")
            lensItem.target = self
            lensItem.representedObject = block.id
        }
        if let promptRow = block.viewportPromptRow, promptRow < 0 {
            let jumpItem = menu.addItem(withTitle: "Jump to Command Top",
                                        action: #selector(jumpToCommandBlockTop(_:)),
                                        keyEquivalent: "")
            jumpItem.target = self
            jumpItem.representedObject = block.id
        }
        let copyBlockItem = menu.addItem(withTitle: "Copy Command Output",
                                         action: #selector(copyCommandBlockOutput(_:)),
                                         keyEquivalent: "")
        copyBlockItem.target = self
        copyBlockItem.representedObject = block.id
        if block.phase == .finished && (block.totalOutputLines > 0 || block.folded) {
            let foldTitle = block.folded ? "Unfold Command Output" : "Fold Command Output"
            let foldItem = menu.addItem(withTitle: foldTitle,
                                        action: #selector(toggleFoldCommandBlock(_:)),
                                        keyEquivalent: "")
            foldItem.target = self
            foldItem.representedObject = block.id
        }
        let pinItem = menu.addItem(withTitle: "Pin Output to Floating Card",
                                   action: #selector(pinCommandBlockOutput(_:)),
                                   keyEquivalent: "")
        pinItem.target = self
        pinItem.representedObject = block.id
        if let code = block.exitCode, code != 0 {
            let agentItem = menu.addItem(withTitle: "Send Failure to Agent…",
                                         action: #selector(sendCommandBlockFailureToAgent(_:)),
                                         keyEquivalent: "")
            agentItem.target = self
            agentItem.representedObject = block.id
        }
    }

    @objc private func showCommandBlockLens(_ sender: Any?) {
        guard let item = sender as? NSMenuItem,
              let id = item.representedObject as? UInt64,
              let block = commandBlocks.first(where: { $0.id == id && $0.phase == .finished }),
              let daemonId = block.daemonId,
              let lens = Extensions.shared.lensView(for: pane, blockId: daemonId) else { return }
        let chrome = SessionManager.shared.config.chrome
        let popover = CommandLensPresentation.makePopover(
            lens: lens,
            chrome: chrome,
            onCopyRaw: { [weak self] in
                guard let self else { return }
                _ = self.commandBlockActionRouter.copyOutput(pane: self.pane, block: block, in: self)
            },
            onClose: {}
        )
        let anchorRect: NSRect
        let cellH = cellSizePoints.height
        if let row = block.viewportPromptRow, row >= 0, cellH > 0 {
            let y = max(0, bounds.height - CGFloat(row + 1) * cellH)
            anchorRect = NSRect(x: 8, y: y, width: max(40, bounds.width - 16), height: cellH)
        } else {
            anchorRect = NSRect(x: 8, y: max(0, bounds.height - 24), width: max(40, bounds.width - 16), height: 24)
        }
        popover.show(relativeTo: anchorRect, of: self, preferredEdge: .minY)
    }

    func commandBlockActionMenu(for block: CommandBlockInfo) -> NSMenu {
        let menu = NSMenu(title: "Command Block")
        addCommandBlockMenuItems(for: block, to: menu)
        return menu
    }

    // MARK: Context menu

    func contextMenu(link: URL?, file: TerminalFileReference? = nil, commandBlock: CommandBlockInfo? = nil) -> NSMenu {
        let menu = NSMenu(title: "Terminal")
        if let commandBlock,
           commandBlock.phase == .finished || commandBlock.totalOutputLines > 0 {
            addCommandBlockMenuItems(for: commandBlock, to: menu)
            menu.addItem(NSMenuItem.separator())
        }
        if let file {
            let request = filePreviewRequest(file)
            if let leafAction = LeafViewer.fileAction(for: request, hasAction: {
                Extensions.shared.hasAction($0, on: pane.host)
            }) {
                let leafItem = menu.addItem(withTitle: "Open in Leaf",
                                            action: #selector(openInLeafFromMenu(_:)),
                                            keyEquivalent: "")
                leafItem.target = self
                leafItem.representedObject = leafAction
            }
            let item = menu.addItem(withTitle: "Quick Look", action: #selector(quickLookFile(_:)),
                                    keyEquivalent: "")
            item.target = self
            item.representedObject = request
            if let nvimTarget = neovimOpenTarget(for: request) {
                let nvimItem = menu.addItem(withTitle: "Open in Neovim Split",
                                            action: #selector(openInNeovimFromMenu(_:)),
                                            keyEquivalent: "")
                nvimItem.target = self
                nvimItem.representedObject = nvimTarget
            }
            menu.addItem(NSMenuItem.separator())
        }
        if let link {
            let host = pane.host
            let hasLeaf: (String) -> Bool = { Extensions.shared.hasAction($0, on: host) }
            let openItem = menu.addItem(withTitle: "Open Link", action: #selector(openLinkFromMenu(_:)),
                                        keyEquivalent: "")
            openItem.target = self
            openItem.representedObject = link
            if let leafAction = LeafViewer.webLinkAction(url: link, hasAction: hasLeaf) {
                let leafItem = menu.addItem(withTitle: "Open in Leaf",
                                            action: #selector(openInLeafFromMenu(_:)),
                                            keyEquivalent: "")
                leafItem.target = self
                leafItem.representedObject = leafAction
                if let readerAction = LeafViewer.readerAction(url: link, hasAction: hasLeaf),
                   readerAction != leafAction {
                    let readerItem = menu.addItem(withTitle: "Open in Leaf Reader",
                                                  action: #selector(openInLeafFromMenu(_:)),
                                                  keyEquivalent: "")
                    readerItem.target = self
                    readerItem.representedObject = readerAction
                }
            }
            let copyLinkItem = menu.addItem(withTitle: "Copy Link", action: #selector(copyLinkFromMenu(_:)),
                                            keyEquivalent: "")
            copyLinkItem.target = self
            copyLinkItem.representedObject = link
            menu.addItem(NSMenuItem.separator())
        }
        let copyItem = menu.addItem(withTitle: "Copy", action: #selector(copy(_:)), keyEquivalent: "")
        copyItem.target = self
        let pasteItem = menu.addItem(withTitle: "Paste", action: #selector(paste(_:)), keyEquivalent: "")
        pasteItem.target = self
        if hostTakesFiles, Self.hasCopiedFiles(NSPasteboard.general) {
            let sendItem = menu.addItem(withTitle: "Send Copied Files to \(pane.host)…",
                                        action: #selector(sendCopiedFiles(_:)), keyEquivalent: "")
            sendItem.target = self
            let privateItem = menu.addItem(withTitle: "Send Copied Files to Private Drops on \(pane.host)…",
                                           action: #selector(sendCopiedFilesPrivately(_:)), keyEquivalent: "")
            privateItem.target = self
        }
        let pathItem = menu.addItem(withTitle: "Insert Path…", action: #selector(insertPath(_:)), keyEquivalent: "")
        pathItem.target = self
        menu.addItem(NSMenuItem.separator())
        menu.addItem(withTitle: "Split Right", action: #selector(TerminalWindowController.splitRight(_:)),
                     keyEquivalent: "")
        menu.addItem(withTitle: "Split Down", action: #selector(TerminalWindowController.splitDown(_:)),
                     keyEquivalent: "")
        let copyIDItem = menu.addItem(withTitle: "Copy Pane ID", action: #selector(copyPaneID(_:)), keyEquivalent: "")
        copyIDItem.target = self
        let copyLinkItem = menu.addItem(withTitle: "Copy Session Link", action: #selector(copySessionLink(_:)),
                                        keyEquivalent: "")
        copyLinkItem.target = self
        menu.addItem(NSMenuItem.separator())
        let clearItem = menu.addItem(withTitle: "Clear", action: #selector(clearScreen(_:)), keyEquivalent: "")
        clearItem.target = self
        return menu
    }

    func filePreviewRequest(_ file: TerminalFileReference) -> FilePreviewRequest {
        FilePreviewRequest(reference: file, cwd: SessionManager.shared.panes[pane]?.cwd, isRemote: pane.isRemote)
    }

    func neovimOpenTarget(
        for request: FilePreviewRequest,
        isConnected: (HostId) -> Bool = { SessionManager.shared.isHostConnectedForTesting?($0) ?? Core.shared.isConnected($0) }
    ) -> NeovimFileOpenTarget? {
        if request.isRemote && !isConnected(pane.host) {
            return nil
        }
        if let cwd = request.cwd, !cwd.isEmpty, !NvimOpenPathValidator.isValidPath(cwd) {
            return nil
        }
        let rawPath: String
        switch request.reference {
        case .fileURL(let url):
            guard url.isFileURL,
                  let parts = URLComponents(url: url, resolvingAgainstBaseURL: false),
                  parts.user == nil, parts.password == nil, parts.port == nil,
                  parts.query == nil, parts.fragment == nil,
                  parts.path.hasPrefix("/") else {
                return nil
            }
            if !request.isRemote {
                let host = (parts.host ?? "").lowercased()
                let localHostName = ProcessInfo.processInfo.hostName.lowercased()
                guard host.isEmpty || host == "localhost" || host == localHostName else {
                    return nil
                }
            }
            rawPath = parts.path
        case .path(let value):
            guard value.hasPrefix("/") || !value.contains("://"),
                  !value.hasPrefix("~") || value.hasPrefix("~/") else {
                return nil
            }
            let (baseWithoutLoc, _, _) = AgentSmartFileScanner.splitLocation(value)
            if let colon = baseWithoutLoc.firstIndex(of: ":"), !baseWithoutLoc[..<colon].contains("/") {
                return nil
            }
            rawPath = value
        }

        guard NvimOpenPathValidator.isValidPath(rawPath) else { return nil }
        if !request.isRemote,
           let literalPath = try? TerminalFileReference.path(rawPath).resolve(cwd: request.cwd, isRemote: false).path,
           FileManager.default.fileExists(atPath: literalPath) {
            return NeovimFileOpenTarget(path: rawPath, line: nil, cwd: request.cwd)
        }
        let (cleanPath, parsedLine, _) = AgentSmartFileScanner.splitLocation(rawPath)
        guard NvimOpenPathValidator.isValidPath(cleanPath) else { return nil }
        let validLine = parsedLine.flatMap { ($0 > 0 && $0 <= Int(UInt32.max)) ? $0 : nil }
        return NeovimFileOpenTarget(path: cleanPath, line: validLine, cwd: request.cwd)
    }

    @objc func openInNeovimFromMenu(_ sender: NSMenuItem) {
        guard let target = sender.representedObject as? NeovimFileOpenTarget else { return }
        SessionManager.shared.openInNeovimSplit(
            path: target.path,
            line: target.line,
            relativeTo: target.cwd,
            pane: pane
        ) { [weak self] message in
            self?.showToast(message, duration: 5)
        }
    }

    /// Opens a file preview in Leaf when the Leaf plugin is active on this pane's host, else
    /// falls back to macOS Quick Look.
    func previewFile(_ request: FilePreviewRequest) {
        if let leafAction = LeafViewer.fileAction(for: request, hasAction: {
            Extensions.shared.hasAction($0, on: pane.host)
        }) {
            SessionManager.shared.runLeafAction(leafAction, on: pane)
            return
        }
        quickLook(request)
    }

    @objc func openInLeafFromMenu(_ sender: NSMenuItem) {
        guard let action = sender.representedObject as? LeafViewer.Action else { return }
        SessionManager.shared.runLeafAction(action, on: pane)
    }

    @objc func quickLookFile(_ sender: NSMenuItem) {
        guard let request = sender.representedObject as? FilePreviewRequest else { return }
        quickLook(request)
    }

    func quickLook(_ request: FilePreviewRequest) {
        if request.isRemote, Core.shared.canTransfer(pane.host) {
            return previewRemote(request.reference, cwd: request.cwd)
        }
        do {
            let url = try request.reference.localFile(cwd: request.cwd, isRemote: request.isRemote)
            present(url)
        } catch {
            showToast(error.localizedDescription, duration: 6)
        }
    }

    /// Fetches a file of this remote pane's host (or finds it cached) and previews it.
    /// With progress and Cancel in the pane's transfer toast until it is shown or fails.
    func previewRemote(_ reference: TerminalFileReference, cwd: String?) {
        let host = pane.host
        let name: String
        switch reference {
        case .path(let path): name = (path as NSString).lastPathComponent
        case .fileURL(let url): name = url.lastPathComponent
        }
        let item = PaneTransfer(text: "Fetching \(name) from \(host)…", revealed: true)
        beginTransfer(item)
        var finished = false
        let cancel = previewCache.fetch(reference, pane: pane, cwd: cwd, progress: { [weak self] p in
            guard !finished else { return }
            self?.updateTransfer(item, "Fetching \(name) from \(host)… \(Int(p.fraction * 100))%",
                                 fraction: p.fraction)
        }) { [weak self] result in
            finished = true
            guard let self else { return }
            self.endTransfer(item)
            switch result {
            case .success(let url):
                self.present(url)
            case .failure(let error as RemoteFileError) where error == .cancelled:
                self.showToast("Preview of \(name) cancelled")
            case .failure(let error):
                self.showToast(error.localizedDescription, duration: 6)
            }
        }
        item.cancel = cancel
    }

    /// Shows `url`, a file on this Mac, in Quick Look.
    func present(_ url: URL) {
        if let openPreview { return openPreview(url) }
        guard let window, let panel = QLPreviewPanel.shared() else { return }
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(self)
        previewURL = url
        panel.makeKeyAndOrderFront(nil)
        panel.updateController()
        guard panel.currentController as AnyObject? === self else {
            previewURL = nil
            if panel.currentController == nil { panel.orderOut(nil) }
            showToast("Quick Look could not open the preview.", duration: 5)
            return
        }
        panel.reloadData()
    }

    override func acceptsPreviewPanelControl(_ panel: QLPreviewPanel!) -> Bool {
        MainActor.assumeIsolated { previewURL != nil && window != nil }
    }

    override func beginPreviewPanelControl(_ panel: QLPreviewPanel!) {
        MainActor.assumeIsolated {
            previewPanel = panel
            panel.dataSource = self
        }
    }

    override func endPreviewPanelControl(_ panel: QLPreviewPanel!) {
        MainActor.assumeIsolated {
            panel.dataSource = nil
            previewPanel = nil
            previewURL = nil
        }
    }

    @objc func openLinkFromMenu(_ sender: NSMenuItem) {
        guard let url = sender.representedObject as? URL else { return }
        SessionManager.shared.openLink(url, from: pane, in: window)
    }

    @objc func copyLinkFromMenu(_ sender: NSMenuItem) {
        guard let url = sender.representedObject as? URL else { return }
        PasteboardCache.shared.writeString(url.absoluteString)
    }

    @objc func copyPaneID(_ sender: Any?) {
        PasteboardCache.shared.writeString(pane.copyText)
    }

    @objc func copySessionLink(_ sender: Any?) {
        SessionManager.shared.copySessionLink(for: pane, toastIn: self)
    }
}

extension TerminalView: @preconcurrency QLPreviewPanelDataSource {
    func numberOfPreviewItems(in panel: QLPreviewPanel!) -> Int {
        previewURL == nil ? 0 : 1
    }

    func previewPanel(_ panel: QLPreviewPanel!, previewItemAt index: Int) -> QLPreviewItem! {
        guard index == 0 else { return nil }
        return previewURL as NSURL?
    }
}

extension TerminalView: NSMenuItemValidation {
    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        if menuItem.action == #selector(enterCopyMode(_:)) {
            menuItem.title = isInCopyMode ? "Exit Copy Mode" : "Enter Copy Mode"
            return !isDetached && !isOffline
        }
        if isInCopyMode {
            switch menuItem.action {
            case #selector(paste(_:)),
                 #selector(selectAll(_:)),
                 #selector(insertPath(_:)),
                 #selector(insertFiles(_:)),
                 #selector(insertPhotos(_:)),
                 #selector(clearScreen(_:)),
                 #selector(clearScrollback(_:)),
                 #selector(jumpPreviousCommandBlock(_:)),
                 #selector(jumpNextCommandBlock(_:)),
                 #selector(copyTargetedCommandOutput(_:)),
                 #selector(toggleFoldTargetedCommandBlock(_:)),
                 #selector(pinTargetedCommandOutput(_:)),
                 #selector(sendTargetedFailureToAgent(_:)):
                return false
            case #selector(copy(_:)):
                return copyModeState?.pending == CopyModePendingKey.none && copyModeState?.selectionKind != nil
            default:
                break
            }
        }
        switch menuItem.action {
        case #selector(copy(_:)):
            return hasNativeSelection()
        case #selector(copySessionLink(_:)):
            return ExternalRoute.sessionURL(for: pane) != nil
        case #selector(jumpPreviousCommandBlock(_:)),
             #selector(jumpNextCommandBlock(_:)):
            return !isDetached && !isOffline && (snapshotModes & TermMode.altScreen) == 0 && !commandBlocks.isEmpty
        case #selector(copyTargetedCommandOutput(_:)),
             #selector(pinTargetedCommandOutput(_:)):
            return !isDetached && !isOffline && (snapshotModes & TermMode.altScreen) == 0
                && targetedCommandBlock(preferFailure: false) != nil
        case #selector(toggleFoldTargetedCommandBlock(_:)):
            guard !isDetached, !isOffline, (snapshotModes & TermMode.altScreen) == 0,
                  let block = targetedCommandBlock(preferFailure: false) else { return false }
            let foldable = block.phase == .finished && (block.totalOutputLines > 0 || block.folded)
            menuItem.title = block.folded ? "Unfold Command Block" : "Fold/Unfold Command Block"
            return foldable
        case #selector(sendTargetedFailureToAgent(_:)):
            return !isDetached && !isOffline && (snapshotModes & TermMode.altScreen) == 0
                && targetedCommandBlock(preferFailure: true) != nil
        default:
            break
        }
        if menuItem.action == #selector(explainLastCommand(_:)) {
            return SessionManager.shared.config.aiExplain
        }
        if menuItem.action == #selector(exportSessionReplay(_:)) {
            return !isDetached && !isOffline
        }
        if menuItem.action == #selector(insertFiles(_:)) || menuItem.action == #selector(insertPhotos(_:)) {
            return !isDetached && !isOffline && (!pane.isRemote || hostTakesFiles)
                && SessionManager.shared.panes[pane]?.alive != false
        }
        return true
    }
}

struct ReplayCastPayload: Equatable, Sendable {
    let pane: UInt64
    let cast: String
    let truncated: Bool
}

enum ReplayExportError: Error, Equatable, LocalizedError, Sendable {
    case notConnected
    case daemonError(String)
    case unexpectedResponse
    case invalidDestination(String)
    case symlinkOrNonRegularFile(String)
    case ioError(String)

    var errorDescription: String? {
        switch self {
        case .notConnected:
            return "The session daemon is not connected."
        case .daemonError(let message):
            return message
        case .unexpectedResponse:
            return "Unexpected response from daemon when exporting replay."
        case .invalidDestination(let message):
            return message
        case .symlinkOrNonRegularFile(let message):
            return message
        case .ioError(let message):
            return message
        }
    }
}

enum ReplayExportHelper {
    nonisolated static func defaultFilename(paneNumber: UInt64) -> String {
        "pane-\(paneNumber).cast"
    }

    nonisolated static func decode(response: Any?) -> Result<ReplayCastPayload, ReplayExportError> {
        guard let response else {
            return .failure(.notConnected)
        }
        guard let dict = response as? [String: Any] else {
            return .failure(.unexpectedResponse)
        }
        if let errorMessage = dict["error"] as? String {
            return .failure(.daemonError(errorMessage))
        }
        guard let rc = dict["ReplayCast"] as? [String: Any],
              let paneRaw = rc["pane"], !(paneRaw is Bool),
              let paneNum = (paneRaw as? NSNumber)?.uint64Value,
              let cast = rc["cast"] as? String
        else {
            return .failure(.unexpectedResponse)
        }
        let truncated = (rc["truncated"] as? NSNumber)?.boolValue ?? false
        return .success(ReplayCastPayload(pane: paneNum, cast: cast, truncated: truncated))
    }

    /// Atomically writes `cast` as UTF-8 to `destination` with `0o600` permissions,
    /// using `O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC`, `fchmod(0o600)`,
    /// `fsync`, and `renameat`, strictly refusing symlinks and non-regular files.
    nonisolated static func writeSafely(cast: String, to destination: URL) throws {
        guard destination.isFileURL else {
            throw ReplayExportError.invalidDestination("Destination must be a local file URL.")
        }
        let path = destination.path
        let fileName = destination.lastPathComponent
        guard !path.isEmpty, !fileName.isEmpty, fileName != "/", fileName != ".", fileName != ".." else {
            throw ReplayExportError.invalidDestination("Invalid destination file path.")
        }
        let parentPath = destination.deletingLastPathComponent().path
        let dirPath = parentPath.isEmpty ? "." : parentPath

        let dirFD = Darwin.open(dirPath, O_RDONLY | O_DIRECTORY | O_CLOEXEC)
        guard dirFD >= 0 else {
            throw ReplayExportError.ioError("Failed to open directory \(dirPath): \(String(cString: strerror(errno)))")
        }
        defer { _ = Darwin.close(dirFD) }

        var dstStat = stat()
        if Darwin.fstatat(dirFD, fileName, &dstStat, AT_SYMLINK_NOFOLLOW) == 0 {
            if (dstStat.st_mode & S_IFMT) != S_IFREG {
                throw ReplayExportError.symlinkOrNonRegularFile(
                    "Refusing to overwrite symlink or non-regular file at \(path)."
                )
            }
        } else if errno != ENOENT {
            throw ReplayExportError.ioError("Failed to inspect \(path): \(String(cString: strerror(errno)))")
        }

        var tmpName: String?
        var tmpFD: Int32 = -1
        for attempt in 0..<64 {
            let candidate = ".\(fileName).replay.tmp.\(getpid())-\(attempt)-\(UUID().uuidString.prefix(8))"
            let fd = Darwin.openat(
                dirFD,
                candidate,
                O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                0o600
            )
            if fd >= 0 {
                tmpName = candidate
                tmpFD = fd
                break
            }
            if errno == EEXIST { continue }
            throw ReplayExportError.ioError("Failed to create temporary replay file: \(String(cString: strerror(errno)))")
        }

        guard let tmpFile = tmpName, tmpFD >= 0 else {
            throw ReplayExportError.ioError("Could not allocate a unique temporary replay file.")
        }

        var committed = false
        defer {
            if tmpFD >= 0 {
                _ = Darwin.close(tmpFD)
            }
            if !committed {
                _ = Darwin.unlinkat(dirFD, tmpFile, 0)
            }
        }

        guard Darwin.fchmod(tmpFD, 0o600) == 0 else {
            throw ReplayExportError.ioError("Failed to set permissions on temporary replay file: \(String(cString: strerror(errno)))")
        }

        let bytes = Array(cast.utf8)
        let writeOK = bytes.withUnsafeBytes { raw -> Bool in
            guard let base = raw.baseAddress else { return true }
            var written = 0
            while written < raw.count {
                let n = Darwin.write(tmpFD, base.advanced(by: written), raw.count - written)
                if n > 0 {
                    written += n
                } else if n < 0 && errno == EINTR {
                    continue
                } else {
                    return false
                }
            }
            return true
        }
        guard writeOK else {
            throw ReplayExportError.ioError("Failed writing replay data: \(String(cString: strerror(errno)))")
        }

        guard Darwin.fsync(tmpFD) == 0 else {
            throw ReplayExportError.ioError("Failed syncing replay file: \(String(cString: strerror(errno)))")
        }
        guard Darwin.close(tmpFD) == 0 else {
            tmpFD = -1
            throw ReplayExportError.ioError("Failed closing temporary replay file: \(String(cString: strerror(errno)))")
        }
        tmpFD = -1

        var preStat = stat()
        if Darwin.fstatat(dirFD, fileName, &preStat, AT_SYMLINK_NOFOLLOW) == 0,
           (preStat.st_mode & S_IFMT) != S_IFREG {
            throw ReplayExportError.symlinkOrNonRegularFile(
                "Refusing to overwrite symlink or non-regular file at \(path)."
            )
        }

        guard Darwin.renameat(dirFD, tmpFile, dirFD, fileName) == 0 else {
            throw ReplayExportError.ioError("Failed replacing \(path): \(String(cString: strerror(errno)))")
        }
        committed = true
        _ = Darwin.fsync(dirFD)
    }
}
