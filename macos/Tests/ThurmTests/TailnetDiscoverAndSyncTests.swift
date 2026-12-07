import CryptoKit
import os
import XCTest
@testable import Thurm

@MainActor
final class TailnetDiscoverAndSyncTests: XCTestCase {
    override func tearDown() async throws {
        RemoteHosts.shared.remoteCallRunnerForTesting = nil
        RemoteHosts.shared.configuredRemoteStateLoaderForTesting = nil
        RemoteHosts.shared.reloadConfigAfterAdoptForTesting = nil
        RemoteHosts.shared.resetHostBookStateForTesting()
        try await super.tearDown()
    }

    // MARK: - Tailnet Peer Discovery

    func testDiscoveredTailnetPeerDecodingAndSuggestedName() throws {
        let json = """
        [
          {
            "name": "studio",
            "dns_name": "studio.tail1234.ts.net",
            "addrs": ["100.64.0.10"],
            "online": true,
            "status": "ready",
            "url": "wss://studio.tail1234.ts.net/v1/connect",
            "via": "node",
            "protocol": 18,
            "build": "0.37.0",
            "daemon_id": "daemon-studio-1",
            "already_saved": false
          },
          {
            "name": "legacy",
            "dns_name": "legacy.tail1234.ts.net",
            "addrs": ["100.64.0.11"],
            "online": true,
            "status": "protocol_mismatch",
            "url": "wss://legacy.tail1234.ts.net/v1/connect",
            "via": "system",
            "protocol": 17,
            "build": null,
            "daemon_id": null,
            "already_saved": false,
            "detail": "daemon speaks protocol 17 (this client speaks 18)"
          },
          {
            "name": "local",
            "dns_name": "local.tail1234.ts.net",
            "addrs": ["100.64.0.12"],
            "online": false,
            "status": "offline",
            "url": null,
            "via": null,
            "protocol": null,
            "build": null,
            "daemon_id": null,
            "already_saved": true,
            "detail": "peer is offline in Tailscale"
          }
        ]
        """

        let peers = try RemoteHosts.parseDiscoveredPeersResponse(json).get()
        XCTAssertEqual(peers.count, 3)

        XCTAssertEqual(peers[0].status, .ready)
        XCTAssertEqual(peers[0].connectAddress, "wss://studio.tail1234.ts.net/v1/connect")
        XCTAssertEqual(peers[0].suggestedHostName, "studio")
        XCTAssertEqual(peers[0].daemonId, "daemon-studio-1")
        XCTAssertEqual(peers[0].protocolVersion, 18)
        XCTAssertFalse(peers[0].alreadySaved)

        XCTAssertEqual(peers[1].status, .protocolMismatch)
        XCTAssertEqual(peers[1].protocolVersion, 17)
        XCTAssertEqual(peers[1].via, "system")
        XCTAssertNotNil(peers[1].detail)

        XCTAssertEqual(peers[2].status, .offline)
        XCTAssertTrue(peers[2].alreadySaved)
        XCTAssertEqual(peers[2].suggestedHostName, "remote-host", "must never suggest reserved 'local' name")
    }

    func testDiscoverTailnetRunsOffMainThreadAndHandlesErrors() throws {
        let sawBackgroundThread = OSAllocatedUnfairLock(initialState: false)
        let capturedOp = OSAllocatedUnfairLock<String?>(initialState: nil)

        RemoteHosts.shared.remoteCallRunnerForTesting = { requestJSON in
            sawBackgroundThread.withLock { $0 = !Thread.isMainThread }
            if let data = requestJSON.data(using: .utf8),
               let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                capturedOp.withLock { $0 = obj["op"] as? String }
            }
            return """
            [
              {
                "name": "mini",
                "dns_name": "mini.tail1234.ts.net",
                "addrs": ["100.64.0.22"],
                "online": true,
                "status": "ready",
                "url": "wss://mini.tail1234.ts.net/v1/connect",
                "via": "node",
                "protocol": 18,
                "build": "0.37.0",
                "daemon_id": "daemon-mini",
                "already_saved": false
              }
            ]
            """
        }

        let exp = expectation(description: "discoverTailnet completes")
        RemoteHosts.shared.discoverTailnet(includeNonThurm: false, includePlain: true) { result in
            switch result {
            case .success(let peers):
                XCTAssertEqual(peers.map(\.name), ["mini"])
            case .failure(let err):
                XCTFail("unexpected discovery error: \(err)")
            }
            exp.fulfill()
        }
        wait(for: [exp], timeout: 3)

