import AppKit
import XCTest
@testable import Thurm

@MainActor
final class ClipboardSpoolTests: XCTestCase {
    private var pb: NSPasteboard!

    override func setUp() async throws {
        try await super.setUp()
        pb = NSPasteboard(name: NSPasteboard.Name("thurm-spool-tests-\(UUID().uuidString)"))
        pb.clearContents()
        PasteboardCache.shared.invalidate(pb)
    }

    override func tearDown() async throws {
        PasteboardCache.shared.invalidate(pb)
        pb.releaseGlobally()
        try await super.tearDown()
    }

    @MainActor
    private final class Harness {
        var focusedPane: PaneKey?
        var allowedHosts: Set<HostId> = [localHost]
        var epochs: [HostId: Int] = [:]
        var chunkCalls: [(pane: PaneKey, id: UInt64, offset: UInt64, maxBytes: UInt32)] = []
        var writes: [String] = []
        var chunkHandler: (@MainActor (PaneKey, UInt64, UInt64, UInt32) async throws -> ClipboardChunkResult)?
        let pasteboard: NSPasteboard?

        init(pasteboard: NSPasteboard? = nil) {
            self.pasteboard = pasteboard
        }

        lazy var coordinator = ClipboardSpoolCoordinator(
            isFocused: { [weak self] key in self?.focusedPane == key },
            writeAllowed: { [weak self] host in self?.allowedHosts.contains(host) ?? false },
            currentEpoch: { [weak self] host in self?.epochs[host] ?? 0 },
            readChunk: { [weak self] key, id, offset, maxBytes in
                guard let self else { throw ClipboardSpoolError(message: "deallocated") }
                self.chunkCalls.append((key, id, offset, maxBytes))
                if let handler = self.chunkHandler {
                    return try await handler(key, id, offset, maxBytes)
                }
                return ClipboardChunkResult(data: Data(), eof: true)
            },
            writePasteboard: { [weak self] text in
                self?.writes.append(text)
                if let pb = self?.pasteboard {
                    return PasteboardCache.shared.writeString(text, to: pb)
                }
                return true
            }
        )
    }

    func testInlineSpoolReadyWritesWhenAllowedSkipsWhenDisallowedAndCancelsPriorFetch() async {
        let h = Harness(pasteboard: pb)
        let pane = PaneKey(localHost, 1)
        h.focusedPane = pane

        PasteboardCache.shared.writeString("initial", to: pb)
        XCTAssertEqual(PasteboardCache.shared.string(pb), "initial")

        var continuation: CheckedContinuation<ClipboardChunkResult, Error>?
        var enteredCont: CheckedContinuation<Void, Never>?
        h.chunkHandler = { _, _, _, _ in
            try await withCheckedThrowingContinuation { cont in
                continuation = cont
                enteredCont?.resume()
                enteredCont = nil
            }
        }
        await withCheckedContinuation { (ready: CheckedContinuation<Void, Never>) in
            enteredCont = ready
            h.coordinator.handleSpoolReady(pane, id: 7, bytes: 100_000, inline: nil)
        }
        XCTAssertNotNil(continuation)
        XCTAssertEqual(h.chunkCalls.count, 1)

        // Disallowed host inline copy does not write.
        let denied = PaneKey("denied-host", 2)
        h.coordinator.handleSpoolReady(denied, id: 0, bytes: 5, inline: "nope")
        XCTAssertEqual(h.writes, [])
        XCTAssertEqual(PasteboardCache.shared.string(pb), "initial")

        // Allowed inline copy cancels prior fetch and keeps PasteboardCache coherent.
        h.coordinator.handleSpoolReady(pane, id: 0, bytes: 6, inline: "inline")
        XCTAssertNil(h.coordinator.activePane)
        XCTAssertEqual(h.writes, ["inline"])
        XCTAssertEqual(PasteboardCache.shared.string(pb), "inline")

        // Even if the older suspended chunk completes later, it must not overwrite "inline".
        continuation?.resume(returning: ClipboardChunkResult(data: Data("stale-blob".utf8), eof: true))
        await h.coordinator.waitForIdleForTesting()
        XCTAssertEqual(h.writes, ["inline"])
        XCTAssertEqual(PasteboardCache.shared.string(pb), "inline")
    }

