import XCTest
@testable import Thurm

@MainActor
final class DirectHostLifecycleTests: XCTestCase {
    func testSettingsModelDirectRoundtripDefaultOmissionAndMoshOnlyWireGuardSupport() throws {
        // Full mode = "direct" roundtrip with all direct fields + forward_links = true safety.
        let raw = JSON.decode("""
        [
          {
            "name": "lab-mosh",
            "host": "deploy@lab.example.com:2222",
            "mode": "direct",
            "transport": "mosh_only",
            "user": "ops",
            "identity_file": "~/.ssh/id_ed25519_ops",
            "host_keys": [
              "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU",
              "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
            ],
            "mosh_server": "/opt/homebrew/bin/mosh-server",
            "mosh_ports": "60000:60100",
            "forward_links": true
          },
          {
            "name": "minimal-direct",
            "host": "bastion.internal",
            "mode": "direct"
          },
          {
            "name": "daemon-host",
            "host": "me@daemon.internal"
          }
        ]
        """)
        let entries = RemoteHostEntry.entries(raw)
        XCTAssertEqual(entries.count, 3)

        let lab = entries[0]
        XCTAssertEqual(lab.mode, .direct)
        XCTAssertTrue(lab.isDirect)
        XCTAssertEqual(lab.transport, .moshOnly)
        XCTAssertEqual(lab.effectiveTransport, .moshOnly)
        XCTAssertEqual(lab.user, "ops")
        XCTAssertEqual(lab.identityFile, "~/.ssh/id_ed25519_ops")
        XCTAssertEqual(lab.hostKeys.count, 2)
        XCTAssertEqual(lab.moshServer, "/opt/homebrew/bin/mosh-server")
        XCTAssertEqual(lab.moshPorts, "60000:60100")
        XCTAssertFalse(lab.forwardLinks)
        XCTAssertFalse(lab.effectiveForwardLinks)

        // Default-omitted direct entry defaults to .mosh and suppresses forwardLinks.
        let minimal = entries[1]
        XCTAssertEqual(minimal.mode, .direct)
        XCTAssertNil(minimal.transport)
        XCTAssertEqual(minimal.effectiveTransport, .mosh)
        XCTAssertEqual(minimal.directBadgeLabel, "Direct · Mosh")
        XCTAssertFalse(minimal.forwardLinks)
        XCTAssertFalse(minimal.effectiveForwardLinks)

        // Existing thurmd entry defaults to .thurmd and preserves forwardLinks default true.
        let daemon = entries[2]
        XCTAssertEqual(daemon.mode, .thurmd)
        XCTAssertFalse(daemon.isDirect)
        XCTAssertTrue(daemon.forwardLinks)
        XCTAssertTrue(daemon.effectiveForwardLinks)

        // mosh_only + WireGuard is allowed (Mosh runs over thurm-wg UDP).
        let comboErr = DirectHostValidation.validateCombination(
            transport: .moshOnly,
            wireguard: "wg0",
            moshServer: nil,
            moshPorts: nil
        )
        XCTAssertNil(comboErr)
        // ssh + mosh_server must still be rejected.
        XCTAssertNotNil(DirectHostValidation.validateCombination(
            transport: .ssh,
            wireguard: "wg0",
            moshServer: "/usr/bin/mosh-server",
            moshPorts: nil
        ))
    }

