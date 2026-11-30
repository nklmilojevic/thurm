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
        let err = Core.shared.connectRemote(fakeHost, socket: "/nonexistent/thurm-\(UUID().uuidString).sock")
        XCTAssertNotNil(err)
        XCTAssertNil(Core.shared.lastCreatedToken, "failed connectRemote must release ConnectionToken immediately")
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
}
