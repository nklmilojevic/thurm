import AppKit
import XCTest
@testable import Thurm

final class DiagnosticsTests: XCTestCase {
    // MARK: - RingBuffer & Collector Bounds

    func testRingBufferBoundsAndChronologicalOrder() {
        var ring = RingBuffer<Int>(capacity: 4)
        XCTAssertTrue(ring.isEmpty)
        XCTAssertNil(ring.last)

        for i in 1...10 {
            ring.append(i)
        }

        XCTAssertEqual(ring.count, 4)
        XCTAssertEqual(ring.totalAppended, 10)
        XCTAssertEqual(ring.droppedCount, 6)
        XCTAssertEqual(ring.elements, [7, 8, 9, 10])
        XCTAssertEqual(ring.last, 10)

        ring.removeAll()
        XCTAssertTrue(ring.isEmpty)
        XCTAssertEqual(ring.elements, [])

        var zero = RingBuffer<Int>(capacity: 0)
        zero.append(1)
        XCTAssertEqual(zero.count, 0)
        XCTAssertEqual(zero.elements, [])
    }

    func testCollectorEnforcesDefaultAndCustomBounds() {
        let defaultCollector = DiagnosticsCollector()
        XCTAssertEqual(defaultCollector.maxEvents, 512)
        XCTAssertEqual(defaultCollector.maxNetworkSamplesPerHost, 240)
        XCTAssertEqual(defaultCollector.maxGPUSamples, 240)
        XCTAssertEqual(defaultCollector.maxHosts, 64)

        for i in 0..<700 {
            defaultCollector.recordEvent(direction: .event, host: localHost, kind: "Ev\(i)")
        }
        for i in 0..<350 {
            defaultCollector.recordNetworkSample(host: localHost, transport: .unix, state: .connected, rttMs: Double(i))
            defaultCollector.recordGPUSample(frameTimeMs: 4.0, fps: 120.0, allocatedBytes: UInt64(i))
        }
        for h in 0..<80 {
            defaultCollector.recordNetworkSample(
                host: "host-\(h)",
                transport: .ssh,
                state: .connected,
                rttMs: 12.0,
                timestamp: Date(timeIntervalSince1970: TimeInterval(1000 + h))
            )
        }

        let snap = defaultCollector.snapshot()
        XCTAssertEqual(snap.events.count, 512)
        XCTAssertEqual(snap.events.first?.kind, "Ev188")
        XCTAssertEqual(snap.events.last?.kind, "Ev699")
        XCTAssertEqual(snap.totalEventsRecorded, 700)

        XCTAssertEqual(snap.gpuSamples.count, 240)
        XCTAssertEqual(snap.gpuSamples.first?.allocatedBytes, 110)
        XCTAssertEqual(snap.gpuSamples.last?.allocatedBytes, 349)

        XCTAssertEqual(snap.networkTimelines.count, 64)
        XCTAssertTrue(snap.networkTimelines.contains(where: { $0.host == localHost }))
        let localTimeline = snap.networkTimelines.first(where: { $0.host == localHost })
        XCTAssertEqual(localTimeline?.samples.count, 240)
    }

    func testConcurrentCollectorWritesStressTest() async {
        let collector = DiagnosticsCollector(maxEvents: 128, maxNetworkSamplesPerHost: 64, maxGPUSamples: 64, maxHosts: 16)

        await withTaskGroup(of: Void.self) { group in
            for worker in 0..<8 {
                group.addTask {
                    for iter in 0..<250 {
                        let host = worker == 0 ? localHost : "worker-\(worker)-\(iter % 5)"
                        collector.recordEvent(
                            direction: iter % 2 == 0 ? .request : .response,
                            host: host,
                            kind: "Ping",
                            durationMs: Double(iter) * 0.1,
                            isError: iter % 17 == 0,
                            summary: "w=\(worker) i=\(iter)"
                        )
                        collector.recordNetworkSample(
                            host: host,
                            transport: worker == 0 ? .unix : .tailnet,
                            state: .connected,
                            rttMs: 1.5 + Double(iter % 10),
                            rxBytesDelta: 32,
                            txBytesDelta: 16
                        )
                        collector.recordGPUSample(frameTimeMs: 3.2, fps: 120.0, allocatedBytes: 1024)
                        if iter % 50 == 0 {
                            _ = collector.snapshot()
                        }
                    }
                }
            }
        }

        let snap = collector.snapshot()
        XCTAssertEqual(snap.events.count, 128)
        XCTAssertEqual(snap.totalEventsRecorded, 2000)
        XCTAssertEqual(snap.gpuSamples.count, 64)
        XCTAssertLessThanOrEqual(snap.networkTimelines.count, 16)
        for tl in snap.networkTimelines {
            XCTAssertLessThanOrEqual(tl.samples.count, 64)
        }
    }