    func testRemoteLayoutSyncAndCommandPaletteExclusionsForDirectHosts() {
        let host = "direct-sync-\(UUID().uuidString)"
        let daemonHost = "daemon-sync-\(UUID().uuidString)"
        Core.shared.setDirectHost(host, isDirect: true)
        defer { Core.shared.setDirectHost(host, isDirect: false) }

        let manager = SessionManager.shared
        let savedSessionReady = manager.sessionReady
        let savedWorkspaces = manager.workspaces
        let savedRemoteStates = manager.remoteLayoutStates
        let savedCallback = manager.onRemoteLayoutSaveForTesting
        defer {
            manager.sessionReady = savedSessionReady
            manager.workspaces = savedWorkspaces
            manager.remoteLayoutStates = savedRemoteStates
            manager.onRemoteLayoutSaveForTesting = savedCallback
        }

        manager.sessionReady = true
        let ws = Workspace(id: 1, name: host, host: host)
        manager.workspaces = [ws]
        var saveCalls: [HostId] = []
        manager.onRemoteLayoutSaveForTesting = { h, _, _ in
            saveCalls.append(h)
        }

        let incoming = Layout(
            windows: [
                WindowLayout(
                    frame: nil,
                    tabs: [TabLayout(title: nil, root: .pane(PaneKey(localHost, 1)), focused: 1, zoomed: nil)],
                    selectedTab: 0,
                    fullscreen: false,
                    workspace: 9
                )
            ],
            workspaces: [WorkspaceLayout(id: 9, name: "remote-override", lastActive: 10, tabs: [], selectedTab: 0)],
            quick: nil
        )
        manager.reconcileRemoteLayout(incoming, revision: 4, host: host)
        XCTAssertNil(manager.remoteLayoutStates[host])
        XCTAssertEqual(ws.name, host)

        manager.remoteLayoutStates[host] = RemoteLayoutSyncState(synced: true, revision: 4)
        manager.saveRemoteLayoutsNow(force: true)
        manager.saveRemoteLayout(for: host, force: true)
        manager.handleExternalRemoteLayoutChanged(host: host)
        manager.syncExternalRemoteLayout(host: host)
        XCTAssertTrue(saveCalls.isEmpty)

        // Command Palette: Hand Off & Forward Port exclude direct hosts.
        let connected = [host, daemonHost]
        let handoffEligible = SessionManager.paletteEligibleDaemonHosts(
            connectedRemotes: connected,
            isDirect: { Core.shared.isDirectHost($0) }
        )
        XCTAssertEqual(handoffEligible, [daemonHost])

        XCTAssertFalse(SessionManager.shouldShowForwardPortInPalette(
            focusedHost: host,
            connectedRemotes: connected,
            isDirect: { Core.shared.isDirectHost($0) }
        ))
        XCTAssertFalse(SessionManager.shouldShowForwardPortInPalette(
            focusedHost: localHost,
            connectedRemotes: [host],
            isDirect: { Core.shared.isDirectHost($0) }
        ))
        XCTAssertTrue(SessionManager.shouldShowForwardPortInPalette(
            focusedHost: daemonHost,
            connectedRemotes: connected,
            isDirect: { Core.shared.isDirectHost($0) }
        ))
    }

