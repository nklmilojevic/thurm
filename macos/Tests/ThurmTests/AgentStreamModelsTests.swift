import CoreGraphics
import Darwin
import Foundation
import ImageIO
import os
import UniformTypeIdentifiers
import XCTest
@testable import Thurm

final class AgentStreamModelsTests: XCTestCase {
    private func makeTestPNGData(width: Int = 16, height: Int = 16) throws -> Data {
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        guard let ctx = CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: width * 4,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ),
        let cgImage = ctx.makeImage() else {
            throw NSError(domain: "AgentStreamModelsTests", code: 1)
        }
        let data = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(data, UTType.png.identifier as CFString, 1, nil) else {
            throw NSError(domain: "AgentStreamModelsTests", code: 2)
        }
        CGImageDestinationAddImage(dest, cgImage, nil)
        guard CGImageDestinationFinalize(dest) else {
            throw NSError(domain: "AgentStreamModelsTests", code: 3)
        }
        return data as Data
    }

    func testDecodesV1AndV2SnapshotsAndDeltasSeamlessly() {
        let v1JSON: [String: Any] = [
            "AgentStream": [
                "pane": 7,
                "supported": true,
                "agent_kind": "claude",
                "session_id": "s-v1",
                "items": [
                    [
                        "seq": 1,
                        "timestamp_ms": 1_700_000_000_000,
                        "kind": ["User": ["text": "Inspect this"]],
                    ],
                ],
                "has_more": false,
                "total_items": 1,
            ]
        ]

        let v1Snap = AgentStreamSnapshot(json: v1JSON)
        XCTAssertNotNil(v1Snap)
        XCTAssertEqual(v1Snap?.pane, 7)
        XCTAssertEqual(v1Snap?.items.count, 1)
        XCTAssertEqual(v1Snap?.items.first?.attachments, [])

        let v2JSON: [String: Any] = [
            "AgentStreamV2": [
                "pane": 9,
                "supported": true,
                "agent_kind": "codex",
                "session_id": "s-v2",
                "items": [
                    [
                        "seq": 10,
                        "timestamp_ms": 1_700_000_001_000,
                        "kind": ["User": ["text": "Fix layout"]],
                        "attachments": [
                            [
                                "Inline": [
                                    "id": "0123456789abcdef0123456789abcdef",
                                    "mime": "image/png",
                                    "width": 320,
                                    "height": 200,
                                    "byte_len": 4096,
                                    "alt": "screenshot",
                                ]
                            ],
                            [
                                "Path": [
                                    "id": "fedcba9876543210fedcba9876543210",
                                    "path": "/tmp/mock.webp",
                                    "cwd": "/repo",
                                    "mime": "image/webp",
                                    "alt": "mock",
                                ]
                            ],
                        ],
                    ],
                ],
                "has_more": true,
                "total_items": 25,
            ]
        ]

        let v2Snap = AgentStreamSnapshot(json: v2JSON)
        XCTAssertEqual(v2Snap?.pane, 9)
        XCTAssertEqual(v2Snap?.hasMore, true)
        XCTAssertEqual(v2Snap?.totalItems, 25)
        XCTAssertEqual(v2Snap?.items.first?.attachments.count, 2)
        XCTAssertEqual(
            v2Snap?.items.first?.attachments.first,
            .inline(
                id: "0123456789abcdef0123456789abcdef",
                mime: "image/png",
                width: 320,
                height: 200,
                byteLen: 4096,
                alt: "screenshot"
            )
        )

        let deltaJSON: [String: Any] = [
            "AgentStreamV2": [
                "pane": 9,
                "supported": true,
                "reset": true,
                "items": [
                    [
                        "seq": 11,
                        "kind": ["Assistant": ["text": "Done"]],
                        "attachments": [
                            [
                                "Path": [
                                    "id": "aaaabbbbccccddddeeeeffff00001111",
                                    "path": "artifacts/after.heic",
                                ]
                            ]
                        ],
                    ]
                ],
                "has_more": false,
                "total_items": 11,
            ]
        ]
        let delta = AgentStreamDelta(json: deltaJSON)
        XCTAssertEqual(delta?.reset, true)
        XCTAssertEqual(delta?.items.first?.attachments.first?.mimeType, "image/heic")
    }

    func testMediaRefRejectsSVGAndRemoteHTTPURLsAndOversizedPayloads() {
        let svgInline: [String: Any] = [
            "Inline": [
                "id": "abc123",
                "mime": "image/svg+xml",
                "byte_len": 100,
            ]
        ]
        XCTAssertNil(AgentMediaRef(json: svgInline))

        let svgPath: [String: Any] = [
            "Path": [
                "id": "abc124",
                "path": "/tmp/diagram.svg",
                "mime": "image/png",
            ]
        ]
        XCTAssertNil(AgentMediaRef(json: svgPath))

        let httpPath: [String: Any] = [
            "Path": [
                "id": "abc125",
                "path": "https://example.com/image.png",
                "mime": "image/png",
            ]
        ]
        XCTAssertNil(AgentMediaRef(json: httpPath))

        let hugeInline: [String: Any] = [
            "Inline": [
                "id": "abc126",
                "mime": "image/png",
                "byte_len": AgentMediaPolicy.maxBytes + 1,
            ]
        ]
        XCTAssertNil(AgentMediaRef(json: hugeInline))

        let traversalID: [String: Any] = [
            "Inline": [
                "id": "../secret",
                "mime": "image/png",
                "byte_len": 10,
            ]
        ]
        XCTAssertNil(AgentMediaRef(json: traversalID))
    }

    func testMarkdownBlockImageParsingAndExtractorRejections() {
        let md = """
        Intro line.

        ![Before screenshot](assets/before.png)

        Check inline ![after](file:///tmp/after.webp "after") and remote ![remote](https://example.com/r.png) plus ![vec](icon.svg).
        """
        let blocks = MarkdownBlock.split(md)
        XCTAssertEqual(
            blocks,
            [
                .prose("Intro line."),
                .image(alt: "Before screenshot", source: "assets/before.png"),
                .prose("Check inline"),
                .image(alt: "after", source: "file:///tmp/after.webp"),
                .prose("and remote ![remote](https://example.com/r.png) plus ![vec](icon.svg)."),
            ]
        )

        let extracted = ImageReferenceExtractor.extract(
            from: """
            [Image: /tmp/screenshot.heic]
            https://example.com/remote.jpg
            /tmp/icon.svg
            ./local/photo.jpeg
            """
        )
        XCTAssertEqual(extracted.map(\.source), ["/tmp/screenshot.heic", "./local/photo.jpeg"])
    }

    func testPaneModePolicyRespectsAgentDefaultView() {
        var policy = PaneModePolicy()
        let modes: [PaneViewMode] = [.chat, .diff, .todo, .terminal]

        XCTAssertEqual(
            policy.resolve(
                hasAgent: true,
                paneID: 1,
                isRegular: false,
                availableModes: modes,
                supportsAgentStream: true,
                streamSupported: true,
                defaultAgentView: .chat
            ),
            .chat
        )
        XCTAssertEqual(
            policy.resolve(
                hasAgent: true,
                paneID: 1,
                isRegular: false,
                availableModes: modes,
                supportsAgentStream: true,
                streamSupported: true,
                defaultAgentView: .terminal
            ),
            .terminal
        )

        policy.select(.chat, for: 1, availableModes: modes)
        XCTAssertEqual(
            policy.resolve(
                hasAgent: true,
                paneID: 1,
                isRegular: false,
                availableModes: modes,
                supportsAgentStream: true,
                streamSupported: true,
                defaultAgentView: .terminal
            ),
            .chat
        )

        // Regular width (iPad) always keeps terminal primary pane even when chat mode exists.
        XCTAssertEqual(
            PaneViewMode.defaultMode(
                hasAgent: true,
                isRegular: true,
                supportsAgentStream: true,
                streamSupported: true,
                defaultAgentView: .chat
            ),
            .terminal
        )
    }

    func testTurnSummariesComputeStepsDurationAndEditedFiles() {
        let items: [AgentItem] = [
            AgentItem(seq: 1, timestampMs: 1_000, kind: .user(text: "Update UI")),
            AgentItem(seq: 2, timestampMs: 2_000, kind: .toolCall(callId: "c1", name: "edit_file", summary: "/repo/Sources/App.swift", detail: nil, isDiff: true)),
            AgentItem(seq: 3, timestampMs: 4_000, kind: .toolResult(callId: "c1", name: nil, output: "ok", isError: false, truncated: false)),
            AgentItem(seq: 4, timestampMs: 9_000, kind: .assistant(text: "Updated App.swift.")),
        ]
        let timeline = AgentTimelineEntry.build(from: items)
        let display = AgentChatDisplayItem.group(from: timeline)
        let summaries = AgentChatDisplayItem.turnSummaries(in: display, gitRoot: "/repo")
        let summary = summaries["a-4"]
        XCTAssertEqual(summary?.stepCount, 1)
        XCTAssertEqual(summary?.editedFiles, ["Sources/App.swift"])
        XCTAssertEqual(summary?.elapsedSeconds, 8.0)
        XCTAssertEqual(summary?.formattedLabel, "1 step · 8s · 1 file")
    }

    func testMediaLoaderMagicBytesDiskIsolationAndLRU() async throws {
        let tempRoot = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-media-test-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tempRoot) }

        let pngData = try makeTestPNGData(width: 16, height: 16)
        XCTAssertEqual(AgentMediaLoader.sniffRasterMimeType(pngData), "image/png")
        XCTAssertNil(AgentMediaLoader.sniffRasterMimeType(Data("<svg xmlns=\"http://www.w3.org/2000/svg\"/>".utf8)))
        XCTAssertEqual(
            AgentMediaLoader.sniffRasterMimeType(Data([0x52, 0x49, 0x46, 0x46, 0, 0, 0, 0, 0x57, 0x45, 0x42, 0x50])),
            "image/webp"
        )
        XCTAssertEqual(
            AgentMediaLoader.sniffRasterMimeType(Data([0, 0, 0, 24, 0x66, 0x74, 0x79, 0x70, 0x68, 0x65, 0x69, 0x63])),
            "image/heic"
        )

        // Bounded disk cache small enough to force eviction between two entries.
        let loader = AgentMediaLoader(
            cacheRoot: tempRoot,
            memoryLimitBytes: 1024,
            diskLimitBytes: pngData.count
        )

        let media1 = AgentMediaRef.inline(
            id: "1111222233334444",
            mime: "image/png",
            width: 16,
            height: 16,
            byteLen: UInt64(pngData.count),
            alt: "one"
        )
        let scope1 = AgentMediaLoader.Scope(hostId: "host-a", daemonIdOrEpoch: "d1", paneId: 1, media: media1)

        let fetchCount = OSAllocatedUnfairLock<Int>(initialState: 0)
        let thumb = try await loader.loadThumbnail(scope: scope1, maxPixelSize: 64) { _, _ in
            fetchCount.withLock { $0 += 1 }
            return ("image/png", pngData)
        }
        XCTAssertEqual(thumb.pixelWidth, 16)
        XCTAssertEqual(thumb.pixelHeight, 16)
        XCTAssertEqual(fetchCount.withLock { $0 }, 1)

        // Second load hits in-memory thumbnail cache.
        _ = try await loader.loadThumbnail(scope: scope1, maxPixelSize: 64) { _, _ in
            fetchCount.withLock { $0 += 1 }
            return ("image/png", pngData)
        }
        XCTAssertEqual(fetchCount.withLock { $0 }, 1)

        // Verify directory 0o700 and file 0o600 permissions + backup exclusion.
        let original = try await loader.loadOriginalData(scope: scope1) { _, _ in
            XCTFail("Expected disk cache hit")
            return ("image/png", pngData)
        }
        let diskURL = try XCTUnwrap(original.diskURL)
        let fileAttrs = try FileManager.default.attributesOfItem(atPath: diskURL.path)
        let fileMode = (fileAttrs[.posixPermissions] as? NSNumber)?.intValue ?? 0
        XCTAssertEqual(fileMode & 0o777, 0o600)
        let dirAttrs = try FileManager.default.attributesOfItem(atPath: tempRoot.path)
        let dirMode = (dirAttrs[.posixPermissions] as? NSNumber)?.intValue ?? 0
        XCTAssertEqual(dirMode & 0o777, 0o700)
        let resVals = try diskURL.resourceValues(forKeys: [.isExcludedFromBackupKey])
        XCTAssertEqual(resVals.isExcludedFromBackup, true)

        // Loading a second image under host-b triggers LRU eviction (diskLimitBytes == pngData.count).
        let media2 = AgentMediaRef.inline(
            id: "5555666677778888",
            mime: "image/png",
            width: 16,
            height: 16,
            byteLen: UInt64(pngData.count),
            alt: "two"
        )
        let scope2 = AgentMediaLoader.Scope(hostId: "host-b", daemonIdOrEpoch: "d2", paneId: 2, media: media2)
        _ = try await loader.loadThumbnail(scope: scope2, maxPixelSize: 64) { _, _ in
            ("image/png", pngData)
        }
        XCTAssertLessThanOrEqual(loader.diskCacheBytes, Int64(pngData.count))

        // Host purge clears host-b files cleanly.
        loader.purgeHost("host-b")
        XCTAssertEqual(loader.diskCacheBytes, 0)
    }

    func testMediaLoaderRejectsSpoofedSVGPayload() async {
        let tempRoot = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-media-svg-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tempRoot) }
        let loader = AgentMediaLoader(cacheRoot: tempRoot)
        let media = AgentMediaRef.inline(
            id: "deadbeef00001111",
            mime: "image/png",
            width: nil,
            height: nil,
            byteLen: 16,
            alt: nil
        )
        let scope = AgentMediaLoader.Scope(hostId: "host-a", daemonIdOrEpoch: "d1", paneId: 1, media: media)
        do {
            _ = try await loader.loadOriginalData(scope: scope) { _, _ in
                ("image/png", Data("<svg></svg>".utf8))
            }
            XCTFail("Expected SVG magic bytes to be rejected")
        } catch let err as AgentMediaError {
            XCTAssertEqual(err, .invalidMagicBytes)
        } catch {
            XCTFail("Unexpected error: \(error)")
        }
    }

    func testAgentMediaRefVersionKeyIsDeterministicAndSensitiveToMetadata() {
        let a = AgentMediaRef.path(id: "id-1", path: "/tmp/out/plot.png", cwd: "/repo", mime: "image/png", alt: "plot")
        let b = AgentMediaRef.path(id: "id-1", path: "/tmp/out/plot.png", cwd: "/repo", mime: "image/png", alt: "different-alt")
        XCTAssertEqual(a.versionKey, b.versionKey)
        XCTAssertEqual(
            a.versionKey,
            "path:id-1:image/png:\(AgentMediaRef.deterministicDigest("/repo\n/tmp/out/plot.png"))"
        )

        let diffPath = AgentMediaRef.path(id: "id-1", path: "/tmp/out/other.png", cwd: "/repo", mime: "image/png", alt: nil)
        let diffCwd = AgentMediaRef.path(id: "id-1", path: "/tmp/out/plot.png", cwd: "/other-repo", mime: "image/png", alt: nil)
        XCTAssertNotEqual(a.versionKey, diffPath.versionKey)
        XCTAssertNotEqual(a.versionKey, diffCwd.versionKey)
    }

    func testMediaLoaderCancellingOneWaiterDoesNotAbortSharedFetch() async throws {
        let tempRoot = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-media-waiters-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tempRoot) }
        let loader = AgentMediaLoader(cacheRoot: tempRoot)

        let pngData = try makeTestPNGData(width: 8, height: 8)

        let media = AgentMediaRef.inline(
            id: "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
            mime: "image/png",
            width: 8,
            height: 8,
            byteLen: UInt64(pngData.count),
            alt: nil
        )
        let scope = AgentMediaLoader.Scope(hostId: "host-a", daemonIdOrEpoch: "d1", paneId: 7, media: media)

        actor Gate {
            private var waiters: [CheckedContinuation<Void, Never>] = []
            private var released = false
            private(set) var fetchCalls = 0

            func awaitRelease() async {
                fetchCalls += 1
                guard !released else { return }
                await withCheckedContinuation { waiters.append($0) }
            }

            func release() {
                released = true
                let pending = waiters
                waiters.removeAll()
                for waiter in pending { waiter.resume() }
            }
        }

        let gate = Gate()
        let fetcher: AgentMediaLoader.FetchHandler = { _, _ in
            await gate.awaitRelease()
            try Task.checkCancellation()
            return ("image/png", pngData)
        }

        let waiter1 = Task {
            try await loader.loadOriginalData(scope: scope, fetcher: fetcher)
        }
        let waiter2 = Task {
            try await loader.loadOriginalData(scope: scope, fetcher: fetcher)
        }

        // Starting the fetch only proves that one reader has joined it.
        let deadline = ContinuousClock.now + .seconds(5)
        while loader.inFlightWaiterCount < 2 && ContinuousClock.now < deadline {
            try? await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertEqual(loader.inFlightWaiterCount, 2)
        waiter1.cancel()
        await gate.release()
        do {
            _ = try await waiter1.value
            XCTFail("Cancelled waiter1 should throw CancellationError")
        } catch is CancellationError {
            // Expected
        }

        let loaded = try await waiter2.value
        XCTAssertEqual(loaded.data, pngData)
        let calls = await gate.fetchCalls
        XCTAssertEqual(calls, 1)
    }

    func testMediaLoaderDeliversInMemoryImageWhenDiskCacheWriteFails() async throws {
        // Place a regular file at `cacheRoot` so creating a cache directory/file inside it fails.
        let blockingFile = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-media-blocked-\(UUID().uuidString)")
        try Data("not-a-directory".utf8).write(to: blockingFile)
        defer { try? FileManager.default.removeItem(at: blockingFile) }

        let loader = AgentMediaLoader(cacheRoot: blockingFile)
        let pngData = try makeTestPNGData(width: 10, height: 10)
        let media = AgentMediaRef.inline(
            id: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
            mime: "image/png",
            width: 10,
            height: 10,
            byteLen: UInt64(pngData.count),
            alt: nil
        )
        let scope = AgentMediaLoader.Scope(hostId: "host-a", daemonIdOrEpoch: "d1", paneId: 3, media: media)
        let loaded = try await loader.loadOriginalData(scope: scope) { _, _ in
            ("image/png", pngData)
        }
        XCTAssertEqual(loaded.data, pngData)
        XCTAssertEqual(loaded.mimeType, "image/png")
        XCTAssertNil(loaded.diskURL, "Disk write error must not prevent delivering validated in-memory payload")
    }

    @MainActor
    func testFirstRowReplacementExcludesCappedAppendsAndHistoryPages() {
        let stream = PaneAgentStream(maxItems: 3)
        func tool(_ seq: UInt64) -> AgentItem {
            AgentItem(seq: seq, kind: .toolCall(callId: "t-\(seq)", name: "Bash", summary: "pwd", detail: nil, isDiff: false))
        }
        func delta(_ items: [AgentItem], reset: Bool = false) {
            stream.applyDelta(AgentStreamDelta(
                pane: 1, supported: true, agentKind: "codex", sessionId: "s", reset: reset,
                items: items, hasMore: false, totalItems: items.last?.seq ?? 0
            ))
        }
        func snapshot(_ items: [AgentItem], prepend: Bool = false) {
            stream.applySnapshot(AgentStreamSnapshot(
                pane: 1, supported: true, agentKind: "codex", sessionId: "s",
                items: items, hasMore: false, totalItems: items.last?.seq ?? 0
            ), prepend: prepend)
        }

        snapshot([AgentItem(seq: 1, kind: .assistant(text: "Earlier")), tool(2), tool(3)])
        XCTAssertEqual(stream.displayItems.count, 2)
        XCTAssertEqual(stream.firstRowReplacementGeneration, 0)
        for seq in UInt64(4)...6 {
            let first = stream.displayItems.first?.id
            delta([tool(seq)])
            XCTAssertEqual(stream.displayItems.count, 1)
            XCTAssertNotEqual(stream.displayItems.first?.id, first)
            XCTAssertEqual(stream.firstRowReplacementGeneration, 0)
        }

        snapshot([tool(10)])
        XCTAssertEqual(stream.firstRowReplacementGeneration, 1)
        snapshot([tool(10), tool(11)])
        XCTAssertEqual(stream.firstRowReplacementGeneration, 1)
        snapshot([tool(9)], prepend: true)
        XCTAssertEqual(stream.firstRowReplacementGeneration, 1)
        delta([tool(20)], reset: true)
        XCTAssertEqual(stream.firstRowReplacementGeneration, 2)
        delta([tool(20)], reset: true)
        XCTAssertEqual(stream.firstRowReplacementGeneration, 2)

        let firstBeforeBurst = stream.displayItems.first?.id
        let rebuildBeforeBurst = stream.displayItemsRebuildGeneration
        delta([tool(21), tool(22), tool(23)])
        XCTAssertNotEqual(stream.displayItems.first?.id, firstBeforeBurst)
        XCTAssertEqual(stream.displayItemsRebuildGeneration, rebuildBeforeBurst + 1)
        XCTAssertEqual(stream.firstRowReplacementGeneration, 2)

        // Transcript sources can restart sequence numbers. Even if the ID is
        // unchanged, different content may have a completely different height.
        delta([AgentItem(seq: 1, kind: .assistant(text: "Long reply"))], reset: true)
        let reusedID = stream.displayItems.first?.id
        XCTAssertEqual(stream.firstRowReplacementGeneration, 3)
        delta([AgentItem(seq: 1, kind: .assistant(text: "Short"))], reset: true)
        XCTAssertEqual(stream.displayItems.first?.id, reusedID)
        XCTAssertEqual(stream.firstRowReplacementGeneration, 4)
        snapshot([AgentItem(seq: 1, kind: .assistant(text: "Rewritten"))])
        XCTAssertEqual(stream.displayItems.first?.id, reusedID)
        XCTAssertEqual(stream.firstRowReplacementGeneration, 5)
    }

    @MainActor
    func testApplySnapshotPreservesHigherSeqLiveDeltasWhileDetectingTrueTruncation() {
        // 1. Live deltas arriving before the initial snapshot must be preserved when the lagging
        //    snapshot has a smaller totalItems than the live delta's seq.
        let stream = PaneAgentStream()
        stream.applyDelta(AgentStreamDelta(
            pane: 1,
            supported: true,
            agentKind: "codex",
            sessionId: "sess-1",
            reset: false,
            items: [
                AgentItem(seq: 10, kind: .assistant(text: "ten")),
                AgentItem(seq: 11, kind: .assistant(text: "eleven")),
                AgentItem(seq: 12, kind: .assistant(text: "twelve")),
            ],
            hasMore: false,
            totalItems: 12
        ))

        let initialOutcome = stream.applySnapshot(
            AgentStreamSnapshot(
                pane: 1,
                supported: true,
                agentKind: "codex",
                sessionId: "sess-1",
                items: (UInt64(1)...8).map { AgentItem(seq: $0, kind: .user(text: "item-\($0)")) },
                hasMore: false,
                totalItems: 8
            ),
            prepend: false
        )
        XCTAssertEqual(initialOutcome, .applied(didReset: false))
        XCTAssertEqual(stream.items.map(\.seq), [1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 12])
        XCTAssertEqual(stream.totalItems, 12)

        // 2. A lagging resync snapshot at or above the prior snapshot baseline (8) still preserves
        //    trailing higher-seq live deltas (10...12).
        let resyncOutcome = stream.applySnapshot(
            AgentStreamSnapshot(
                pane: 1,
                supported: true,
                agentKind: "codex",
                sessionId: "sess-1",
                items: (UInt64(1)...8).map { AgentItem(seq: $0, kind: .user(text: "item-\($0)")) },
                hasMore: false,
                totalItems: 8
            ),
            prepend: false
        )
        XCTAssertEqual(resyncOutcome, .applied(didReset: false))
        XCTAssertEqual(stream.items.map(\.seq), [1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 12])

        // 3. A true same-session truncation below the established snapshot baseline (totalItems 4 < 8)
        //    must still report didReset = true and replace stale cached items.
        let truncatedOutcome = stream.applySnapshot(
            AgentStreamSnapshot(
                pane: 1,
                supported: true,
                agentKind: "codex",
                sessionId: "sess-1",
                items: (UInt64(1)...4).map { AgentItem(seq: $0, kind: .user(text: "item-\($0)")) },
                hasMore: false,
                totalItems: 4
            ),
            prepend: false
        )
        XCTAssertEqual(truncatedOutcome, .applied(didReset: true))
        XCTAssertEqual(stream.items.map(\.seq), [1, 2, 3, 4])
        XCTAssertEqual(stream.totalItems, 4)

        // 4. Respects maxItems cap when merging lagging snapshot + higher-seq live delta.
        let capped = PaneAgentStream(maxItems: 5)
        capped.applyDelta(AgentStreamDelta(
            pane: 2,
            supported: true,
            agentKind: "claude",
            sessionId: "s-cap",
            reset: false,
            items: [AgentItem(seq: 11, kind: .assistant(text: "live-11"))],
            hasMore: false,
            totalItems: 11
        ))
        let cappedOutcome = capped.applySnapshot(
            AgentStreamSnapshot(
                pane: 2,
                supported: true,
                agentKind: "claude",
                sessionId: "s-cap",
                items: (UInt64(1)...10).map { AgentItem(seq: $0, kind: .user(text: "u-\($0)")) },
                hasMore: false,
                totalItems: 10
            ),
            prepend: false
        )
        XCTAssertEqual(cappedOutcome, .applied(didReset: false))
        XCTAssertEqual(capped.items.map(\.seq), [7, 8, 9, 10, 11])
        XCTAssertTrue(capped.hasMore)
    }
}
