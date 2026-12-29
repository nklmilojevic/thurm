import Foundation
import XCTest
@testable import Thurm

@MainActor
final class LifecycleAndSafetyTests: XCTestCase {
    func testPerformConnectAndHelloDisconnectsWhenHelloReturnsNilOrFallbackFails() {
        // 1. Primary Hello returns nil -> must disconnect and return false.
        var disconnects = 0
        var connected = 0
        let okNil = SessionManager.performConnectAndHello(
            buildId: "app-build",
            protocolVersion: 1,
            connect: { true },
            lastError: { nil },
            sendHello: { _ in nil },
            disconnect: { disconnects += 1 },
            upgradeInPlace: { XCTFail("must not upgrade on nil response"); return false },
            helloRefused: { _ in XCTFail("must not call helloRefused on nil"); return false },
            setLocalDaemonBuild: { _ in },
            onConnected: { connected += 1 }
        )
        XCTAssertFalse(okNil)
        XCTAssertEqual(disconnects, 1)
        XCTAssertEqual(connected, 0)

        // 2. Build mismatch -> upgrade fails -> reconnects -> fallback Hello returns nil -> must disconnect!
        disconnects = 0
        connected = 0
        var helloCall = 0
        var connects = 0
        let okFallbackNil = SessionManager.performConnectAndHello(
            buildId: "new-build",
            protocolVersion: 1,
            connect: { connects += 1; return true },
            lastError: { nil },
            sendHello: { _ in
                helloCall += 1
                return helloCall == 1 ? ["Hello": ["build": "old-build"]] : nil
            },
            disconnect: { disconnects += 1 },
            upgradeInPlace: { false },
            helloRefused: { _ in false },
            setLocalDaemonBuild: { _ in },
            onConnected: { connected += 1 }
        )
        XCTAssertFalse(okFallbackNil)
        XCTAssertEqual(connects, 2)
        XCTAssertEqual(disconnects, 2)
        XCTAssertEqual(connected, 0)

        // 3. Build mismatch -> upgrade fails -> fallback Hello returns error -> disconnect + helloRefused!
        disconnects = 0
        helloCall = 0
        var refusedMsg: String?
        let okFallbackErr = SessionManager.performConnectAndHello(
            buildId: "new-build",
            protocolVersion: 1,
            connect: { true },
            lastError: { nil },
            sendHello: { _ in
                helloCall += 1
                return helloCall == 1 ? ["Hello": ["build": "old-build"]] : ["error": "bad fallback"]
            },
            disconnect: { disconnects += 1 },
            upgradeInPlace: { false },
            helloRefused: { refusedMsg = $0; return false },
            setLocalDaemonBuild: { _ in },
            onConnected: { connected += 1 }
        )
        XCTAssertFalse(okFallbackErr)
        XCTAssertEqual(disconnects, 2)
        XCTAssertEqual(refusedMsg, "bad fallback")
        XCTAssertEqual(connected, 0)

        // 4. Matching build succeeds and invokes onConnected.
        var daemonBuild: String? = "stale"
        let okSuccess = SessionManager.performConnectAndHello(
            buildId: "same-build",
            protocolVersion: 1,
            connect: { true },
            lastError: { nil },
            sendHello: { _ in ["Hello": ["build": "same-build"]] },
            disconnect: { XCTFail("must not disconnect") },
            upgradeInPlace: { XCTFail("must not upgrade"); return false },
            helloRefused: { _ in false },
            setLocalDaemonBuild: { daemonBuild = $0 },
            onConnected: { connected += 1 }
        )
        XCTAssertTrue(okSuccess)
        XCTAssertNil(daemonBuild)
        XCTAssertEqual(connected, 1)
    }

    func testConnectionTokenReleasesViaDropCallbackAndFailedConnectRemoteDoesNotLeak() {
        weak var weakToken: ConnectionToken?
        var rawPtr: UnsafeMutableRawPointer?
        autoreleasepool {
            let token = ConnectionToken(host: "test", epoch: 1)
            weakToken = token
            rawPtr = Unmanaged.passRetained(token).toOpaque()
        }
        XCTAssertNotNil(weakToken, "Unmanaged retain keeps ConnectionToken alive")
        coreTokenDropCallback(rawPtr)
        XCTAssertNil(weakToken, "coreTokenDropCallback must release ConnectionToken")

        let fakeHost = "nonexistent-\(UUID().uuidString)"
        let done = expectation(description: "connectRemoteAsync fails and releases token")
        Core.shared.connectRemoteAsync(fakeHost, socket: "/nonexistent/thurm-\(UUID().uuidString).sock") { err in
            XCTAssertNotNil(err)
            XCTAssertNil(Core.shared.lastCreatedToken, "failed connectRemoteAsync must release ConnectionToken immediately")
            XCTAssertFalse(Core.shared.isConnecting(fakeHost))
            XCTAssertFalse(Core.shared.isConnected(fakeHost))
            done.fulfill()
        }
        wait(for: [done], timeout: 5.0)
    }