        XCTAssertTrue(sawBackgroundThread.withLock { $0 }, "discover_tailnet FFI must run off main thread")
        XCTAssertEqual(capturedOp.withLock { $0 }, "discover_tailnet")
        XCTAssertEqual(RemoteHosts.shared.discoveredPeers.map(\.name), ["mini"])
        XCTAssertNil(RemoteHosts.shared.discoveryError)
        XCTAssertFalse(RemoteHosts.shared.discoveringTailnet)

        // Error response clears discoveredPeers and records discoveryError.
        RemoteHosts.shared.remoteCallRunnerForTesting = { _ in
            #"{"error":"Tailscale is not connected"}"#
        }
        let errExp = expectation(description: "discoverTailnet error")
        RemoteHosts.shared.discoverTailnet { result in
            guard case .failure(let err) = result else {
                return XCTFail("expected error")
            }
            XCTAssertEqual(err.message, "Tailscale is not connected")
            errExp.fulfill()
        }
        wait(for: [errExp], timeout: 3)
        XCTAssertTrue(RemoteHosts.shared.discoveredPeers.isEmpty)
        XCTAssertEqual(RemoteHosts.shared.discoveryError, "Tailscale is not connected")
    }

    // MARK: - Host-Book Sync, Events & Adoption Collisions

    func testSignedHostBookEventMonotonicRevisionAndAdoptionFiltering() throws {
        RemoteHosts.shared.updateConfiguredHostsForTesting(
            [
                RemoteHostEntry(name: "lab", target: "me@lab.example", mode: .direct),
                RemoteHostEntry(name: "prod", target: "me@prod.example", tailnet: "wss://prod.tail.ts.net/v1/connect", mode: .thurmd),
            ],
            daemonIds: ["daemon-prod"]
        )

        let eventRev5: [String: Any] = [
            "book_id": "mac-book-1",
            "revision": NSNumber(value: 5),
            "updated_at_ms": NSNumber(value: 1_700_000_005_000),
            "signing_pubkey": "BTestPubKey==",
            "signature": "SigRev5==",
            "records": [
                [
                    "id": "rec-local",
                    "name": "local-only",
                    "ssh_host_keys": [] as [String],
                    "tailnet_url": "wss://localonly.tail.ts.net/v1/connect",
                    "plain_urls": [] as [String],
                    "forward_links": false,
                    "enabled": true,
                    "rev": 1,
                    "updated_at_ms": 10,
                    "writer_id": "local",
                    "deleted": false,
                ],
                [
                    "id": "rec-self",
                    "name": "this-mac",
                    "daemon_id": "mac-book-1",
                    "ssh_host_keys": [] as [String],
                    "tailnet_url": "wss://mac.tail.ts.net/v1/connect",
                    "plain_urls": [] as [String],
                    "forward_links": false,
                    "enabled": true,
                    "rev": 1,
                    "updated_at_ms": 10,
                    "writer_id": "iphone-key",
                    "deleted": false,
                ],
                [
                    "id": "rec-deleted",
                    "name": "oldbox",
                    "ssh_host_keys": [] as [String],
                    "tailnet_url": "wss://oldbox.tail.ts.net/v1/connect",
                    "plain_urls": [] as [String],
                    "forward_links": false,
                    "enabled": true,
                    "rev": 2,
                    "updated_at_ms": 20,
                    "writer_id": "iphone-key",
                    "deleted": true,
                ],
                [
                    "id": "rec-already-prod",
                    "name": "prod-alias",
                    "daemon_id": "daemon-prod",
                    "ssh_host_keys": [] as [String],
                    "tailnet_url": "wss://prod.tail.ts.net/v1/connect",
                    "plain_urls": [] as [String],
                    "forward_links": false,
                    "enabled": true,
                    "rev": 1,
                    "updated_at_ms": 25,
                    "writer_id": "iphone-key",
                    "deleted": false,
                ],
                [
                    "id": "rec-direct-collision",
                    "name": "lab",
                    "daemon_id": "daemon-lab-thurmd",
                    "ssh_host_keys": [] as [String],
                    "tailnet_url": "wss://lab-daemon.tail.ts.net/v1/connect",
                    "plain_urls": [] as [String],
                    "forward_links": false,
                    "enabled": true,
                    "rev": 1,
                    "updated_at_ms": 30,
                    "writer_id": "iphone-key",
                    "deleted": false,
                ],
                [
                    "id": "rec-bad-name",
                    "name": "My Studio",
                    "daemon_id": "daemon-my-studio",
                    "ssh_host_keys": [] as [String],
                    "tailnet_url": "wss://studio.tail.ts.net/v1/connect",
                    "plain_urls": [] as [String],
                    "forward_links": false,
                    "enabled": true,
                    "rev": 1,
                    "updated_at_ms": 40,
                    "writer_id": "iphone-key",
                    "deleted": false,
                ],
            ],
        ]

        RemoteHosts.shared.handleHostBookUpdatedEvent(eventRev5)
        XCTAssertEqual(RemoteHosts.shared.hostBook?.revision, 5)

        let pending = RemoteHosts.shared.pendingHostBookAdoptions
        XCTAssertEqual(pending.map(\.id), ["rec-direct-collision", "rec-bad-name"])

        let directCollision = pending[0]
        XCTAssertTrue(directCollision.nameCollision)
        XCTAssertTrue(directCollision.isDirectCollision)
        XCTAssertTrue(directCollision.needsRename)
        XCTAssertEqual(directCollision.defaultAdoptedName, "lab-2")

        let badName = pending[1]
        XCTAssertFalse(badName.nameCollision)
        XCTAssertTrue(badName.invalidMacName)
        XCTAssertTrue(badName.needsRename)
        XCTAssertEqual(badName.defaultAdoptedName, "My-Studio")

        // Stale lower revision event for the same book_id must be ignored.
        var staleRev4 = eventRev5
        staleRev4["revision"] = NSNumber(value: 4)
        staleRev4["records"] = []
        RemoteHosts.shared.handleHostBookUpdatedEvent(staleRev4)
        XCTAssertEqual(RemoteHosts.shared.hostBook?.revision, 5)
        XCTAssertEqual(RemoteHosts.shared.pendingHostBookAdoptions.count, 2)

        // Dismissing hides that revision, but a newer rev re-surfaces it if not adopted.
        RemoteHosts.shared.dismissHostBookAdoption(badName)
        XCTAssertEqual(RemoteHosts.shared.pendingHostBookAdoptions.map(\.id), ["rec-direct-collision"])
    }

    func testPendingAdoptionsMatchesNonFirstPlainURLAndUserHostPortTargets() {
        let configured = [
            RemoteHostEntry(
                name: "plain-box",
                target: "",
                tailnet: "ws://100.64.0.55:8080/v1/connect",
                mode: .thurmd
            ),
            RemoteHostEntry(
                name: "ssh-user-port",
                target: "Me@BuildBox.Example:2222",
                tailnet: nil,
                mode: .thurmd
            ),
            RemoteHostEntry(
                name: "ssh-ipv6",
                target: "ops@[2001:db8::42]:2200",
                tailnet: nil,
                mode: .thurmd
            ),
        ]

        let book = SignedHostBook(
            bookId: "mac-book-dest-match",
            revision: 1,
            updatedAtMs: 1_700_000_000_000,
            signingPubkey: "BTest==",
            signature: "Sig==",
            records: [
                // Matches entry.tailnet via NON-first plain_urls element.
                SyncedHostRecord(
                    id: "rec-plain-second",
                    name: "plain-box-alias",
                    plainUrls: [
                        "ws://100.64.0.10:8080/v1/connect",
                        "WS://100.64.0.55:8080/v1/connect",
                    ],
                    writerId: "iphone-key"
                ),
                // Matches entry.target "Me@BuildBox.Example:2222" via bare ssh_host + matching ssh_user.
                SyncedHostRecord(
                    id: "rec-ssh-bare-host",
                    name: "buildbox",
                    sshHost: "buildbox.example",
                    sshUser: "me",
                    writerId: "iphone-key"
                ),
                // Matches entry.target "Me@BuildBox.Example:2222" via bare ssh_host with nil ssh_user.
                SyncedHostRecord(
                    id: "rec-ssh-host-no-user",
                    name: "buildbox-nouser",
                    sshHost: "buildbox.example",
                    writerId: "iphone-key"
                ),
                // Matches entry.target "ops@[2001:db8::42]:2200" via unbracketed IPv6 ssh_host.
                SyncedHostRecord(
                    id: "rec-ssh-ipv6",
                    name: "v6box",
                    sshHost: "2001:DB8::42",
                    sshUser: "ops",
                    writerId: "iphone-key"
                ),
                // Same host but explicitly different user account must NOT be deduplicated away.
                SyncedHostRecord(
                    id: "rec-ssh-diff-user",
                    name: "buildbox-deploy",
                    sshHost: "buildbox.example",
                    sshUser: "deploy",
                    writerId: "iphone-key"
                ),
            ]
        )

        let pending = RemoteHostAdoption.pendingAdoptions(from: book, configuredHosts: configured)
        XCTAssertEqual(pending.map(\.id), ["rec-ssh-diff-user"])
    }

    func testValidateMacRemoteNameRejectsUnsafeUnicodeScalarsAndReservedLocal() {
        XCTAssertNil(RemoteHostAdoption.validateMacRemoteName("devbox_01-a"))
        XCTAssertNil(RemoteHostAdoption.validateMacRemoteName(String(repeating: "a", count: 32)))

        for invalid in [
            "",
            "local",
            "LOCAL",
            "Local",
            String(repeating: "a", count: 33),
            "bad name",
            "bad.name",
            "café",
            "bad\u{200B}name",
            "bad\u{0600}name",
            "bad\nname",
        ] {
            XCTAssertNotNil(RemoteHostAdoption.validateMacRemoteName(invalid), "expected rejection for \(invalid.debugDescription)")
        }
    }

    func testAdoptHostBookRecordRejectsCollisionsAndDispatchesValidRecord() {
        RemoteHosts.shared.updateConfiguredHostsForTesting([
            RemoteHostEntry(name: "lab", target: "me@lab.example", mode: .direct),
        ])

        let rec = SyncedHostRecord(
            id: "rec-1",
            name: "lab",
            tailnetUrl: "wss://lab-daemon.tail.ts.net/v1/connect",
            daemonId: "daemon-lab-1",
            writerId: "iphone-key"
        )

        var runnerCalled = false
        RemoteHosts.shared.remoteCallRunnerForTesting = { _ in
            runnerCalled = true
            return #"{"name":"lab","adopted":true}"#
        }

        // 1. Adopting under colliding Direct host name fails closed before FFI.
        let collisionExp = expectation(description: "collision rejected")
        RemoteHosts.shared.adoptHostBookRecord(rec) { err in
            XCTAssertNotNil(err)
            XCTAssertTrue(err?.contains("Direct") == true, err ?? "")
            collisionExp.fulfill()
        }
        wait(for: [collisionExp], timeout: 2)
        XCTAssertFalse(runnerCalled)

        // 2. Adopting under reserved "local" fails closed before FFI.
        let localExp = expectation(description: "local name rejected")
        RemoteHosts.shared.adoptHostBookRecord(rec, asName: "LOCAL") { err in
            XCTAssertNotNil(err)
            localExp.fulfill()
        }
        wait(for: [localExp], timeout: 2)
        XCTAssertFalse(runnerCalled)

        // 3. Adopting under a clean renamed name dispatches Call::HostBookAdopt off main thread.
        let sentPayload = OSAllocatedUnfairLock<[String: Any]?>(initialState: nil)
        let ranOffMain = OSAllocatedUnfairLock(initialState: false)
        RemoteHosts.shared.remoteCallRunnerForTesting = { json in
            ranOffMain.withLock { $0 = !Thread.isMainThread }
            if let data = json.data(using: .utf8),
               let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                sentPayload.withLock { $0 = obj }
            }
            return #"{"name":"lab-daemon","adopted":true,"daemon_id":"daemon-lab-1"}"#
        }
        var reloaded = false
        RemoteHosts.shared.reloadConfigAfterAdoptForTesting = {
            reloaded = true
        }

        let okExp = expectation(description: "adopt succeeds")
        RemoteHosts.shared.adoptHostBookRecord(rec, asName: "lab-daemon") { err in
            XCTAssertNil(err)
            okExp.fulfill()
        }
        wait(for: [okExp], timeout: 3)

        XCTAssertTrue(ranOffMain.withLock { $0 })
        XCTAssertTrue(reloaded)
        let sent = sentPayload.withLock { $0 }
        XCTAssertEqual(sent?["op"] as? String, "host_book_adopt")
        let sentRecord = sent?["record"] as? [String: Any]
        XCTAssertEqual(sentRecord?["name"] as? String, "lab-daemon")
        XCTAssertEqual(sentRecord?["tailnet_url"] as? String, "wss://lab-daemon.tail.ts.net/v1/connect")
    }

    // MARK: - PairPhone Sync Key, Daemon ID, Trust Writer & Revocation

    func testPairingPayloadCarriesOptionalSyncKeyDaemonIDAndRemoteDaemonID() throws {
        var remote = try XCTUnwrap(PhonePairing.RemoteHost(json: [
            "name": "studio",
            "host": "studio.tail1234.ts.net",
            "port": 22,
            "user": "me",
            "host_keys": ["SHA256:studio"],
            "daemon_id": "daemon-studio",
            "sync_key": "BStudioSyncKey==",
        ] as [String: Any]))
        XCTAssertEqual(remote.daemonId, "daemon-studio")
        XCTAssertEqual(remote.syncKey, "BStudioSyncKey==")
        XCTAssertEqual(remote.payload["daemon_id"] as? String, "daemon-studio")

        let link = PhonePairing.payload(
            name: "macbook",
            host: "macbook.tail1234.ts.net",
            port: 22,
            user: "me",
            hostKeys: [],
            relay: nil,
            code: nil,
            remotes: [remote],
            tailnet: "wss://macbook.tail1234.ts.net/v1/connect",
            syncKey: "BMacSyncKey==",
            daemonID: "daemon-macbook"
        )

        let decoded = try decodePairingLink(link)
        XCTAssertEqual(decoded["sync_key"] as? String, "BMacSyncKey==")
        XCTAssertEqual(decoded["daemon_id"] as? String, "daemon-macbook")

        let remotes = try XCTUnwrap(decoded["remotes"] as? [[String: Any]])
        XCTAssertEqual(remotes.first?["daemon_id"] as? String, "daemon-studio")

        // Omitted when nil/empty (backward-compatible with older daemons).
        remote.daemonId = nil
        let legacyLink = PhonePairing.payload(
            name: "macbook",
            host: "macbook.tail1234.ts.net",
            port: 22,
            user: "me",
            hostKeys: ["SHA256:mac"],
            relay: nil,
            code: nil,
            remotes: [remote],
            syncKey: "",
            daemonID: nil
        )
        let legacyDecoded = try decodePairingLink(legacyLink)
        XCTAssertNil(legacyDecoded["sync_key"])
        XCTAssertNil(legacyDecoded["daemon_id"])
    }

    func testParseDeviceKeyAndRequestTrustHostBookWriter() throws {
        let priv = P256.Signing.PrivateKey()
        let x963 = priv.publicKey.x963Representation
        XCTAssertEqual(x963.count, 65)

        let sshBlob = encodeOpenSSHP256Blob(point: x963)
        let line = "ecdsa-sha2-nistp256 \(sshBlob.base64EncodedString()) thurm-ios:iPhone-16"

        let parsed = try XCTUnwrap(PhonePairing.parseDeviceKey(line))
        XCTAssertEqual(parsed.device, "iPhone-16")
        XCTAssertEqual(parsed.sec1Base64, x963.base64EncodedString())

        // Fails closed when disconnected.
        let discExp = expectation(description: "disconnected trust rejected")
        PhonePairing.requestTrustHostBookWriter(
            label: parsed.device,
            sec1Base64: parsed.sec1Base64,
            isConnected: { _ in false },
            hasCapability: { _, _ in true },
            sendRequest: { _, _, _, _ in XCTFail("must not send when disconnected") },
            done: { result in
                guard case .failure(let msg) = result else { return XCTFail("expected failure") }
                XCTAssertTrue(msg.contains("not connected"), msg)
                discExp.fulfill()
            }
        )
        wait(for: [discExp], timeout: 2)

        // Fails closed when daemon lacks host-book-sync capability.
        let capExp = expectation(description: "unsupported trust rejected")
        PhonePairing.requestTrustHostBookWriter(
            label: parsed.device,
            sec1Base64: parsed.sec1Base64,
            isConnected: { _ in true },
            hasCapability: { _, _ in false },
            sendRequest: { _, _, _, _ in XCTFail("must not send without capability") },
            done: { result in
                guard case .failure(let msg) = result else { return XCTFail("expected failure") }
                XCTAssertTrue(msg.contains("does not support"), msg)
                capExp.fulfill()
            }
        )
        wait(for: [capExp], timeout: 2)

        // Fails closed on invalid SEC1 public key.
        let badKeyExp = expectation(description: "invalid pubkey rejected")
        PhonePairing.requestTrustHostBookWriter(
            label: parsed.device,
            sec1Base64: Data(repeating: 0x42, count: 65).base64EncodedString(),
            isConnected: { _ in true },
            hasCapability: { _, _ in true },
            sendRequest: { _, _, _, _ in XCTFail("must not send invalid key") },
            done: { result in
                guard case .failure = result else { return XCTFail("expected failure") }
                badKeyExp.fulfill()
            }
        )
        wait(for: [badKeyExp], timeout: 2)

        // Sends exact HostBookTrustWriter request shape when connected + capable.
        var capturedRequest: [String: Any]?
        let okExp = expectation(description: "trust writer succeeds")
        PhonePairing.requestTrustHostBookWriter(
            label: parsed.device,
            sec1Base64: parsed.sec1Base64,
            addedAtMs: 1_700_000_000_123,
            isConnected: { $0 == localHost },
            hasCapability: { host, cap in host == localHost && cap == "host-book-sync" },
            sendRequest: { object, host, _, done in
                XCTAssertEqual(host, localHost)
                capturedRequest = object as? [String: Any]
                done("Ok")
            },
            done: { result in
                guard case .success = result else { return XCTFail("expected success") }
                okExp.fulfill()
            }
        )
        wait(for: [okExp], timeout: 2)

        let trustPayload = try XCTUnwrap(capturedRequest?["HostBookTrustWriter"] as? [String: Any])
        let writer = try XCTUnwrap(trustPayload["writer"] as? [String: Any])
        XCTAssertEqual(writer["label"] as? String, "iPhone-16")
        XCTAssertEqual(writer["pubkey"] as? String, parsed.sec1Base64)
        XCTAssertEqual((writer["added_at_ms"] as? NSNumber)?.uint64Value, 1_700_000_000_123)
    }

    func testPendingPushRevokesStorePersistsAndFlushesRevokePhoneAcrossDisconnects() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let authFile = dir.appendingPathComponent(".ssh/authorized_keys")
        try FileManager.default.createDirectory(at: authFile.deletingLastPathComponent(), withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let store = PhonePairing.PendingPushRevokesStore(file: dir.appendingPathComponent("pending-revokes.json"))
        let priv = P256.Signing.PrivateKey()
        let sshBlob = encodeOpenSSHP256Blob(point: priv.publicKey.x963Representation)
        let parsed = try XCTUnwrap(PhonePairing.parseDeviceKey("ecdsa-sha2-nistp256 \(sshBlob.base64EncodedString()) thurm-ios:iPad-Pro"))
        try PhonePairing.add(key: parsed.key, device: parsed.device, to: authFile)
        let device = try XCTUnwrap(PhonePairing.devices(in: authFile).first)

        // Revoking while daemon is disconnected removes SSH key and keeps pending RevokePhone entry.
        var revokeOutcome: PhonePairing.RevokeResult?
        PhonePairing.revokeLocalWithPushCleanup(
            device: device,
            in: authFile,
            pendingStore: store,
            revokePhone: { _, done in done(.failure("daemon disconnected")) },
            completion: { revokeOutcome = $0 }
        )
        guard case .revokedKeyPushPending = revokeOutcome else {
            return XCTFail("expected revokedKeyPushPending, got \(String(describing: revokeOutcome))")
        }

        // Simulate restart/reconnect with a fresh store instance reading the same 0600 file.
        let reloadedStore = PhonePairing.PendingPushRevokesStore(file: dir.appendingPathComponent("pending-revokes.json"))
        XCTAssertEqual(reloadedStore.pending(for: localHost), ["iPad-Pro"])

        var flushedNames: [String] = []
        let flushExp = expectation(description: "flush pending revokes on reconnect")
        PhonePairing.flushPendingPushRevokes(
            for: localHost,
            pendingStore: reloadedStore,
            isConnected: { $0 == localHost },
            revokePhone: { host, name, done in
                XCTAssertEqual(host, localHost)
                flushedNames.append(name)
                done(.success)
            },
            completion: { flushExp.fulfill() }
        )
        wait(for: [flushExp], timeout: 2)

        XCTAssertEqual(flushedNames, ["iPad-Pro"])
        XCTAssertEqual(reloadedStore.pending(for: localHost), [])
    }

    func testRefreshHostBookAndConfigStateDoNotRegressUnderConcurrentUpdates() throws {
        let refreshStarted = DispatchSemaphore(value: 0)
        let releaseRefresh = DispatchSemaphore(value: 0)

        RemoteHosts.shared.remoteCallRunnerForTesting = { _ in
            refreshStarted.signal()
            _ = releaseRefresh.wait(timeout: .now() + 2)
            return """
            {
              "book_id": "mac-book-race",
              "revision": 5,
              "updated_at_ms": 1700000005000,
              "signing_pubkey": "BTest==",
              "signature": "SigRev5==",
              "records": []
            }
            """
        }

        let refreshExp = expectation(description: "in-flight refresh completes")
        RemoteHosts.shared.refreshHostBook { result in
            guard case .success(let book) = result else {
                return XCTFail("expected success")
            }
            XCTAssertEqual(book.revision, 5)
            refreshExp.fulfill()
        }

        XCTAssertEqual(refreshStarted.wait(timeout: .now() + 2), .success)

        // Newer HostBookUpdated push arrives while rev-5 refresh is in flight.
        RemoteHosts.shared.handleHostBookUpdatedEvent([
            "book_id": "mac-book-race",
            "revision": NSNumber(value: 6),
            "updated_at_ms": NSNumber(value: 1_700_000_006_000),
            "signing_pubkey": "BTest==",
            "signature": "SigRev6==",
            "records": [
                [
                    "id": "rec-new",
                    "name": "newbox",
                    "daemon_id": "daemon-newbox",
                    "ssh_host_keys": [] as [String],
                    "tailnet_url": "wss://newbox.tail.ts.net/v1/connect",
                    "plain_urls": [] as [String],
                    "forward_links": false,
                    "enabled": true,
                    "rev": 1,
                    "updated_at_ms": 60,
                    "writer_id": "iphone-key",
                    "deleted": false,
                ],
            ],
        ])
        XCTAssertEqual(RemoteHosts.shared.hostBook?.revision, 6)
        XCTAssertEqual(RemoteHosts.shared.pendingHostBookAdoptions.map(\.id), ["rec-new"])

        releaseRefresh.signal()
        wait(for: [refreshExp], timeout: 3)

        // Rev-5 response must NOT overwrite rev-6 snapshot or drop rec-new.
        XCTAssertEqual(RemoteHosts.shared.hostBook?.revision, 6)
        XCTAssertEqual(RemoteHosts.shared.pendingHostBookAdoptions.map(\.id), ["rec-new"])

        // Now verify stale loadConfiguredRemoteState from an older handleLocalConfigChanged cannot regress newer state.
        let load1Started = DispatchSemaphore(value: 0)
        let releaseLoad1 = DispatchSemaphore(value: 0)
        let load1Returned = DispatchSemaphore(value: 0)
        let load2Returned = DispatchSemaphore(value: 0)
        let callIndex = OSAllocatedUnfairLock(initialState: 0)

        RemoteHosts.shared.configuredRemoteStateLoaderForTesting = {
            let idx = callIndex.withLock { n -> Int in
                n += 1
                return n
            }
            if idx == 1 {
                load1Started.signal()
                _ = releaseLoad1.wait(timeout: .now() + 2)
                defer { load1Returned.signal() }
                // Stale config snapshot: does NOT include rec-new's daemon-id yet.
                return (entries: [], daemonIds: Set<String>())
            }
            defer { load2Returned.signal() }
            // Newer config snapshot: already adopted daemon-newbox.
            return (
                entries: [RemoteHostEntry(name: "newbox", target: "", tailnet: "wss://newbox.tail.ts.net/v1/connect", mode: .thurmd)],
                daemonIds: ["daemon-newbox"]
            )
        }

        RemoteHosts.shared.handleLocalConfigChanged()
        XCTAssertEqual(load1Started.wait(timeout: .now() + 2), .success)

        // Second config reload finishes immediately with adopted daemon-newbox.
        RemoteHosts.shared.handleLocalConfigChanged()
        XCTAssertEqual(load2Returned.wait(timeout: .now() + 2), .success)
        let load2Applied = expectation(description: "newer config load applied on main")
        DispatchQueue.main.async { load2Applied.fulfill() }
        wait(for: [load2Applied], timeout: 2)
        XCTAssertTrue(RemoteHosts.shared.pendingHostBookAdoptions.isEmpty)

        // Release stale first load and verify it does NOT resurrect rec-new.
        releaseLoad1.signal()
        XCTAssertEqual(load1Returned.wait(timeout: .now() + 2), .success)
        let drainExp = expectation(description: "stale config load drained")
        DispatchQueue.main.async { drainExp.fulfill() }
        wait(for: [drainExp], timeout: 2)
        XCTAssertTrue(RemoteHosts.shared.pendingHostBookAdoptions.isEmpty)
    }

    func testHostBookWritersListingAndSyncWriterRevokeUsesPendingPushRevokesStore() throws {
        // 1. JSON decoding of Response::HostBookWriters
        let rawResp = JSON.decode("""
        {"HostBookWriters":[{"name":"iPhone 16","pubkey":"BTestWriterKey==","added_at_ms":4242}]}
        """)
        let decoded = try XCTUnwrap(PhonePairing.parseHostBookWritersResponse(rawResp))
        XCTAssertEqual(decoded, [
            PhonePairing.TrustedSyncWriter(name: "iPhone 16", pubkey: "BTestWriterKey==", addedAtMs: 4242),
        ])

        // 2. Request shape matches externally tagged serde Request::HostBookListWriters -> "\"HostBookListWriters\"".
        var encodedRequestJSON: String?
        let listExp = expectation(description: "list trusted sync writers")
        PhonePairing.requestTrustedSyncWriters(
            isConnected: { $0 == localHost },
            hasCapability: { $0 == localHost && $1 == "host-book-sync" },
            sendRequest: { obj, host, _, done in
                XCTAssertEqual(host, localHost)
                encodedRequestJSON = JSON.encode(obj)
                done(rawResp)
            },
            done: { result in
                guard case .success(let writers) = result else {
                    return XCTFail("expected success")
                }
                XCTAssertEqual(writers.map(\.name), ["iPhone 16"])
                listExp.fulfill()
            }
        )
        wait(for: [listExp], timeout: 2)
        XCTAssertEqual(encodedRequestJSON, "\"HostBookListWriters\"")

        // Older daemons without host-book-sync gracefully return empty list without sending RPC.
        let legacyExp = expectation(description: "legacy daemon returns empty writers")
        PhonePairing.requestTrustedSyncWriters(
            isConnected: { _ in true },
            hasCapability: { _, _ in false },
            sendRequest: { _, _, _, _ in XCTFail("must not send without host-book-sync") },
            done: { result in
                guard case .success(let writers) = result else {
                    return XCTFail("expected empty success")
                }
                XCTAssertTrue(writers.isEmpty)
                legacyExp.fulfill()
            }
        )
        wait(for: [legacyExp], timeout: 2)

        // 3. Revoking a Tailscale-only sync writer persists to PendingPushRevokesStore on failure and removes on success.
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let storeFile = dir.appendingPathComponent("pending-revokes.json")
        let store = PhonePairing.PendingPushRevokesStore(file: storeFile)
        let writer = PhonePairing.TrustedSyncWriter(name: "iPhone 16", pubkey: "BTestWriterKey==", addedAtMs: 4242)

        let offlineExp = expectation(description: "offline sync writer revoke queued")
        PhonePairing.revokeSyncWriterWithPushCleanup(
            writer,
            pendingStore: store,
            revokePhone: { name, done in
                XCTAssertEqual(name, "iPhone 16")
                done(.failure("daemon offline"))
            },
            completion: { result in
                guard case .revokedKeyPushPending = result else {
                    return XCTFail("expected queued pending revoke, got \(result)")
                }
                offlineExp.fulfill()
            }
        )
        wait(for: [offlineExp], timeout: 2)

        // Reload store from disk and verify flush cleans up on reconnect.
        let reloadedStore = PhonePairing.PendingPushRevokesStore(file: storeFile)
        XCTAssertEqual(reloadedStore.pending(for: localHost), ["iPhone 16"])

        var flushedNames: [String] = []
        let flushExp = expectation(description: "sync writer revoke flushed on reconnect")
        PhonePairing.flushPendingPushRevokes(
            for: localHost,
            pendingStore: reloadedStore,
            isConnected: { $0 == localHost },
            revokePhone: { _, name, done in
                flushedNames.append(name)
                done(.success)
            },
            completion: { flushExp.fulfill() }
        )
        wait(for: [flushExp], timeout: 2)
        XCTAssertEqual(flushedNames, ["iPhone 16"])
        XCTAssertEqual(reloadedStore.pending(for: localHost), [])

        // Direct online revoke inserts & removes cleanly.
        let onlineExp = expectation(description: "online sync writer revoke succeeds")
        PhonePairing.revokeSyncWriterWithPushCleanup(
            writer,
            pendingStore: reloadedStore,
            revokePhone: { _, done in done(.success) },
            completion: { result in
                guard case .revoked = result else {
                    return XCTFail("expected .revoked, got \(result)")
                }
                onlineExp.fulfill()
            }
        )
        wait(for: [onlineExp], timeout: 2)
        XCTAssertEqual(reloadedStore.pending(for: localHost), [])
    }

    // MARK: - Helpers

    private func decodePairingLink(_ link: String) throws -> [String: Any] {
        var b64 = String(link.dropFirst("thurm://pair?d=".count))
            .replacingOccurrences(of: "-", with: "+")
            .replacingOccurrences(of: "_", with: "/")
        b64 += String(repeating: "=", count: (4 - b64.count % 4) % 4)
        let data = try XCTUnwrap(Data(base64Encoded: b64))
        return try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    private func encodeOpenSSHP256Blob(point: Data) -> Data {
        func sshString(_ data: Data) -> Data {
            var out = Data()
            var len = UInt32(data.count).bigEndian
            out.append(Data(bytes: &len, count: 4))
            out.append(data)
            return out
        }
        var blob = Data()
        blob.append(sshString(Data("ecdsa-sha2-nistp256".utf8)))
        blob.append(sshString(Data("nistp256".utf8)))
        blob.append(sshString(point))
        return blob
    }
}