    // MARK: - Privacy / Public-Repo Sanitization

    func testSanitizeRedactsDomainsAndPrivateHostnames() {
        let input = "Connecting to my-mac.tail9abc.ts.net, studio.local, gpu-01.corp.internal, and secret-box"
        let out = DebugInfoFormatter.sanitize(input, privateHostnames: ["secret-box"])

        XCTAssertFalse(out.contains("my-mac.tail9abc.ts.net"))
        XCTAssertFalse(out.contains("studio.local"))
        XCTAssertFalse(out.contains("gpu-01.corp.internal"))
        XCTAssertFalse(out.contains("secret-box"))
        XCTAssertEqual(out, "Connecting to <redacted-host>, <redacted-host>, <redacted-host>, and <redacted-host>")
    }

    func testSanitizeRedactsIPv4AndIPv6WhilePreservingLoopbackAndVersions() {
        let input = """
        Thurm 0.12.1+830 on macOS 15.4.1 at 12:34:56
        peer4=100.64.12.34 lan=192.168.1.50 priv=10.0.0.5 loop4=127.0.0.1
        peer6=fd7a:115c:a1e0::42 doc=2001:db8::1 zone=[fe80::1%en0]:8080 mapped=::ffff:192.168.1.9 loop6=::1 bracket=[::1]
        """
        let out = DebugInfoFormatter.sanitize(input)

        XCTAssertTrue(out.contains("0.12.1+830"))
        XCTAssertTrue(out.contains("15.4.1"))
        XCTAssertTrue(out.contains("12:34:56"))
        XCTAssertTrue(out.contains("loop4=127.0.0.1"))
        XCTAssertTrue(out.contains("loop6=::1"))
        XCTAssertTrue(out.contains("bracket=[::1]"))

        for leaked in ["100.64.12.34", "192.168.1.50", "10.0.0.5", "fd7a:115c:a1e0::42", "2001:db8::1", "fe80::1", "192.168.1.9"] {
            XCTAssertFalse(out.contains(leaked), "Leaked IP \(leaked) in: \(out)")
        }
        XCTAssertTrue(out.contains("zone=[<redacted-ip>]:8080"))
    }

    func testSanitizeRedactsHomePathsAndCredentials() {
        let pem = """
        -----BEGIN OPENSSH PRIVATE KEY-----
        b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
        -----END OPENSSH PRIVATE KEY-----
        """
        let input = """
        config=/Users/alice/.config/thurm/config.toml remote=/home/bob/work/thurm homedir=/Users/alice
        Authorization: Bearer super_secret_bearer_token_123
        X-Thurm-Signature: 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b
        password=hunter2 token=tok_live_999 secret=hmac_xyz key=my_secret_key api_key=ak_live_42
        {"token":"json_tok_1","secret":"json_sec_2","X-Thurm-Signature":"json_sig_3"}
        url=https://alice:s3cr3t@relay.tail123.ts.net/v1/push?token=qtok123&sig=qsig456
        pair=thurm://pair?d=eyJ2IjoxLCJzZWNyZXQiOiJhYmMifQ
        ssh=bob:pw123@prod-host loopssh=bob:pw123@127.0.0.1:22
        \(pem)
        truncated=-----BEGIN RSA PRIVATE KEY----- MIIEowIBAAKCAQEAsecret
        """
        let out = DebugInfoFormatter.sanitize(input, privateHostnames: ["prod-host"])

        let forbidden = [
            "/Users/alice",
            "/home/bob",
            "super_secret_bearer_token_123",
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b",
            "hunter2",
            "tok_live_999",
            "hmac_xyz",
            "my_secret_key",
            "ak_live_42",
            "json_tok_1",
            "json_sec_2",
            "json_sig_3",
            "alice:s3cr3t",
            "relay.tail123.ts.net",
            "qtok123",
            "qsig456",
            "eyJ2IjoxLCJzZWNyZXQiOiJhYmMifQ",
            "bob:pw123",
            "prod-host",
            "b3BlbnNzaC1rZXktdjE",
            "MIIEowIBAAKCAQEAsecret",
        ]
        for secret in forbidden {
            XCTAssertFalse(out.contains(secret), "Leaked secret '\(secret)' in:\n\(out)")
        }

        XCTAssertTrue(out.contains("config=~/.config/thurm/config.toml"))
        XCTAssertTrue(out.contains("remote=~/work/thurm"))
        XCTAssertTrue(out.contains("<redacted-private-key>"))
        XCTAssertTrue(out.contains("loopssh=<redacted>@127.0.0.1:22"))
    }