    func testConnectRemoteAsyncFailureReleasesConnectionToken() {
        let host = "fail-token-\(UUID().uuidString)"
        let exp = expectation(description: "async connect failure")
        var receivedError: String?
        Core.shared.connectRemoteAsync(host, socket: "/nonexistent/thurm-async-\(UUID().uuidString).sock") { err in
            receivedError = err
            XCTAssertNil(Core.shared.lastCreatedToken)
            XCTAssertFalse(Core.shared.isConnecting(host))
            exp.fulfill()
        }
        wait(for: [exp], timeout: 5.0)
        XCTAssertNotNil(receivedError)
    }

    func testConnectRemoteAsyncDisconnectCancelsInFlightConnect() throws {
        // Bind a Unix socket that accepts the connection and stalls without answering Hello,
        // so `thurm_connect_socket` blocks in-flight until we call `Core.shared.disconnect(host)`.
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-swift-cancel-\(ProcessInfo.processInfo.processIdentifier)")
        try? FileManager.default.removeItem(at: dir)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let sockPath = dir.appendingPathComponent("s.sock").path

        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        XCTAssertGreaterThanOrEqual(fd, 0)
        defer { close(fd) }

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(sockPath.utf8CString)
        XCTAssertLessThanOrEqual(bytes.count, MemoryLayout.size(ofValue: addr.sun_path))
        withUnsafeMutableBytes(of: &addr.sun_path) { raw in
            bytes.withUnsafeBytes { src in
                raw.copyMemory(from: src)
            }
        }
        let bindRc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sa in
                Darwin.bind(fd, sa, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        XCTAssertEqual(bindRc, 0)
        XCTAssertEqual(listen(fd, 4), 0)

        let host = "cancel-inflight-\(UUID().uuidString)"
        var completionFired = false
        Core.shared.connectRemoteAsync(host, socket: sockPath) { _ in
            completionFired = true
        }
        XCTAssertTrue(Core.shared.isConnecting(host))
        let epochDuring = Core.shared.connectionEpoch(for: host)

        // Cancel while in-flight.
        Core.shared.disconnect(host)
        XCTAssertFalse(Core.shared.isConnecting(host))
        XCTAssertFalse(Core.shared.isConnected(host))
        XCTAssertGreaterThan(Core.shared.connectionEpoch(for: host), epochDuring)

        // Accept and immediately close the peer so the background `thurm_connect_socket` returns.
        let clientFd = accept(fd, nil, nil)
        if clientFd >= 0 {
            close(clientFd)
        }
        let drainExp = expectation(description: "allow background connect return to drain on main")
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) {
            drainExp.fulfill()
        }
        wait(for: [drainExp], timeout: 2.0)
        XCTAssertFalse(completionFired, "cancelled connectRemoteAsync must not fire completion")
    }

    private func bindUnixSocket(at sockPath: String) throws -> Int32 {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        XCTAssertGreaterThanOrEqual(fd, 0)
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(sockPath.utf8CString)
        XCTAssertLessThanOrEqual(bytes.count, MemoryLayout.size(ofValue: addr.sun_path))
        withUnsafeMutableBytes(of: &addr.sun_path) { raw in
            bytes.withUnsafeBytes { src in
                raw.copyMemory(from: src)
            }
        }
        let bindRc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sa in
                Darwin.bind(fd, sa, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        XCTAssertEqual(bindRc, 0)
        XCTAssertEqual(listen(fd, 4), 0)
        return fd
    }

    private func readExact(_ fd: Int32, count: Int) -> [UInt8]? {
        var buf = [UInt8](repeating: 0, count: count)
        var offset = 0
        while offset < count {
            let n = buf.withUnsafeMutableBytes { raw in
                Darwin.recv(fd, raw.baseAddress!.advanced(by: offset), count - offset, 0)
            }
            if n <= 0 { return nil }
            offset += n
        }
        return buf
    }

    private func readClientHello(_ clientFd: Int32) {
        // Read 4-byte LE length + Request::Hello payload.
        guard let hdr = readExact(clientFd, count: 4) else {
            XCTFail("failed to read Hello length header")
            return
        }
        let len = Int(hdr[0]) | (Int(hdr[1]) << 8) | (Int(hdr[2]) << 16) | (Int(hdr[3]) << 24)
        XCTAssertGreaterThan(len, 0)
        XCTAssertNotNil(readExact(clientFd, count: len))
    }

    private func sendHelloResponse(_ clientFd: Int32) {
        // Length-prefixed postcard: ServerMessage::Response { id: 1, result: Ok(Response::Hello {
        //   version: 18, daemon_pid: 1, restored: false, build: "", capabilities: ["active-size"]
        // }) }
        var payload: [UInt8] = [
            0x00, // ServerMessage::Response
            0x01, // id = 1
            0x00, // Result::Ok
            0x01, // Response::Hello
            0x12, // version = 18
            0x01, // daemon_pid = 1
            0x00, // restored = false
            0x00, // build = ""
            0x01, // capabilities len = 1
            0x0b, // "active-size" len = 11
        ]
        payload.append(contentsOf: Array("active-size".utf8))
        let len = UInt32(payload.count)
        var frame: [UInt8] = [
            UInt8(len & 0xff),
            UInt8((len >> 8) & 0xff),
            UInt8((len >> 16) & 0xff),
            UInt8((len >> 24) & 0xff),
        ]
        frame.append(contentsOf: payload)
        let sent = frame.withUnsafeBytes { raw in
            Darwin.send(clientFd, raw.baseAddress!, raw.count, 0)
        }
        XCTAssertEqual(sent, frame.count)
    }

    private func waitUntil(timeout: TimeInterval = 2.0, _ condition: () -> Bool) {
        let deadline = Date().addingTimeInterval(timeout)
        while !condition() && Date() < deadline {
            RunLoop.main.run(until: Date().addingTimeInterval(0.01))
        }
    }

    func testConnectRemoteAsyncDisconnectCancelsSucceededHelloAndReleasesToken() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-swift-cancel-ok-\(ProcessInfo.processInfo.processIdentifier)")
        try? FileManager.default.removeItem(at: dir)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let sockPath = dir.appendingPathComponent("s.sock").path

        let listenFd = try bindUnixSocket(at: sockPath)
        defer { close(listenFd) }

        let host = "cancel-ok-\(UUID().uuidString)"
        var completionFired = false
        Core.shared.connectRemoteAsync(host, socket: sockPath) { _ in
            completionFired = true
        }
        weak var token = Core.shared.lastCreatedToken
        XCTAssertNotNil(token)
        XCTAssertTrue(Core.shared.isConnecting(host))

        let clientFd = accept(listenFd, nil, nil)
        XCTAssertGreaterThanOrEqual(clientFd, 0)
        defer { if clientFd >= 0 { close(clientFd) } }
        readClientHello(clientFd)

        // Cancel while thurm_connect_socket is waiting for Response::Hello.
        Core.shared.disconnect(host)
        XCTAssertFalse(Core.shared.isConnecting(host))
        XCTAssertFalse(Core.shared.isConnected(host))

        // Answer Hello so thurm_connect_socket returns non-null and exercises the @MainActor stale disposal path.
        sendHelloResponse(clientFd)

        waitUntil(timeout: 2.0) { token == nil }
        XCTAssertFalse(completionFired, "cancelled connectRemoteAsync must not fire completion even when Hello succeeds")
        XCTAssertFalse(Core.shared.isConnected(host))
        XCTAssertNil(token, "ConnectionToken must be released after stale thurm_disconnect drains")
        XCTAssertNil(Core.shared.lastCreatedToken)
    }