    func testBlobFetchDropsImmediatelyWhenUnfocusedDisallowedOrOutOfBounds() async {
        let h = Harness()
        let pane = PaneKey("devbox", 3)

        // Unfocused -> 0 RPCs
        h.allowedHosts.insert("devbox")
        h.focusedPane = nil
        h.coordinator.handleSpoolReady(pane, id: 1, bytes: 64_000, inline: nil)
        await h.coordinator.waitForIdleForTesting()
        XCTAssertTrue(h.chunkCalls.isEmpty)

        // Disallowed -> 0 RPCs
        h.focusedPane = pane
        h.allowedHosts.remove("devbox")
        h.coordinator.handleSpoolReady(pane, id: 1, bytes: 64_000, inline: nil)
        await h.coordinator.waitForIdleForTesting()
        XCTAssertTrue(h.chunkCalls.isEmpty)

        // Zero or > 16 MiB bytes -> 0 RPCs
        h.allowedHosts.insert("devbox")
        h.coordinator.handleSpoolReady(pane, id: 1, bytes: 0, inline: nil)
        h.coordinator.handleSpoolReady(pane, id: 1, bytes: UInt64(ClipboardSpoolCoordinator.maxBytes + 1), inline: nil)
        await h.coordinator.waitForIdleForTesting()
        XCTAssertTrue(h.chunkCalls.isEmpty)
    }

    func testMultiChunkBlobReassemblesSplitUTF8AndWritesViaPasteboardCache() async {
        let h = Harness(pasteboard: pb)
        let pane = PaneKey(localHost, 4)
        h.focusedPane = pane

        let expected = "hello 🚀 world!"
        let full = Data(expected.utf8)
        // Split right inside the 4-byte 🚀 sequence ("hello " + 2 bytes of 🚀, then rest).
        let splitAt = 8
        h.chunkHandler = { _, _, offset, _ in
            let off = Int(offset)
            if off == 0 {
                return ClipboardChunkResult(data: full.subdata(in: 0..<splitAt), eof: false)
            }
            return ClipboardChunkResult(data: full.subdata(in: splitAt..<full.count), eof: true)
        }

        h.coordinator.handleSpoolReady(pane, id: 11, bytes: UInt64(full.count), inline: nil)
        await h.coordinator.waitForIdleForTesting()

        XCTAssertEqual(h.chunkCalls.map(\.offset), [0, UInt64(splitAt)])
        XCTAssertEqual(h.writes, [expected])
        XCTAssertEqual(PasteboardCache.shared.string(pb), expected)
    }

    func testMidPullCancellationAbortsWithoutWritingPasteboard() async {
        enum CancelTrigger {
            case focusLost
            case paneClosed
            case disconnected
            case epochBumped
        }

        for trigger in [CancelTrigger.focusLost, .paneClosed, .disconnected, .epochBumped] {
            let h = Harness(pasteboard: pb)
            PasteboardCache.shared.writeString("keep-me", to: pb)
            let pane = PaneKey("remote-a", 9)
            h.focusedPane = pane
            h.allowedHosts.insert("remote-a")
            h.epochs["remote-a"] = 1

            var secondCont: CheckedContinuation<ClipboardChunkResult, Error>?
            var secondEntered: CheckedContinuation<Void, Never>?
            h.chunkHandler = { _, _, offset, _ in
                if offset == 0 {
                    return ClipboardChunkResult(data: Data("part1-".utf8), eof: false)
                }
                return try await withCheckedThrowingContinuation { cont in
                    secondCont = cont
                    secondEntered?.resume()
                    secondEntered = nil
                }
            }

            await withCheckedContinuation { (ready: CheckedContinuation<Void, Never>) in
                secondEntered = ready
                h.coordinator.handleSpoolReady(pane, id: 5, bytes: 100_000, inline: nil)
            }
            XCTAssertNotNil(secondCont, "expected second chunk in flight for \(trigger)")

            switch trigger {
            case .focusLost:
                h.focusedPane = PaneKey(localHost, 99)
                h.coordinator.cancel()
            case .paneClosed:
                h.coordinator.cancel(pane: pane)
            case .disconnected:
                h.coordinator.cancel(host: "remote-a")
            case .epochBumped:
                h.epochs["remote-a"] = 2
            }

            secondCont?.resume(returning: ClipboardChunkResult(data: Data("part2".utf8), eof: true))
            await h.coordinator.waitForIdleForTesting()

            XCTAssertTrue(h.writes.isEmpty, "trigger \(trigger) wrote to pasteboard")
            XCTAssertEqual(PasteboardCache.shared.string(pb), "keep-me")
        }
    }

