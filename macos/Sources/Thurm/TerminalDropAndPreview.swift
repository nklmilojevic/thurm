import AppKit
import QuickLookUI

/// A transfer a pane's toast shows: what it says, and what Cancel does.
@MainActor
final class PaneTransfer {
    var text: String
    var cancel: () -> Void = {}

    init(text: String) {
        self.text = text
    }
}

/// Keep the directory from the time the context menu opened.
struct FilePreviewRequest: Sendable {
    let reference: TerminalFileReference
    let cwd: String?
    let isRemote: Bool
}

extension TerminalView {
    // MARK: Edit actions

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
        guard let text = selectedText() else { return }
        PasteboardCache.shared.writeString(text)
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
        closeCompletion()
        paste(from: NSPasteboard.general)
    }

    /// Types `text` into the pane as a paste.
    func type(_ text: String) {
        if pendingFallbackTab != nil {
            completionQuery &+= 1
            flushPendingFallbackTab()
        }
        if let pasteText { return pasteText(text) }
        Core.shared.paste(pane, text: text)
    }

    /// "Send 2 files to devbox?", naming every one of them.
    static func askToSend(_ urls: [URL], _ host: HostId) -> Bool {
        sendAlert(urls, host).runModal() == .alertFirstButtonReturn
    }

    /// The question `askToSend` asks: every file it would send is listed, in a list that
    /// scrolls, none left out.
    static func sendAlert(_ urls: [URL], _ host: HostId) -> NSAlert {
        let alert = NSAlert()
        alert.messageText = urls.count == 1 ? "Send \(urls[0].lastPathComponent) to \(host)?"
            : "Send \(urls.count) files to \(host)?"
        alert.informativeText = "These files are copied to the host and their paths there typed."
        let list = NSTextView(frame: NSRect(x: 0, y: 0, width: 420, height: 0))
        list.isEditable = false
        list.isSelectable = true
        list.drawsBackground = false
        list.font = NSFont.monospacedSystemFont(ofSize: 11, weight: .regular)
        list.string = urls.map(\.path).joined(separator: "\n")
        list.isVerticallyResizable = true
        list.textContainer?.widthTracksTextView = true
        list.sizeToFit()
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 420,
                                                height: min(160, max(40, list.frame.height + 8))))
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder
        scroll.documentView = list
        alert.accessoryView = scroll
        alert.addButton(withTitle: "Send")
        alert.addButton(withTitle: "Cancel")
        return alert
    }

    var hostTakesFiles: Bool {
        pane.isRemote && (transfersFiles ?? Core.shared.canTransfer(pane.host))
    }

    func paste(from pb: NSPasteboard) {
        if isOffline { return }
        // Files and images copied here go to a remote pane's host as files. Files only once
        // asked: any app can put a file's address on the pasteboard.
        if hostTakesFiles {
            switch Self.uploadPlan(pb, pasting: true) {
            case .none: break
            case .files(let urls):
                if (confirmSend ?? Self.askToSend)(urls, pane.host) {
                    startUpload(.files(urls), from: pb)
                }
                return
            case let plan: return startUpload(plan, from: pb)
            }
        }
        if PasteboardCache.shared.string(pb) == nil, PasteboardCache.shared.hasImage(pb) {
            // An image: its file's path (on the pane's host).
            if pane.isRemote {
                guard let png = Self.pngData(pb) else { return }
                uploadRemoteTempImage(png)
            } else if let path = Self.saveDroppedImage(pb), let escaped = Self.shellEscape(path) {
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
        dropText(sender.draggingPasteboard) == nil ? [] : .copy
    }

    override func draggingUpdated(_ sender: NSDraggingInfo) -> NSDragOperation {
        draggingEntered(sender)
    }

    override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
        if isOffline { return false }
        let pb = sender.draggingPasteboard
        // Files dropped on a remote pane go to its host, and their paths there are typed. Files
        // only once asked, by name: the app a drag comes from may put a file's address in it
        // beside what it shows.
        if hostTakesFiles {
            switch Self.uploadPlan(pb, pasting: false) {
            case .none: break
            case .files(let urls):
                window?.makeKeyAndOrderFront(nil)
                window?.makeFirstResponder(self)
                guard (confirmSend ?? Self.askToSend)(urls, pane.host) else { return false }
                startUpload(.files(urls), from: pb)
                return true
            case let plan:
                window?.makeKeyAndOrderFront(nil)
                window?.makeFirstResponder(self)
                startUpload(plan, from: pb)
                return true
            }
        }
        if pane.isRemote, PasteboardCache.shared.hasImage(pb), let png = Self.pngData(pb) {
            window?.makeKeyAndOrderFront(nil)
            window?.makeFirstResponder(self)
            uploadRemoteTempImage(png)
            return true
        }
        guard let text = dropText(pb, materialize: true) else { return false }
        window?.makeKeyAndOrderFront(nil)
        window?.makeFirstResponder(self)
        guard pasteConfirmed(text) else { return false }
        type(text)
        return true
    }

    /// What a drop inserts: shell-escaped paths for files, the URL for links, image data saved to
    /// a temporary PNG (e.g. an image dragged out of a browser), or plain text. `materialize`
    /// writes that PNG; without it only the kind of content is checked.
    func dropText(_ pb: NSPasteboard, materialize: Bool = false) -> String? {
        // Mac paths mean nothing on a remote host: files dropped on a remote pane go by name only
        // when they are images (copied over), else as their paths as text.
        let urls = PasteboardCache.shared.fileURLs(pb)
        if !urls.isEmpty, !pane.isRemote || !PasteboardCache.shared.hasImage(pb) {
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

    /// What `pb` sends to a remote pane's host. A paste with text pastes the text, whatever
    /// else is there: any app may put a file's address beside the text it copied, and nothing
    /// on the pasteboard tells such a file from one the user meant to send. Files copied with
    /// their names as text (Finder's) go with **Send Copied Files**, asked for by name.
    static func uploadPlan(_ pb: NSPasteboard, pasting: Bool) -> UploadPlan {
        TerminalTextInputLogic.uploadPlan(
            fileURLs: PasteboardCache.shared.fileURLs(pb),
            hasImage: PasteboardCache.shared.hasImage(pb),
            stringValue: PasteboardCache.shared.string(pb),
            pasting: pasting
        ) { url in
            var isDir: ObjCBool = false
            return FileManager.default.fileExists(atPath: url.path, isDirectory: &isDir) && isDir.boolValue
        }
    }

    /// **Send Copied Files**: the files on the pasteboard go to the host, asked for by name,
    /// its text aside. What a user picks to send files they copied, where a paste pastes text.
    @objc func sendCopiedFiles(_ sender: Any?) {
        sendCopiedFiles(from: NSPasteboard.general)
    }

    func sendCopiedFiles(from pb: NSPasteboard) {
        guard !isOffline, hostTakesFiles else { return }
        switch Self.uploadPlan(pb, pasting: false) {
        case .files(let urls):
            if (confirmSend ?? Self.askToSend)(urls, pane.host) {
                startUpload(.files(urls), from: pb)
            }
        case .folder(let name):
            startUpload(.folder(name), from: pb)
        case .image, .none:
            showToast("No files were copied.")
        }
    }

    /// Whether `pb` has files to send to the host (for **Send Copied Files**).
    static func hasCopiedFiles(_ pb: NSPasteboard) -> Bool {
        !PasteboardCache.shared.fileURLs(pb).isEmpty
    }

    /// Sends what `plan` names to the pane's host as one batch, with a toast that shows how far
    /// it got and can cancel it.
    func startUpload(_ plan: UploadPlan, from pb: NSPasteboard) {
        let host = pane.host
        var files: [(path: String, name: String?)] = []
        var owned: URL?
        switch plan {
        case .none:
            return
        case .folder(let name):
            showToast("\(name) is a folder: only files are sent to \(host).", duration: 5)
            return
        case .files(let urls):
            files = urls.map { ($0.path, nil) }
        case .image:
            guard let path = Self.saveDroppedImage(pb) else {
                showToast("Could not read the image.", duration: 5)
                return
            }
            files = [(path, (path as NSString).lastPathComponent)]
            owned = URL(fileURLWithPath: path)
        }
        let what = files.count == 1 ? (files[0].name ?? (files[0].path as NSString).lastPathComponent)
            : "\(files.count) files"
        // A batch dropped while another is sent waits for it: neither is given up. Waiting, it
        // is behind the one being sent in the toast; its Cancel comes once it is sent.
        let item = PaneTransfer(text: "Waiting to send \(what) to \(host)…")
        uploadQueue.append((files, what, item, owned))
        beginTransfer(item)
        sendNextUpload()
    }

    /// Starts the first waiting batch, unless one is being sent.
    func sendNextUpload() {
        guard !uploading, !uploadQueue.isEmpty else { return }
        let (files, what, item, owned) = uploadQueue.removeFirst()
        let host = pane.host
        uploading = true
        var finished = false
        updateTransfer(item, "Sending \(what) to \(host)…")
        let cancel = uploader(pane, files, { [weak self] p in
            guard !finished else { return }
            self?.updateTransfer(item, "Sending \(what) to \(host)… \(Int(p.fraction * 100))%")
        }, { [weak self] outcome in
            finished = true
            // The image made for it is on the host now, or not wanted.
            if let owned { try? FileManager.default.removeItem(at: owned) }
            guard let self else { return }
            self.endTransfer(item)
            if outcome.cancelled {
                self.showToast("Upload of \(what) cancelled")
            } else if outcome.folder {
                self.showToast("Only files are sent to \(host), not folders.", duration: 5)
            } else if let e = outcome.error {
                self.showToast("Could not send \(what) to \(host): \(e)", duration: 6)
            }
            self.uploading = false
            self.sendNextUpload()
        })
        item.cancel = cancel ?? {}
    }

    /// Downloads the file at `path` on this pane's host into `dir` (`~/Downloads`) under a
    /// free name, with progress and Cancel in the toast. Shows the file in Finder when done.
    func download(remotePath path: String, into dir: URL,
                  start: Core.FolderDownloadStarter = Core.startFolderDownload,
                  reveal: @escaping (URL) -> Void = { NSWorkspace.shared.activateFileViewerSelecting([$0]) }) {
        let name = (path as NSString).lastPathComponent
        let host = pane.host
        let item = PaneTransfer(text: "Downloading \(name) from \(host)…")
        beginTransfer(item)
        var finished = false
        let cancel = start(pane, path, dir, name.isEmpty ? "file" : name, { [weak self] p in
            guard !finished else { return }
            self?.updateTransfer(item, "Downloading \(name) from \(host)… \(Int(p.fraction * 100))%")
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
        for waiting in uploadQueue {
            if let owned = waiting.owned { try? FileManager.default.removeItem(at: owned) }
        }
        uploadQueue.removeAll()
        for transfer in transfers { transfer.cancel() }
    }

    // MARK: Transfer toast

    func beginTransfer(_ item: PaneTransfer) {
        transfers.append(item)
        refreshTransferToast()
    }

    func updateTransfer(_ item: PaneTransfer, _ text: String) {
        item.text = text
        if transfers.first === item { refreshTransferToast() }
    }

    func endTransfer(_ item: PaneTransfer) {
        transfers.removeAll { $0 === item }
        refreshTransferToast()
    }

    /// The first transfer, and how many more, or no toast once none is left. A message shown
    /// meanwhile (an error, a result) stays its time: the transfer comes back once it is gone
    /// (`removeToast`).
    func refreshTransferToast() {
        guard let first = transfers.first else { return hideTransferToast() }
        if let shown = toastView, shown !== transferToast?.box {
            transferToast?.label.stringValue = first.text
            return
        }
        let more = transfers.count - 1
        showTransferToast(more > 0 ? "\(first.text) (\(more) more)" : first.text)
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
    func showTransferToast(_ text: String) {
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(fadeToast), object: nil)
        NSObject.cancelPreviousPerformRequests(withTarget: self, selector: #selector(removeToast), object: nil)
        if let t = transferToast, t.box === toastView {
            t.box.alphaValue = 1
            t.label.stringValue = text
            t.label.sizeToFit()
            t.box.frame.size.width = t.label.frame.width + 90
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
        label.frame.origin = NSPoint(x: 10, y: (height - label.frame.height) / 2)
        label.autoresizingMask = [.maxXMargin]
        cancel.frame.origin = NSPoint(x: box.frame.width - cancel.frame.width - 8,
                                      y: (height - cancel.frame.height) / 2)
        cancel.autoresizingMask = [.minXMargin]
        box.addSubview(label)
        box.addSubview(cancel)
        addSubview(box)
        toastView = box
        transferToast = (box, label)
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
        transfers.first?.cancel()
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

    static func saveDroppedImage(_ pb: NSPasteboard) -> String? {
        guard let png = pngData(pb) else { return nil }
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("thurm-drops", isDirectory: true)
        let file = dir.appendingPathComponent("image-\(UUID().uuidString.prefix(8)).png")
        do {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            pruneOldFiles(in: dir)
            try png.write(to: file)
        } catch {
            return nil
        }
        return file.path
    }

    /// Dropped images are used by path for a moment, then never again: forget old ones.
    static func pruneOldFiles(in dir: URL, olderThan age: TimeInterval = 24 * 60 * 60) {
        let fm = FileManager.default
        guard let files = try? fm.contentsOfDirectory(at: dir, includingPropertiesForKeys: [.contentModificationDateKey])
        else { return }
        for file in files {
            if let date = try? file.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate,
               Date().timeIntervalSince(date) > age {
                try? fm.removeItem(at: file)
            }
        }
    }

    @objc override func selectAll(_ sender: Any?) {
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

    // MARK: Context menu

    func contextMenu(link: URL?, file: TerminalFileReference? = nil) -> NSMenu {
        let menu = NSMenu(title: "Terminal")
        if let file {
            let item = menu.addItem(withTitle: "Quick Look", action: #selector(quickLookFile(_:)),
                                    keyEquivalent: "")
            item.target = self
            item.representedObject = filePreviewRequest(file)
            menu.addItem(NSMenuItem.separator())
        }
        if let link {
            let openItem = menu.addItem(withTitle: "Open Link", action: #selector(openLinkFromMenu(_:)),
                                        keyEquivalent: "")
            openItem.target = self
            openItem.representedObject = link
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
        menu.addItem(NSMenuItem.separator())
        let clearItem = menu.addItem(withTitle: "Clear", action: #selector(clearScreen(_:)), keyEquivalent: "")
        clearItem.target = self
        return menu
    }

    func filePreviewRequest(_ file: TerminalFileReference) -> FilePreviewRequest {
        FilePreviewRequest(reference: file, cwd: SessionManager.shared.panes[pane]?.cwd, isRemote: pane.isRemote)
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
        let item = PaneTransfer(text: "Fetching \(name) from \(host)…")
        beginTransfer(item)
        var finished = false
        let cancel = previewCache.fetch(reference, pane: pane, cwd: cwd, progress: { [weak self] p in
            guard !finished else { return }
            self?.updateTransfer(item, "Fetching \(name) from \(host)… \(Int(p.fraction * 100))%")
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
        if menuItem.action == #selector(explainLastCommand(_:)) {
            return SessionManager.shared.config.aiExplain
        }
        return true
    }
}