    func testConnectRemoteAsyncSocketReplacementReleasesReplacedToken() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-swift-replace-\(ProcessInfo.processInfo.processIdentifier)")
        try? FileManager.default.removeItem(at: dir)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let sockA = dir.appendingPathComponent("a.sock").path
        let sockB = dir.appendingPathComponent("b.sock").path

        let listenA = try bindUnixSocket(at: sockA)
        defer { close(listenA) }
        let listenB = try bindUnixSocket(at: sockB)
        defer { close(listenB) }

        let host = "replace-\(UUID().uuidString)"
        var compAFired = false
        Core.shared.connectRemoteAsync(host, socket: sockA) { _ in
            compAFired = true
        }
        weak var tokenA = Core.shared.lastCreatedToken
        XCTAssertNotNil(tokenA)

        let fdA = accept(listenA, nil, nil)
        XCTAssertGreaterThanOrEqual(fdA, 0)
        defer { if fdA >= 0 { close(fdA) } }
        readClientHello(fdA)

        // Replace sockA with sockB while sockA is still awaiting Response::Hello.
        let compBExp = expectation(description: "replacement socketB connects")
        var compBResult: String? = "unset"
        Core.shared.connectRemoteAsync(host, socket: sockB) { err in
            compBResult = err
            compBExp.fulfill()
        }
        weak var tokenB = Core.shared.lastCreatedToken
        XCTAssertNotNil(tokenB)

        let fdB = accept(listenB, nil, nil)
        XCTAssertGreaterThanOrEqual(fdB, 0)
        defer { if fdB >= 0 { close(fdB) } }
        readClientHello(fdB)

        // Complete Hello on both sockets.
        sendHelloResponse(fdA)
        sendHelloResponse(fdB)

        wait(for: [compBExp], timeout: 5.0)
        XCTAssertNil(compBResult)
        XCTAssertFalse(compAFired, "replaced connectRemoteAsync must not fire completion")
        XCTAssertTrue(Core.shared.isConnected(host))

        waitUntil(timeout: 2.0) { tokenA == nil }
        XCTAssertNil(tokenA, "replaced socketA ConnectionToken must be released")
        XCTAssertNotNil(tokenB, "active socketB ConnectionToken must stay alive while connected")

