import XCTest
@testable import Thurm

@MainActor
final class DirectHostLifecycleTests: XCTestCase {
    func testSettingsModelDirectRoundtripDefaultOmissionAndMoshOnlyWireGuardRejection() throws {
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

        // mosh_only + WireGuard must be rejected inline.
        let comboErr = DirectHostValidation.validateCombination(
            transport: .moshOnly,
            wireguard: "wg0",
            moshServer: nil,
            moshPorts: nil
        )
        XCTAssertNotNil(comboErr)
        XCTAssertTrue(comboErr?.localizedCaseInsensitiveContains("wireguard") == true)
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
        defer {
            manager.sessionReady = savedSessionReady
            manager.isTerminating = savedIsTerminating
            manager.config.quitTerminates = savedQuitTerminates
        }

        manager.sessionReady = false
        manager.config.quitTerminates = false
        let start = CFAbsoluteTimeGetCurrent()
        manager.prepareForTermination()
        let elapsed = CFAbsoluteTimeGetCurrent() - start
        XCTAssertTrue(manager.isTerminating)
        XCTAssertLessThan(elapsed, 4.0)

        // Direct disconnectAllAndWait(timeoutMs: 3500) is also safe and bounded.
        Core.shared.disconnectAllAndWait(timeoutMs: 3500)
        XCTAssertTrue(Core.shared.connectedRemotes.isEmpty)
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