    func testInvalidUTF8EmptyNonEOFAndOversizedChunksAbortWithoutWriting() async {
        let h = Harness(pasteboard: pb)
        PasteboardCache.shared.writeString("untouched", to: pb)
        let pane = PaneKey(localHost, 12)
        h.focusedPane = pane

        // 1. Invalid UTF-8
        h.chunkHandler = { _, _, _, _ in
            ClipboardChunkResult(data: Data([0xFF, 0xFE, 0xFD]), eof: true)
        }
        h.coordinator.handleSpoolReady(pane, id: 1, bytes: 3, inline: nil)
        await h.coordinator.waitForIdleForTesting()

        // 2. Empty non-EOF chunk
        h.chunkHandler = { _, _, _, _ in
            ClipboardChunkResult(data: Data(), eof: false)
        }
        h.coordinator.handleSpoolReady(pane, id: 2, bytes: 100, inline: nil)
        await h.coordinator.waitForIdleForTesting()

        // 3. Oversized chunk sum (> 16 MiB)
        let over = Data(repeating: 0x41, count: ClipboardSpoolCoordinator.maxBytes / 2 + 1)
        h.chunkHandler = { _, _, offset, _ in
            ClipboardChunkResult(data: over, eof: offset > 0)
        }
        h.coordinator.handleSpoolReady(pane, id: 3, bytes: UInt64(ClipboardSpoolCoordinator.maxBytes), inline: nil)
        await h.coordinator.waitForIdleForTesting()

        XCTAssertTrue(h.writes.isEmpty)
        XCTAssertEqual(PasteboardCache.shared.string(pb), "untouched")
    }

    func testWaitForIdleAwaitsCancelledTaskCompletion() async {
        let h = Harness(pasteboard: pb)
        PasteboardCache.shared.writeString("keep-cancelled", to: pb)
        let pane = PaneKey("remote-a", 15)
        h.focusedPane = pane
        h.allowedHosts.insert("remote-a")
        h.epochs["remote-a"] = 1

        var chunkCont: CheckedContinuation<ClipboardChunkResult, Error>?
        var chunkEntered: CheckedContinuation<Void, Never>?
        var postCancelExited = false
        h.chunkHandler = { _, _, _, _ in
            let res = try await withCheckedThrowingContinuation { cont in
                chunkCont = cont
                chunkEntered?.resume()
                chunkEntered = nil
            }
            postCancelExited = true
            return res
        }

        await withCheckedContinuation { (ready: CheckedContinuation<Void, Never>) in
            chunkEntered = ready
            h.coordinator.handleSpoolReady(pane, id: 9, bytes: 100_000, inline: nil)
        }
        XCTAssertNotNil(chunkCont)

        h.coordinator.cancel()

        var waitCompleted = false
        let waiter = Task { @MainActor in
            await h.coordinator.waitForIdleForTesting()
            waitCompleted = true
        }
        await Task.yield()
        XCTAssertFalse(waitCompleted, "waitForIdleForTesting must await cancelled tasks")
        XCTAssertFalse(postCancelExited)

        chunkCont?.resume(returning: ClipboardChunkResult(data: Data("ignored".utf8), eof: true))
        await waiter.value

        XCTAssertTrue(waitCompleted)
        XCTAssertTrue(postCancelExited)
        XCTAssertTrue(h.writes.isEmpty)
        XCTAssertEqual(PasteboardCache.shared.string(pb), "keep-cancelled")
    }
}