    func testFormatAndExporterInjectWithoutTouchingSystemPasteboard() {
        let collector = DiagnosticsCollector()
        collector.recordEvent(
            direction: .response,
            host: "secret-workstation.ts.net",
            kind: "ListPanes",
            durationMs: 42.3,
            isError: true,
            summary: "failed connecting to /Users/alice/.local/run/sock with token=abc123"
        )
        collector.recordNetworkSample(
            host: "secret-workstation.ts.net",
            transport: .tailnet,
            state: .reconnecting,
            rttMs: 42.3,
            rxBytesDelta: 128,
            txBytesDelta: 64,
            incrementReconnect: true
        )
        collector.recordGPUSample(frameTimeMs: 4.1, fps: 120.0, allocatedBytes: 16 * 1024 * 1024)
        collector.updateGPUDeviceInfo(GPUDeviceInfo(
            deviceName: "Apple M3 Max",
            hasUnifiedMemory: true,
            recommendedMaxWorkingSetBytes: 32 * 1024 * 1024 * 1024,
            currentAllocatedBytes: 128 * 1024 * 1024,
            grayAtlasDescription: "1024×1024 (epoch 1)",
            colorAtlasDescription: nil,
            isPulsePipelineCompiled: true,
            commitCount: 420
        ))
        collector.updateSyncStatus(SyncStatusSnapshot(
            updatedAt: Date(),
            hosts: [
                HostSyncState(
                    host: "secret-workstation.ts.net",
                    isLocal: false,
                    connectionState: .reconnecting,
                    transport: .tailnet,
                    phaseLabel: "reconnecting",
                    protocolVersion: "12",
                    buildId: "0.12.1+830",
                    capabilitiesCount: 5,
                    paneCount: 3,
                    layoutRevision: 9,
                    lastSyncAt: Date()
                ),
            ],
            tailscaleState: "Serving",
            tailscaleHTTPS: "ready",
            tailscaleDetail: "Only alice@example.ts.net may connect.",
            pushRelayConfigured: true,
            pendingPushRevokesCount: 1,
            pairedDevicesCount: 1,
            activeForwardsCount: 2,
            handoffsCount: 0
        ))

        let report = DebugInfoFormatter.format(
            snapshot: collector.snapshot(),
            appVersion: "0.12.1",
            buildId: "0.12.1+830",
            osVersion: "Version 15.4",
            cpuArch: "arm64",
            screenSummary: "1 (2.0x)",
            activeWindowCount: 1,
            activePaneCount: 3,
            privateHostnames: ["secret-workstation.ts.net"]
        )

        XCTAssertTrue(report.contains("## Thurm Diagnostics"))
        XCTAssertTrue(report.contains("Apple M3 Max"))
        XCTAssertTrue(report.contains("remote-1"))
        XCTAssertFalse(report.contains("secret-workstation"))
        XCTAssertFalse(report.contains("/Users/alice"))
        XCTAssertFalse(report.contains("abc123"))

        var written: String?
        let exported = MainActor.assumeIsolated {
            DebugInfoExporter.copyDebugInfo(collector: collector) { text in
                written = text
            }
        }
        XCTAssertEqual(written, exported)
        XCTAssertTrue(exported.contains("## Thurm Diagnostics"))
    }

    // MARK: - Window Lifecycle & Menu / Command Palette Wiring

    @MainActor
    func testWindowLifecycleStopsTimerOnClose() {
        _ = NSApplication.shared
        let collector = DiagnosticsCollector()
        let controller = DiagnosticsWindowController(collector: collector, probePings: false)

        XCTAssertFalse(controller.isVisible)
        XCTAssertFalse(controller.hasActiveRefreshTimer)

        controller.show()
        XCTAssertTrue(controller.isVisible)
        XCTAssertTrue(controller.hasActiveRefreshTimer)

        controller.close()
        XCTAssertFalse(controller.isVisible)
        XCTAssertFalse(controller.hasActiveRefreshTimer)
    }

    @MainActor
    func testMainMenuAndCommandPaletteExposeDiagnosticsEntries() {
        _ = NSApplication.shared
        let previousDelegate = NSApp.delegate
        let delegate = AppDelegate()
        NSApp.delegate = delegate
        defer { NSApp.delegate = previousDelegate }

        let main = MainMenu.build()
        let paletteItems = CommandPalette.menuCommands(main)

        let diagMatches = CommandPalette.filterItems(paletteItems, query: "Open Diagnostics")
        XCTAssertTrue(diagMatches.contains(where: { $0.title == "Diagnostics…" }))

        let copyMatches = CommandPalette.filterItems(paletteItems, query: "Copy Debug Info")
        XCTAssertTrue(copyMatches.contains(where: { $0.title == "Copy Debug Info" }))

        let standalone = CommandPalette.diagnosticsItems()
        XCTAssertEqual(standalone.map(\.title), ["Open Diagnostics", "Copy Debug Info"])
    }
}
