import AppKit
import Darwin
import XCTest
@testable import Thurm

/// What a drop or paste on a remote pane sends to its host.
@MainActor
final class RemoteDropTests: XCTestCase {
    private var pb: NSPasteboard!
    private var dir: URL!

    override func setUp() async throws {
        try await super.setUp()
        pb = NSPasteboard(name: NSPasteboard.Name("thurm-tests-\(UUID().uuidString)"))
        dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-drop-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    }

    override func tearDown() async throws {
        pb.releaseGlobally()
        try? FileManager.default.removeItem(at: dir)
        try await super.tearDown()
    }

    private func file(_ name: String) throws -> URL {
        let url = dir.appendingPathComponent(name)
        try Data(name.utf8).write(to: url)
        return url
    }

    private var png: Data {
        let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: 1, pixelsHigh: 1, bitsPerSample: 8,
                                   samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                                   colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
        return rep.representation(using: .png, properties: [:])!
    }

    /// Transfers started, standing in for Core: each with its progress, end and cancels.
    final class FakeTransfers {
        var started: [[String]] = []
        var startedDestinations: [UploadDestination] = []
        var startedAllowFolders: [Bool] = []
        var progress: [(TransferProgress) -> Void] = []
        var finish: [(TransferOutcome) -> Void] = []
        var cancels = 0
        var cancelledIndices: [Int] = []
        /// What was typed into the pane.
        var typed: [String] = []

        func upload(_ pane: PaneKey, _ files: [(path: String, name: String?)],
                    _ destination: UploadDestination, _ allowFolders: Bool,
                    _ onProgress: @escaping (TransferProgress) -> Void,
                    _ onFinish: @escaping (TransferOutcome) -> Void) -> (() -> Void)? {
            let idx = started.count
            started.append(files.map(\.path))
            startedDestinations.append(destination)
            startedAllowFolders.append(allowFolders)
            progress.append(onProgress)
            finish.append(onFinish)
            return { [weak self] in
                self?.cancels += 1
                self?.cancelledIndices.append(idx)
            }
        }

        func downloadToFolder(_ pane: PaneKey, _ path: String, _ dir: URL, _ name: String,
                              _ onProgress: @escaping (TransferProgress) -> Void,
                              _ onFinish: @escaping (TransferOutcome) -> Void) -> (() -> Void)? {
            download(pane, path, dir.appendingPathComponent(name), nil, 0, onProgress, onFinish)
        }

        func download(_ pane: PaneKey, _ path: String, _ dest: URL, _ ifVersion: String?, _ maxBytes: UInt64,
                      _ onProgress: @escaping (TransferProgress) -> Void,
                      _ onFinish: @escaping (TransferOutcome) -> Void) -> (() -> Void)? {
            started.append([path, dest.path])
            progress.append(onProgress)
            finish.append(onFinish)
            return { [weak self] in self?.cancels += 1 }
        }
    }