        Core.shared.disconnect(host)
        waitUntil(timeout: 2.0) { tokenB == nil }
        XCTAssertNil(tokenB)
    }

    func testSleepGapDetectorWallVsMonotonicAndCooldown() {
        let c0 = ContinuousClock.Instant.now
        let s0 = SuspendingClock.Instant.now
        var detector = SleepGapDetector(
            threshold: .seconds(3),
            cooldown: .seconds(2),
            continuousNow: c0,
            suspendingNow: s0
        )

        // 1. Active CPU delay (both clocks advance equally): must NOT trigger.
        Thread.sleep(forTimeInterval: 0.05)
        XCTAssertNil(detector.check())

        // 2. Simulated active CPU load of 5s where both clocks advance 5s: must NOT trigger.
        let c1 = c0 + .seconds(5)
        let s1 = s0 + .seconds(5)
        var synth = SleepGapDetector(
            threshold: .seconds(3),
            cooldown: .seconds(2),
            continuousNow: c0,
            suspendingNow: s0
        )
        XCTAssertNil(synth.check(continuousNow: c1, suspendingNow: s1))

        // 3. Simulated sleep gap: Continuous advances 6s while Suspending advances 0.5s -> 5.5s gap!
        let c2 = c1 + .seconds(6)
        let s2 = s1 + .milliseconds(500)
        let gap1 = synth.check(continuousNow: c2, suspendingNow: s2)
        XCTAssertNotNil(gap1)
        if let gap1 {
            XCTAssertGreaterThanOrEqual(gap1, .seconds(5))
        }

        // 4. Cooldown suppresses duplicate triggers within the cooldown window and allows again after.
        var cdDetector = SleepGapDetector(
            threshold: .seconds(3),
            cooldown: .seconds(10),
            continuousNow: c0,
            suspendingNow: s0
        )
        XCTAssertNotNil(cdDetector.check(
            continuousNow: c0 + .seconds(4),
            suspendingNow: s0 + .milliseconds(100)
        ))
        // 5s after trigger (< 10s cooldown), even a 4s sleep gap is suppressed.
        XCTAssertNil(cdDetector.check(
            continuousNow: c0 + .seconds(9),
            suspendingNow: s0 + .milliseconds(200)
        ))
        // 11s after trigger (> 10s cooldown), a new sleep gap triggers again.
        XCTAssertNotNil(cdDetector.check(
            continuousNow: c0 + .seconds(20),
            suspendingNow: s0 + .milliseconds(300)
        ))
    }

    func testPendingClosesPruneAndApplyDoNotClobberConcurrentOrPartialUpdates() {
        let saved = Remotes.shared.pendingCloses
        defer { Remotes.shared.pendingCloses = saved }
        Remotes.shared.pendingCloses = [:]

        let host = "test-host-\(UUID().uuidString)"

        // 1. Pruning drops only stale keys from the snapshot, preserving concurrent additions.
        Remotes.shared.pendingCloses[host] = [1: 100, 2: 200, 3: 300]
        Remotes.shared.prunePendingCloses(for: host, snapshot: [1: 100, 2: 200], keeping: [1])
        XCTAssertEqual(Remotes.shared.pendingCloses[host], [1: 100, 3: 300])

        // 2. Pruning the last remaining key clears the host entry to nil.
        Remotes.shared.pendingCloses[host] = [2: 200]
        Remotes.shared.prunePendingCloses(for: host, snapshot: [2: 200], keeping: [])
        XCTAssertNil(Remotes.shared.pendingCloses[host])

        // 3. Per-RPC updates preserve newly queued closes (Bug B) and apply regardless of partial disconnect (Bug A).
        Remotes.shared.pendingCloses[host] = [1: 100, 2: 0]
        Remotes.shared.pendingCloses[host, default: [:]][4] = 400
        Remotes.shared.applyPendingCloseResult(for: host, pane: 1, expectedPid: 100, resolvedPid: 100, succeeded: true)
        XCTAssertEqual(Remotes.shared.pendingCloses[host], [2: 0, 4: 400])

        // 4. Failed RPC updates pid from resolved info without clobbering sibling keys.
        Remotes.shared.applyPendingCloseResult(for: host, pane: 2, expectedPid: 0, resolvedPid: 2222, succeeded: false)
        XCTAssertEqual(Remotes.shared.pendingCloses[host], [2: 2222, 4: 400])

        // 5. Stale RPC reply does not overwrite or remove a newer close for the same pane ID with a different pid.
        Remotes.shared.pendingCloses[host]?[2] = 9999
        Remotes.shared.applyPendingCloseResult(for: host, pane: 2, expectedPid: 2222, resolvedPid: 2222, succeeded: true)
        Remotes.shared.applyPendingCloseResult(for: host, pane: 2, expectedPid: 2222, resolvedPid: 1111, succeeded: false)
        XCTAssertEqual(Remotes.shared.pendingCloses[host], [2: 9999, 4: 400])

        // 6. Removing remaining entries clears the host entry to nil.
        Remotes.shared.applyPendingCloseResult(for: host, pane: 4, expectedPid: 400, resolvedPid: 400, succeeded: true)
        Remotes.shared.applyPendingCloseResult(for: host, pane: 2, expectedPid: 9999, resolvedPid: 9999, succeeded: true)
        XCTAssertNil(Remotes.shared.pendingCloses[host])
    }

    func testBoundedProcessEnforcesMaxBytesWithoutOOM() {
        let exact = BoundedProcess.run(
            executable: "/usr/bin/printf",
            arguments: ["%016d", "0"],
            timeout: 5,
            maxBytes: 16
        )
        XCTAssertEqual(exact, .exited(status: 0, output: Data(repeating: 0x30, count: 16)))

        let over = BoundedProcess.run(
            executable: "/usr/bin/printf",
            arguments: ["%064d", "0"],
            timeout: 5,
            maxBytes: 16
        )
        XCTAssertEqual(over, .outputLimitExceeded)

        let start = Date()
        let runaway = BoundedProcess.run(
            executable: "/bin/sh",
            arguments: ["-c", "printf '%064d' 0; sleep 5"],
            timeout: 5,
            maxBytes: 16
        )
        let elapsed = Date().timeIntervalSince(start)
        XCTAssertEqual(runaway, .outputLimitExceeded)
        XCTAssertLessThan(elapsed, 2.5, "exceeding maxBytes must terminate the child promptly instead of waiting for timeout")
    }

    func testDirectHostErrorClassificationAndProbeParsing() {
        let attentionKinds = [
            "unknown_host_key",
            "host_key_changed",
            "host_key_revoked",
            "unsupported_host_key",
            "passphrase_required",
            "bad_passphrase",
            "key_rejected",
            "unsafe_agent_socket",
            "unsupported_proxy_config",
            "auth_failed",
        ]
        for kind in attentionKinds {
            let err = DirectHostConnectError.parse(#"{"kind":"\#(kind)","message":"detail","fingerprint":"SHA256:abc"}"#)
            XCTAssertEqual(err.kind.rawValue, kind)
            XCTAssertTrue(err.kind.requiresAttention, "\(kind) must require attention")
        }
        XCTAssertFalse(DirectHostConnectError.parse(#"{"kind":"failed","message":"timed out"}"#).kind.requiresAttention)
        XCTAssertFalse(DirectHostConnectError.parse(#"{"kind":"auth_cancelled","message":"cancelled"}"#).kind.requiresAttention)

        XCTAssertTrue(DirectHostConnectError.parse(#"{"kind":"passphrase_required","message":"locked"}"#).kind.isPassphraseError)
        XCTAssertTrue(DirectHostConnectError.parse(#"{"kind":"bad_passphrase","message":"wrong"}"#).kind.isPassphraseError)
        XCTAssertTrue(DirectHostConnectError.parse(#"{"kind":"host_key_changed","message":"changed"}"#).kind.isHostKeyError)

        // Probe parsing: known, pinned, unknown (TOFU), mismatch, revoked, unsupported
        let known = DirectHostProbeResult.parse(
            json: #"{"algorithm":"ssh-ed25519","fingerprint":"SHA256:fp1","host":"lab","port":22,"user":"me","trusted":true,"known_hosts_fingerprints":["SHA256:fp1"]}"#,
            errorJSON: nil,
            hadPinnedKeys: false
        )
        guard case .probed(let knownInfo) = known else { return XCTFail("expected .probed") }
        XCTAssertEqual(knownInfo.status, .known)

        let pinned = DirectHostProbeResult.parse(
            json: #"{"algorithm":"ssh-ed25519","fingerprint":"SHA256:fp1","host":"lab","port":22,"user":"me","trusted":true,"known_hosts_fingerprints":["SHA256:fp1"]}"#,
            errorJSON: nil,
            hadPinnedKeys: true
        )
        guard case .probed(let pinnedInfo) = pinned else { return XCTFail("expected .probed") }
        XCTAssertEqual(pinnedInfo.status, .pinned)

        let unknown = DirectHostProbeResult.parse(
            json: #"{"algorithm":"ssh-ed25519","fingerprint":"SHA256:new","host":"lab","port":2222,"user":"me","trusted":false,"known_hosts_fingerprints":[]}"#,
            errorJSON: nil,
            hadPinnedKeys: false
        )
        guard case .probed(let unknownInfo) = unknown else { return XCTFail("expected .probed") }
        XCTAssertEqual(unknownInfo.status, .unknown)
        XCTAssertEqual(unknownInfo.port, 2222)

        let mismatch = DirectHostProbeResult.parse(
            json: #"{"algorithm":"ssh-ed25519","fingerprint":"SHA256:new","host":"lab","port":22,"user":"me","trusted":false,"known_hosts_fingerprints":["SHA256:old"]}"#,
            errorJSON: nil,
            hadPinnedKeys: false
        )
        guard case .probed(let mismatchInfo) = mismatch else { return XCTFail("expected .probed") }
        XCTAssertEqual(mismatchInfo.status, .mismatch)

        let revoked = DirectHostProbeResult.parse(
            json: nil,
            errorJSON: #"{"kind":"host_key_revoked","message":"revoked"}"#,
            hadPinnedKeys: false
        )
        XCTAssertEqual(revoked, .revoked("revoked"))

        let unsupported = DirectHostProbeResult.parse(
            json: nil,
            errorJSON: #"{"kind":"unsupported_host_key","message":"rsa only"}"#,
            hadPinnedKeys: false
        )
        XCTAssertEqual(unsupported, .unsupportedAlgorithm("rsa only"))
    }

    func testDirectConnectFailureHaltsRetriesOnAttentionAndBacksOffOnTransient() {
        let host = "direct-retry-\(UUID().uuidString)"
        Core.shared.setDirectHost(host, isDirect: true)
        defer {
            Remotes.shared.clearRetryState(host)
            Core.shared.setDirectHost(host, isDirect: false)
        }

        var scheduled: [(HostId, TimeInterval)] = []
        let transient = DirectHostConnectError(kind: .failed, message: "connection refused", fingerprint: nil, url: nil)
        Remotes.shared.connectDirectFailed(host, transient) { h, delay, _ in
            scheduled.append((h, delay))
        }
        XCTAssertEqual(scheduled.count, 1)
        XCTAssertEqual(scheduled[0].0, host)
        XCTAssertEqual(scheduled[0].1, 1.0)
        XCTAssertNotNil(Remotes.shared.connectRetries[host])
        XCTAssertNil(Remotes.shared.attentionError(for: host))

        // NeedsAttention must clear pending retry tokens and schedule zero retries.
        let attention = DirectHostConnectError(
            kind: .passphraseRequired,
            message: "encrypted key needs passphrase",
            fingerprint: nil,
            url: nil
        )
        Remotes.shared.connectDirectFailed(host, attention) { h, delay, _ in
            scheduled.append((h, delay))
        }
        XCTAssertEqual(scheduled.count, 1, "attention errors must not schedule backoff retries")
        XCTAssertNil(Remotes.shared.connectRetries[host])
        XCTAssertEqual(Remotes.shared.statuses[host]?.phase, "needs_attention")
        XCTAssertEqual(Remotes.shared.attentionError(for: host), attention)
    }

    func testColdDirectConnectSuppressesGonePanesToastAndPaletteExcludesDirectHosts() {
        XCTAssertFalse(SessionManager.shouldShowGonePanesToast(gone: 2, isDirectHost: true, fetchedCount: 0))
        XCTAssertTrue(SessionManager.shouldShowGonePanesToast(gone: 2, isDirectHost: false, fetchedCount: 0))
        XCTAssertFalse(SessionManager.shouldShowGonePanesToast(gone: 0, isDirectHost: false, fetchedCount: 0))

        let directHosts: Set<HostId> = ["lab", "router"]
        let connected = ["devbox", "lab", "router"]
        XCTAssertEqual(
            SessionManager.paletteEligibleDaemonHosts(connectedRemotes: connected, isDirect: { directHosts.contains($0) }),
            ["devbox"]
        )
        XCTAssertFalse(SessionManager.shouldShowForwardPortInPalette(
            focusedHost: "lab",
            connectedRemotes: connected,
            isDirect: { directHosts.contains($0) }
        ))
        XCTAssertTrue(SessionManager.shouldShowForwardPortInPalette(
            focusedHost: "devbox",
            connectedRemotes: connected,
            isDirect: { directHosts.contains($0) }
        ))
        XCTAssertFalse(SessionManager.shouldShowForwardPortInPalette(
            focusedHost: localHost,
            connectedRemotes: ["lab", "router"],
            isDirect: { directHosts.contains($0) }
        ))
        XCTAssertTrue(SessionManager.shouldShowForwardPortInPalette(
            focusedHost: localHost,
            connectedRemotes: connected,
            isDirect: { directHosts.contains($0) }
        ))
    }

    func testAsyncPaneCompletionPolicyCleansUpStaleSplitTargetsWithoutLeaking() {
        let target = PaneKey("lab", 1)
        let orphan = PaneKey("lab", 2)

        // 1. Live controller + same epoch + target present -> proceed.
        XCTAssertEqual(
            AsyncPaneCompletionPolicy.decide(
                isTerminating: false,
                isConnected: true,
                expectedEpoch: 3,
                currentEpoch: 3,
                requiresController: true,
                controllerClosed: false,
                hasWindow: true,
                expectedWorkspaceID: 10,
                currentWorkspaceID: 10,
                requiredTargetPane: target,
                controllerPaneIDs: [target]
            ),
            .proceed
        )

        // 2. Disconnected or epoch changed -> drop without sending ClosePane to a newer epoch.
        XCTAssertEqual(
            AsyncPaneCompletionPolicy.decide(
                isTerminating: false,
                isConnected: true,
                expectedEpoch: 3,
                currentEpoch: 4,
                requiresController: true,
                controllerClosed: false,
                hasWindow: true,
                expectedWorkspaceID: 10,
                currentWorkspaceID: 10,
                requiredTargetPane: target,
                controllerPaneIDs: [target]
            ),
            .dropWithoutClose
        )

        // 3. Same epoch, target pane gone from controller -> orphanClosePane.
        XCTAssertEqual(
            AsyncPaneCompletionPolicy.decide(
                isTerminating: false,
                isConnected: true,
                expectedEpoch: 3,
                currentEpoch: 3,
                requiresController: true,
                controllerClosed: false,
                hasWindow: true,
                expectedWorkspaceID: 10,
                currentWorkspaceID: 10,
                requiredTargetPane: target,
                controllerPaneIDs: [PaneKey("lab", 99)]
            ),
            .orphanClosePane
        )

        // 4. Same epoch, controller closed or switched workspace -> orphanClosePane.
        XCTAssertEqual(
            AsyncPaneCompletionPolicy.decide(
                isTerminating: false,
                isConnected: true,
                expectedEpoch: 3,
                currentEpoch: 3,
                requiresController: true,
                controllerClosed: false,
                hasWindow: true,
                expectedWorkspaceID: 10,
                currentWorkspaceID: 11,
                requiredTargetPane: target,
                controllerPaneIDs: [target]
            ),
            .orphanClosePane
        )

        // Verify SessionManager.validateOrCleanupAsyncPane sends ClosePane when connected at same epoch
        // and controller is closed / target vanished.
        let sm = SessionManager.shared
        let savedTransport = sm.undoCloseTransport
        defer { sm.undoCloseTransport = savedTransport }
        @MainActor final class PaneCloseRecorder {
            var panes: [PaneKey] = []
        }
        let recorder = PaneCloseRecorder()
        sm.undoCloseTransport = UndoCloseTransport(
            isConnected: { $0 == "lab" },
            supportsUndoClose: { _ in false },
            closePaneUndoableAsync: { _, _, completion in completion(false) },
            closePanesUndoableAsync: { _, _, _, completion in completion(false) },
            undoCloseAsync: { _, completion in completion(nil) },
            sendClosePane: { recorder.panes.append($0) },
            currentEventSeq: { _ in 0 }
        )

        // When epoch mismatches (0 vs 999), dropWithoutClose must NOT close on wrong epoch.
        let keptEpochZero = sm.validateOrCleanupAsyncPane(
            orphan,
            expectedEpoch: 999,
            controller: nil,
            requiresController: true
        )
        XCTAssertFalse(keptEpochZero)
        XCTAssertTrue(recorder.panes.isEmpty)

        // When controller has closed/deallocated (controller == nil, requiresController == true)
        // on the live matching epoch, validateOrCleanupAsyncPane must send ClosePane (.orphanClosePane)
        // so direct shells/mosh-servers are never leaked.
        let liveEpoch = Core.shared.connectionEpoch(for: "lab")
        let keptOrphan = sm.validateOrCleanupAsyncPane(
            orphan,
            expectedEpoch: liveEpoch,
            controller: nil,
            requiresController: true
        )
        XCTAssertFalse(keptOrphan)
        XCTAssertEqual(recorder.panes, [orphan])

        // DirectHostErrorKind.invalidConfig maps cleanly and halts auto-retry via requiresAttention.
        let invalidCfgErr = DirectHostConnectError.parse(#"{"kind":"invalid_config","message":"invalid host config"}"#)
        XCTAssertEqual(invalidCfgErr.kind, .invalidConfig)
        XCTAssertTrue(invalidCfgErr.kind.requiresAttention)

        Core.shared.disconnectAllAndWait(timeoutMs: 100)
        XCTAssertFalse(Core.shared.isDirectHost(localHost))
    }

    func testSidebarHostsPopoverStatePrefixesDirectHosts() {
        let host = "direct-sidebar-\(UUID().uuidString)"
        Core.shared.setDirectHost(host, isDirect: true)
        defer { Core.shared.setDirectHost(host, isDirect: false) }

        let savedConfig = SessionManager.shared.config
        let cfg = AppConfig()
        cfg.remoteNames = [host, "daemon-box"]
        SessionManager.shared.config = cfg
        defer { SessionManager.shared.config = savedConfig }

        XCTAssertTrue(SidebarHostsPopover.state(host)?.hasPrefix("direct · ") == true)
        XCTAssertEqual(SidebarHostsPopover.state("daemon-box"), TabSidebarViewController.hostState("daemon-box") ?? "connected")
    }

    func testNetworkPathSnapshotFiltersOfflineAndDuplicateUpdatesAndResetsOnRecovery() {
        let wifi = NetworkPathSnapshot(satisfied: true, interfaces: ["en0"], gateways: ["192.168.1.1"])
        let wifiDup = NetworkPathSnapshot(satisfied: true, interfaces: ["en0"], gateways: ["192.168.1.1"])
        let offline = NetworkPathSnapshot(satisfied: false, interfaces: [])
        let wifiNewGateway = NetworkPathSnapshot(satisfied: true, interfaces: ["en0"], gateways: ["10.0.0.1"])
        let wifiPreferred = NetworkPathSnapshot(satisfied: true, interfaces: ["en0", "en7"], gateways: ["192.168.1.1"])
        let ethernetPreferred = NetworkPathSnapshot(satisfied: true, interfaces: ["en7", "en0"], gateways: ["192.168.1.1"])

        // Initial snapshot must never trigger a reset.
        XCTAssertFalse(NetworkPathSnapshot.shouldResetOnUpdate(previous: nil, current: wifi))
        XCTAssertFalse(NetworkPathSnapshot.shouldResetOnUpdate(previous: nil, current: offline))

        // Transitioning to offline must NOT trigger a doomed connect attempt.
        XCTAssertFalse(NetworkPathSnapshot.shouldResetOnUpdate(previous: wifi, current: offline))
        XCTAssertFalse(NetworkPathSnapshot.shouldResetOnUpdate(previous: offline, current: offline))

        // Duplicate identical satisfied updates must NOT abort an in-flight handshake.
        XCTAssertFalse(NetworkPathSnapshot.shouldResetOnUpdate(previous: wifi, current: wifiDup))

        // Offline -> satisfied, interface set/preference change, and gateway change must trigger reset.
        XCTAssertTrue(NetworkPathSnapshot.shouldResetOnUpdate(previous: offline, current: wifi))
        XCTAssertTrue(NetworkPathSnapshot.shouldResetOnUpdate(previous: wifi, current: ethernetPreferred))
        XCTAssertTrue(
            NetworkPathSnapshot.shouldResetOnUpdate(previous: wifiPreferred, current: ethernetPreferred),
            "switching preferred interface with identical interface set and gateway must trigger reset"
        )
        XCTAssertTrue(NetworkPathSnapshot.shouldResetOnUpdate(previous: wifi, current: wifiNewGateway))

        // Direct-host Offline (`reconnecting`) status drops must keep the non-restarting retry kick.
        XCTAssertTrue(Remotes.shouldKickOnDirectStatusDrop(phase: "reconnecting"))
        XCTAssertFalse(Remotes.shouldKickOnDirectStatusDrop(phase: "connecting"))
        XCTAssertFalse(Remotes.shouldKickOnDirectStatusDrop(phase: "needs_attention"))
        XCTAssertFalse(Remotes.shouldKickOnDirectStatusDrop(phase: "disabled"))
        XCTAssertFalse(Remotes.shouldKickOnDirectStatusDrop(phase: "stopped"))
    }

    func testClearTransientRetryBackoffClearsRetriesWhilePreservingAttentionErrors() {
        let transientHost = "wake-transient-\(UUID().uuidString)"
        let attentionHost = "wake-attention-\(UUID().uuidString)"
        defer {
            Remotes.shared.clearRetryState(transientHost)
            Remotes.shared.clearRetryState(attentionHost)
        }

        let transientErr = DirectHostConnectError(kind: .failed, message: "network down", fingerprint: nil, url: nil)
        var delays: [TimeInterval] = []
        Remotes.shared.connectDirectFailed(transientHost, transientErr) { _, delay, _ in delays.append(delay) }
        Remotes.shared.connectDirectFailed(transientHost, transientErr) { _, delay, _ in delays.append(delay) }
        XCTAssertEqual(delays, [1.0, 2.0])
        XCTAssertNotNil(Remotes.shared.connectRetries[transientHost])

        let attentionErr = DirectHostConnectError(kind: .authFailed, message: "permission denied", fingerprint: nil, url: nil)
        Remotes.shared.connectDirectFailed(attentionHost, attentionErr) { _, _, _ in }
        XCTAssertEqual(Remotes.shared.attentionError(for: attentionHost), attentionErr)

        Remotes.shared.clearTransientRetryBackoff()

        XCTAssertNil(
            Remotes.shared.connectRetries[transientHost],
            "wake/path recovery must clear transient retry backoff timers"
        )
        XCTAssertEqual(
            Remotes.shared.attentionError(for: attentionHost),
            attentionErr,
            "wake/path recovery must preserve attention-class errors"
        )

        var postRecoveryDelay: TimeInterval?
        Remotes.shared.connectDirectFailed(transientHost, transientErr) { _, delay, _ in
            postRecoveryDelay = delay
        }
        XCTAssertEqual(
            postRecoveryDelay,
            1.0,
            "recovery must reset connectFailures so the next transient failure starts at 1s"
        )
    }

    func testWakeResetCoalescerDebouncesDuplicateWakeNotificationsAndAllowsPathChanges() {
        let t0 = ContinuousClock.Instant.now
        var coalescer = WakeResetCoalescer(
            wakeCooldown: .seconds(2),
            postWakePathWindow: .seconds(15)
        )

        XCTAssertFalse(coalescer.isInPostWakePathWindow(now: t0))

        // First wake triggers reset and opens the post-wake same-SSID path window.
        XCTAssertTrue(coalescer.shouldTriggerReset(isPathChange: false, now: t0))
        XCTAssertTrue(coalescer.isInPostWakePathWindow(now: t0 + .seconds(1)))

        // Rapid `screensDidWake` arriving 50ms after `didWake` is coalesced so it cannot cancel
        // the in-flight probe/reconnect.
        XCTAssertFalse(coalescer.shouldTriggerReset(isPathChange: false, now: t0 + .milliseconds(50)))
        XCTAssertFalse(coalescer.shouldTriggerReset(isPathChange: false, now: t0 + .milliseconds(1500)))

        // A genuine network path change always bypasses wake cooldown immediately.
        XCTAssertTrue(coalescer.shouldTriggerReset(isPathChange: true, now: t0 + .milliseconds(200)))
        XCTAssertFalse(coalescer.isInPostWakePathWindow(now: t0 + .milliseconds(200)))

        // After wakeCooldown elapses, a subsequent screen-wake triggers reset again.
        XCTAssertTrue(coalescer.shouldTriggerReset(isPathChange: false, now: t0 + .seconds(3)))
        XCTAssertTrue(coalescer.isInPostWakePathWindow(now: t0 + .seconds(10)))
        XCTAssertFalse(coalescer.isInPostWakePathWindow(now: t0 + .seconds(20)))
    }

    func testRemoteStatusDecodesTunnelPid() {
        let status = RemoteStatus(json: [
            "name": "devbox",
            "host": "me@devbox",
            "phase": "connected",
            "socket": "/tmp/devbox.sock",
            "transport": "ssh",
            "tunnel_pid": NSNumber(value: 42424),
        ])
        XCTAssertEqual(status?.tunnelPid, 42424)
    }
}