    func testAsyncCreatePaneCleanupForStaleSplitTargetAndDisconnectedEpoch() {
        let host = "direct-async-\(UUID().uuidString)"
        let target = PaneKey(host, 10)
        let orphan = PaneKey(host, 11)

        // 1. createPaneAsync fails cleanly when host is disconnected (never blocks).
        let exp = expectation(description: "createPaneAsync disconnected")
        SessionManager.shared.createPaneAsync(
            cols: 80,
            rows: 24,
            inheritFrom: nil,
            host: host,
            timeout: SessionManager.directCreatePaneTimeout
        ) { result in
            switch result {
            case .success:
                XCTFail("expected notConnected failure")
            case .failure(let err):
                XCTAssertTrue(err.localizedDescription.contains(host))
            }
            exp.fulfill()
        }
        wait(for: [exp], timeout: 2.0)

        // 2. Stale split target on same live epoch triggers ClosePane cleanup via AsyncPaneCompletionPolicy.
        XCTAssertEqual(
            AsyncPaneCompletionPolicy.decide(
                isTerminating: false,
                isConnected: true,
                expectedEpoch: 5,
                currentEpoch: 5,
                requiresController: true,
                controllerClosed: false,
                hasWindow: true,
                expectedWorkspaceID: 1,
                currentWorkspaceID: 1,
                requiredTargetPane: target,
                controllerPaneIDs: [PaneKey(host, 99)]
            ),
            .orphanClosePane
        )

        // 3. Disconnected / advanced epoch drops without sending ClosePane to the newer connection.
        XCTAssertEqual(
            AsyncPaneCompletionPolicy.decide(
                isTerminating: false,
                isConnected: false,
                expectedEpoch: 5,
                currentEpoch: 5,
                requiresController: true,
                controllerClosed: false,
                hasWindow: true,
                expectedWorkspaceID: 1,
                currentWorkspaceID: 1,
                requiredTargetPane: target,
                controllerPaneIDs: [target]
            ),
            .dropWithoutClose
        )
        XCTAssertEqual(
            AsyncPaneCompletionPolicy.decide(
                isTerminating: false,
                isConnected: true,
                expectedEpoch: 5,
                currentEpoch: 6,
                requiresController: true,
                controllerClosed: false,
                hasWindow: true,
                expectedWorkspaceID: 1,
                currentWorkspaceID: 1,
                requiredTargetPane: target,
                controllerPaneIDs: [target]
            ),
            .dropWithoutClose
        )

        // 4. SessionManager.validateOrCleanupAsyncPane never calls ClosePane on epoch mismatch.
        let sm = SessionManager.shared
        let savedTransport = sm.undoCloseTransport
        defer { sm.undoCloseTransport = savedTransport }
        @MainActor final class CloseRecorder {
            var closed: [PaneKey] = []
        }
        let recorder = CloseRecorder()
        sm.undoCloseTransport = UndoCloseTransport(
            isConnected: { $0 == host },
            supportsUndoClose: { _ in false },
            closePaneUndoableAsync: { _, _, c in c(false) },
            closePanesUndoableAsync: { _, _, _, c in c(false) },
            undoCloseAsync: { _, c in c(nil) },
            sendClosePane: { recorder.closed.append($0) },
            currentEventSeq: { _ in 0 }
        )

        let okMismatch = sm.validateOrCleanupAsyncPane(
            orphan,
            expectedEpoch: 999,
            controller: nil,
            requiresController: true
        )
        XCTAssertFalse(okMismatch)
        XCTAssertTrue(recorder.closed.isEmpty)
    }

    func testColdDirectConnectSuppressesGonePanesToastAndNeedsAttentionHaltsRetry() {
        XCTAssertFalse(SessionManager.shouldShowGonePanesToast(gone: 3, isDirectHost: true, fetchedCount: 0))
        XCTAssertTrue(SessionManager.shouldShowGonePanesToast(gone: 3, isDirectHost: true, fetchedCount: 1))
        XCTAssertTrue(SessionManager.shouldShowGonePanesToast(gone: 1, isDirectHost: false, fetchedCount: 0))

        let host = "direct-attn-\(UUID().uuidString)"
        Core.shared.setDirectHost(host, isDirect: true)
        defer {
            Remotes.shared.clearRetryState(host)
            Core.shared.setDirectHost(host, isDirect: false)
        }

        var scheduledDelays: [TimeInterval] = []
        let transient = DirectHostConnectError(
            kind: .failed,
            message: "network unreachable",
            fingerprint: nil,
            url: nil
        )
        Remotes.shared.connectDirectFailed(host, transient) { _, delay, _ in
            scheduledDelays.append(delay)
        }
        Remotes.shared.connectDirectFailed(host, transient) { _, delay, _ in
            scheduledDelays.append(delay)
        }
        XCTAssertEqual(scheduledDelays, [1.0, 2.0])
        XCTAssertNotNil(Remotes.shared.connectRetries[host])

        // Every attention-class failure must clear retries and transition to needs_attention.
        let attentionKinds: [DirectHostErrorKind] = [
            .unknownHostKey,
            .hostKeyChanged,
            .hostKeyRevoked,
            .unsupportedHostKey,
            .passphraseRequired,
            .badPassphrase,
            .keyRejected,
            .unsupportedProxyConfig,
            .unsafeAgentSocket,
            .authFailed,
        ]
        for kind in attentionKinds {
            XCTAssertTrue(kind.requiresAttention, "\(kind) must require attention")
            let err = DirectHostConnectError(kind: kind, message: "attn:\(kind.rawValue)", fingerprint: nil, url: nil)
            Remotes.shared.connectDirectFailed(host, err) { _, delay, _ in
                scheduledDelays.append(delay)
            }
            XCTAssertEqual(scheduledDelays.count, 2, "attention kind \(kind) must not schedule retry")
            XCTAssertNil(Remotes.shared.connectRetries[host])
            XCTAssertEqual(Remotes.shared.statuses[host]?.phase, "needs_attention")
            XCTAssertEqual(Remotes.shared.attentionError(for: host), err)
        }

        Remotes.shared.clearRetryState(host)
        XCTAssertNil(Remotes.shared.attentionError(for: host))
    }

