import AppKit
import XCTest
@testable import Thurm

final class DiagnosticsTests: XCTestCase {
    // MARK: - P0: Never Probe localHost

    @MainActor
    func testHostsToProbeNeverIncludesLocalHost() {
        let candidates = [localHost, "devbox", "gpu-node", "offline-host"]
        let probed = DiagnosticsWindowController.hostsToProbe(
            connectedRemotes: candidates,
            isConnected: { $0 != "offline-host" }
        )
        XCTAssertFalse(probed.contains(localHost))
        XCTAssertEqual(probed, ["devbox", "gpu-node"])
    }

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
        XCTAssertEqual(ring.droppedCount, 0)
        XCTAssertEqual(ring.totalAppended, 0)
        XCTAssertEqual(ring.elements, [])

        var zero = RingBuffer<Int>(capacity: 0)
        zero.append(1)
        XCTAssertEqual(zero.count, 0)
        XCTAssertEqual(zero.droppedCount, 1)
        XCTAssertEqual(zero.elements, [])
    }

    func testCollectorEnforcesBoundsAndStringTruncation() {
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

        let longHost = String(repeating: "h", count: 300)
        let longKind = String(repeating: "k", count: 200)
        let longSummary = String(repeating: "s", count: 600)
        defaultCollector.recordEvent(direction: .request, host: longHost, kind: longKind, summary: longSummary)

        let manySyncHosts = (0..<80).map { i in
            HostSyncState(
                host: i == 0 ? localHost : "sync-\(i)",
                isLocal: i == 0,
                connectionState: .connected,
                transport: .ssh,
                phaseLabel: "connected",
                protocolVersion: "12",
                buildId: nil,
                capabilitiesCount: 1,
                paneCount: 1,
                layoutRevision: nil,
                lastSyncAt: nil
            )
        }
        defaultCollector.updateSyncStatus(SyncStatusSnapshot(
            updatedAt: Date(),
            hosts: manySyncHosts,
            tailscaleState: "Serving",
            tailscaleHTTPS: "ready",
            tailscaleDetail: String(repeating: "d", count: 1000),
            pushRelayConfigured: false,
            pendingPushRevokesCount: 0,
            pairedDevicesCount: nil,
            activeForwardsCount: 0,
            handoffsCount: 0
        ))

        let snap = defaultCollector.snapshot()
        XCTAssertEqual(snap.events.count, 512)
        XCTAssertEqual(snap.events.last?.host.unicodeScalars.count, DiagnosticsCollector.maxHostScalars)
        XCTAssertEqual(snap.events.last?.kind.unicodeScalars.count, DiagnosticsCollector.maxKindScalars)
        XCTAssertEqual(snap.events.last?.summary.unicodeScalars.count, DiagnosticsCollector.maxSummaryScalars)
        XCTAssertEqual(snap.totalEventsRecorded, 701)

        XCTAssertEqual(snap.gpuSamples.count, 240)
        XCTAssertEqual(snap.gpuSamples.first?.allocatedBytes, 110)
        XCTAssertEqual(snap.gpuSamples.last?.allocatedBytes, 349)

        XCTAssertEqual(snap.networkTimelines.count, 64)
        XCTAssertTrue(snap.networkTimelines.contains(where: { $0.host == localHost }))
        XCTAssertEqual(snap.networkTimelines.first(where: { $0.host == localHost })?.samples.count, 240)

        XCTAssertEqual(snap.syncStatus.hosts.count, 64)
        XCTAssertEqual(snap.syncStatus.hosts.first?.host, localHost)
        XCTAssertEqual(snap.syncStatus.tailscaleDetail?.unicodeScalars.count, DiagnosticsCollector.maxTailscaleDetailScalars)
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
                            isError: iter % 17 == 0
                        )
                        collector.recordGPUSample(frameTimeMs: nil, fps: 120.0, allocatedBytes: 1024)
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

    func testSanitizeRedactsDomainsAndNormalizedPrivateHostnames() {
        let input = "Connecting to my_dev_box.tail9abc.ts.net, studio.local, gpu-01.corp.internal, secret-box, db, pi, and myhost"
        let out = DebugInfoFormatter.sanitize(
            input,
            privateHostnames: ["secret-box", "db", "pi", "alice@myhost.local:2222"]
        )

        for leaked in ["my_dev_box", "tail9abc.ts.net", "studio.local", "gpu-01.corp.internal", "secret-box", "myhost"] {
            XCTAssertFalse(out.contains(leaked), "Leaked '\(leaked)' in: \(out)")
        }
        XCTAssertEqual(
            out,
            "Connecting to <redacted-host>, <redacted-host>, <redacted-host>, <redacted-host>, <redacted-host>, <redacted-host>, and <redacted-host>"
        )
    }

    func testSanitizeRedactsEdgeCaseIPv4AndIPv6WhilePreservingLoopbackAndVersions() {
        let input = """
        Thurm 0.12.1+830 on macOS 15.4.1 at 12:34:56
        Failed to reach 100.64.12.34. Also 192.168.001.005 and 10.0.0.5, loop4=127.0.0.1
        fd7a:115c:a1e0::42: connection refused
        [peer=fd7a:115c:a1e0::42]
        failed:fd7a:115c:a1e0:ab12:4843:cd96:6258:b240
        mapped=::ffff:192.168.1.5 zone=[fe80::1%en0]:8080 loop6=::1 bracket=[::1]
        """
        let out = DebugInfoFormatter.sanitize(input)

        XCTAssertTrue(out.contains("0.12.1+830"))
        XCTAssertTrue(out.contains("15.4.1"))
        XCTAssertTrue(out.contains("12:34:56"))
        XCTAssertTrue(out.contains("Failed to reach <redacted-ip>."))
        XCTAssertTrue(out.contains("loop4=127.0.0.1"))
        XCTAssertTrue(out.contains("loop6=::1"))
        XCTAssertTrue(out.contains("bracket=[::1]"))
        XCTAssertTrue(out.contains("<redacted-ip>: connection refused"))
        XCTAssertTrue(out.contains("[peer=<redacted-ip>]"))
        XCTAssertTrue(out.contains("failed:<redacted-ip>"))
        XCTAssertTrue(out.contains("zone=[<redacted-ip>]:8080"))

        for leaked in [
            "100.64.12.34", "192.168.001.005", "10.0.0.5",
            "fd7a:115c:a1e0::42", "fd7a:115c:a1e0:ab12:4843:cd96:6258:b240",
            "192.168.1.5", "fe80::1",
        ] {
            XCTAssertFalse(out.contains(leaked), "Leaked IP '\(leaked)' in:\n\(out)")
        }
    }

    func testSanitizeRedactsAuthCookiesEmailsFragmentsPGPAndTailscaleKeys() {
        let pgp = """
        -----BEGIN PGP PRIVATE KEY BLOCK-----
        Version: GnuPG v2

        lQOYBFSecretPGPKeyPayloadLineOne1234567890
        lQOYBFSecretPGPKeyPayloadLineTwo0987654321
        =AbCd
        -----END PGP PRIVATE KEY BLOCK-----
        """
        let truncatedMultilinePem = """
        -----BEGIN RSA PRIVATE KEY-----
        Proc-Type: 4,ENCRYPTED
        DEK-Info: AES-128-CBC,DEADBEEF00112233445566778899AABB
        MIIEowIBAAKCAQEASecretBase64LineOne1234567890
        MIIEowIBAAKCAQEASecretBase64LineTwo0987654321
        after_key_safe_status=ok
        """
        let input = """
        path=`/Users/alice` and /home/bob/.ssh/id_ed25519
        Authorization: Basic dXNlcjpwYXNz
        Proxy-Authorization: Bearer proxy_tok_123
        Cookie: session_id=cookie_secret_999; theme=dark
        Set-Cookie: sid=set_cookie_secret_888; Path=/; HttpOnly
        {"Authorization":"Bearer json_auth_1","Proxy-Authorization":"Basic json_proxy_2","X-API-Key":"json_xapi_3","auth_key":"json_ak_4"}
        tskey-auth-kAbCdEf12345-67890XYZ
        fragment=https://example.org/cb#token=frag_tok_1&secret=frag_sec_2
        email=alice+thurm@company.com
        ssh=bob:pw123@prod-host loopssh=bob:pw123@127.0.0.1:22
        \(pgp)
        \(truncatedMultilinePem)
        """
        let out = DebugInfoFormatter.sanitize(input, privateHostnames: ["prod-host"])

        let forbidden = [
            "/Users/alice",
            "/home/bob",
            "dXNlcjpwYXNz",
            "proxy_tok_123",
            "cookie_secret_999",
            "set_cookie_secret_888",
            "json_auth_1",
            "json_proxy_2",
            "json_xapi_3",
            "json_ak_4",
            "tskey-auth-kAbCdEf12345-67890XYZ",
            "frag_tok_1",
            "frag_sec_2",
            "alice+thurm",
            "company.com",
            "bob:pw123",
            "prod-host",
            "SecretPGPKeyPayloadLineOne",
            "SecretPGPKeyPayloadLineTwo",
            "DEADBEEF00112233445566778899AABB",
            "SecretBase64LineOne",
            "SecretBase64LineTwo",
        ]
        for secret in forbidden {
            XCTAssertFalse(out.contains(secret), "Leaked secret '\(secret)' in:\n\(out)")
        }

        XCTAssertTrue(out.contains("path=`~`"))
        XCTAssertTrue(out.contains("~/"))
        XCTAssertTrue(out.contains("after_key_safe_status=ok"))
        XCTAssertTrue(out.contains("loopssh=<redacted>@127.0.0.1:22"))
        XCTAssertTrue(out.contains("email=<redacted>@<redacted-host>"))
    }

    func testFormatAutomaticallyPropagatesHostAliasKeysAndExporterIsolation() {
        let collector = DiagnosticsCollector()
        collector.recordEvent(
            direction: .response,
            host: "unlisted-private-box",
            kind: "ListPanes",
            durationMs: 42.3,
            isError: true,
            summary: "failed reaching unlisted-private-box at /Users/alice/.local/run/sock"
        )
        collector.recordNetworkSample(
            host: "unlisted-private-box",
            transport: .tailnet,
            state: .reconnecting,
            rttMs: 42.3,
            isError: true,
            incrementReconnect: true
        )
        collector.recordGPUSample(frameTimeMs: nil, fps: 120.0, allocatedBytes: 16 * 1024 * 1024)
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
                    host: "unlisted-private-box",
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

        // Deliberately pass privateHostnames: [] to verify format() propagates hostAlias keys automatically.
        let report = DebugInfoFormatter.format(
            snapshot: collector.snapshot(),
            appVersion: "0.12.1",
            buildId: "0.12.1+830",
            osVersion: "Version 15.4",
            cpuArch: "arm64",
            screenSummary: "1 (2.0x)",
            activeWindowCount: 1,
            activePaneCount: 3,
            privateHostnames: []
        )

        XCTAssertTrue(report.contains("## Thurm Diagnostics"))
        XCTAssertTrue(report.contains("Apple M3 Max"))
        XCTAssertTrue(report.contains("remote-1"))
        XCTAssertTrue(report.contains("frame time n/a"))
        XCTAssertFalse(report.contains("unlisted-private-box"))
        XCTAssertFalse(report.contains("/Users/alice"))

        var written: String?
        let exported = MainActor.assumeIsolated {
            DebugInfoExporter.copyDebugInfo(
                collector: collector,
                environmentProvider: {
                    DebugEnvironmentSnapshot(
                        appVersion: "0.12.1",
                        buildId: "0.12.1+830",
                        osVersion: "Version 15.4",
                        cpuArch: "arm64",
                        screenSummary: "1 (2.0x)",
                        activeWindowCount: 1,
                        activePaneCount: 3,
                        privateHostnames: []
                    )
                }
            ) { text in
                written = text
            }
        }
        XCTAssertEqual(written, exported)
        XCTAssertFalse(exported.contains("unlisted-private-box"))
    }

    func testStopWordRemoteHostnameIsRedactedInFreeTextWhileTemplateLabelPreserved() {
        let collector = DiagnosticsCollector()
        collector.recordEvent(
            direction: .response,
            host: "direct",
            kind: "ConnectRemote",
            durationMs: 15.0,
            isError: true,
            summary: "connect to direct failed"
        )
        collector.recordNetworkSample(
            host: "direct",
            transport: .direct,
            state: .reconnecting,
            rttMs: 15.0,
            isError: true
        )
        collector.updateSyncStatus(SyncStatusSnapshot(
            updatedAt: Date(),
            hosts: [
                HostSyncState(
                    host: "direct",
                    isLocal: false,
                    connectionState: .reconnecting,
                    transport: .direct,
                    phaseLabel: "reconnecting",
                    protocolVersion: "12",
                    buildId: "0.12.1+830",
                    capabilitiesCount: 4,
                    paneCount: 1,
                    layoutRevision: 2,
                    lastSyncAt: Date()
                ),
            ],
            tailscaleState: "Off",
            tailscaleHTTPS: "unavailable",
            tailscaleDetail: nil,
            pushRelayConfigured: false,
            pendingPushRevokesCount: 0,
            pairedDevicesCount: nil,
            activeForwardsCount: 0,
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
            activePaneCount: 1,
            privateHostnames: ["direct"]
        )

        XCTAssertTrue(report.contains("reconnecting (Direct)"))
        XCTAssertTrue(report.contains("- `remote-1` (Direct, reconnecting): rtt avg=15.0ms p95=15.0ms max=15.0ms, probes=1, errors=1, reconnects=0"))
        XCTAssertTrue(report.contains("connect to <redacted-host> failed"))
        XCTAssertFalse(report.contains("connect to direct failed"))
    }

    // MARK: - P1: Non-Blocking PendingPushRevokesStore Cache

    func testPendingPushRevokesStoreUpdatesCachedCountWithoutDiskOnRead() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-diag-test-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let file = dir.appendingPathComponent("pending.json")
        let store = PhonePairing.PendingPushRevokesStore(file: file)
        XCTAssertEqual(store.cachedPendingCount, 0)

        try store.insert("iPhone-1", host: localHost)
        try store.insert("iPhone-2", host: "devbox")
        XCTAssertEqual(store.cachedPendingCount, 2)

        store.remove("iPhone-1", host: localHost)
        XCTAssertEqual(store.cachedPendingCount, 1)

        // Delete backing file to prove cachedPendingCount reads from memory, not disk.
        try FileManager.default.removeItem(at: file)
        XCTAssertEqual(store.cachedPendingCount, 1)
    }

    // MARK: - Window Lifecycle & Menu / Command Palette Wiring

    @MainActor
    func testWindowLifecycleStopsTimerOnCloseMiniaturizeHideAndTerminate() {
        _ = NSApplication.shared
        let collector = DiagnosticsCollector()
        let controller = DiagnosticsWindowController(
            collector: collector,
            probePings: false,
            autosaveFrame: false
        )

        XCTAssertFalse(controller.isVisible)
        XCTAssertFalse(controller.hasActiveRefreshTimer)

        controller.show()
        XCTAssertTrue(controller.isVisible)
        XCTAssertTrue(controller.hasActiveRefreshTimer)

        // Miniaturizing stops timer; deminiaturizing restarts it.
        controller.windowWillMiniaturize(Notification(name: NSWindow.willMiniaturizeNotification))
        XCTAssertFalse(controller.hasActiveRefreshTimer)
        controller.windowDidDeminiaturize(Notification(name: NSWindow.didDeminiaturizeNotification))
        XCTAssertTrue(controller.hasActiveRefreshTimer)

        // App hide stops timer; app unhide restarts it while visible.
        controller.handleAppDidHide()
        XCTAssertFalse(controller.hasActiveRefreshTimer)
        controller.handleAppDidUnhide()
        XCTAssertTrue(controller.hasActiveRefreshTimer)

        // App termination stops timer.
        controller.stopTimersForTermination()
        XCTAssertFalse(controller.hasActiveRefreshTimer)

        // Re-show and close via NSWindowDelegate stops timer.
        controller.show()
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
    }
}