    /// The images saved for uploads now.
    private func drops() -> Set<URL> {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("thurm-drops")
        let files = (try? FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)) ?? []
        return Set(files.map(\.standardizedFileURL))
    }

    /// A remote pane whose host takes files, its uploads going to a `FakeTransfers`.
    private func remotePane(
        takesFiles: Bool = true,
        takesCwd: Bool? = nil,
        revealDelay: TimeInterval = 0
    ) -> (TerminalView, FakeTransfers) {
        let view = TerminalView(pane: PaneKey("devbox", 7))
        // No connection in the tests: the pane would show as offline and take no input.
        view.setOffline(nil)
        view.transfersFiles = takesFiles
        view.transfersCwd = takesCwd ?? takesFiles
        view.transferRevealDelay = revealDelay
        view.uploadStore = PaneUploadStore(notifiesChrome: false)
        let fake = FakeTransfers()
        view.uploader = fake.upload
        view.pasteText = { fake.typed.append($0) }
        return (view, fake)
    }

    private func localPane() -> (TerminalView, FakeTransfers) {
        let view = TerminalView(pane: PaneKey.local(9))
        view.setOffline(nil)
        view.uploadStore = PaneUploadStore(notifiesChrome: false)
        let fake = FakeTransfers()
        view.uploader = fake.upload
        view.pasteText = { fake.typed.append($0) }
        return (view, fake)
    }

    func testADropOrPasteSendsTheFilesAsOneBatchInOrder() throws {
        let urls = [try file("one.txt"), try file("two words.png"), try file("three")]
        pb.clearContents()
        pb.writeObjects(urls as [NSURL])
        let (view, fake) = remotePane()
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        XCTAssertEqual(fake.started, [urls.map(\.path)])
        fake.finish[0](TransferOutcome())
        view.paste(from: pb)
        XCTAssertEqual(fake.started, [urls.map(\.path), urls.map(\.path)])
    }

    func testDroppedFilesGoImmediatelyEvenBesideWhatTheDragShows() throws {
        // A drag from another app: text it shows, and a file's address beside it.
        let secret = try file("id_ed25519")
        pb.clearContents()
        pb.declareTypes([.string, .fileURL], owner: nil)
        pb.setString("a picture", forType: .string)
        pb.setString(secret.absoluteString, forType: .fileURL)
        let (view, fake) = remotePane()
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        XCTAssertEqual(fake.started, [[secret.path]])
        XCTAssertTrue(fake.typed.isEmpty)
    }

    func testASecondDropWaitsForTheFirstInsteadOfCancellingIt() throws {
        let first = [try file("a.txt")]
        let second = [try file("b.txt"), try file("c.txt")]
        let firstSize = TerminalTextInputLogic.uploadToastTitle(
            fileCount: 1, totalBytes: TerminalView.regularFileSize(first[0])!
        )
        let secondSize = TerminalTextInputLogic.uploadToastTitle(
            fileCount: 2,
            totalBytes: TerminalView.regularFileSize(second[0])! + TerminalView.regularFileSize(second[1])!
        )
        let (view, fake) = remotePane()
        pb.clearContents()
        pb.writeObjects(first as [NSURL])
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        pb.clearContents()
        pb.writeObjects(second as [NSURL])
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        XCTAssertEqual(fake.started, [first.map(\.path)])
        XCTAssertEqual(fake.cancels, 0)
        XCTAssertEqual(view.shownTransfer, "\(firstSize) (1 more)")
        // The first lands; then the second goes.
        fake.finish[0](TransferOutcome())
        XCTAssertEqual(fake.started, [first.map(\.path), second.map(\.path)])
        XCTAssertEqual(fake.cancels, 0)
        XCTAssertEqual(view.shownTransfer, secondSize)
        // Cancel stops the one shown, silently with no error toast.
        view.cancelShownTransfer(nil)
        XCTAssertEqual(fake.cancels, 1)
        var cancelled = TransferOutcome(error: "cancelled")
        cancelled.cancelled = true
        fake.finish[1](cancelled)
        XCTAssertNil(view.shownTransfer)
        XCTAssertNil(view.shownMessage)
    }

    func testAnotherToastDoesNotTakeTheUploadsCancelAway() throws {
        let a = try file("a.txt")
        let expected = TerminalTextInputLogic.uploadToastTitle(
            fileCount: 1, totalBytes: TerminalView.regularFileSize(a)!, fraction: 0.4
        )
        let (view, fake) = remotePane()
        pb.clearContents()
        pb.writeObjects([a] as [NSURL])
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        view.showToast("Session restored", duration: 0.05)
        // Its fade has begun, and its removal is due, when the next progress comes.
        RunLoop.current.run(until: Date().addingTimeInterval(0.08))
        fake.progress[0](TransferProgress(done: 2, total: 5))
        RunLoop.current.run(until: Date().addingTimeInterval(0.6))
        XCTAssertEqual(view.shownTransfer, expected)
    }

    /// The toast's Cancel, and Finder for one that finishes, under the name it was saved as.
    /// What a download leaves in the folder is the download's, checked with the real one in
    /// thurm-daemon's a_download_into_a_folder_takes_a_free_name_and_touches_nothing_there.
    func testADownloadCanBeCancelledFromItsToast() throws {
        let (view, fake) = remotePane()
        var revealed: [URL] = []
        view.download(remotePath: "/srv/big.iso", into: dir, start: fake.downloadToFolder) { revealed.append($0) }
        XCTAssertEqual(fake.started, [["/srv/big.iso", dir.appendingPathComponent("big.iso").path]])
        fake.progress[0](TransferProgress(done: 1, total: 4))
        XCTAssertEqual(view.shownTransfer, "Downloading big.iso from devbox… 25%")
        view.cancelShownTransfer(nil)
        XCTAssertEqual(fake.cancels, 1)
        var cancelled = TransferOutcome(error: "cancelled")
        cancelled.cancelled = true
        fake.finish[0](cancelled)
        XCTAssertNil(view.shownTransfer)
        XCTAssertEqual(view.shownMessage, "Download of big.iso cancelled")
        XCTAssertEqual(revealed, [])
        // One that finishes is shown in Finder where it was saved, beside one of its name.
        view.download(remotePath: "/srv/big.iso", into: dir, start: fake.downloadToFolder) { revealed.append($0) }
        let saved = dir.appendingPathComponent("big 2.iso")
        var done = TransferOutcome()
        done.savedTo = saved.path
        fake.finish[1](done)
        XCTAssertEqual(revealed, [saved])
        XCTAssertEqual(view.shownMessage, "Downloaded big 2.iso to \(dir.lastPathComponent)")
    }

    func testATransfersCancelComesBackAfterAnotherToast() throws {
        let a = try file("a.txt")
        let expected = TerminalTextInputLogic.uploadToastTitle(
            fileCount: 1, totalBytes: TerminalView.regularFileSize(a)!
        )
        let (view, _) = remotePane()
        pb.clearContents()
        pb.writeObjects([a] as [NSURL])
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        // A message comes and goes, and the transfer reports nothing more.
        view.showToast("Session restored", duration: 0.05)
        XCTAssertNil(view.shownTransfer)
        RunLoop.current.run(until: Date().addingTimeInterval(0.6))
        XCTAssertEqual(view.shownTransfer, expected)
    }

    func testAPastedOrDroppedImageIsSentAsAFile() throws {
        let (view, fake) = remotePane()
        pb.clearContents()
        pb.setData(png, forType: .png)
        view.paste(from: pb)
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        // The second waits for the first; each is the image as a PNG file while it is sent.
        for i in 0..<2 {
            XCTAssertEqual(fake.started.count, i + 1)
            let batch = fake.started[i]
            XCTAssertEqual(batch.count, 1)
            XCTAssertTrue(batch[0].hasSuffix(".png"), batch[0])
            XCTAssertEqual(try Data(contentsOf: URL(fileURLWithPath: batch[0])), png)
            fake.finish[i](TransferOutcome())
        }
    }

    func testPastedTextIsPastedEvenWithAFileBesideIt() throws {
        let secret = try file("id_ed25519")
        let (view, fake) = remotePane()
        // An app copied some text and put a file's address beside it.
        pb.clearContents()
        pb.writeObjects([secret] as [NSURL])
        pb.setString("make test", forType: .string)
        view.paste(from: pb)
        XCTAssertEqual(fake.typed, ["make test"])
        XCTAssertEqual(fake.started, [])
        // Finder copied files (filename list in .string alongside .fileURL): Cmd+V uploads directly.
        pb.clearContents()
        pb.writeObjects([secret] as [NSURL])
        pb.setString("id_ed25519", forType: .string)
        view.paste(from: pb)
        XCTAssertEqual(fake.typed, ["make test"])
        XCTAssertEqual(fake.started, [[secret.path]])
        fake.finish[0](TransferOutcome())

        let copied = [try file("one.txt"), try file("two.txt")]
        pb.clearContents()
        pb.writeObjects(copied as [NSURL])
        pb.setString("one.txt\rtwo.txt", forType: .string)
        XCTAssertTrue(TerminalView.hasCopiedFiles(pb))
        view.paste(from: pb)
        XCTAssertEqual(fake.started, [[secret.path], copied.map(\.path)])
    }

    func testAnImageMadeForAnUploadGoesWhenTheUploadEnds() throws {
        let (view, fake) = remotePane()
        pb.clearContents()
        pb.setData(png, forType: .png)
        view.paste(from: pb)
        view.paste(from: pb)
        let first = fake.started[0][0]
        XCTAssertTrue(FileManager.default.fileExists(atPath: first))
        fake.finish[0](TransferOutcome())
        XCTAssertFalse(FileManager.default.fileExists(atPath: first))
        // The second waited, then went; cancelled, its image goes too.
        let second = fake.started[1][0]
        var cancelled = TransferOutcome(error: "cancelled")
        cancelled.cancelled = true
        fake.finish[1](cancelled)
        XCTAssertFalse(FileManager.default.fileExists(atPath: second))
        // One waiting behind a file of the user's goes once sent and ended; the user's file
        // stays. (A waiting batch is dropped, with its image, when its pane's view goes:
        // testAViewGoingAwayEndsItsTransfers.)
        let user = try file("mine.txt")
        pb.clearContents()
        pb.writeObjects([user] as [NSURL])
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        pb.clearContents()
        pb.setData(png, forType: .png)
        let before = drops()
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        let added = drops().subtracting(before)
        XCTAssertEqual(added.count, 1, "\(added)")
        let image = try XCTUnwrap(added.first)
        fake.finish[2](TransferOutcome())
        XCTAssertEqual(fake.started.count, 4)
        fake.finish[3](cancelled)
        XCTAssertFalse(FileManager.default.fileExists(atPath: image.path))
        // A file of the user's is never deleted.
        XCTAssertTrue(FileManager.default.fileExists(atPath: user.path))
    }

    func testPastedFilesGoImmediatelyWithoutModalAndImagesDoToo() throws {
        let files = [try file("one.txt"), try file("two.txt")]
        let (view, fake) = remotePane()
        pb.clearContents()
        pb.writeObjects(files as [NSURL])
        view.paste(from: pb)
        XCTAssertEqual(fake.started, [files.map(\.path)])
        fake.finish[0](TransferOutcome())
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        XCTAssertEqual(fake.started.count, 2)
        fake.finish[1](TransferOutcome())
        pb.clearContents()
        pb.setData(png, forType: .png)
        view.paste(from: pb)
        XCTAssertEqual(fake.started.count, 3)
    }

    func testAViewGoingAwayEndsItsTransfers() throws {
        let fake = FakeTransfers()
        let before = drops()
        let pane = PaneKey("devbox", 8)
        let store = PaneUploadStore(notifiesChrome: false)
        autoreleasepool {
            let view = TerminalView(pane: pane)
            view.setOffline(nil)
            view.transfersFiles = true
            view.transfersCwd = true
            view.transferRevealDelay = 0
            view.uploadStore = store
            view.uploader = fake.upload
            pb.clearContents()
            pb.setData(png, forType: .png)
            view.paste(from: pb)
            view.paste(from: pb)
            XCTAssertEqual(store.uploads(for: pane).count, 2)
        }
        // The one being sent is cancelled; the one waiting is dropped with its image;
        // both rows are removed from the shared store even though the view is gone.
        XCTAssertEqual(fake.started.count, 1)
        XCTAssertEqual(fake.cancels, 1)
        XCTAssertTrue(store.uploads(for: pane).isEmpty, "upload rows must be cleared after view deallocation")
        let left = drops().subtracting(before)
        XCTAssertEqual(left.map(\.path), [fake.started[0][0]].map { URL(fileURLWithPath: $0).standardizedFileURL.path })
        // The sent one's image goes when its upload ends, and the dropped one never starts.
        var cancelled = TransferOutcome(error: "cancelled")
        cancelled.cancelled = true
        fake.finish[0](cancelled)
        XCTAssertEqual(drops().subtracting(before), [])
        XCTAssertEqual(fake.started.count, 1)
        XCTAssertTrue(store.uploads(for: pane).isEmpty)
    }

    func testAPreviewBeingFetchedShowsProgressAndCancels() throws {
        let (view, fake) = remotePane()
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-preview-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let cache = RemoteFileCache(root: root)
        cache.download = fake.download
        view.previewCache = cache
        view.previewRemote(.path("/srv/notes.md"), cwd: nil)
        XCTAssertEqual(view.shownTransfer, "Fetching notes.md from devbox…")
        fake.progress[0](TransferProgress(done: 1, total: 2))
        XCTAssertEqual(view.shownTransfer, "Fetching notes.md from devbox… 50%")
        // Half of it written where it was going.
        let staged = URL(fileURLWithPath: fake.started[0][1])
        try Data("half".utf8).write(to: staged)
        view.cancelShownTransfer(nil)
        XCTAssertEqual(fake.cancels, 1)
        XCTAssertNil(view.shownTransfer)
        var cancelled = TransferOutcome(error: "cancelled")
        cancelled.cancelled = true
        fake.finish[0](cancelled)
        XCTAssertNil(view.shownTransfer)
        XCTAssertFalse(FileManager.default.fileExists(atPath: staged.path))
        // Nothing staged is left of it.
        let entries = (try? FileManager.default.subpathsOfDirectory(atPath: root.path)) ?? []
        XCTAssertEqual(entries.filter { $0.contains(".staging") }, [])
    }

    func testAnErrorStaysItsTimeWhileTheNextTransferGoes() throws {
        let (view, fake) = remotePane()
        pb.clearContents()
        pb.writeObjects([try file("a.txt")] as [NSURL])
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        pb.clearContents()
        pb.writeObjects([try file("b.txt")] as [NSURL])
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        // The first fails; the second starts and reports progress at once.
        fake.finish[0](TransferOutcome(error: "the host's disk is full"))
        fake.progress[1](TransferProgress(done: 4, total: 8))
        XCTAssertEqual(view.shownMessage, "Could not upload to devbox: the host's disk is full")
        XCTAssertNil(view.shownTransfer)
    }

    func testADownloadThatNeverStartedLeavesNothing() throws {
        let (view, _) = remotePane()
        view.download(remotePath: "/srv/x.bin", into: dir, start: { _, _, _, _, _, done in
            done(TransferOutcome(error: "devbox is not connected"))
            return nil
        }) { _ in }
        XCTAssertFalse(FileManager.default.fileExists(atPath: dir.appendingPathComponent("x.bin").path))
        XCTAssertEqual(view.shownMessage, "Could not download x.bin: devbox is not connected")
    }

    func testAToastIsNotTakenDownByAnEarlierOnesRemoval() {
        let (view, _) = remotePane()
        view.showToast("first", duration: 0.05)
        // Its fade has begun and its removal is due when the next comes.
        RunLoop.current.run(until: Date().addingTimeInterval(0.08))
        view.showToast("second", duration: 5)
        RunLoop.current.run(until: Date().addingTimeInterval(0.6))
        XCTAssertEqual(view.shownMessage, "second")
    }

    func testAFolderOrMixedDropUploadsToPaneCwdAndAnOlderHostSendsNothing() throws {
        let folder = dir.appendingPathComponent("folder", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let one = try file("one.txt")
        pb.clearContents()
        pb.writeObjects([one, folder] as [NSURL])
        let (view, fake) = remotePane()
        XCTAssertEqual(view.draggingEntered(FakeDrag(pb)), .copy)
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        XCTAssertEqual(fake.started, [[one.path, folder.path]])
        XCTAssertEqual(fake.startedDestinations, [.paneCwd])
        XCTAssertEqual(fake.startedAllowFolders, [true])
        // Older daemon rejecting folders surfaces a clear toast.
        var folderErr = TransferOutcome(error: "folder is a folder; only files are sent")
        folderErr.folder = true
        fake.finish[0](folderErr)
        XCTAssertEqual(view.shownMessage, "Only files are sent to devbox, not folders.")

        // Remote pane without CAP_TRANSFER: disallows file URL drops and never pastes local Mac paths.
        let two = try file("two.txt")
        pb.clearContents()
        pb.writeObjects([two] as [NSURL])
        let (older, olderFake) = remotePane(takesFiles: false)
        XCTAssertEqual(older.draggingEntered(FakeDrag(pb)), [])
        XCTAssertFalse(older.performDragOperation(FakeDrag(pb)))
        XCTAssertEqual(olderFake.started, [])
        XCTAssertEqual(olderFake.typed, [])
        // Even with an image preview alongside a file URL, remote !takesFiles refuses the drop.
        pb.clearContents()
        pb.declareTypes([.fileURL, .png], owner: nil)
        pb.setString(two.absoluteString, forType: .fileURL)
        pb.setData(png, forType: .png)
        XCTAssertEqual(older.draggingEntered(FakeDrag(pb)), [])
        XCTAssertFalse(older.performDragOperation(FakeDrag(pb)))
        XCTAssertEqual(olderFake.typed, [])
        // Cmd+V with .fileURL (and no .string) types nothing; with .string, pastes only the .string.
        pb.clearContents()
        pb.writeObjects([two] as [NSURL])
        older.paste(from: pb)
        XCTAssertEqual(olderFake.typed, [])
        pb.clearContents()
        pb.declareTypes([.fileURL, .string], owner: nil)
        pb.setString(two.absoluteString, forType: .fileURL)
        pb.setString("plain text", forType: .string)
        older.paste(from: pb)
        XCTAssertEqual(olderFake.typed, ["plain text"])
    }

    func testDroppedFilesArePlannedInOrder() throws {
        let urls = [try file("one.txt"), try file("two words.png")]
        pb.clearContents()
        pb.writeObjects(urls as [NSURL])
        XCTAssertEqual(TerminalView.uploadPlan(pb, pasting: false), .files(urls))
        // Copied in Finder and pasted: the files, not their names as text.
        XCTAssertEqual(TerminalView.uploadPlan(pb, pasting: true), .files(urls))
    }

    func testAFolderIsAcceptedInUploadPlanAndPastedImagesUseDropsDestination() throws {
        let folder = dir.appendingPathComponent("folder", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let one = try file("one.txt")
        pb.clearContents()
        pb.writeObjects([one, folder] as [NSURL])
        XCTAssertEqual(TerminalView.uploadPlan(pb, pasting: false), .files([one, folder]))

        // Pasted clipboard screenshot stays on .drops (does not pollute shell CWD).
        let (view, fake) = remotePane()
        pb.clearContents()
        pb.setData(png, forType: .png)
        view.paste(from: pb)
        XCTAssertEqual(fake.startedDestinations, [.drops])
        XCTAssertEqual(fake.startedAllowFolders, [false])
        fake.finish[0](TransferOutcome())
    }

    func testImagesGoAsFilesAndTextStaysText() {
        pb.clearContents()
        pb.setData(png, forType: .png)
        XCTAssertEqual(TerminalView.uploadPlan(pb, pasting: true), .image)
        XCTAssertEqual(TerminalView.uploadPlan(pb, pasting: false), .image)
        // An image that comes with text pastes the text; dropped, it is the image.
        pb.clearContents()
        pb.setData(png, forType: .png)
        pb.setString("caption", forType: .string)
        XCTAssertEqual(TerminalView.uploadPlan(pb, pasting: true), .none)
        XCTAssertEqual(TerminalView.uploadPlan(pb, pasting: false), .image)
        pb.clearContents()
        pb.setString("just text", forType: .string)
        XCTAssertEqual(TerminalView.uploadPlan(pb, pasting: true), .none)
        pb.clearContents()
        pb.writeObjects([URL(string: "https://example.com")!] as [NSURL])
        XCTAssertEqual(TerminalView.uploadPlan(pb, pasting: false), .none)
    }

    func testRemoteImagePasteAndDropWriteTempFileAsyncAndIgnoreStaleCompletions() {
        // 1. Async paste succeeds and inserts escaped remote path.
        let (view, fake) = remotePane(takesFiles: false)
        var pending: (@MainActor @Sendable ((path: String?, error: String?)) -> Void)?
        view.tempFileWriter = { host, name, data, completion in
            XCTAssertEqual(host, "devbox")
            XCTAssertEqual(name, "paste.png")
            XCTAssertEqual(data, self.png)
            pending = completion
        }
        pb.clearContents()
        pb.setData(png, forType: .png)
        view.paste(from: pb)
        XCTAssertTrue(fake.typed.isEmpty, "paste must not block synchronously")
        pending?(("/tmp/paste 1.png", nil))
        XCTAssertEqual(fake.typed, ["/tmp/paste\\ 1.png "])

        // 2. Async drop succeeds; failure shows toast without typing.
        pb.clearContents()
        pb.setData(png, forType: .png)
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        pending?((nil, "disk full"))
        XCTAssertEqual(fake.typed.count, 1)
        XCTAssertEqual(view.shownMessage, "Could not copy the image to devbox: disk full")

        // 3. Stale completion is ignored when isDetached, isOffline, epoch advances, or view deallocates.
        let cases: [(@MainActor (TerminalView, inout Int) -> Void)] = [
            { v, _ in v.isDetached = true },
            { v, _ in v.setOffline("reconnecting") },
            { _, epoch in epoch += 1 },
        ]
        for mutate in cases {
            let (v, f) = remotePane(takesFiles: false)
            var epoch = 1
            v.currentConnectionEpoch = { _ in epoch }
            var cb: (@MainActor @Sendable ((path: String?, error: String?)) -> Void)?
            v.tempFileWriter = { _, _, _, completion in cb = completion }
            pb.clearContents()
            pb.setData(png, forType: .png)
            v.paste(from: pb)
            mutate(v, &epoch)
            cb?(("/tmp/stale.png", nil))
            XCTAssertTrue(f.typed.isEmpty)
        }
    }

    func testLstatAcceptsFoldersAndRejectsSymlinksAndFifosBeforeRPC() throws {
        let regular = try file("ok.txt")
        let folder = dir.appendingPathComponent("subdir", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let liveLink = dir.appendingPathComponent("live-link.txt")
        try FileManager.default.createSymbolicLink(at: liveLink, withDestinationURL: regular)
        let dirLink = dir.appendingPathComponent("dir-link")
        try FileManager.default.createSymbolicLink(at: dirLink, withDestinationURL: folder)
        let danglingLink = dir.appendingPathComponent("dangling-link.txt")
        try FileManager.default.createSymbolicLink(at: danglingLink, withDestinationURL: dir.appendingPathComponent("missing"))
        let fifo = dir.appendingPathComponent("named-pipe")
        XCTAssertEqual(Darwin.mkfifo(fifo.path, 0o600), 0)

        XCTAssertNotNil(TerminalView.regularFileSize(regular))
        XCTAssertEqual(TerminalView.uploadableItemKind(folder), .folder)
        XCTAssertNil(TerminalView.regularFileSize(folder))
        XCTAssertNil(TerminalView.uploadableItemKind(liveLink))
        XCTAssertNil(TerminalView.uploadableItemKind(dirLink))
        XCTAssertNil(TerminalView.uploadableItemKind(danglingLink))
        XCTAssertNil(TerminalView.uploadableItemKind(fifo))

        let (view, fake) = remotePane()
        for bad in [liveLink, dirLink, danglingLink, fifo] {
            pb.clearContents()
            pb.writeObjects([regular, bad] as [NSURL])
            XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
            XCTAssertEqual(fake.started, [], "no RPC should start when \(bad.lastPathComponent) is non-regular")
            XCTAssertEqual(view.shownMessage, "\"\(bad.lastPathComponent)\" can't be uploaded. Select regular files or folders.")

            view.paste(from: pb)
            XCTAssertEqual(fake.started, [])
        }
    }

    func testFastUploadDoesNotFlashToastWithinRevealDelayAndDelayedUploadRevealsProgressBar() throws {
        let a = try file("fast.txt")
        let sizeTitle = TerminalTextInputLogic.uploadToastTitle(
            fileCount: 1, totalBytes: TerminalView.regularFileSize(a)!
        )
        let progressTitle = TerminalTextInputLogic.uploadToastTitle(
            fileCount: 1, totalBytes: TerminalView.regularFileSize(a)!, fraction: 0.5
        )
        let (view, fake) = remotePane(revealDelay: 0.08)

        // 1. Fast upload finishes before revealDelay: toast never flashes.
        pb.clearContents()
        pb.writeObjects([a] as [NSURL])
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        XCTAssertNil(view.shownTransfer)
        fake.finish[0](TransferOutcome())
        RunLoop.current.run(until: Date().addingTimeInterval(0.12))
        XCTAssertNil(view.shownTransfer)

        // 2. Slow upload stays active past revealDelay: toast reveals with 2px progress bar, and cancel is silent.
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        XCTAssertNil(view.shownTransfer)
        RunLoop.current.run(until: Date().addingTimeInterval(0.12))
        XCTAssertEqual(view.shownTransfer, sizeTitle)

        fake.progress[1](TransferProgress(done: 4, total: 8))
        XCTAssertEqual(view.shownTransfer, progressTitle)
        let toast = try XCTUnwrap(view.transferToast)
        XCTAssertEqual(toast.progressBar.frame.height, 2)
        XCTAssertGreaterThan(toast.progressBar.frame.width, 0)

        view.cancelShownTransfer(nil)
        XCTAssertEqual(fake.cancels, 1)
        var cancelled = TransferOutcome(error: "cancelled")
        cancelled.cancelled = true
        fake.finish[1](cancelled)
        XCTAssertNil(view.shownTransfer)
        XCTAssertNil(view.shownMessage)
    }

    func testQueuedUploadDrainsAndUnlinksOwnedTempFilesWhenPaneClosesOrGoesOffline() throws {
        let (view, fake) = remotePane()
        let before = drops()
        pb.clearContents()
        pb.setData(png, forType: .png)
        view.paste(from: pb)
        view.paste(from: pb)
        XCTAssertEqual(fake.started.count, 1)
        let added = drops().subtracting(before)
        XCTAssertEqual(added.count, 2)

        // Pane closes while first batch is active and second is queued.
        SessionManager.shared.panes[view.pane] = PaneInfo(json: ["id": view.pane.number, "title": "closed", "alive": false])
        defer { SessionManager.shared.panes[view.pane] = nil }

        fake.finish[0](TransferOutcome())
        XCTAssertEqual(fake.started.count, 1, "queued batch must not start on dead pane")
        XCTAssertEqual(drops().subtracting(before), [], "all owned temp files must be unlinked")
        XCTAssertEqual(view.shownMessage, "This terminal has closed.")
    }

    func testStructuredTransferErrorKindsDisplayActionableToasts() throws {
        let jsonCases: [(String, TransferOutcome.ErrorKind)] = [
            ("file_changed", .fileChanged),
            ("no_space", .noSpace),
            ("disconnected", .disconnected),
            ("terminal_closed", .terminalClosed),
        ]
        for (raw, expected) in jsonCases {
            let decoded = TransferOutcome(json: ["finished": true, "error": "raw", "error_kind": raw])
            XCTAssertEqual(decoded.errorKind, expected)
        }

        let (view, fake) = remotePane()
        let a = try file("a.txt")
        let expectedMessages: [(TransferOutcome.ErrorKind, String)] = [
            (.fileChanged, "Could not upload to devbox: a file was modified during upload."),
            (.noSpace, "Could not upload to devbox: not enough free space on the host."),
            (.disconnected, "Could not upload to devbox: connection interrupted."),
            (.terminalClosed, "Could not upload: this terminal has closed."),
        ]
        for (idx, (kind, msg)) in expectedMessages.enumerated() {
            pb.clearContents()
            pb.writeObjects([a] as [NSURL])
            XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
            fake.finish[idx](TransferOutcome(error: "raw", errorKind: kind))
            XCTAssertEqual(view.shownMessage, msg)
        }

        // A mid-commit terminal-closed error that already published entries presents a persistent
        // alert (not a clipped 6-second toast) so the full list of published entries stays
        // readable and copyable before retrying, even if the pane closes mid-commit.
        var presentedAlerts: [NSAlert] = []
        view.partialPublishPresenter = { alert, _ in
            presentedAlerts.append(alert)
        }
        let partialDetail =
            "This terminal has closed. (2 already published in working directory: a.txt, folder)"
        let decodedPartial = TransferOutcome(json: [
            "finished": true,
            "error": partialDetail,
            "error_kind": "terminal_closed",
            "partial_publish": true,
        ])
        XCTAssertEqual(decodedPartial.errorKind, .terminalClosed)
        XCTAssertTrue(decodedPartial.partialPublish)
        pb.clearContents()
        pb.writeObjects([a] as [NSURL])
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))
        fake.finish[expectedMessages.count](decodedPartial)
        XCTAssertEqual(presentedAlerts.count, 1)
        XCTAssertEqual(presentedAlerts[0].messageText, "Upload partially completed on devbox")
        XCTAssertEqual(presentedAlerts[0].informativeText, "Could not upload to devbox: \(partialDetail)")

        // Long multi-file partial-publication lists use a scrollable, selectable text accessory so
        // no filenames are clipped to a narrow pane width.
        let longNames = (1...20).map { "published_file_number_\($0)_with_long_name.txt" }.joined(separator: ", ")
        let longPartialDetail =
            "This terminal has closed. (20 already published in working directory: \(longNames))"
        let longAlert = TerminalView.makePartialPublishAlert(
            host: HostId("devbox"),
            message: "Could not upload to devbox: \(longPartialDetail)"
        )
        let scroll = try XCTUnwrap(longAlert.accessoryView as? NSScrollView)
        let textView = try XCTUnwrap(scroll.documentView as? NSTextView)
        XCTAssertEqual(textView.string, "Could not upload to devbox: \(longPartialDetail)")
        XCTAssertTrue(textView.isSelectable)
        XCTAssertFalse(textView.isEditable)

        // A mid-commit terminal-closed error whose published filename contains the marker phrase
        // preserves the daemon's published-names detail via the FFI partial_publish flag.
        let markerFilenameDetail =
            "This terminal has closed. (1 already published in working directory: notes already published in working directory.txt)"
        let decodedMarkerFilename = TransferOutcome(json: [
            "finished": true,
            "error": markerFilenameDetail,
            "error_kind": "terminal_closed",
            "partial_publish": true,
        ])
        XCTAssertEqual(decodedMarkerFilename.errorKind, .terminalClosed)
        XCTAssertTrue(decodedMarkerFilename.partialPublish)
        XCTAssertEqual(
            TerminalView.uploadErrorMessage(decodedMarkerFilename, host: HostId("devbox")),
            "Could not upload to devbox: \(markerFilenameDetail)"
        )

        // Even when the TerminalView is deallocated before the mid-commit partial-publish outcome
        // arrives (e.g. pane closed mid-commit), the persistent alert is still presented.
        var detachedAlerts: [NSAlert] = []
        var detachedFinish: ((TransferOutcome) -> Void)?
        do {
            let (detachedView, detachedFake) = remotePane()
            detachedView.partialPublishPresenter = { alert, _ in
                detachedAlerts.append(alert)
            }
            pb.clearContents()
            pb.writeObjects([a] as [NSURL])
            XCTAssertTrue(detachedView.performDragOperation(FakeDrag(pb)))
            detachedFinish = detachedFake.finish.first
        }
        try XCTUnwrap(detachedFinish)(decodedMarkerFilename)
        XCTAssertEqual(detachedAlerts.count, 1)
        XCTAssertEqual(detachedAlerts[0].informativeText, "Could not upload to devbox: \(markerFilenameDetail)")
    }

    func testInsertFilesAndPhotosMenuValidationCommandPaletteAndRouting() throws {
        _ = NSApplication.shared
        let main = MainMenu.build()
        let editSub = main.items.first { $0.title == "Edit" }?.submenu
        let filesItem = try XCTUnwrap(editSub?.items.first { $0.identifier == MainMenu.actionIdentifier("insert_files") })
        let photosItem = try XCTUnwrap(editSub?.items.first { $0.identifier == MainMenu.actionIdentifier("insert_photos") })
        XCTAssertEqual(filesItem.title, "Insert Files…")
        XCTAssertEqual(photosItem.title, "Insert Photos…")

        let (remote, remoteFake) = remotePane(takesFiles: true)
        XCTAssertTrue(remote.validateMenuItem(filesItem))
        XCTAssertTrue(remote.validateMenuItem(photosItem))
        remote.transfersFiles = false
        XCTAssertFalse(remote.validateMenuItem(filesItem))
        XCTAssertFalse(remote.validateMenuItem(photosItem))
        remote.transfersFiles = true
        remote.setOffline("offline")
        XCTAssertFalse(remote.validateMenuItem(filesItem))
        remote.setOffline(nil)
        remote.isDetached = true
        XCTAssertFalse(remote.validateMenuItem(filesItem))
        remote.isDetached = false

        let (local, localFake) = localPane()
        XCTAssertTrue(local.validateMenuItem(filesItem))
        XCTAssertTrue(local.validateMenuItem(photosItem))
        filesItem.target = local
        photosItem.target = local
        let paletteTitles = Set(CommandPalette.menuCommands(main).map(\.title))
        XCTAssertTrue(paletteTitles.contains("Insert Files…"))
        XCTAssertTrue(paletteTitles.contains("Insert Photos…"))

        // Insert Files… on remote validates regular files via lstat and uploads.
        let one = try file("picked one.txt")
        let link = dir.appendingPathComponent("picked-link.txt")
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: one)
        remote.pickFiles = { done in done([one, link]) }
        remote.insertFiles(nil)
        XCTAssertEqual(remoteFake.started, [])
        XCTAssertEqual(remote.shownMessage, "\"picked-link.txt\" can't be uploaded. Select regular files or folders.")

        remote.pickFiles = { done in done([one]) }
        remote.insertFiles(nil)
        XCTAssertEqual(remoteFake.started, [[one.path]])
        remoteFake.finish[0](TransferOutcome())

        // Insert Files… on local shell-escapes and inserts into PTY.
        local.pickFiles = { done in done([one]) }
        local.insertFiles(nil)
        XCTAssertEqual(localFake.typed, [TerminalView.shellEscape(one.path)! + " "])

        // Insert Photos… on remote owns and cleans up all exported photo temp files; on local keeps them.
        let srcPhoto1 = try file("p1.png")
        let srcPhoto2 = try file("p2.jpg")
        try png.write(to: srcPhoto1)
        try png.write(to: srcPhoto2)
        let exported1 = try XCTUnwrap(TerminalView.exportPhotoFile(from: srcPhoto1))
        let exported2 = try XCTUnwrap(TerminalView.exportPhotoFile(from: srcPhoto2))
        defer {
            try? FileManager.default.removeItem(at: exported1)
            try? FileManager.default.removeItem(at: exported2)
        }
        XCTAssertTrue(FileManager.default.fileExists(atPath: exported1.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: exported2.path))

        remote.pickPhotos = { done in done([exported1, exported2]) }
        remote.insertPhotos(nil)
        XCTAssertEqual(remoteFake.started, [[one.path], [exported1.path, exported2.path]])
        remoteFake.finish[1](TransferOutcome())
        XCTAssertFalse(FileManager.default.fileExists(atPath: exported1.path))
        XCTAssertFalse(FileManager.default.fileExists(atPath: exported2.path))

        let localExported = try XCTUnwrap(TerminalView.exportPhotoFile(from: srcPhoto1))
        defer { try? FileManager.default.removeItem(at: localExported) }
        local.pickPhotos = { done in done([localExported]) }
        local.insertPhotos(nil)
        XCTAssertEqual(localFake.typed.last, TerminalView.shellEscape(localExported.path)! + " ")
        XCTAssertTrue(FileManager.default.fileExists(atPath: localExported.path), "local photo temp file stays for shell consumption")

        // Streaming export handles multi-chunk (>64 KiB) files and rejects symlinks.
        let largePhoto = dir.appendingPathComponent("large.heic")
        let largeBytes = Data(repeating: 0x5A, count: 150_000)
        try largeBytes.write(to: largePhoto)
        let largeExported = try XCTUnwrap(TerminalView.exportPhotoFile(from: largePhoto))
        defer { try? FileManager.default.removeItem(at: largeExported) }
        XCTAssertEqual(try Data(contentsOf: largeExported), largeBytes)
        let photoLink = dir.appendingPathComponent("link.png")
        try FileManager.default.createSymbolicLink(at: photoLink, withDestinationURL: srcPhoto1)
        XCTAssertNil(TerminalView.exportPhotoFile(from: photoLink))
    }

    func testPastedFinderFilesWithLeadingOrTrailingSpacesUploadInsteadOfPastingText() throws {
        let lead = try file(" leading.txt")
        let trail = try file("trailing.txt ")
        let (view, fake) = remotePane()

        pb.clearContents()
        pb.writeObjects([lead] as [NSURL])
        pb.setString(" leading.txt", forType: .string)
        view.paste(from: pb)
        XCTAssertEqual(fake.started, [[lead.path]])
        XCTAssertEqual(fake.typed, [])
        fake.finish[0](TransferOutcome())

        pb.clearContents()
        pb.writeObjects([trail] as [NSURL])
        pb.setString("trailing.txt ", forType: .string)
        view.paste(from: pb)
        XCTAssertEqual(fake.started, [[lead.path], [trail.path]])
        XCTAssertEqual(fake.typed, [])
        fake.finish[1](TransferOutcome())

        pb.clearContents()
        pb.writeObjects([lead, trail] as [NSURL])
        pb.setString(" leading.txt\r\ntrailing.txt \r\n", forType: .string)
        view.paste(from: pb)
        XCTAssertEqual(fake.started, [[lead.path], [trail.path], [lead.path, trail.path]])
        XCTAssertEqual(fake.typed, [])
        fake.finish[2](TransferOutcome())

        pb.clearContents()
        pb.writeObjects([lead] as [NSURL])
        pb.setString(" make test ", forType: .string)
        view.paste(from: pb)
        XCTAssertEqual(fake.started.count, 3)
        XCTAssertEqual(fake.typed, [" make test "])
    }

    func testHandlePickedPhotosShowsOfflineVsClosedToastAndUnlinksOwnedFiles() throws {
        let srcPhoto = try file("photo.png")
        try png.write(to: srcPhoto)

        // 1. Offline while pane is alive -> "Not connected to <host>." and unlink all owned files.
        let (offlineView, offlineFake) = remotePane()
        let e1 = try XCTUnwrap(TerminalView.exportPhotoFile(from: srcPhoto))
        let e2 = try XCTUnwrap(TerminalView.exportPhotoFile(from: srcPhoto))
        defer {
            try? FileManager.default.removeItem(at: e1)
            try? FileManager.default.removeItem(at: e2)
        }
        SessionManager.shared.panes[offlineView.pane] = PaneInfo(json: ["id": offlineView.pane.number, "title": "live", "alive": true])
        defer { SessionManager.shared.panes[offlineView.pane] = nil }
        offlineView.setOffline("reconnecting")
        offlineView.handlePickedPhotos([e1, e2], failures: 0)
        XCTAssertEqual(offlineFake.started, [])
        XCTAssertEqual(offlineView.shownMessage, "Not connected to devbox.")
        XCTAssertFalse(FileManager.default.fileExists(atPath: e1.path))
        XCTAssertFalse(FileManager.default.fileExists(atPath: e2.path))

        // 2. Pane closed while sheet open -> "This terminal has closed." and unlink owned file.
        let (closedView, closedFake) = remotePane()
        let e3 = try XCTUnwrap(TerminalView.exportPhotoFile(from: srcPhoto))
        defer { try? FileManager.default.removeItem(at: e3) }
        SessionManager.shared.panes[closedView.pane] = PaneInfo(json: ["id": closedView.pane.number, "title": "closed", "alive": false])
        defer { SessionManager.shared.panes[closedView.pane] = nil }
        closedView.handlePickedPhotos([e3], failures: 0)
        XCTAssertEqual(closedFake.started, [])
        XCTAssertEqual(closedView.shownMessage, "This terminal has closed.")
        XCTAssertFalse(FileManager.default.fileExists(atPath: e3.path))

        // 3. Detached -> silent and unlink owned file.
        let (detachedView, detachedFake) = remotePane()
        let e4 = try XCTUnwrap(TerminalView.exportPhotoFile(from: srcPhoto))
        defer { try? FileManager.default.removeItem(at: e4) }
        detachedView.isDetached = true
        detachedView.handlePickedPhotos([e4], failures: 0)
        XCTAssertEqual(detachedFake.started, [])
        XCTAssertNil(detachedView.shownMessage)
        XCTAssertFalse(FileManager.default.fileExists(atPath: e4.path))
    }

    func testPaneHeaderUploadsBadgeAndPopoverProgressAndIndividualCancel() throws {
        _ = NSApplication.shared
        let (view, fake) = remotePane()
        let window = NSWindow(
            contentRect: NSRect(x: 100, y: 100, width: 520, height: 120),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        defer {
            window.orderOut(nil)
            window.close()
        }
        let header = PaneHeader(pane: view.pane)
        header.uploadStore = view.uploadStore
        header.frame = NSRect(x: 0, y: 0, width: 480, height: PaneHeader.height)
        window.contentView?.addSubview(header)
        window.orderFront(nil)
        header.update(focused: true)
        window.layoutIfNeeded()
        XCTAssertFalse(header.isUploadsBadgeVisibleForTesting)

        // A sibling header for a different pane sharing the store must stay unaffected.
        let otherHeader = PaneHeader(pane: PaneKey("devbox", 99))
        otherHeader.uploadStore = view.uploadStore
        otherHeader.frame = NSRect(x: 0, y: 40, width: 480, height: PaneHeader.height)
        window.contentView?.addSubview(otherHeader)
        XCTAssertFalse(otherHeader.isUploadsBadgeVisibleForTesting)

        let firstFile = try file("report.pdf")
        let folder = dir.appendingPathComponent("my-project", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)

        // Drop #1 starts immediately; Drop #2 queues behind it. Pane-scoped notifications update
        // `header` automatically without calling `header.update(...)`.
        pb.clearContents()
        pb.writeObjects([firstFile] as [NSURL])
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))

        pb.clearContents()
        pb.writeObjects([folder] as [NSURL])
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))

        XCTAssertTrue(header.isUploadsBadgeVisibleForTesting)
        XCTAssertFalse(otherHeader.isUploadsBadgeVisibleForTesting)
        XCTAssertEqual(view.uploadStore.uploads(for: view.pane).count, 2)

        // Progress updates reflect in the header badge automatically via pane-scoped observation.
        fake.progress[0](TransferProgress(done: 4, total: 10))
        XCTAssertEqual(header.uploadsBadgeTextForTesting, "2 · 40%")
        XCTAssertTrue(header.uploadsBadgeToolTipForTesting?.contains("1 active, 1 waiting") == true)

        // Lay out the header so `uploadsButton` has a real frame inside the visible window before
        // opening the popover.
        header.layoutSubtreeIfNeeded()
        window.layoutIfNeeded()

        // Open the real displayed popover from the header button and inspect rendered rows.
        header.clickUploadsBadgeForTesting()
        let popover = try XCTUnwrap(header.uploadsPopoverForTesting)
        XCTAssertTrue(popover.isShown, "popover must actually display when header is mounted in a window")
        let controller = try XCTUnwrap(header.uploadsPopoverControllerForTesting)
        XCTAssertEqual(controller.headerCountTextForTesting, "1 active, 1 waiting")
        XCTAssertEqual(controller.rowTitlesForTesting, ["report.pdf", "my-project"])
        XCTAssertTrue(controller.rowDetailsForTesting[0].contains("40%"))
        XCTAssertEqual(controller.rowDetailsForTesting[1], "Waiting…")

        // Click the real Cancel NSButton on the queued folder row before it ever starts.
        let buttonsAfterOpen = controller.rowCancelButtonsForTesting
        XCTAssertEqual(buttonsAfterOpen.count, 2)
        buttonsAfterOpen[1].performClick(nil)
        XCTAssertEqual(view.uploadStore.uploads(for: view.pane).count, 1)
        XCTAssertEqual(fake.cancels, 0, "cancelling a queued item should not cancel the active FFI handle")
        XCTAssertEqual(header.uploadsBadgeTextForTesting, "40%")
        XCTAssertEqual(controller.headerCountTextForTesting, "1 active")
        XCTAssertTrue(popover.isShown)

        // Click the real Cancel NSButton on the active file row: immediately cancels Rust/FFI,
        // clears UI, and closes the visible popover.
        let remainingButtons = controller.rowCancelButtonsForTesting
        XCTAssertEqual(remainingButtons.count, 1)
        remainingButtons[0].performClick(nil)
        XCTAssertEqual(fake.cancels, 1)
        XCTAssertEqual(fake.cancelledIndices, [0])
        XCTAssertTrue(view.uploadStore.uploads(for: view.pane).isEmpty)
        XCTAssertFalse(header.isUploadsBadgeVisibleForTesting)
        XCTAssertFalse(popover.isShown, "visible popover must close after the last row is cancelled")
        XCTAssertNil(header.uploadsPopoverForTesting)

        // Late completion from Rust finishes cleanly without starting the cancelled queued folder.
        var cancelled = TransferOutcome(error: "cancelled")
        cancelled.cancelled = true
        fake.finish[0](cancelled)
        XCTAssertEqual(fake.started.count, 1)
        XCTAssertNil(view.shownTransfer)
        XCTAssertNil(view.shownMessage)
    }

    func testUploadSummaryDistinguishesQueuedFromActive() {
        let loneQueued = PaneUploadSummary(
            activeCount: 0,
            queuedCount: 1,
            doneBytes: 0,
            totalBytes: 100,
            leadingTitle: "archive.zip"
        )
        XCTAssertEqual(loneQueued.badgeText, "Waiting")
        XCTAssertTrue(loneQueued.toolTipText.contains("Waiting to upload archive.zip"))
        XCTAssertFalse(loneQueued.toolTipText.contains("Uploading"))
        XCTAssertEqual(loneQueued.accessibilityLabelText, "Waiting to upload archive.zip")

        let twoQueued = PaneUploadSummary(
            activeCount: 0,
            queuedCount: 2,
            doneBytes: 0,
            totalBytes: 200,
            leadingTitle: "a.txt"
        )
        XCTAssertEqual(twoQueued.badgeText, "2 waiting")
        XCTAssertTrue(twoQueued.toolTipText.contains("2 waiting uploads"))
        XCTAssertEqual(twoQueued.accessibilityLabelText, "2 waiting uploads")

        let mixed = PaneUploadSummary(
            activeCount: 1,
            queuedCount: 1,
            doneBytes: 50,
            totalBytes: 100,
            leadingTitle: "a.txt"
        )
        XCTAssertEqual(mixed.badgeText, "2 · 50%")
        XCTAssertTrue(mixed.toolTipText.contains("2 uploads (1 active, 1 waiting, 50%)"))
        XCTAssertFalse(mixed.toolTipText.contains("2 active"))
        XCTAssertTrue(mixed.accessibilityLabelText.contains("1 active, 1 waiting"))
    }

    func testSendCopiedFilesPrivatelyUsesDropsAndRejectsFolders() throws {
        let regular = try file("secret.env")
        let folder = dir.appendingPathComponent("src-folder", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let (view, fake) = remotePane()

        // Regular files go to private Drops with allowFolders == false.
        pb.clearContents()
        pb.writeObjects([regular] as [NSURL])
        view.sendCopiedFilesPrivately(from: pb)
        XCTAssertEqual(fake.started, [[regular.path]])
        XCTAssertEqual(fake.startedDestinations, [.drops])
        XCTAssertEqual(fake.startedAllowFolders, [false])
        fake.finish[0](TransferOutcome())

        // Folders are refused for Private Drops with a clear toast and zero uploader calls.
        pb.clearContents()
        pb.writeObjects([regular, folder] as [NSURL])
        view.sendCopiedFilesPrivately(from: pb)
        XCTAssertEqual(fake.started.count, 1)
        XCTAssertEqual(view.shownMessage, "Only regular files can be sent to Private Drops, not folders.")
    }

    func testOlderDaemonWithoutTransferCwdRejectsFoldersWithUpgradeToastAndKeepsFileFallback() throws {
        let regular = try file("note.txt")
        let folder = dir.appendingPathComponent("proj", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)

        // 1. Host has `transfer` but NOT `transfer-cwd`.
        let (olderView, olderFake) = remotePane(takesFiles: true, takesCwd: false)
        pb.clearContents()
        pb.writeObjects([regular, folder] as [NSURL])
        XCTAssertTrue(olderView.performDragOperation(FakeDrag(pb)))
        XCTAssertTrue(olderFake.started.isEmpty, "folder batch must be rejected before enqueueing")
        XCTAssertTrue(olderView.uploadStore.uploads(for: olderView.pane).isEmpty)
        XCTAssertEqual(olderView.shownMessage, "Update thurmd on devbox to upload folders.")

        // Regular-file-only drops still reach the uploader so Rust falls back to private Drops.
        pb.clearContents()
        pb.writeObjects([regular] as [NSURL])
        XCTAssertTrue(olderView.performDragOperation(FakeDrag(pb)))
        XCTAssertEqual(olderFake.started, [[regular.path]])
        XCTAssertEqual(olderFake.startedDestinations, [.paneCwd])
        olderFake.finish[0](TransferOutcome())

        // 2. Host with NO `transfer` capability at all rejects file drops outright.
        let (noTransferView, noTransferFake) = remotePane(takesFiles: false, takesCwd: false)
        pb.clearContents()
        pb.writeObjects([regular] as [NSURL])
        XCTAssertEqual(noTransferView.draggingEntered(FakeDrag(pb)), [])
        XCTAssertFalse(noTransferView.performDragOperation(FakeDrag(pb)))
        XCTAssertTrue(noTransferFake.started.isEmpty)
    }

    func testFinderPasteRoutingKeepsRegularFilesInDropsAndConfirmsFolderCwdPaste() throws {
        let regular = try file("creds.txt")
        let folder = dir.appendingPathComponent("assets", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let (view, fake) = remotePane()

        // Pasting regular Finder files preserves private Drops (does not silently widen visibility in CWD).
        pb.clearContents()
        pb.writeObjects([regular] as [NSURL])
        pb.setString("creds.txt", forType: .string)
        view.paste(from: pb)
        XCTAssertEqual(fake.started, [[regular.path]])
        XCTAssertEqual(fake.startedDestinations, [.drops])
        XCTAssertEqual(fake.startedAllowFolders, [false])
        fake.finish[0](TransferOutcome())

        // Pasting a Finder folder asks explicit confirmation; declining starts nothing.
        var confirmCalls = 0
        view.confirmCwdPaste = { urls, host in
            confirmCalls += 1
            XCTAssertEqual(urls, [folder])
            XCTAssertEqual(host, "devbox")
            return false
        }
        pb.clearContents()
        pb.writeObjects([folder] as [NSURL])
        pb.setString("assets", forType: .string)
        view.paste(from: pb)
        XCTAssertEqual(confirmCalls, 1)
        XCTAssertEqual(fake.started.count, 1)

        // Accepting confirmation uploads the folder to .paneCwd.
        view.confirmCwdPaste = { _, _ in true }
        view.paste(from: pb)
        XCTAssertEqual(fake.started.count, 2)
        XCTAssertEqual(fake.startedDestinations.last, .paneCwd)
        XCTAssertEqual(fake.startedAllowFolders.last, true)
        fake.finish[1](TransferOutcome())

        // Ordinary text paste and image paste remain unchanged.
        pb.clearContents()
        pb.setString("echo hello", forType: .string)
        view.paste(from: pb)
        XCTAssertEqual(fake.typed, ["echo hello"])

        pb.clearContents()
        pb.setData(png, forType: .png)
        view.paste(from: pb)
        XCTAssertEqual(fake.started.count, 3)
        XCTAssertEqual(fake.startedDestinations.last, .drops)
        fake.finish[2](TransferOutcome())
    }

    func testZeroByteUploadStaysIndeterminateUntilFinished() throws {
        let emptyFolder = dir.appendingPathComponent("empty-dir", isDirectory: true)
        try FileManager.default.createDirectory(at: emptyFolder, withIntermediateDirectories: true)
        let (view, fake) = remotePane()

        pb.clearContents()
        pb.writeObjects([emptyFolder] as [NSURL])
        XCTAssertTrue(view.performDragOperation(FakeDrag(pb)))

        // Before first progress update: preparing.
        let beforeItem = try XCTUnwrap(view.uploadStore.uploads(for: view.pane).first)
        XCTAssertEqual(beforeItem.detailText, "Preparing…")

        // First progress reports a known 0-byte total: neither toast nor popover may show 100% or stay on "Preparing…".
        fake.progress[0](TransferProgress(done: 0, total: 0))
        let activeItem = try XCTUnwrap(view.uploadStore.uploads(for: view.pane).first)
        XCTAssertTrue(activeItem.totalKnown)
        XCTAssertEqual(activeItem.detailText, "Uploading…")
        XCTAssertEqual(activeItem.fraction, 0)
        XCTAssertFalse(view.shownTransfer?.contains("100%") == true, "toast must not show 100% for active 0-byte upload: \(view.shownTransfer ?? "")")

        fake.finish[0](TransferOutcome())
        XCTAssertTrue(view.uploadStore.uploads(for: view.pane).isEmpty)
    }

    func testCwdPasteConfirmationWarnsRegularFilesInMixedSelectionToo() {
        let text = TerminalView.cwdPasteConfirmationInformativeText(host: "devbox")
        XCTAssertTrue(text.contains("All selected items, including regular files"), text)
        XCTAssertTrue(text.contains("Private Drops"), text)
        XCTAssertTrue(text.contains("source permissions"), text)
        XCTAssertTrue(text.contains("devbox"), text)
    }
}

/// A drop of `draggingPasteboard`, for `performDragOperation`.
@MainActor
private final class FakeDrag: NSObject, @preconcurrency NSDraggingInfo {
    let draggingPasteboard: NSPasteboard

    init(_ pb: NSPasteboard) {
        draggingPasteboard = pb
    }

    var draggingDestinationWindow: NSWindow? { nil }
    var draggingSourceOperationMask: NSDragOperation { .copy }
    var draggingLocation: NSPoint { .zero }
    var draggedImageLocation: NSPoint { .zero }
    var draggedImage: NSImage? { nil }
    var draggingSource: Any? { nil }
    var draggingSequenceNumber: Int { 1 }
    func slideDraggedImage(to screenPoint: NSPoint) {}
    var draggingFormation: NSDraggingFormation = .default
    var animatesToDestination = false
    var numberOfValidItemsForDrop = 1
    func enumerateDraggingItems(options enumOpts: NSDraggingItemEnumerationOptions = [], for view: NSView?,
                                classes classArray: [AnyClass],
                                searchOptions: [NSPasteboard.ReadingOptionKey: Any] = [:],
                                using block: (NSDraggingItem, Int, UnsafeMutablePointer<ObjCBool>) -> Void) {}
    var springLoadingHighlight: NSSpringLoadingHighlight { .none }
    func resetSpringLoading() {}
}