    func testPrepareForTerminationCallsDisconnectAllAndWaitWithinDeadline() {
        let manager = SessionManager.shared
        let savedSessionReady = manager.sessionReady
        let savedIsTerminating = manager.isTerminating
        let savedQuitTerminates = manager.config.quitTerminates
        let savedTransport = manager.terminationTransport
        defer {
            manager.sessionReady = savedSessionReady
            manager.isTerminating = savedIsTerminating
            manager.config.quitTerminates = savedQuitTerminates
            manager.terminationTransport = savedTransport
        }

        @MainActor final class TerminationRecorder {
            var clearedAgentHosts: [HostId] = []
            var shutdownKillPanesCalls = 0
            var stopRemotesCalls = 0
            var clearRetainedCalls = 0
            var disconnectAllAndWaitTimeouts: [UInt64] = []
            var releaseSecureInputCalls = 0
            var events: [String] = []
        }
        let recorder = TerminationRecorder()
        manager.terminationTransport = TerminationTransport(
            clearAgentStreamHost: { recorder.clearedAgentHosts.append($0) },
            requestShutdownKillPanes: {
                recorder.shutdownKillPanesCalls += 1
                recorder.events.append("shutdownKillPanes")
            },
            stopRemotes: {
                recorder.stopRemotesCalls += 1
                recorder.events.append("stopRemotes")
            },
            clearRetained: {
                recorder.clearRetainedCalls += 1
                recorder.events.append("clearRetained")
            },
            disconnectAllAndWait: { timeoutMs in
                recorder.disconnectAllAndWaitTimeouts.append(timeoutMs)
                recorder.events.append("disconnectAllAndWait:\(timeoutMs)")
            },
            releaseSecureInput: {
                recorder.releaseSecureInputCalls += 1
                recorder.events.append("releaseSecureInput")
            }
        )

        manager.sessionReady = false
        manager.isTerminating = false
        manager.config.quitTerminates = false
        manager.prepareForTermination()

        XCTAssertTrue(manager.isTerminating)
        XCTAssertEqual(recorder.shutdownKillPanesCalls, 0)
        XCTAssertEqual(recorder.stopRemotesCalls, 1)
        XCTAssertEqual(recorder.clearRetainedCalls, 1)
        XCTAssertEqual(recorder.disconnectAllAndWaitTimeouts, [3500])
        XCTAssertEqual(recorder.releaseSecureInputCalls, 1)
        XCTAssertEqual(
            recorder.events,
            ["stopRemotes", "clearRetained", "disconnectAllAndWait:3500", "releaseSecureInput"]
        )

        // Now verify Core.disconnectAllAndWait(timeoutMs:) directly against an isolated Core
        // instance with both a fake direct client and a fake non-direct client.
        final class CoreDisconnectRecorder: @unchecked Sendable {
            let lock = NSLock()
            var disconnectedPtrs: [UInt] = []
            var disconnectAndWaitCalls: [(bits: UInt, timeoutMs: UInt64, offMainThread: Bool)] = []
            var cleanedHosts: [(HostId, Bool)] = []
        }
        let coreRec = CoreDisconnectRecorder()
        let directPtr = OpaquePointer(bitPattern: 0x1001)!
        let daemonPtr = OpaquePointer(bitPattern: 0x1002)!
        let directBits = UInt(bitPattern: UnsafeRawPointer(directPtr))
        let daemonBits = UInt(bitPattern: UnsafeRawPointer(daemonPtr))

        let core = Core(disconnectTransport: Core.DisconnectTransport(
            isDirectHost: { ptr in
                UInt(bitPattern: UnsafeRawPointer(ptr)) == directBits
            },
            disconnect: { ptr in
                coreRec.lock.withLock {
                    coreRec.disconnectedPtrs.append(UInt(bitPattern: UnsafeRawPointer(ptr)))
                }
            },
            disconnectAndWait: { ptr, timeoutMs in
                Thread.sleep(forTimeInterval: 0.06)
                coreRec.lock.withLock {
                    coreRec.disconnectAndWaitCalls.append((
                        bits: UInt(bitPattern: UnsafeRawPointer(ptr)),
                        timeoutMs: timeoutMs,
                        offMainThread: !Thread.isMainThread
                    ))
                }
            },
            cleanupHost: { host, notify in
                coreRec.lock.withLock {
                    coreRec.cleanedHosts.append((host, notify))
                }
            }
        ))

        let directHost = "direct-term-\(UUID().uuidString)"
        let daemonHost = "daemon-term-\(UUID().uuidString)"
        core.installConnectedClientForTesting(directPtr, host: directHost)
        core.installConnectedClientForTesting(daemonPtr, host: daemonHost)
        XCTAssertEqual(Set(core.connectedRemotes), Set([directHost, daemonHost]))

        let start = CFAbsoluteTimeGetCurrent()
        core.disconnectAllAndWait(timeoutMs: 3500)
        let elapsed = CFAbsoluteTimeGetCurrent() - start

        XCTAssertTrue(core.connectedRemotes.isEmpty)
        XCTAssertGreaterThanOrEqual(elapsed, 0.05, "disconnectAllAndWait must wait for direct teardown")
        XCTAssertLessThan(elapsed, 2.0)

        coreRec.lock.withLock {
            XCTAssertEqual(coreRec.disconnectedPtrs, [daemonBits])
            XCTAssertEqual(coreRec.disconnectAndWaitCalls.count, 1)
            XCTAssertEqual(coreRec.disconnectAndWaitCalls.first?.bits, directBits)
            XCTAssertEqual(coreRec.disconnectAndWaitCalls.first?.timeoutMs, 3500)
            XCTAssertEqual(coreRec.disconnectAndWaitCalls.first?.offMainThread, true)
            XCTAssertEqual(coreRec.cleanedHosts.count, 2)
        }

        // Verify bounded deadline when a direct host disconnect worker exceeds timeoutMs + 250ms.
        let slowFinished = DispatchSemaphore(value: 0)
        let slowCore = Core(disconnectTransport: Core.DisconnectTransport(
            isDirectHost: { _ in true },
            disconnect: { _ in },
            disconnectAndWait: { _, _ in
                Thread.sleep(forTimeInterval: 0.5)
                slowFinished.signal()
            },
            cleanupHost: { _, _ in }
        ))
        slowCore.installConnectedClientForTesting(directPtr, host: directHost)
        let slowStart = CFAbsoluteTimeGetCurrent()
        slowCore.disconnectAllAndWait(timeoutMs: 50)
        let slowElapsed = CFAbsoluteTimeGetCurrent() - slowStart
        XCTAssertGreaterThanOrEqual(slowElapsed, 0.25)
        XCTAssertLessThan(slowElapsed, 1.5, "disconnectAllAndWait must return at bounded deadline")
        XCTAssertEqual(slowFinished.wait(timeout: .now() + 2.0), .success)
    }

    func testDirectHostValidationRejectsLeadingDashMoshServerQuotesAndBidiScalars() {
        XCTAssertNotNil(DirectHostValidation.validateMoshServer("-"))
        XCTAssertNotNil(DirectHostValidation.validateMoshServer("-foo"))
        XCTAssertNotNil(DirectHostValidation.validateUser("alice'bob"))
        XCTAssertNotNil(DirectHostValidation.validateUser("alice\"bob"))
        XCTAssertNotNil(DirectHostValidation.validateUser("alice\\bob"))
        XCTAssertNotNil(DirectHostValidation.validateUser("alice\u{202E}bob"))
        XCTAssertNotNil(DirectHostValidation.validateUser("alice\u{0600}bob"))
        XCTAssertNotNil(DirectHostValidation.validateCombination(
            transport: .mosh,
            wireguard: nil,
            identityFile: "/tmp/id\u{202E}key"
        ))
    }
}
