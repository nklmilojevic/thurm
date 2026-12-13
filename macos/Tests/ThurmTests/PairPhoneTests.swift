import XCTest
@testable import Thurm

@MainActor
final class PairPhoneTests: XCTestCase {
    private let deviceKey = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBCX3gCbaYfg5u9YLs2Wl/JueENke93ZHXviQRq40gOlkHjaEa1MveakIBTyg0/VVXe/fFWxV3pteMd9Pe1sUf8g= thurm-ios:iPhone"

    func testFingerprintMatchesSshKeygen() {
        // `ssh-keygen -lf` of this key.
        let line = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINx8GUwWGlzynTf2livkowYPZiyb97ww3S3Lhj7csFN+ host"
        XCTAssertEqual(PhonePairing.fingerprint(publicKeyLine: line),
                       "SHA256:YU6LvFHdTg1dnOOH+NqrecmSEjtnOCbFmqP7ct+qH0o")
    }

    func testAcceptsOnlyThurmDeviceKeys() {
        XCTAssertEqual(PhonePairing.validDeviceKey(deviceKey)?.device, "iPhone")
        XCTAssertNil(PhonePairing.validDeviceKey(deviceKey.replacingOccurrences(of: "thurm-ios:", with: "")))
        XCTAssertNil(PhonePairing.validDeviceKey("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINx8GUwWGlzynTf2livkowYPZiyb97ww3S3Lhj7csFN+ thurm-ios:x"))
        XCTAssertNil(PhonePairing.validDeviceKey("command=\"x\" " + deviceKey))
    }

    func testRejectsALineBreakSmugglingASecondKey() {
        let second = "ssh-ed25519\tAAAAC3NzaC1lZDI1NTE5AAAAINx8GUwWGlzynTf2livkowYPZiyb97ww3S3Lhj7csFN+\tx"
        XCTAssertNil(PhonePairing.validDeviceKey(deviceKey + "\n" + second))
        XCTAssertNil(PhonePairing.validDeviceKey(deviceKey.replacingOccurrences(of: "thurm-ios:", with: "thurm-ios:a\nb")))
        XCTAssertNil(PhonePairing.validDeviceKey(deviceKey.replacingOccurrences(of: "iPhone", with: "i\tPhone")))
    }

    func testRejectsAKeyBlobOfTheRightLengthThatIsNoKey() {
        let parts = deviceKey.split(separator: " ")
        let garbage = Data(repeating: 0x41, count: 104).base64EncodedString()
        XCTAssertNil(PhonePairing.validDeviceKey("\(parts[0]) \(garbage) \(parts[2])"))
        // The right header, but a point that is not on the curve.
        var blob = Data(base64Encoded: String(parts[1]))!
        blob[blob.count - 1] ^= 0xFF
        XCTAssertNil(PhonePairing.validDeviceKey("\(parts[0]) \(blob.base64EncodedString()) \(parts[2])"))
    }

    func testAnUnreadableFileIsNotReplaced() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let file = dir.appendingPathComponent(".ssh/authorized_keys")
        try FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        // Not UTF-8: unreadable as text.
        try Data([0x73, 0x73, 0x68, 0xFF, 0xFE, 0x0A]).write(to: file)
        let (key, device) = try XCTUnwrap(PhonePairing.validDeviceKey(deviceKey))
        XCTAssertThrowsError(try PhonePairing.add(key: key, device: device, to: file))
        XCTAssertThrowsError(try PhonePairing.revoke(.init(name: "x", line: "x"), in: file))
        XCTAssertEqual(try Data(contentsOf: file), Data([0x73, 0x73, 0x68, 0xFF, 0xFE, 0x0A]))
        // A missing file is an empty one.
        try FileManager.default.removeItem(at: file)
        try PhonePairing.add(key: key, device: device, to: file)
        XCTAssertEqual(PhonePairing.devices(in: file).map(\.name), ["iPhone"])
    }

    func testAddReplaceAndRevokeKeepOtherKeys() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let file = dir.appendingPathComponent(".ssh/authorized_keys")
        try FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
        try "ssh-ed25519 AAAA other@laptop\n".write(to: file, atomically: true, encoding: .utf8)
        defer { try? FileManager.default.removeItem(at: dir) }

        let (key, device) = try XCTUnwrap(PhonePairing.validDeviceKey(deviceKey))
        try PhonePairing.add(key: key, device: device, to: file)
        try PhonePairing.add(key: key, device: device, to: file)
        var devices = PhonePairing.devices(in: file)
        XCTAssertEqual(devices.map(\.name), ["iPhone"], "pairing again replaces the key")
        XCTAssertTrue(devices[0].line.hasPrefix("restrict,port-forwarding ecdsa-sha2-nistp256 "))
        let mode = try FileManager.default.attributesOfItem(atPath: file.path)[.posixPermissions] as? Int
        XCTAssertEqual(mode, 0o600)
        let dirEntries = try FileManager.default.contentsOfDirectory(atPath: file.deletingLastPathComponent().path)
            .filter { $0 != ".authorized_keys.thurm-lock" }
        XCTAssertEqual(dirEntries, ["authorized_keys"], "no temporary file left behind")

        try PhonePairing.revoke(devices[0], in: file)
        devices = PhonePairing.devices(in: file)
        XCTAssertTrue(devices.isEmpty)
        XCTAssertEqual(try String(contentsOf: file, encoding: .utf8), "ssh-ed25519 AAAA other@laptop\n")

        // Pairing the same public key under a unique name and then a generic name (and vice versa)
        // must deduplicate by key blob so revoking removes all access for that key.
        XCTAssertFalse(try PhonePairing.add(key: key, device: "iPhone-7f3a", to: file))
        XCTAssertFalse(try PhonePairing.add(key: key, device: "iPhone", to: file))
        devices = PhonePairing.devices(in: file)
        XCTAssertEqual(devices.map(\.name), ["iPhone"])
        XCTAssertFalse(try PhonePairing.add(key: key, device: "iPhone-7f3a", to: file))
        devices = PhonePairing.devices(in: file)
        XCTAssertEqual(devices.map(\.name), ["iPhone-7f3a"])
        // Replacing a different key under the same device name reports replacement so push
        // registrations for the previous phone are revoked.
        let otherKey = "ecdsa-sha2-nistp256 AAAAotherKeyBlobForSameNamePhone"
        XCTAssertTrue(try PhonePairing.add(key: otherKey, device: "iPhone-7f3a", to: file))
        devices = PhonePairing.devices(in: file)
        XCTAssertEqual(devices.map(\.name), ["iPhone-7f3a"])
        try PhonePairing.revoke(devices[0], in: file)
        XCTAssertTrue(PhonePairing.devices(in: file).isEmpty)
    }

    func testAFailedWriteChangesNothing() throws {
        try XCTSkipIf(getuid() == 0, "root writes into read-only directories")
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let ssh = dir.appendingPathComponent(".ssh")
        let file = ssh.appendingPathComponent("authorized_keys")
        try FileManager.default.createDirectory(at: ssh, withIntermediateDirectories: true)
        try "ssh-ed25519 AAAA other@laptop\n".write(to: file, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o500], ofItemAtPath: ssh.path)
        defer {
            try? FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: ssh.path)
            try? FileManager.default.removeItem(at: dir)
        }
        let (key, device) = try XCTUnwrap(PhonePairing.validDeviceKey(deviceKey))
        XCTAssertThrowsError(try PhonePairing.add(key: key, device: device, to: file))
        XCTAssertEqual(try String(contentsOf: file, encoding: .utf8), "ssh-ed25519 AAAA other@laptop\n")
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: ssh.path), ["authorized_keys"])
    }

    func testOnlyLinesThurmWroteAreDevices() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let file = dir.appendingPathComponent(".ssh/authorized_keys")
        try FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let (key, device) = try XCTUnwrap(PhonePairing.validDeviceKey(deviceKey))
        let lookalikes = """
        # retired: thurm-ios:iPhone
        ssh-ed25519 AAAAC3Nz admin thurm-ios:iPhone
        ssh-ed25519 AAAAC3Nz thurm-ios:iPhone
        restrict,port-forwarding \(key) extra thurm-ios:iPhone
        no-pty \(key) thurm-ios:iPhone

        """
        try lookalikes.write(to: file, atomically: true, encoding: .utf8)
        XCTAssertTrue(PhonePairing.devices(in: file).isEmpty)
        try PhonePairing.add(key: key, device: device, to: file)
        XCTAssertEqual(try String(contentsOf: file, encoding: .utf8),
                       lookalikes + "restrict,port-forwarding \(key) thurm-ios:iPhone\n",
                       "pairing again replaces only the line Thurm wrote")
        let devices = PhonePairing.devices(in: file)
        XCTAssertEqual(devices.map(\.name), ["iPhone"])
        try PhonePairing.revoke(devices[0], in: file)
        XCTAssertEqual(try String(contentsOf: file, encoding: .utf8), lookalikes)
    }

    func testPairingLinkRoundTrips() throws {
        let link = PhonePairing.payload(name: "studio", host: "studio.tail.ts.net", port: 22, user: "me",
                                        hostKeys: ["SHA256:abc"], relay: nil, code: nil)
        XCTAssertTrue(link.hasPrefix("thurm://pair?d="))
        var b64 = String(link.dropFirst("thurm://pair?d=".count))
            .replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        b64 += String(repeating: "=", count: (4 - b64.count % 4) % 4)
        let d = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(Data(base64Encoded: b64))) as? [String: Any])
        XCTAssertEqual(d["v"] as? Int, 1)
        XCTAssertEqual(d["host_keys"] as? [String], ["SHA256:abc"])
        XCTAssertNil(d["relay"])
        XCTAssertNil(d["remotes"], "no remote hosts, no key")
        XCTAssertNil(d["tailnet"], "not serving over Tailscale, no key")
    }

    func testPairingLinkCarriesTheTailnetAddress() throws {
        let link = PhonePairing.payload(name: "studio", host: "studio.tail.ts.net", port: 22, user: "me",
                                        hostKeys: ["SHA256:abc"], relay: nil, code: nil,
                                        tailnet: "wss://thurm.tail1234.ts.net/v1/connect")
        let d = try decode(link)
        let tailnet = try XCTUnwrap(d["tailnet"] as? [String: Any])
        XCTAssertEqual(tailnet["url"] as? String, "wss://thurm.tail1234.ts.net/v1/connect")
        XCTAssertEqual(d["host_keys"] as? [String], ["SHA256:abc"], "older apps still pair over ssh")
    }

    func testPairsWithoutHostKeysOnlyOverTailscale() {
        XCTAssertTrue(PhonePairing.canPair(host: "studio", hostKeys: ["SHA256:abc"], tailnet: nil))
        XCTAssertFalse(PhonePairing.canPair(host: "studio", hostKeys: [], tailnet: nil), "no way to trust it")
        XCTAssertFalse(PhonePairing.canPair(host: "", hostKeys: ["SHA256:abc"], tailnet: nil), "no address")
        XCTAssertTrue(PhonePairing.canPair(host: "studio", hostKeys: [],
                                           tailnet: "wss://thurm.tail1234.ts.net/v1/connect"))
        XCTAssertFalse(PhonePairing.canPair(host: "studio", hostKeys: [], tailnet: ""))
    }

    func testRejectsInvalidDeviceNamesAndInvalidLocalSSHPorts() throws {
        let keyPrefix = deviceKey.split(separator: " ").prefix(2).joined(separator: " ") + " "
        // Reject empty, overlong (>128 bytes), quotes, backslashes and control characters.
        for bad in [
            "",
            String(repeating: "a", count: 129),
            "Nikola's-iPhone",
            "phone\\name",
            "phone\u{7}",
            "a\"${x}",
            "a`b`",
        ] {
            XCTAssertNil(PhonePairing.validDeviceKey("\(keyPrefix)thurm-ios:\(bad)"), "expected rejection for '\(bad)'")
        }
        // Names from older app builds (the phone's own name, spaces as dashes) still pair.
        for old in ["Nikola’s-iPhone", "iPhone+work", "café"] {
            XCTAssertEqual(PhonePairing.validDeviceKey("\(keyPrefix)thurm-ios:\(old)")?.device, old)
        }
        // Accept valid 128-char boundary and allowed punctuation.
        let maxValid = String(repeating: "a", count: 128)
        XCTAssertEqual(PhonePairing.validDeviceKey("\(keyPrefix)thurm-ios:\(maxValid)")?.device, maxValid)
        XCTAssertEqual(PhonePairing.validDeviceKey("\(keyPrefix)thurm-ios:iPhone-15_Pro.local")?.device,
                       "iPhone-15_Pro.local")

        // Local SSH port validation boundaries in canPair.
        XCTAssertFalse(PhonePairing.canPair(host: "studio", port: 0, hostKeys: ["SHA256:abc"], tailnet: nil))
        XCTAssertTrue(PhonePairing.canPair(host: "studio", port: 1, hostKeys: ["SHA256:abc"], tailnet: nil))
        XCTAssertTrue(PhonePairing.canPair(host: "studio", port: 65535, hostKeys: ["SHA256:abc"], tailnet: nil))
        XCTAssertFalse(PhonePairing.canPair(host: "studio", port: 65536, hostKeys: ["SHA256:abc"], tailnet: nil))
        XCTAssertTrue(PhonePairing.canPair(host: "studio", port: 0, hostKeys: ["SHA256:abc"],
                                           tailnet: "wss://thurm.tail1234.ts.net/v1/connect"))

        // Invalid local SSH ports must strip host_keys from payload even when a tailnet route exists.
        for badPort in [0, -1, 65536] {
            let link = PhonePairing.payload(name: "studio", host: "studio.tail.ts.net", port: badPort,
                                            user: "me", hostKeys: ["SHA256:abc"], relay: nil, code: nil,
                                            tailnet: "wss://thurm.tail1234.ts.net/v1/connect")
            let d = try decode(link)
            XCTAssertEqual(d["host_keys"] as? [String], [], "invalid port \(badPort) must omit SSH host_keys")
            XCTAssertEqual(d["port"] as? Int, 22)
            XCTAssertNotNil(d["tailnet"])
        }
    }

    func testTailscaleStatusPairsOnlyOnceServingHTTPS() throws {
        var json: [String: Any] = [
            "state": "running", "hostname": "thurm", "dns_name": "thurm.tail1234.ts.net",
            "url": "wss://thurm.tail1234.ts.net/v1/connect", "allow_tailnet_members": false,
            "tags": [] as [String], "host_urls": [] as [String], "auth_url": NSNull(),
            "account": ["login_name": "me@example.com", "display_name": "Me"],
            "https": ["state": "provisioning", "error": NSNull()],
        ]
        let provisioning = try XCTUnwrap(TailscaleStatus(json: json))
        XCTAssertEqual(provisioning.account, "me@example.com")
        XCTAssertNil(provisioning.pairingURL, "no certificate yet")
        json["https"] = ["state": "ready"]
        XCTAssertEqual(TailscaleStatus(json: json)?.pairingURL, "wss://thurm.tail1234.ts.net/v1/connect")
        json["state"] = "needs_login"
        json["auth_url"] = "https://login.tailscale.com/a/x"
        let login = try XCTUnwrap(TailscaleStatus(json: json))
        XCTAssertNil(login.pairingURL)
        XCTAssertEqual(login.authURL?.host, "login.tailscale.com")
        XCTAssertNil(TailscaleStatus(json: ["hostname": "x"]), "no state")
    }

    private func decode(_ link: String) throws -> [String: Any] {
        var b64 = String(link.dropFirst("thurm://pair?d=".count))
            .replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        b64 += String(repeating: "=", count: (4 - b64.count % 4) % 4)
        return try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(Data(base64Encoded: b64))) as? [String: Any])
    }

    func testRemoteHostsParsedFromPairingHosts() throws {
        let ok = try XCTUnwrap(PhonePairing.RemoteHost(json: [
            "name": "devbox", "host": "10.0.0.5", "port": 2222, "user": "me",
            "host_keys": ["SHA256:a", "SHA256:b"], "socket": NSNull(), "proxy": "bastion",
        ] as [String: Any]))
        XCTAssertTrue(ok.included, "on by default with host keys")
        XCTAssertEqual(ok.port, 2222)
        XCTAssertEqual(ok.proxy, "bastion")
        XCTAssertNil(ok.socket)
        let unknown = try XCTUnwrap(PhonePairing.RemoteHost(json: [
            "name": "pi", "host": "pi", "port": 22, "user": "me", "host_keys": [] as [String],
            "error": "no known host key for pi: connect to it from this Mac once",
        ] as [String: Any]))
        XCTAssertFalse(unknown.included)
        XCTAssertFalse(unknown.inCode)
        XCTAssertNil(PhonePairing.RemoteHost(json: ["error": "x"]))
    }

    func testPairingLinkWithRemotesRoundTrips() throws {
        var devbox = PhonePairing.RemoteHost(name: "devbox", address: "devbox.tail.ts.net", port: 2222, user: "me",
                                             hostKeys: ["SHA256:dev"], socket: "/run/user/1000/thurm/thurmd.sock")
        devbox.address = " devbox.tail.ts.net "
        var unchecked = PhonePairing.RemoteHost(name: "nas", address: "nas", user: "admin", hostKeys: ["SHA256:nas"])
        unchecked.included = false
        let noKeys = PhonePairing.RemoteHost(name: "pi", address: "pi", user: "me", hostKeys: [],
                                             error: "no known host key for pi")
        var noAddress = PhonePairing.RemoteHost(name: "vm", address: "vm", user: "me", hostKeys: ["SHA256:vm"])
        noAddress.address = "  "
        let link = PhonePairing.payload(name: "studio", host: "studio.tail.ts.net", port: 22, user: "me",
                                        hostKeys: ["SHA256:abc"], relay: nil, code: nil,
                                        remotes: [devbox, unchecked, noKeys, noAddress])
        let d = try decode(link)
        let remotes = try XCTUnwrap(d["remotes"] as? [[String: Any]])
        XCTAssertEqual(remotes.count, 1, "unchecked hosts, and hosts without keys or an address, are left out")
        // Add Device Key authorizes the phone on exactly the hosts in the code.
        XCTAssertEqual(PhonePairing.keyHosts([devbox, unchecked, noKeys, noAddress]).map(\.name),
                       remotes.compactMap { $0["name"] as? String })
        let r = remotes[0]
        XCTAssertEqual(r["name"] as? String, "devbox")
        XCTAssertEqual(r["host"] as? String, "devbox.tail.ts.net")
        XCTAssertEqual(r["port"] as? Int, 2222)
        XCTAssertEqual(r["user"] as? String, "me")
        XCTAssertEqual(r["host_keys"] as? [String], ["SHA256:dev"])
        XCTAssertEqual(r["socket"] as? String, "/run/user/1000/thurm/thurmd.sock")
        XCTAssertEqual(Set(r.keys), ["name", "host", "port", "user", "host_keys", "socket"])
        XCTAssertEqual(d["host"] as? String, "studio.tail.ts.net", "the Mac stays the first host")
    }

    func testRemoteHostsCarryTheirTailnetAddress() throws {
        var devbox = PhonePairing.RemoteHost(name: "devbox", address: "devbox", user: "me", hostKeys: ["SHA256:dev"])
        devbox.setTailnet("wss://devbox.tail1234.ts.net/v1/connect")
        let link = PhonePairing.payload(name: "studio", host: "studio", port: 22, user: "me",
                                        hostKeys: ["SHA256:abc"], relay: nil, code: nil, remotes: [devbox])
        let r = try XCTUnwrap((try decode(link)["remotes"] as? [[String: Any]])?.first)
        let tailnet = try XCTUnwrap(r["tailnet"] as? [String: Any])
        XCTAssertEqual(tailnet["url"] as? String, "wss://devbox.tail1234.ts.net/v1/connect")
        XCTAssertEqual(r["host_keys"] as? [String], ["SHA256:dev"], "ssh stays the fallback")
        XCTAssertEqual(PhonePairing.keyHosts([devbox]).map(\.name), ["devbox"])
    }

    func testRemoteHostsWithoutHostKeysPairOnlyOverTailscale() throws {
        var bastion = PhonePairing.RemoteHost(name: "bastion", address: "bastion", user: "me", hostKeys: [],
                                              error: "no known host key for bastion: connect to it from this Mac once")
        XCTAssertFalse(bastion.inCode, "no way to trust it yet")
        bastion.setTailnet(nil)
        XCTAssertFalse(bastion.inCode, "an older daemon, or not serving over Tailscale")
        bastion.setTailnet("wss://bastion.tail1234.ts.net/v1/connect")
        XCTAssertTrue(bastion.included, "checked once it can be reached")
        XCTAssertTrue(bastion.inCode)
        let link = PhonePairing.payload(name: "studio", host: "studio", port: 22, user: "me",
                                        hostKeys: ["SHA256:abc"], relay: nil, code: nil, remotes: [bastion])
        let r = try XCTUnwrap((try decode(link)["remotes"] as? [[String: Any]])?.first)
        XCTAssertEqual(r["host_keys"] as? [String], [])
        XCTAssertNotNil(r["tailnet"])
        XCTAssertTrue(PhonePairing.keyHosts([bastion]).isEmpty, "no ssh there for the phone's key")

        var noAddress = bastion
        noAddress.address = "  "
        XCTAssertTrue(noAddress.inCode, "the phone needs no ssh address over Tailscale")
        var both = PhonePairing.RemoteHost(name: "devbox", address: "devbox", user: "me", hostKeys: ["SHA256:dev"])
        both.setTailnet("wss://devbox.tail1234.ts.net/v1/connect")
        both.address = ""
        let blank = PhonePairing.payload(name: "studio", host: "studio", port: 22, user: "me",
                                         hostKeys: ["SHA256:abc"], relay: nil, code: nil, remotes: [noAddress, both])
        let entries = try XCTUnwrap(try decode(blank)["remotes"] as? [[String: Any]])
        XCTAssertEqual(entries.compactMap { $0["name"] as? String }, ["bastion", "devbox"])
        XCTAssertEqual(entries[1]["host"] as? String, "")
        XCTAssertEqual(entries[1]["host_keys"] as? [String], [], "no ssh fallback without an address")
        XCTAssertNotNil(entries[1]["tailnet"])
        XCTAssertTrue(PhonePairing.keyHosts([noAddress, both]).isEmpty)

        var unchecked = bastion
        unchecked.included = false
        unchecked.setTailnet("wss://bastion.tail1234.ts.net/v1/connect")
        XCTAssertFalse(unchecked.inCode, "an address arriving again keeps the user's choice")
    }

    func testRemoteTailscaleStatusGivesTheAddressOnlyWhenServing() {
        let status: [String: Any] = [
            "state": "running", "hostname": "bastion", "url": "wss://bastion.tail1234.ts.net/v1/connect",
            "allow_tailnet_members": false, "tags": [] as [String], "host_urls": [] as [String],
            "https": ["state": "ready"],
        ]
        XCTAssertEqual(PhonePairing.tailnetRoutes(statusResponse: ["TailscaleStatus": status])?.url,
                       "wss://bastion.tail1234.ts.net/v1/connect")
        var off = status
        off["state"] = "off"
        XCTAssertNil(PhonePairing.tailnetRoutes(statusResponse: ["TailscaleStatus": off])?.url)
        XCTAssertNil(PhonePairing.tailnetRoutes(statusResponse: ["error": "the daemon does not know the request"]))
        XCTAssertNil(PhonePairing.tailnetRoutes(statusResponse: nil))
    }

    func testPairingLinkCarriesPlainTailnetRoutes() throws {
        let plain = ["ws://100.64.0.7:7297/v1/connect", "ws://thurm.hs.example:7297/v1/connect"]
        let link = PhonePairing.payload(name: "studio", host: "studio", port: 22, user: "me",
                                        hostKeys: [], relay: nil, code: nil, plain: plain)
        let d = try decode(link)
        XCTAssertEqual(d["tailnet_plain"] as? [String], plain)
        XCTAssertNil(d["tailnet"], "no HTTPS address, so no wss entry")
        let withoutPlain = try decode(PhonePairing.payload(name: "studio", host: "studio", port: 22, user: "me",
                                                           hostKeys: [], relay: nil, code: nil))
        XCTAssertNil(withoutPlain["tailnet_plain"], "the key is left out when there are no plain routes")
    }

    func testPlainRoutesAreWsOnlyUniqueAndAddressesFirst() {
        let routes = PhonePairing.plainRoutes([
            "ws://bastion.hs.example:7297/v1/connect", "ws://100.64.0.7:7297/v1/connect",
            "ws://100.64.0.7:7297/v1/connect", "wss://bastion.hs.example/v1/connect",
        ])
        XCTAssertEqual(routes, ["ws://100.64.0.7:7297/v1/connect", "ws://bastion.hs.example:7297/v1/connect"])
        XCTAssertEqual(PhonePairing.plainRoutes([
            "ws://bastion.hs.example:7297/v1/connect", "ws://[fd7a:115c:a1e0::1]:7297/v1/connect",
            "ws://100.64.0.7:7297/v1/connect",
        ]), [
            "ws://100.64.0.7:7297/v1/connect", "ws://[fd7a:115c:a1e0::1]:7297/v1/connect",
            "ws://bastion.hs.example:7297/v1/connect",
        ])
    }

    func testPlainRoutesPairWithoutHTTPS() {
        XCTAssertTrue(PhonePairing.canPair(host: "", hostKeys: [], tailnet: nil,
                                           plain: ["ws://100.64.0.7:7297/v1/connect"]))
        XCTAssertFalse(PhonePairing.canPair(host: "", hostKeys: [], tailnet: nil, plain: []))
    }

    func testRemoteHostTakesItsPlainRoutes() throws {
        var host = try XCTUnwrap(PhonePairing.RemoteHost(json: [
            "name": "bastion", "host": "", "user": "me", "host_keys": [] as [String],
        ]))
        XCTAssertFalse(host.inCode)
        host.setTailnet(nil, plain: ["ws://100.64.0.7:7297/v1/connect"])
        XCTAssertTrue(host.inCode)
        XCTAssertEqual(host.payload["tailnet_plain"] as? [String], ["ws://100.64.0.7:7297/v1/connect"])
    }

    func testAPlainRouteCountsAsATailnetRoute() throws {
        var json: [String: Any] = [
            "state": "running", "hostname": "thurm", "https": ["state": "certs_off"], "url": NSNull(),
            "host_urls": ["ws://100.64.0.7:7297/v1/connect"], "tags": [] as [String],
        ]
        XCTAssertTrue(try XCTUnwrap(TailscaleStatus(json: json)).hasTailnetRoute)
        json["host_urls"] = [] as [String]
        XCTAssertFalse(try XCTUnwrap(TailscaleStatus(json: json)).hasTailnetRoute)
    }

    func testTailscaleStatusOnAnotherCoordinationServer() throws {
        var json: [String: Any] = [
            "state": "running", "hostname": "thurm", "https": ["state": "unavailable"],
            "url": NSNull(), "control_url": "https://headscale.example", "allow_tailnet_members": false,
            "tags": [] as [String], "host_urls": ["ws://100.64.0.7:7297/v1/connect"],
            "node_urls": ["ws://100.64.0.9:7297/v1/connect"],
        ]
        let status = try XCTUnwrap(TailscaleStatus(json: json))
        XCTAssertTrue(status.hasCustomControl)
        XCTAssertEqual(status.serverName, "your coordination server")
        XCTAssertEqual(status.pairingPlain, ["ws://100.64.0.9:7297/v1/connect", "ws://100.64.0.7:7297/v1/connect"])
        XCTAssertNil(status.pairingURL)
        json["state"] = "off"
        XCTAssertEqual(TailscaleStatus(json: json)?.pairingPlain, [], "plain routes only while running")
        json["control_url"] = ""
        XCTAssertEqual(TailscaleStatus(json: json)?.serverName, "Tailscale")
    }

    func testQRCodeStaysScannableWithManyHosts() {
        XCTAssertEqual(PhonePairing.correctionLevel(remotes: 0), "M")
        XCTAssertEqual(PhonePairing.correctionLevel(remotes: 6), "M")
        XCTAssertEqual(PhonePairing.correctionLevel(remotes: 7), "L")
        let hosts = (0..<10).map {
            PhonePairing.RemoteHost(name: "host\($0)", address: "host\($0).tail1234.ts.net", user: "me",
                                    hostKeys: ["SHA256:YU6LvFHdTg1dnOOH+NqrecmSEjtnOCbFmqP7ct+qH0o"])
        }
        let link = PhonePairing.payload(name: "studio", host: "studio.tail1234.ts.net", port: 22, user: "me",
                                        hostKeys: ["SHA256:abc"], relay: "https://push.example", code: "x",
                                        remotes: hosts)
        XCTAssertNotNil(PhonePairing.qrImage(link, remotes: hosts.count))
    }

    func testLocalReplacementRecordsCleanupFirstFailsClosedAndRetries() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let file = dir.appendingPathComponent(".ssh/authorized_keys")
        try FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = PhonePairing.PendingPushRevokesStore(file: dir.appendingPathComponent("pending.json"))

        let (key1, device) = try XCTUnwrap(PhonePairing.validDeviceKey(deviceKey))
        let key2 = "ecdsa-sha2-nistp256 AAAAotherKeyBlobForReplacementPhone"
        let line = { (key: String) in "\(PhonePairing.keyOptions) \(key) \(PhonePairing.commentPrefix)\(device)" }
        let ready: () -> String? = { nil }
        func add(_ key: String, daemonReady: () -> String? = { nil },
                 revoke: @escaping (String, @escaping (PhonePairing.CleanupResult) -> Void) -> Void)
            -> PhonePairing.LocalKeyAddResult? {
            var result: PhonePairing.LocalKeyAddResult?
            PhonePairing.addWithPushCleanup(key: key, device: device, to: file, pendingStore: store,
                                            daemonReady: daemonReady, revokePhone: revoke,
                                            completion: { result = $0 })
            return result
        }

        // A new name needs no daemon.
        XCTAssertEqual(add(key1, daemonReady: { XCTFail("no daemon needed"); return nil },
                           revoke: { _, _ in XCTFail("nothing to revoke") }),
                       .added(replaced: false))

        // Replacing it with the daemon away changes nothing.
        let away = add(key2, daemonReady: { "this Mac's Thurm daemon is not connected" },
                       revoke: { _, _ in XCTFail("nothing to revoke") })
        guard case .failed(let why) = away else { return XCTFail("\(String(describing: away))") }
        XCTAssertTrue(why.contains("not connected"), why)
        XCTAssertEqual(PhonePairing.devices(in: file).map(\.line), [line(key1)])
        XCTAssertFalse(try store.contains(device))

        // The key changes and the revoke fails: the cleanup was recorded before the edit, and stays.
        var revoked: [String] = []
        let failed = add(key2) { name, done in
            XCTAssertEqual(try? store.contains(name), true, "recorded before the key file changed")
            done(.failure("timeout"))
        }
        guard case .failed(let msg) = failed else { return XCTFail("\(String(describing: failed))") }
        XCTAssertTrue(msg.contains("timeout"), msg)
        XCTAssertEqual(PhonePairing.devices(in: file).map(\.line), [line(key2)])
        XCTAssertTrue(try store.contains(device))

        // The same key again (nothing left to replace) finishes the cleanup.
        XCTAssertEqual(add(key2) { name, done in revoked.append(name); done(.success) },
                       .added(replaced: true))
        XCTAssertEqual(revoked, [device])
        XCTAssertFalse(try store.contains(device))
        XCTAssertEqual(add(key2, daemonReady: ready) { _, _ in XCTFail("done already") },
                       .added(replaced: false))

        // A record that can't be read stops the add, and is left as it is.
        let garbage = Data("not json".utf8)
        try garbage.write(to: dir.appendingPathComponent("pending.json"))
        let unreadable = add(key1) { _, _ in XCTFail("nothing may run") }
        guard case .failed(let why2) = unreadable else { return XCTFail("\(String(describing: unreadable))") }
        XCTAssertTrue(why2.contains("can't be read"), why2)
        XCTAssertEqual(try Data(contentsOf: dir.appendingPathComponent("pending.json")), garbage)
        XCTAssertEqual(PhonePairing.devices(in: file).map(\.line), [line(key2)])
    }

    func testRevokeLocalWithPushCleanupRecordsFirstPersistsAcrossFailureAndFlushes() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let file = dir.appendingPathComponent(".ssh/authorized_keys")
        try FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = PhonePairing.PendingPushRevokesStore(file: dir.appendingPathComponent("pending.json"))

        let (key, deviceName) = try XCTUnwrap(PhonePairing.validDeviceKey(deviceKey))
        try PhonePairing.add(key: key, device: deviceName, to: file)
        let device = try XCTUnwrap(PhonePairing.devices(in: file).first)

        // RevokePhone fails (daemon offline): pending cleanup recorded BEFORE key removal stays.
        var revokeResult: PhonePairing.RevokeResult?
        PhonePairing.revokeLocalWithPushCleanup(
            device: device,
            in: file,
            pendingStore: store,
            revokePhone: { name, done in
                XCTAssertEqual(try? store.contains(name, host: localHost), true,
                               "pending cleanup must be recorded before authorized_keys mutation")
                XCTAssertTrue(PhonePairing.devices(in: file).isEmpty, "SSH key must already be removed")
                done(.failure("daemon disconnected"))
            },
            completion: { revokeResult = $0 }
        )
        guard case .revokedKeyPushPending(let warn) = revokeResult else {
            return XCTFail("expected revokedKeyPushPending, got \(String(describing: revokeResult))")
        }
        XCTAssertTrue(warn.contains("daemon disconnected"), warn)
        XCTAssertEqual(store.pending(for: localHost), [deviceName])

        // Once the daemon connects, flushPendingPushRevokes clears it on "Ok".
        var flushed: [String] = []
        let doneExp = expectation(description: "flushed local pending revokes")
        PhonePairing.flushPendingPushRevokes(
            for: localHost,
            pendingStore: store,
            isConnected: { $0 == localHost },
            revokePhone: { host, name, done in
                XCTAssertEqual(host, localHost)
                flushed.append(name)
                done(.success)
            },
            completion: { doneExp.fulfill() }
        )
        wait(for: [doneExp], timeout: 2)
        XCTAssertEqual(flushed, [deviceName])
        XCTAssertFalse(try store.contains(deviceName, host: localHost))
    }

    func testRevokeRemoteWithPushCleanupRecordsPerHostAndFlushesOnConnect() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let store = PhonePairing.PendingPushRevokesStore(file: dir.appendingPathComponent("pending.json"))

        @MainActor
        final class RevokeResultHolder {
            var value: PhonePairing.RevokeResult?
        }
        let resultHolder = RevokeResultHolder()
        PhonePairing.revokeRemoteWithPushCleanup(
            host: "devbox",
            device: "iPhone",
            pendingStore: store,
            revokeRemoteKey: { host, name, done in
                XCTAssertEqual(try? store.contains(name, host: host), true,
                               "remote pending cleanup must be recorded before revoke_device")
                done(.success(()))
            },
            revokePhone: { _, _, done in
                done(.failure("offline"))
            },
            completion: { resultHolder.value = $0 }
        )
        guard case .revokedKeyPushPending = resultHolder.value else {
            return XCTFail("expected revokedKeyPushPending, got \(String(describing: resultHolder.value))")
        }
        XCTAssertEqual(store.pending(for: "devbox"), ["iPhone"])
        XCTAssertEqual(store.pending(for: localHost), [])

        // Disconnected flush leaves it pending.
        let offlineExp = expectation(description: "offline flush")
        PhonePairing.flushPendingPushRevokes(
            for: "devbox",
            pendingStore: store,
            isConnected: { _ in false },
            revokePhone: { _, _, _ in XCTFail("must not revoke while disconnected") },
            completion: { offlineExp.fulfill() }
        )
        wait(for: [offlineExp], timeout: 2)
        XCTAssertEqual(store.pending(for: "devbox"), ["iPhone"])

        // Connected flush completes and clears it.
        var flushed: [(HostId, String)] = []
        let onlineExp = expectation(description: "online flush")
        PhonePairing.flushPendingPushRevokes(
            for: "devbox",
            pendingStore: store,
            isConnected: { $0 == "devbox" },
            revokePhone: { host, name, done in
                flushed.append((host, name))
                done(.success)
            },
            completion: { onlineExp.fulfill() }
        )
        wait(for: [onlineExp], timeout: 2)
        XCTAssertEqual(flushed.count, 1)
        XCTAssertEqual(flushed.first?.0, "devbox")
        XCTAssertEqual(flushed.first?.1, "iPhone")
        XCTAssertEqual(store.pending(for: "devbox"), [])
    }

    func testPendingPushRevokesStoreDecodesLegacyAndPersistsMultiHost0600() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let file = dir.appendingPathComponent("pending.json")
        try Data(#"["OldPhone","SecondPhone"]"#.utf8).write(to: file)

        let store = PhonePairing.PendingPushRevokesStore(file: file)
        XCTAssertTrue(try store.contains("OldPhone"))
        XCTAssertTrue(try store.contains("SecondPhone", host: localHost))
        XCTAssertEqual(store.pending(for: localHost), ["OldPhone", "SecondPhone"])

        try store.insert("iPad", host: "studio")
        let reloaded = PhonePairing.PendingPushRevokesStore(file: file)
        XCTAssertEqual(reloaded.pending(for: localHost), ["OldPhone", "SecondPhone"])
        XCTAssertEqual(reloaded.pending(for: "studio"), ["iPad"])
        let mode = try FileManager.default.attributesOfItem(atPath: file.path)[.posixPermissions] as? Int
        XCTAssertEqual(mode, 0o600)
    }

    func testWritableSymlinkToOwnedRegularFileUpdatesTargetAndPreservesSymlink() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let ssh = dir.appendingPathComponent(".ssh")
        let dotfiles = dir.appendingPathComponent("dotfiles/ssh")
        try FileManager.default.createDirectory(at: ssh, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: dotfiles, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let target = dotfiles.appendingPathComponent("authorized_keys")
        let (key1, device1) = try XCTUnwrap(PhonePairing.validDeviceKey(deviceKey))
        let line1 = "\(PhonePairing.keyOptions) \(key1) \(PhonePairing.commentPrefix)\(device1)"
        try ("ssh-ed25519 AAAA other@laptop\n" + line1 + "\n").write(to: target, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: target.path)

        let symlink = ssh.appendingPathComponent("authorized_keys")
        try FileManager.default.createSymbolicLink(at: symlink, withDestinationURL: target)

        XCTAssertEqual(PhonePairing.devices(in: symlink).map(\.name), [device1])
        XCTAssertFalse(try PhonePairing.willReplaceDifferentKey(key: key1, device: device1, in: symlink))

        let key2 = "ecdsa-sha2-nistp256 AAAAotherKeyBlobForSymlinkTarget"
        XCTAssertTrue(try PhonePairing.willReplaceDifferentKey(key: key2, device: device1, in: symlink))
        XCTAssertTrue(try PhonePairing.add(key: key2, device: device1, to: symlink))

        let attrs = try FileManager.default.attributesOfItem(atPath: symlink.path)
        XCTAssertEqual(attrs[.type] as? FileAttributeType, .typeSymbolicLink)
        XCTAssertEqual(try FileManager.default.destinationOfSymbolicLink(atPath: symlink.path), target.path)
        let targetMode = try FileManager.default.attributesOfItem(atPath: target.path)[.posixPermissions] as? Int
        XCTAssertEqual(targetMode, 0o600)
        XCTAssertEqual(PhonePairing.devices(in: symlink).map(\.name), [device1])

        let added = try XCTUnwrap(PhonePairing.devices(in: symlink).first)
        XCTAssertTrue(added.line.contains(key2))
        try PhonePairing.revoke(added, in: symlink)
        XCTAssertTrue(PhonePairing.devices(in: symlink).isEmpty)
        XCTAssertEqual(try String(contentsOf: target, encoding: .utf8), "ssh-ed25519 AAAA other@laptop\n")
        let attrsAfterRevoke = try FileManager.default.attributesOfItem(atPath: symlink.path)
        XCTAssertEqual(attrsAfterRevoke[.type] as? FileAttributeType, .typeSymbolicLink)
        XCTAssertEqual(try FileManager.default.destinationOfSymbolicLink(atPath: symlink.path), target.path)
    }

    func testReadOnlySymlinkTargetShowsDevicesButRefusesAddAndRevokeWithClearError() throws {
        try XCTSkipIf(getuid() == 0, "root bypasses read-only POSIX permissions")
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let ssh = dir.appendingPathComponent(".ssh")
        let nixStore = dir.appendingPathComponent("nix-store")
        try FileManager.default.createDirectory(at: ssh, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: nixStore, withIntermediateDirectories: true)
        let target = nixStore.appendingPathComponent("authorized_keys")
        let (key, device) = try XCTUnwrap(PhonePairing.validDeviceKey(deviceKey))
        let line = "\(PhonePairing.keyOptions) \(key) \(PhonePairing.commentPrefix)\(device)"
        try (line + "\n").write(to: target, atomically: true, encoding: .utf8)
        let symlink = ssh.appendingPathComponent("authorized_keys")
        try FileManager.default.createSymbolicLink(at: symlink, withDestinationURL: target)

        defer {
            try? FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: nixStore.path)
            try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: target.path)
            try? FileManager.default.removeItem(at: dir)
        }

        // Case 1: Read-only file (0o444) in writable dir.
        try FileManager.default.setAttributes([.posixPermissions: 0o444], ofItemAtPath: target.path)
        let expectedTargetPath = realpath(target.path, nil).map { raw in
            defer { free(raw) }
            return String(cString: raw)
        } ?? target.path

        let listed = PhonePairing.devices(in: symlink)
        XCTAssertEqual(listed.map(\.name), [device], "paired phones on a read-only symlink must still be listed")

        let key2 = "ecdsa-sha2-nistp256 AAAAotherKeyBlobForReadOnlySymlink"
        XCTAssertThrowsError(try PhonePairing.add(key: key2, device: "AnotherPhone", to: symlink)) { err in
            guard case .readOnlySymlink(let path, let resolved)? = err as? PhonePairing.AuthorizedKeysError else {
                return XCTFail("expected readOnlySymlink, got \(err)")
            }
            XCTAssertEqual(path, symlink.path)
            XCTAssertEqual(resolved, expectedTargetPath)
            XCTAssertTrue(err.localizedDescription.contains("read-only symlink"))
            XCTAssertTrue(err.localizedDescription.contains("Nix") || err.localizedDescription.contains("Home Manager"))
        }
        XCTAssertThrowsError(try PhonePairing.revoke(.init(name: device, line: line), in: symlink)) { err in
            guard case .readOnlySymlink(let path, let resolved)? = err as? PhonePairing.AuthorizedKeysError else {
                return XCTFail("expected readOnlySymlink, got \(err)")
            }
            XCTAssertEqual(path, symlink.path)
            XCTAssertEqual(resolved, expectedTargetPath)
        }
        // Even if owned by another UID (like root/nixbld in /nix/store), read-only target still yields readOnlySymlink.
        XCTAssertThrowsError(
            try PhonePairing.resolveAuthorizedKeysTarget(symlink, forWriting: true, expectedUID: getuid() &+ 1)
        ) { err in
            guard case .readOnlySymlink? = err as? PhonePairing.AuthorizedKeysError else {
                return XCTFail("expected readOnlySymlink for unowned read-only target, got \(err)")
            }
        }

        // Case 2: Writable file permissions (0o644) inside read-only directory (0o555), e.g. Nix store dir.
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: target.path)
        try FileManager.default.setAttributes([.posixPermissions: 0o555], ofItemAtPath: nixStore.path)
        XCTAssertEqual(PhonePairing.devices(in: symlink).map(\.name), [device])
        XCTAssertThrowsError(try PhonePairing.add(key: key2, device: "AnotherPhone", to: symlink)) { err in
            guard case .readOnlySymlink? = err as? PhonePairing.AuthorizedKeysError else {
                return XCTFail("expected readOnlySymlink for read-only parent dir, got \(err)")
            }
        }
        XCTAssertThrowsError(try PhonePairing.revoke(.init(name: device, line: line), in: symlink)) { err in
            guard case .readOnlySymlink? = err as? PhonePairing.AuthorizedKeysError else {
                return XCTFail("expected readOnlySymlink for read-only parent dir, got \(err)")
            }
        }

        // Push-cleanup wrappers surface the read-only symlink error cleanly and keep pending store clean.
        let store = PhonePairing.PendingPushRevokesStore(file: dir.appendingPathComponent("pending.json"))
        var revokeRes: PhonePairing.RevokeResult?
        PhonePairing.revokeLocalWithPushCleanup(
            device: .init(name: device, line: line),
            in: symlink,
            pendingStore: store,
            revokePhone: { _, _ in XCTFail("daemon revoke must not run when file edit failed") },
            completion: { revokeRes = $0 }
        )
        guard case .failed(let revokeMsg) = revokeRes else {
            return XCTFail("expected .failed, got \(String(describing: revokeRes))")
        }
        XCTAssertTrue(revokeMsg.contains("read-only symlink"), revokeMsg)
        XCTAssertFalse(try store.contains(device))

        let attrs = try FileManager.default.attributesOfItem(atPath: symlink.path)
        XCTAssertEqual(attrs[.type] as? FileAttributeType, .typeSymbolicLink)
        XCTAssertEqual(try String(contentsOf: target, encoding: .utf8), line + "\n")
    }

    func testInvalidSymlinkTargetsAreRejectedAndLeaveTargetUntouched() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let ssh = dir.appendingPathComponent(".ssh")
        try FileManager.default.createDirectory(at: ssh, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let (key, device) = try XCTUnwrap(PhonePairing.validDeviceKey(deviceKey))
        let line = "\(PhonePairing.keyOptions) \(key) \(PhonePairing.commentPrefix)\(device)"
        let symlink = ssh.appendingPathComponent("authorized_keys")

        // 1. Symlink to directory.
        let subdir = dir.appendingPathComponent("some-dir")
        try FileManager.default.createDirectory(at: subdir, withIntermediateDirectories: true)
        try FileManager.default.createSymbolicLink(at: symlink, withDestinationURL: subdir)
        XCTAssertTrue(PhonePairing.devices(in: symlink).isEmpty)
        XCTAssertThrowsError(try PhonePairing.add(key: key, device: device, to: symlink)) { err in
            guard case .invalidSymlinkTarget(let path, let reason)? = err as? PhonePairing.AuthorizedKeysError else {
                return XCTFail("expected invalidSymlinkTarget, got \(err)")
            }
            XCTAssertEqual(path, symlink.path)
            XCTAssertTrue(reason.contains("regular file"), reason)
        }
        XCTAssertThrowsError(try PhonePairing.revoke(.init(name: device, line: line), in: symlink)) { err in
            XCTAssertTrue(err is PhonePairing.AuthorizedKeysError, "got \(err)")
        }
        XCTAssertEqual((try FileManager.default.attributesOfItem(atPath: symlink.path))[.type] as? FileAttributeType,
                       .typeSymbolicLink)

        // 2. Dangling symlink.
        try FileManager.default.removeItem(at: symlink)
        let missing = dir.appendingPathComponent("does-not-exist")
        try FileManager.default.createSymbolicLink(at: symlink, withDestinationURL: missing)
        XCTAssertTrue(PhonePairing.devices(in: symlink).isEmpty)
        XCTAssertThrowsError(try PhonePairing.add(key: key, device: device, to: symlink)) { err in
            guard case .invalidSymlinkTarget(let path, let reason)? = err as? PhonePairing.AuthorizedKeysError else {
                return XCTFail("expected invalidSymlinkTarget, got \(err)")
            }
            XCTAssertEqual(path, symlink.path)
            XCTAssertTrue(reason.contains("missing"), reason)
        }
        XCTAssertThrowsError(try PhonePairing.revoke(.init(name: device, line: line), in: symlink)) { err in
            guard case .invalidSymlinkTarget? = err as? PhonePairing.AuthorizedKeysError else {
                return XCTFail("expected invalidSymlinkTarget, got \(err)")
            }
        }
        XCTAssertFalse(FileManager.default.fileExists(atPath: missing.path))

        // 3. Symlink to FIFO (non-regular file).
        try FileManager.default.removeItem(at: symlink)
        let fifo = dir.appendingPathComponent("pipe")
        XCTAssertEqual(mkfifo(fifo.path, 0o600), 0)
        try FileManager.default.createSymbolicLink(at: symlink, withDestinationURL: fifo)
        XCTAssertTrue(PhonePairing.devices(in: symlink).isEmpty)
        XCTAssertThrowsError(try PhonePairing.add(key: key, device: device, to: symlink)) { err in
            guard case .invalidSymlinkTarget(_, let reason)? = err as? PhonePairing.AuthorizedKeysError else {
                return XCTFail("expected invalidSymlinkTarget, got \(err)")
            }
            XCTAssertTrue(reason.contains("regular file"), reason)
        }

        // 4. Symlink to writable regular file not owned by expectedUID.
        try FileManager.default.removeItem(at: symlink)
        let unowned = dir.appendingPathComponent("other-users-file")
        try (line + "\n").write(to: unowned, atomically: true, encoding: .utf8)
        try FileManager.default.createSymbolicLink(at: symlink, withDestinationURL: unowned)
        XCTAssertThrowsError(
            try PhonePairing.resolveAuthorizedKeysTarget(symlink, forWriting: true, expectedUID: getuid() &+ 1)
        ) { err in
            guard case .invalidSymlinkTarget(let path, let reason)? = err as? PhonePairing.AuthorizedKeysError else {
                return XCTFail("expected invalidSymlinkTarget, got \(err)")
            }
            XCTAssertEqual(path, symlink.path)
            XCTAssertTrue(reason.contains("not owned"), reason)
            XCTAssertTrue(err.localizedDescription.contains("symlink"))
        }
        XCTAssertEqual(try String(contentsOf: unowned, encoding: .utf8), line + "\n")
    }

    func testStrictSymlinkGuardsStayEnforcedForLockFileAndPendingStore() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let ssh = dir.appendingPathComponent(".ssh")
        try FileManager.default.createDirectory(at: ssh, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let file = ssh.appendingPathComponent("authorized_keys")
        let target = dir.appendingPathComponent("victim.txt")
        try "untouched\n".write(to: target, atomically: true, encoding: .utf8)

        let lockFile = ssh.appendingPathComponent(".authorized_keys.thurm-lock")
        try FileManager.default.createSymbolicLink(at: lockFile, withDestinationURL: target)

        let (key, device) = try XCTUnwrap(PhonePairing.validDeviceKey(deviceKey))
        XCTAssertThrowsError(try PhonePairing.add(key: key, device: device, to: file)) { err in
            XCTAssertEqual((err as? POSIXError)?.code, .ELOOP)
        }
        XCTAssertEqual(try String(contentsOf: target, encoding: .utf8), "untouched\n")

        let pendingSymlink = dir.appendingPathComponent("pending.json")
        try FileManager.default.createSymbolicLink(at: pendingSymlink, withDestinationURL: target)
        let store = PhonePairing.PendingPushRevokesStore(file: pendingSymlink)
        XCTAssertThrowsError(try store.contains(device)) { err in
            XCTAssertEqual((err as? POSIXError)?.code, .ELOOP)
        }
        XCTAssertThrowsError(try store.insert(device)) { err in
            XCTAssertEqual((err as? POSIXError)?.code, .ELOOP)
        }
        XCTAssertEqual(try String(contentsOf: target, encoding: .utf8), "untouched\n")
    }

    func testRunProcessOutputTimesOutCleanly() {
        let start = Date()
        let out = PhonePairing.runProcessOutput(executable: "/bin/sleep", arguments: ["10"], timeout: 0.2)
        let elapsed = Date().timeIntervalSince(start)
        XCTAssertNil(out)
        XCTAssertLessThan(elapsed, 1.0)
    }

    func testWithFileLockRejectsNonRegularLockFileWithEINVAL() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let ssh = dir.appendingPathComponent(".ssh")
        try FileManager.default.createDirectory(at: ssh, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let file = ssh.appendingPathComponent("authorized_keys")
        let lockFile = ssh.appendingPathComponent(".authorized_keys.thurm-lock")
        XCTAssertEqual(mkfifo(lockFile.path, 0o600), 0)

        let (key, device) = try XCTUnwrap(PhonePairing.validDeviceKey(deviceKey))
        XCTAssertThrowsError(try PhonePairing.add(key: key, device: device, to: file)) { err in
            XCTAssertEqual((err as? POSIXError)?.code, .EINVAL)
        }
    }

    // MARK: - Iroh Pairing & Settings Tests

    private let validIrohIdA = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6"
    private let validIrohIdB = "1b4b2c3d4e5f60718293a4b5c6d7e8f90123456789abcdef0123456789abcdef"

    func testValidIrohEndpointIdEnforcesStrictUnicodeScalars() {
        XCTAssertEqual(PhonePairing.validIrohEndpointId(validIrohIdA), validIrohIdA)
        XCTAssertEqual(PhonePairing.validIrohEndpointId("  \(validIrohIdA)  "), validIrohIdA)

        // Reject uppercase, wrong lengths, non-hex, all-zeros.
        XCTAssertNil(PhonePairing.validIrohEndpointId(validIrohIdA.uppercased()))
        XCTAssertNil(PhonePairing.validIrohEndpointId(String(validIrohIdA.dropLast())))
        XCTAssertNil(PhonePairing.validIrohEndpointId(validIrohIdA + "0"))
        XCTAssertNil(PhonePairing.validIrohEndpointId(String(repeating: "g", count: 64)))
        XCTAssertNil(PhonePairing.validIrohEndpointId(String(repeating: "0", count: 64)))
        XCTAssertNil(PhonePairing.validIrohEndpointId(""))

        // Reject control, format/bidi, and line-separator scalars.
        XCTAssertNil(PhonePairing.validIrohEndpointId(validIrohIdA + "\0"))
        XCTAssertNil(PhonePairing.validIrohEndpointId(validIrohIdA + "\n"))
        XCTAssertNil(PhonePairing.validIrohEndpointId(validIrohIdA + "\t"))
        XCTAssertNil(PhonePairing.validIrohEndpointId(validIrohIdA + "\u{202E}"))
        XCTAssertNil(PhonePairing.validIrohEndpointId(validIrohIdA + "\u{0600}"))
        XCTAssertNil(PhonePairing.validIrohEndpointId(validIrohIdA + "\u{200B}"))
        XCTAssertNil(PhonePairing.validIrohEndpointId(validIrohIdA + "\u{2028}"))
        XCTAssertNil(PhonePairing.validIrohEndpointId("\u{FEFF}" + validIrohIdA))
    }

    func testParseDeviceRegistrationHandlesSshOnlyIrohOnlyCombinedAndRejectsAbuse() throws {
        // 1. SSH-only registration.
        let sshOnly = try XCTUnwrap(PhonePairing.parseDeviceRegistration(deviceKey))
        XCTAssertNotNil(sshOnly.sshKey)
        XCTAssertNil(sshOnly.irohEndpointId)
        XCTAssertEqual(sshOnly.device, "iPhone")
        XCTAssertNotNil(sshOnly.sec1Base64)

        // 2. Iroh-only registration.
        let irohLine = "thurm-iroh:\(validIrohIdA) iPhone"
        let irohOnly = try XCTUnwrap(PhonePairing.parseDeviceRegistration(irohLine))
        XCTAssertNil(irohOnly.sshKey)
        XCTAssertEqual(irohOnly.irohEndpointId, validIrohIdA)
        XCTAssertEqual(irohOnly.device, "iPhone")
        XCTAssertNil(irohOnly.sec1Base64)

        // 3. Combined SSH + Iroh (LF, CRLF, leading/trailing blank lines, both line orders).
        let combined1 = try XCTUnwrap(PhonePairing.parseDeviceRegistration("\n  \n\(deviceKey)\n\(irohLine)\n  \n"))
        XCTAssertEqual(combined1.sshKey, sshOnly.sshKey)
        XCTAssertEqual(combined1.irohEndpointId, validIrohIdA)
        XCTAssertEqual(combined1.device, "iPhone")
        XCTAssertEqual(combined1.sec1Base64, sshOnly.sec1Base64)

        let combined2 = try XCTUnwrap(PhonePairing.parseDeviceRegistration("\r\n\(irohLine)\r\n\(deviceKey)\r\n\r\n"))
        XCTAssertEqual(combined2.sshKey, sshOnly.sshKey)
        XCTAssertEqual(combined2.irohEndpointId, validIrohIdA)
        XCTAssertEqual(combined2.device, "iPhone")

        // 4. Reject mismatched device names.
        let mismatched = "\(deviceKey)\nthurm-iroh:\(validIrohIdA) iPad"
        XCTAssertNil(PhonePairing.parseDeviceRegistration(mismatched))

        // 5. Reject multi-line injection, extra lines, duplicate lines, empty middle line.
        XCTAssertNil(PhonePairing.parseDeviceRegistration("\(deviceKey)\n\(irohLine)\nssh-ed25519 AAAA evil"))
        XCTAssertNil(PhonePairing.parseDeviceRegistration("\(deviceKey)\n\(deviceKey)"))
        XCTAssertNil(PhonePairing.parseDeviceRegistration("\(irohLine)\n\(irohLine)"))
        XCTAssertNil(PhonePairing.parseDeviceRegistration("\(deviceKey)\n\n\(irohLine)"))

        // 6. Reject malformed Iroh ID or control/bidi/format scalars.
        XCTAssertNil(PhonePairing.parseDeviceRegistration("thurm-iroh:\(validIrohIdA.uppercased()) iPhone"))
        XCTAssertNil(PhonePairing.parseDeviceRegistration("thurm-iroh:\(validIrohIdA) iPhone\u{202E}"))
        XCTAssertNil(PhonePairing.parseDeviceRegistration("thurm-iroh:\(validIrohIdA) i\tPhone"))
        XCTAssertNil(PhonePairing.parseDeviceRegistration("\(deviceKey)\u{2028}\(irohLine)"))
    }

    func testValidIrohRelayURLMatchesDaemonRulesForLongPathsAndAtInPath() {
        // 513..2048 byte URL accepted (previously rejected at 512).
        let longPath = String(repeating: "a", count: 700)
        let longURL = "https://relay.example.com/\(longPath)"
        XCTAssertGreaterThan(longURL.utf8.count, 512)
        XCTAssertEqual(PhonePairing.validIrohRelayURL(longURL), longURL)

        // Exact 2048 bytes accepted; 2049 bytes rejected.
        let prefix = "https://relay.example.com/"
        let exact2048 = prefix + String(repeating: "x", count: 2048 - prefix.utf8.count)
        XCTAssertEqual(exact2048.utf8.count, 2048)
        XCTAssertEqual(PhonePairing.validIrohRelayURL(exact2048), exact2048)
        XCTAssertNil(PhonePairing.validIrohRelayURL(exact2048 + "y"))

        // `@` in path is accepted; `@` in authority (userinfo) is rejected.
        let pathAt = "https://relay.example.com/v1/@team/relay"
        XCTAssertEqual(PhonePairing.validIrohRelayURL(pathAt), pathAt)
        XCTAssertNil(PhonePairing.validIrohRelayURL("https://user@relay.example.com/v1"))

        // Scheme normalized to lowercase; IPv4/IPv6/ports validated; query/fragment/backslash rejected.
        XCTAssertEqual(PhonePairing.validIrohRelayURL("HTTPS://relay.example.com:8443/path"), "https://relay.example.com:8443/path")
        XCTAssertEqual(PhonePairing.validIrohRelayURL("https://[2001:db8::1]:443/relay"), "https://[2001:db8::1]:443/relay")
        XCTAssertNil(PhonePairing.validIrohRelayURL("http://relay.example.com"))
        XCTAssertNil(PhonePairing.validIrohRelayURL("https://relay.example.com/path?q=1"))
        XCTAssertNil(PhonePairing.validIrohRelayURL("https://relay.example.com/path#frag"))
        XCTAssertNil(PhonePairing.validIrohRelayURL("https://relay.example.com/a\\b"))
        XCTAssertNil(PhonePairing.validIrohRelayURL("https://xn--bcher-kva.example/relay"))
        XCTAssertNil(PhonePairing.validIrohRelayURL("https://foo.123/relay"))
    }

    func testIrohRouteAndRemoteHostPayloadDistinguishManageableAndUnmanageableIrohHosts() throws {
        // Running IrohStatus with valid EndpointId and custom relay.
        let runningResp: [String: Any] = [
            "IrohStatus": [
                "enabled": true,
                "running": true,
                "endpoint_id": validIrohIdA,
                "relay_url": "https://relay.example.com/@prod/relay",
                "paired_peers": [
                    ["name": "iPhone", "endpoint_id": validIrohIdB, "source": "paired"],
                ],
            ],
        ]
        let route = try XCTUnwrap(PhonePairing.irohRoute(statusResponse: runningResp))
        XCTAssertEqual(route.endpointId, validIrohIdA)
        XCTAssertEqual(route.relayUrl, "https://relay.example.com/@prod/relay")

        // Stopped listener or older daemon error returns nil.
        let stoppedResp: [String: Any] = [
            "IrohStatus": [
                "enabled": true,
                "running": false,
                "endpoint_id": validIrohIdA,
            ],
        ]
        XCTAssertNil(PhonePairing.irohRoute(statusResponse: stoppedResp))
        XCTAssertNil(PhonePairing.irohRoute(statusResponse: ["error": "does not know the request"]))

        // 1. Unmanageable Iroh-only remote (no SSH management route) must NOT be usable or auto-included.
        let unmanageableJson: [String: Any] = [
            "name": "studio-iroh-only",
            "host": "",
            "port": 22,
            "user": "",
            "host_keys": [String](),
            "can_manage_iroh": false,
            "error": "studio-iroh-only has no SSH management route",
            "iroh": [
                "endpoint_id": validIrohIdA,
                "relay_url": "https://relay.example.com",
            ],
        ]
        let unmanageable = try XCTUnwrap(PhonePairing.RemoteHost(json: unmanageableJson))
        XCTAssertFalse(unmanageable.hasSSH)
        XCTAssertTrue(unmanageable.hasIroh)
        XCTAssertFalse(unmanageable.canManageIroh)
        XCTAssertFalse(unmanageable.canPairIroh)
        // Manually authorized Iroh-only hosts CAN enter the QR pairing code, while staying out of
        // automatic SSH-based irohHosts(...) and surfacing in manualIrohHosts(...).
        XCTAssertTrue(unmanageable.usable)
        XCTAssertTrue(unmanageable.included)
        XCTAssertTrue(unmanageable.inCode)
        XCTAssertEqual(PhonePairing.irohHosts([unmanageable]), [])
        XCTAssertEqual(PhonePairing.manualIrohHosts([unmanageable]), [unmanageable])
        let manualIrohPayload = try XCTUnwrap(unmanageable.payload["iroh"] as? [String: Any])
        XCTAssertEqual(manualIrohPayload["endpoint_id"] as? String, validIrohIdA)

        // 2. Manageable Iroh remote (SSH target configured for admin, even without phone SSH keys).
        let manageableJson: [String: Any] = [
            "name": "studio",
            "host": "",
            "port": 22,
            "user": "",
            "host_keys": [String](),
            "can_manage_iroh": true,
            "management_key": "remote:studio\0me@studio:22\0",
            "error": "no known host key for studio",
            "iroh": [
                "endpoint_id": validIrohIdA,
                "relay_url": "https://relay.example.com",
            ],
        ]
        let host = try XCTUnwrap(PhonePairing.RemoteHost(json: manageableJson))
        XCTAssertFalse(host.hasSSH)
        XCTAssertTrue(host.hasIroh)
        XCTAssertTrue(host.canManageIroh)
        XCTAssertTrue(host.canPairIroh)
        XCTAssertTrue(host.usable)
        XCTAssertTrue(host.included)
        XCTAssertTrue(host.inCode)
        XCTAssertEqual(host.managementKey, "remote:studio\0me@studio:22\0")
        XCTAssertEqual(PhonePairing.keyHosts([host]), [])
        XCTAssertEqual(PhonePairing.irohHosts([host]), [host])

        let payload = host.payload
        let irohObj = try XCTUnwrap(payload["iroh"] as? [String: Any])
        XCTAssertEqual(irohObj["endpoint_id"] as? String, validIrohIdA)
        XCTAssertEqual(irohObj["relay_url"] as? String, "https://relay.example.com")
        XCTAssertEqual(payload["host_keys"] as? [String], [])

        // Mac-level canPair & payload work for Iroh-only Mac without SSH or Tailscale.
        XCTAssertTrue(PhonePairing.canPair(host: "", port: 22, hostKeys: [], tailnet: nil, plain: [], irohEndpointId: validIrohIdA))
        let link = PhonePairing.payload(
            name: "Mac",
            host: "",
            port: 22,
            user: "me",
            hostKeys: [],
            relay: nil,
            code: nil,
            remotes: [host, unmanageable],
            irohEndpointId: validIrohIdB,
            irohRelayUrl: "https://relay2.example.com"
        )
        var b64 = String(link.dropFirst("thurm://pair?d=".count))
            .replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        b64 += String(repeating: "=", count: (4 - b64.count % 4) % 4)
        let decoded = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(Data(base64Encoded: b64))) as? [String: Any])
        let topIroh = try XCTUnwrap(decoded["iroh"] as? [String: Any])
        XCTAssertEqual(topIroh["endpoint_id"] as? String, validIrohIdB)
        XCTAssertEqual(topIroh["relay_url"] as? String, "https://relay2.example.com")
        let decodedRemotes = try XCTUnwrap(decoded["remotes"] as? [[String: Any]])
        XCTAssertEqual(decodedRemotes.map { $0["name"] as? String }, ["studio", "studio-iroh-only"])

        // RemoteHostEntry decodes Iroh target, RemoteStatus & TransportKind map "iroh".
        let entry = try XCTUnwrap(RemoteHostEntry(json: [
            "name": "studio",
            "host": "",
            "enabled": true,
            "iroh": ["endpoint_id": validIrohIdA, "relay_url": "https://relay.example.com"],
        ]))
        XCTAssertTrue(entry.hasIroh)
        XCTAssertEqual(entry.irohEndpointId, validIrohIdA)
        XCTAssertEqual(entry.irohRelayUrl, "https://relay.example.com")
        XCTAssertEqual(RemoteStatus(name: "studio", host: "", phase: "connected", transport: "iroh").transportLabel, "Iroh")
        XCTAssertEqual(TransportKind(remoteTransport: "iroh"), .iroh)
        XCTAssertEqual(TransportKind.iroh.label, "Iroh")

        // visibleLocalIrohOnlyPeers hides phones already covered by SSH or sync-only writers.
        let peers = [
            IrohPeerEntry(name: "iPhone", endpointId: validIrohIdA, source: "paired"),
            IrohPeerEntry(name: "iPad", endpointId: validIrohIdB, source: "paired"),
            IrohPeerEntry(name: "desktop", endpointId: validIrohIdB, source: "config"),
        ]
        let visible = PhonePairing.visibleLocalIrohOnlyPeers(
            loadingLocalData: false,
            devices: [PhonePairing.Device(name: "iPhone", line: "line")],
            trustedSyncWriters: [],
            irohPeers: peers
        )
        XCTAssertEqual(visible.map(\.name), ["iPad"])
    }

    @MainActor
    func testIrohServiceInvalidatesStatusOnDisconnectIgnoresStaleEpochsUsesIrohRevokeAndSurfacesClientError() {
        var connected = true
        var epoch = 1
        var sentObjects: [Any] = []
        var capturedCompletion: (@MainActor @Sendable (Any?) -> Void)?
        var clientIdResult: Result<String, RemoteCallError> = .failure(RemoteCallError("iroh-client.key has mode 0644"))

        let service = IrohService(
            isConnected: { _ in connected },
            connectionEpoch: { _ in epoch },
            sendRequest: { obj, _, _, completion in
                sentObjects.append(obj)
                capturedCompletion = completion
            },
            loadClientEndpointId: { clientIdResult }
        )

        // 1. Successful IrohStatus populates pairingRoute.
        service.refreshStatus()
        capturedCompletion?([
            "IrohStatus": [
                "enabled": true,
                "running": true,
                "endpoint_id": validIrohIdA,
                "paired_peers": [
                    ["name": "iPhone", "endpoint_id": validIrohIdB, "source": "paired"],
                ],
            ],
        ])
        XCTAssertEqual(service.status?.pairingRoute?.endpointId, validIrohIdA)

        // 2. Disconnect clears cached status so pairingRoute is never stale.
        connected = false
        epoch += 1
        service.refreshStatus()
        XCTAssertNil(service.status)
        XCTAssertNil(service.status?.pairingRoute)
        XCTAssertNotNil(service.unavailable)

        // 3. Reconnect, issue request in epoch 2, then bump to epoch 3 before reply arrives: stale reply ignored.
        connected = true
        service.refreshStatus()
        let staleCompletion = capturedCompletion
        epoch += 1
        staleCompletion?([
            "IrohStatus": [
                "enabled": true,
                "running": true,
                "endpoint_id": validIrohIdA,
            ],
        ])
        XCTAssertNil(service.status, "reply from older connection epoch must be discarded")

        // 4. revokePeer sends IrohRevokePeer (NOT RevokePhone) and handles IrohRevokeOutcome
        // (clean revoke, still_statically_allowed warning, and legacy IrohStatus fallback).
        var revokeErr: String? = "sentinel"
        service.revokePeer(name: "iPhone") { err in
            revokeErr = err
        }
        let lastReq = sentObjects.last as? [String: Any]
        XCTAssertNotNil(lastReq?["IrohRevokePeer"], "IrohService.revokePeer must send IrohRevokePeer, not RevokePhone")
        XCTAssertNil(lastReq?["RevokePhone"])
        capturedCompletion?([
            "IrohRevokeOutcome": [
                "removed_paired": 1,
                "revoked_endpoint_ids": [validIrohIdB],
                "still_statically_allowed": [],
                "status": [
                    "enabled": true,
                    "running": true,
                    "endpoint_id": validIrohIdA,
                    "paired_peers": [],
                ],
            ],
        ])
        XCTAssertNil(revokeErr)
        XCTAssertNil(service.failure)
        XCTAssertEqual(service.status?.pairedPeers, [])

        var staticWarn: String?
        service.revokePeer(name: "iPhone") { err in
            staticWarn = err
        }
        capturedCompletion?([
            "IrohRevokeOutcome": [
                "removed_paired": 1,
                "revoked_endpoint_ids": [],
                "still_statically_allowed": [validIrohIdB],
                "status": [
                    "enabled": true,
                    "running": true,
                    "endpoint_id": validIrohIdA,
                    "paired_peers": [
                        ["name": "iPhone", "endpoint_id": validIrohIdB, "source": "config"],
                    ],
                ],
            ],
        ])
        XCTAssertNotNil(staticWarn)
        XCTAssertTrue(staticWarn?.contains("[[iroh.listen.peers]]") == true)
        XCTAssertEqual(service.failure, staticWarn)
        XCTAssertEqual(service.status?.pairedPeers.count, 1)

        var legacyErr: String? = "sentinel"
        service.revokePeer(name: "iPhone") { err in
            legacyErr = err
        }
        capturedCompletion?([
            "IrohStatus": [
                "enabled": true,
                "running": true,
                "endpoint_id": validIrohIdA,
                "paired_peers": [],
            ],
        ])
        XCTAssertNil(legacyErr)
        XCTAssertNil(service.failure)
        XCTAssertEqual(service.status?.pairedPeers, [])

        // 5. Client identity lookup failure clears clientEndpointId and surfaces clientEndpointError.
        let exp = expectation(description: "client id error")
        service.refreshClientEndpointId()
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) {
            exp.fulfill()
        }
        wait(for: [exp], timeout: 2)
        XCTAssertNil(service.clientEndpointId)
        XCTAssertEqual(service.clientEndpointError, "iroh-client.key has mode 0644")

        clientIdResult = .success(validIrohIdB)
        let exp2 = expectation(description: "client id recovery")
        service.refreshClientEndpointId()
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) {
            exp2.fulfill()
        }
        wait(for: [exp2], timeout: 2)
        XCTAssertEqual(service.clientEndpointId, validIrohIdB)
        XCTAssertNil(service.clientEndpointError)
    }

    func testIrohPeerDisplayGroupsMakeDuplicateNameRevocationExplicit() {
        let peers = [
            IrohPeerEntry(name: "iPhone", endpointId: validIrohIdA, source: "paired"),
            IrohPeerEntry(name: "iPhone", endpointId: validIrohIdB, source: "paired"),
            IrohPeerEntry(name: "iPhone", endpointId: validIrohIdA, source: "config"),
        ]
        let groups = IrohPeerEntry.displayGroups(from: peers)
        XCTAssertEqual(groups.count, 2)
        XCTAssertEqual(groups[0].name, "iPhone")
        XCTAssertEqual(groups[0].endpointIds, [validIrohIdA, validIrohIdB])
        XCTAssertTrue(groups[0].canRevoke)
        XCTAssertTrue(groups[0].revokeConfirmationTitle.contains("2 keys"))
        XCTAssertTrue(groups[0].revokeConfirmationMessage.contains(IrohPeerEntry.abbreviatedEndpointId(validIrohIdA)))
        XCTAssertTrue(groups[0].revokeConfirmationMessage.contains(IrohPeerEntry.abbreviatedEndpointId(validIrohIdB)))
        XCTAssertFalse(groups[1].canRevoke)
    }

    func testRegistrationReadinessRejectsMissingOnlyAdvertisedCredential() {
        let irohLine = "thurm-iroh:\(validIrohIdA) iPhone"
        let combined = "\(deviceKey)\n\(irohLine)"

        // 1. Iroh-only Mac: SSH-only paste is rejected; Iroh-only and combined are accepted.
        let sshOnIrohMac = PhonePairing.registrationReadiness(
            text: deviceKey,
            localHasSSH: false,
            localHasTailnet: false,
            localHasIroh: true,
            remotes: []
        )
        XCTAssertFalse(sshOnIrohMac.isReady)
        XCTAssertNotNil(sshOnIrohMac.missingMessage)

        XCTAssertTrue(PhonePairing.registrationReadiness(
            text: irohLine,
            localHasSSH: false,
            localHasTailnet: false,
            localHasIroh: true,
            remotes: []
        ).isReady)

        // 2. Iroh-only Mac + selected SSH-only remote: Iroh-only paste is rejected; combined is accepted.
        let sshOnlyRemote = PhonePairing.RemoteHost(
            name: "box",
            address: "box.example",
            user: "me",
            hostKeys: ["SHA256:abc"]
        )
        let irohMissingSSHRemote = PhonePairing.registrationReadiness(
            text: irohLine,
            localHasSSH: false,
            localHasTailnet: false,
            localHasIroh: true,
            remotes: [sshOnlyRemote]
        )
        XCTAssertFalse(irohMissingSSHRemote.isReady)
        XCTAssertTrue(irohMissingSSHRemote.missingMessage?.contains("box") == true)

        XCTAssertTrue(PhonePairing.registrationReadiness(
            text: combined,
            localHasSSH: false,
            localHasTailnet: false,
            localHasIroh: true,
            remotes: [sshOnlyRemote]
        ).isReady)
    }

    @MainActor
    func testSubmitDeviceRegistrationGatesLocalWritesSequencesDualRemotesAndPreservesSeparateResults() {
        let irohLine = "thurm-iroh:\(validIrohIdA) iPhone"
        let combined = "\(deviceKey)\n\(irohLine)"

        // Case A: Tailscale-only Mac + selected manageable Iroh remote -> NO local Iroh auth, remote Iroh authorized directly.
        let irohRemote = PhonePairing.RemoteHost(
            name: "studio",
            address: "",
            user: "me",
            hostKeys: [],
            error: "no known host key",
            irohEndpointId: validIrohIdB,
            canManageIroh: true
        )
        var localSSHCalls = 0
        var localIrohCalls = 0
        var remoteIrohCalls: [String] = []
        var remoteResults: [String: PhonePairing.RemoteAuthResult] = [:]

        PhonePairing.submitDeviceRegistration(
            text: irohLine,
            localHasSSH: false,
            localHasTailnet: true,
            localHasIroh: false,
            remotes: [irohRemote],
            shouldTrustSync: false,
            addLocalSSH: { _, _, done in localSSHCalls += 1; done(.added(replaced: false)) },
            trustLocalSync: { _, _, done in done(.success) },
            authorizeLocalIroh: { _, _, done in localIrohCalls += 1; done(nil) },
            authorizeRemoteSSH: { _, _, done in done(.added) },
            authorizeRemoteIroh: { h, _, _, done in remoteIrohCalls.append(h.name); done(nil) },
            onMessage: { _ in },
            onClearInput: {},
            onRemoteResult: { name, update in
                var r = remoteResults[name] ?? PhonePairing.RemoteAuthResult()
                update(&r)
                remoteResults[name] = r
            },
            onBusyChanged: { _ in }
        )
        XCTAssertEqual(localSSHCalls, 0)
        XCTAssertEqual(localIrohCalls, 0, "Tailscale-only Mac must not persist a local Iroh peer")
        XCTAssertEqual(remoteIrohCalls, ["studio"])
        XCTAssertEqual(remoteResults["studio"]?.iroh, .added)

        // Case B: Iroh-only Mac + combined SSH+Iroh paste -> NO local SSH write, local Iroh + sync trust run independently.
        var syncTrustCalls = 0
        localSSHCalls = 0
        localIrohCalls = 0
        PhonePairing.submitDeviceRegistration(
            text: combined,
            localHasSSH: false,
            localHasTailnet: false,
            localHasIroh: true,
            remotes: [],
            shouldTrustSync: true,
            addLocalSSH: { _, _, done in localSSHCalls += 1; done(.added(replaced: false)) },
            trustLocalSync: { _, _, done in syncTrustCalls += 1; done(.success) },
            authorizeLocalIroh: { _, _, done in localIrohCalls += 1; done(nil) },
            authorizeRemoteSSH: { _, _, done in done(.added) },
            authorizeRemoteIroh: { _, _, _, done in done(nil) },
            onMessage: { _ in },
            onClearInput: {},
            onRemoteResult: { _, _ in },
            onBusyChanged: { _ in }
        )
        XCTAssertEqual(localSSHCalls, 0, "Iroh-only Mac must not touch local authorized_keys")
        XCTAssertEqual(localIrohCalls, 1)
        XCTAssertEqual(syncTrustCalls, 1, "P-256 key from combined paste should still trust sync")

        // Case C: Dual-transport remote sequences SSH replacement before Iroh and blocks Iroh on cleanupPending.
        let dualRemote = PhonePairing.RemoteHost(
            name: "devbox",
            address: "devbox.example",
            user: "me",
            hostKeys: ["SHA256:abc"],
            irohEndpointId: validIrohIdB,
            canManageIroh: true
        )
        var order: [String] = []
        remoteResults = [:]
        var deferredSSHDone: (@MainActor @Sendable (PhonePairing.RemoteSSHAuthOutcome) -> Void)?

        PhonePairing.submitDeviceRegistration(
            text: combined,
            localHasSSH: false,
            localHasTailnet: true,
            localHasIroh: false,
            remotes: [dualRemote],
            shouldTrustSync: false,
            addLocalSSH: { _, _, done in done(.added(replaced: false)) },
            trustLocalSync: { _, _, done in done(.success) },
            authorizeLocalIroh: { _, _, done in done(nil) },
            authorizeRemoteSSH: { _, _, done in
                order.append("ssh-start")
                deferredSSHDone = done
            },
            authorizeRemoteIroh: { _, _, _, done in
                order.append("iroh-start")
                done(nil)
            },
            onMessage: { _ in },
            onClearInput: {},
            onRemoteResult: { name, update in
                var r = remoteResults[name] ?? PhonePairing.RemoteAuthResult()
                update(&r)
                remoteResults[name] = r
            },
            onBusyChanged: { _ in }
        )
        XCTAssertEqual(order, ["ssh-start"], "Iroh auth must wait until SSH finishes")
        XCTAssertEqual(remoteResults["devbox"]?.iroh, .waitingForSSHCleanup)
        deferredSSHDone?(.cleanupPending("earlier replacement still pending"))
        XCTAssertEqual(order, ["ssh-start"], "cleanupPending must NOT start Iroh auth")
        if case .addedWithWarning = remoteResults["devbox"]?.ssh {} else {
            XCTFail("expected addedWithWarning for SSH, got \(String(describing: remoteResults["devbox"]?.ssh))")
        }
        if case .failed = remoteResults["devbox"]?.iroh {} else {
            XCTFail("expected failed/blocked for Iroh on cleanupPending")
        }

        // Case D: Dual-transport remote with manual NixOS SSH result + successful Iroh keeps BOTH outcomes.
        remoteResults = [:]
        PhonePairing.submitDeviceRegistration(
            text: combined,
            localHasSSH: false,
            localHasTailnet: true,
            localHasIroh: false,
            remotes: [dualRemote],
            shouldTrustSync: false,
            addLocalSSH: { _, _, done in done(.added(replaced: false)) },
            trustLocalSync: { _, _, done in done(.success) },
            authorizeLocalIroh: { _, _, done in done(nil) },
            authorizeRemoteSSH: { _, _, done in done(.manual("NixOS managed", text: "users.users.me...")) },
            authorizeRemoteIroh: { _, _, _, done in done(nil) },
            onMessage: { _ in },
            onClearInput: {},
            onRemoteResult: { name, update in
                var r = remoteResults[name] ?? PhonePairing.RemoteAuthResult()
                update(&r)
                remoteResults[name] = r
            },
            onBusyChanged: { _ in }
        )
        XCTAssertEqual(remoteResults["devbox"]?.ssh, .manual("NixOS managed", text: "users.users.me..."))
        XCTAssertEqual(remoteResults["devbox"]?.iroh, .added)
    }

    @MainActor
    func testPendingRemoteRevokeUsesPinnedManagementRouteOnRetry() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let store = PhonePairing.PendingPushRevokesStore(file: dir.appendingPathComponent("pending.json"))
        let target = PhonePairing.PendingPushRevokesStore.PendingRevokeTarget(
            host: "studio",
            device: "iPhone",
            viaManagementRoute: true,
            expectedDaemonId: "daemon-studio-1",
            expectedDaemonEndpointId: validIrohIdA,
            expectedJournalHostKey: "remote:studio\0me@studio:22\0",
            expectedRemoteSocket: "/run/user/1000/thurm.sock"
        )
        try store.insert(target)
        XCTAssertEqual(store.managementTarget(for: "iPhone", host: "studio"), target)

        // Flush retries via management route (NOT via active Iroh tunnel revokePhone).
        var tunnelRevokes = 0
        var managementTargets: [PhonePairing.PendingPushRevokesStore.PendingRevokeTarget] = []
        var completed = false
        PhonePairing.flushPendingPushRevokes(
            for: "studio",
            pendingStore: store,
            isConnected: { _ in false },
            revokePhone: { _, _, done in
                tunnelRevokes += 1
                done(.failure("iroh principal refused"))
            },
            revokeViaManagement: { t, done in
                managementTargets.append(t)
                done(.success)
            },
            completion: {
                completed = true
            }
        )
        XCTAssertTrue(completed)
        XCTAssertEqual(tunnelRevokes, 0, "management-bound revoke must not use active Iroh tunnel")
        XCTAssertEqual(managementTargets, [target])
        XCTAssertEqual(store.pending(for: "studio"), [])
        XCTAssertNil(store.managementTarget(for: "iPhone", host: "studio"))
    }

    @MainActor
    func testRequestRevokeRemotePhoneViaManagementRequiresExpectedDaemonIdAndPassesIt() {
        // 1. Missing expectedDaemonId fails closed without invoking remoteCallRaw.
        var rawCalls = 0
        var missingResult: PhonePairing.CleanupResult?
        let missingTarget = PhonePairing.PendingPushRevokesStore.PendingRevokeTarget(
            host: "studio",
            device: "iPhone",
            viaManagementRoute: true,
            expectedDaemonId: nil,
            expectedDaemonEndpointId: validIrohIdA,
            expectedJournalHostKey: "remote:studio\0me@studio:22\0",
            expectedRemoteSocket: "/run/user/1000/thurm.sock"
        )
        PhonePairing.requestRevokeRemotePhoneViaManagement(
            target: missingTarget,
            remoteCallRaw: { _ in
                rawCalls += 1
                return #"{"ok":true}"#
            },
            done: { missingResult = $0 }
        )
        XCTAssertEqual(rawCalls, 0, "must fail closed before calling remoteCallRaw when expectedDaemonId is missing")
        if case .failure(let msg) = missingResult {
            XCTAssertTrue(msg.contains("expected_daemon_id"), msg)
        } else {
            XCTFail("expected failure for missing expectedDaemonId, got \(String(describing: missingResult))")
        }

        // 1b. Missing expectedRemoteSocket also fails closed without invoking remoteCallRaw.
        var missingSockResult: PhonePairing.CleanupResult?
        let missingSockTarget = PhonePairing.PendingPushRevokesStore.PendingRevokeTarget(
            host: "studio",
            device: "iPhone",
            viaManagementRoute: true,
            expectedDaemonId: "daemon-studio-42",
            expectedDaemonEndpointId: validIrohIdA,
            expectedJournalHostKey: "remote:studio\0me@studio:22\0",
            expectedRemoteSocket: nil
        )
        PhonePairing.requestRevokeRemotePhoneViaManagement(
            target: missingSockTarget,
            remoteCallRaw: { _ in
                rawCalls += 1
                return #"{"ok":true}"#
            },
            done: { missingSockResult = $0 }
        )
        XCTAssertEqual(rawCalls, 0, "must fail closed before calling remoteCallRaw when expectedRemoteSocket is missing")
        if case .failure(let msg) = missingSockResult {
            XCTAssertTrue(msg.contains("expected_remote_socket"), msg)
        } else {
            XCTFail("expected failure for missing expectedRemoteSocket, got \(String(describing: missingSockResult))")
        }

        // 2. Present expectedDaemonId + expectedRemoteSocket are sent over FFI alongside management pins.
        let exp = expectation(description: "management revoke rpc")
        var capturedReqJSON: String?
        var okResult: PhonePairing.CleanupResult?
        let validTarget = PhonePairing.PendingPushRevokesStore.PendingRevokeTarget(
            host: "studio",
            device: "iPhone",
            viaManagementRoute: true,
            expectedDaemonId: "daemon-studio-42",
            expectedDaemonEndpointId: validIrohIdA,
            expectedJournalHostKey: "remote:studio\0me@studio:22\0",
            expectedRemoteSocket: "/run/user/1000/thurm.sock"
        )
        PhonePairing.requestRevokeRemotePhoneViaManagement(
            target: validTarget,
            remoteCallRaw: { req in
                capturedReqJSON = req
                return #"{"ok":true,"daemon_id":"daemon-studio-42","remote_socket":"/run/user/1000/thurm.sock"}"#
            },
            done: { res in
                okResult = res
                exp.fulfill()
            }
        )
        wait(for: [exp], timeout: 2)
        if case .success = okResult {} else {
            XCTFail("expected success, got \(String(describing: okResult))")
        }
        let decoded = capturedReqJSON.flatMap(JSON.decode) as? [String: Any]
        XCTAssertEqual(decoded?["op"] as? String, "revoke_remote_phone")
        XCTAssertEqual(decoded?["expected_daemon_id"] as? String, "daemon-studio-42")
        XCTAssertEqual(decoded?["expected_daemon_endpoint_id"] as? String, validIrohIdA)
        XCTAssertEqual(decoded?["expected_journal_host_key"] as? String, "remote:studio\0me@studio:22\0")
        XCTAssertEqual(decoded?["expected_remote_socket"] as? String, "/run/user/1000/thurm.sock")
    }

    func testIrohPeerDisplayGroupsUseByteExactKeysAndDaemonSpaceNormalization() {
        let precomposed = "Caf\u{00E9}"   // NFC: 43 61 66 c3 a9
        let decomposed = "Cafe\u{0301}"   // NFD: 43 61 66 65 cc 81
        XCTAssertEqual(precomposed, decomposed, "Swift String equality folds NFC/NFD")
        XCTAssertNotEqual(Array(precomposed.utf8), Array(decomposed.utf8))

        let peers = [
            IrohPeerEntry(name: precomposed, endpointId: validIrohIdA, source: "paired"),
            IrohPeerEntry(name: decomposed, endpointId: validIrohIdB, source: "paired"),
        ]
        let groups = IrohPeerEntry.displayGroups(from: peers)
        XCTAssertEqual(groups.count, 2, "canonically equivalent spellings with distinct UTF-8 bytes must not merge")
        XCTAssertNotEqual(groups[0].id, groups[1].id, "group IDs must be byte-derived so SwiftUI ForEach never collides")
        XCTAssertEqual(Array(groups[0].name.utf8), Array(precomposed.utf8), "original NFC spelling preserved for RPC")
        XCTAssertEqual(Array(groups[1].name.utf8), Array(decomposed.utf8), "original NFD spelling preserved for RPC")
        XCTAssertEqual(groups[0].endpointIds, [validIrohIdA])
        XCTAssertEqual(groups[1].endpointIds, [validIrohIdB])
        XCTAssertTrue(groups[0].canRevoke)
        XCTAssertTrue(groups[1].canRevoke)

        // Daemon's normalize_device_name (trim + ASCII space-to-hyphen) groups space/hyphen variants.
        let spaceHyphenPeers = [
            IrohPeerEntry(name: "  My iPhone ", endpointId: validIrohIdA, source: "paired"),
            IrohPeerEntry(name: "My-iPhone", endpointId: validIrohIdB, source: "paired"),
        ]
        let merged = IrohPeerEntry.displayGroups(from: spaceHyphenPeers)
        XCTAssertEqual(merged.count, 1)
        XCTAssertEqual(merged[0].endpointIds, [validIrohIdA, validIrohIdB])
        XCTAssertEqual(merged[0].name, "My iPhone")
    }

    @MainActor
    func testIrohServiceRevokePeerAllowsNonEmptyDaemonReportedNamesIncludingZWJ() {
        let idA = validIrohIdA
        var sentObjects: [Any] = []
        var capturedCompletion: (@MainActor @Sendable (Any?) -> Void)?
        let service = IrohService(
            isConnected: { _ in true },
            connectionEpoch: { _ in 1 },
            sendRequest: { obj, _, _, completion in
                sentObjects.append(obj)
                capturedCompletion = completion
            },
            loadClientEndpointId: { .success(idA) }
        )

        let zwjName = "Alex\u{200D}iPhone"
        // Authorization still enforces the stricter registration validator.
        var authErr: String?
        service.authorizePeer(name: zwjName, endpointId: validIrohIdB) { authErr = $0 }
        XCTAssertEqual(authErr, "Invalid device name.")
        XCTAssertTrue(sentObjects.isEmpty)

        // Revocation rejects empty/whitespace-only names.
        var emptyErr: String?
        service.revokePeer(name: "   \t\n ") { emptyErr = $0 }
        XCTAssertEqual(emptyErr, "Invalid peer name.")
        XCTAssertTrue(sentObjects.isEmpty)

        // Revocation sends daemon-reported peer name containing U+200D unchanged in IrohRevokePeer.
        var revokeErr: String? = "sentinel"
        service.revokePeer(name: zwjName) { revokeErr = $0 }
        let req = sentObjects.last as? [String: Any]
        let payload = req?["IrohRevokePeer"] as? [String: Any]
        XCTAssertEqual(payload?["name"] as? String, zwjName)
        XCTAssertEqual(Array((payload?["name"] as? String ?? "").utf8), Array(zwjName.utf8))
        capturedCompletion?([
            "IrohRevokeOutcome": [
                "removed_paired": 1,
                "revoked_endpoint_ids": [validIrohIdB],
                "still_statically_allowed": [],
                "status": [
                    "enabled": true,
                    "running": true,
                    "endpoint_id": validIrohIdA,
                    "paired_peers": [],
                ],
            ],
        ])
        XCTAssertNil(revokeErr)
    }

    @MainActor
    func testIrohServiceStaleEpochMutationDoesNotWipeLiveEpochRefreshOrStatus() {
        let idA = validIrohIdA
        var connected = true
        var epoch = 1
        var completions: [@MainActor @Sendable (Any?) -> Void] = []

        let service = IrohService(
            isConnected: { _ in connected },
            connectionEpoch: { _ in epoch },
            sendRequest: { _, _, _, completion in
                completions.append(completion)
            },
            loadClientEndpointId: { .success(idA) }
        )

        // Scenario A: Old authorizePeer & revokePeer callbacks arrive AFTER new epoch's
        // refreshStatus() has STARTED (in-flight). Neither may call handleLocalDisconnect() or
        // bump statusRequestGeneration.
        var staleAuthErr: String?
        service.authorizePeer(name: "iPhone", endpointId: validIrohIdB) { staleAuthErr = $0 }
        let oldAuthCompletion = completions.removeLast()

        var staleRevokeErr: String?
        service.revokePeer(name: "iPhone") { staleRevokeErr = $0 }
        let oldRevokeCompletion = completions.removeLast()

        // Daemon reconnects under epoch 2 and starts a fresh status refresh.
        epoch = 2
        connected = true
        service.refreshStatus()
        let newRefreshCompletion = completions.removeLast()

        // Deliver old epoch-1 mutation replies while epoch-2 refresh is still in-flight.
        oldAuthCompletion(["IrohStatus": ["enabled": true, "running": true, "endpoint_id": validIrohIdA]])
        XCTAssertNotNil(staleAuthErr)
        XCTAssertNil(service.unavailable, "stale-epoch reply on live connection must not mark unavailable")
        XCTAssertNil(service.failure)

        oldRevokeCompletion(["IrohStatus": ["enabled": true, "running": true, "endpoint_id": validIrohIdA]])
        XCTAssertNotNil(staleRevokeErr)
        XCTAssertNil(service.unavailable, "stale-epoch reply on live connection must not mark unavailable")
        XCTAssertNil(service.failure)

        // Now deliver epoch-2's refresh reply: must be accepted (statusRequestGeneration NOT bumped!).
        newRefreshCompletion([
            "IrohStatus": [
                "enabled": true,
                "running": true,
                "endpoint_id": validIrohIdA,
                "paired_peers": [],
            ],
        ])
        XCTAssertEqual(service.status?.endpointId, validIrohIdA)
        XCTAssertNil(service.unavailable)
        XCTAssertNil(service.failure)

        // Scenario B: Old mutation callbacks delivered AFTER new epoch's refresh has COMPLETED
        // leave the completed status untouched.
        var staleAuthAfterErr: String?
        service.authorizePeer(name: "iPad", endpointId: validIrohIdB) { staleAuthAfterErr = $0 }
        let epoch2AuthCompletion = completions.removeLast()

        var staleRevokeAfterErr: String?
        service.revokePeer(name: "iPad") { staleRevokeAfterErr = $0 }
        let epoch2RevokeCompletion = completions.removeLast()

        epoch = 3
        service.refreshStatus()
        let epoch3RefreshCompletion = completions.removeLast()
        epoch3RefreshCompletion([
            "IrohStatus": [
                "enabled": true,
                "running": true,
                "endpoint_id": validIrohIdB,
                "paired_peers": [],
            ],
        ])
        XCTAssertEqual(service.status?.endpointId, validIrohIdB)

        epoch2AuthCompletion(nil)
        epoch2RevokeCompletion(nil)
        XCTAssertNotNil(staleAuthAfterErr)
        XCTAssertNotNil(staleRevokeAfterErr)
        XCTAssertEqual(service.status?.endpointId, validIrohIdB, "completed new-epoch status must stay intact")
        XCTAssertNil(service.unavailable)
        XCTAssertNil(service.failure)

        // Scenario C: When actually disconnected, mutation callback calls handleLocalDisconnect().
        var discErr: String?
        service.revokePeer(name: "iPad") { discErr = $0 }
        let discCompletion = completions.removeLast()
        connected = false
        discCompletion(nil)
        XCTAssertNotNil(discErr)
        XCTAssertNil(service.status)
        XCTAssertNotNil(service.unavailable)
    }

    @MainActor
    func testPendingPushRevokesStorePreservesDistinctDestinationsForSameAliasAndDevice() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let file = dir.appendingPathComponent("pending.json")
        let store = PhonePairing.PendingPushRevokesStore(file: file)

        let targetA = PhonePairing.PendingPushRevokesStore.PendingRevokeTarget(
            host: "studio",
            device: "iPhone",
            viaManagementRoute: true,
            expectedDaemonId: "daemon-A",
            expectedDaemonEndpointId: validIrohIdA,
            expectedJournalHostKey: "remote:studio\0me@host-a:22\0",
            expectedRemoteSocket: "/run/user/1000/thurm-a.sock"
        )
        let targetB = PhonePairing.PendingPushRevokesStore.PendingRevokeTarget(
            host: "studio",
            device: "iPhone",
            viaManagementRoute: true,
            expectedDaemonId: "daemon-B",
            expectedDaemonEndpointId: validIrohIdB,
            expectedJournalHostKey: "remote:studio\0me@host-b:22\0",
            expectedRemoteSocket: "/run/user/1000/thurm-b.sock"
        )

        // 1. Queue revoke for destination A (fails offline, stays persisted).
        var resA: PhonePairing.RevokeResult?
        PhonePairing.revokeIrohOnlyWithPushCleanup(
            name: "iPhone",
            on: "studio",
            managementTarget: targetA,
            pendingStore: store,
            revokePhone: { _, _, done in done(.failure("host-a offline")) },
            completion: { resA = $0 }
        )
        if case .revokedKeyPushPending = resA {} else {
            XCTFail("expected revokedKeyPushPending for targetA, got \(String(describing: resA))")
        }

        // 2. Repoint alias "studio" to destination B and submit a revoke for the same device "iPhone"
        //    (fails initially so both are queued simultaneously).
        var resB: PhonePairing.RevokeResult?
        PhonePairing.revokeIrohOnlyWithPushCleanup(
            name: "iPhone",
            on: "studio",
            managementTarget: targetB,
            pendingStore: store,
            revokePhone: { _, _, done in done(.failure("host-b offline")) },
            completion: { resB = $0 }
        )
        if case .revokedKeyPushPending = resB {} else {
            XCTFail("expected revokedKeyPushPending for targetB, got \(String(describing: resB))")
        }

        // Reload from disk and verify BOTH distinct destinations are preserved.
        let reloaded = PhonePairing.PendingPushRevokesStore(file: file)
        XCTAssertEqual(Set(reloaded.managementTargets(for: "studio")), Set([targetA, targetB]))
        XCTAssertEqual(reloaded.cachedPendingCount, 2)

        // 3. Flush while alias points to destination B: targetB succeeds and is removed, while
        //    targetA fails with mismatch and remains preserved!
        var seenFirstFlush: [PhonePairing.PendingPushRevokesStore.PendingRevokeTarget] = []
        var flush1Done = false
        PhonePairing.flushPendingPushRevokes(
            for: "studio",
            pendingStore: reloaded,
            isConnected: { _ in false },
            revokeViaManagement: { t, done in
                seenFirstFlush.append(t)
                if t == targetB {
                    done(.success)
                } else {
                    done(.failure("daemon identity mismatch"))
                }
            },
            completion: { flush1Done = true }
        )
        XCTAssertTrue(flush1Done)
        XCTAssertEqual(Set(seenFirstFlush), Set([targetA, targetB]))
        XCTAssertEqual(reloaded.managementTargets(for: "studio"), [targetA])
        XCTAssertEqual(reloaded.cachedPendingCount, 1)

        // 4. Flush again when destination A is reachable: targetA completes independently.
        var seenSecondFlush: [PhonePairing.PendingPushRevokesStore.PendingRevokeTarget] = []
        var flush2Done = false
        PhonePairing.flushPendingPushRevokes(
            for: "studio",
            pendingStore: reloaded,
            isConnected: { _ in false },
            revokeViaManagement: { t, done in
                seenSecondFlush.append(t)
                done(.success)
            },
            completion: { flush2Done = true }
        )
        XCTAssertTrue(flush2Done)
        XCTAssertEqual(seenSecondFlush, [targetA])
        XCTAssertEqual(reloaded.managementTargets(for: "studio"), [])
        XCTAssertEqual(reloaded.pending(for: "studio"), [])
        XCTAssertEqual(reloaded.cachedPendingCount, 0)
    }

    @MainActor
    func testOptionalLocalSSHKeyHandlerInstallsSSHKeyEvenWhenActiveQRRoutesHaveNoSSH() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let authKeys = dir.appendingPathComponent("authorized_keys")
        let pendingStore = PhonePairing.PendingPushRevokesStore(file: dir.appendingPathComponent("pending.json"))

        // Confirm route-scoped submitDeviceRegistration refuses local SSH write on Tailscale-only Mac.
        var routeScopedLocalCalls = 0
        PhonePairing.submitDeviceRegistration(
            text: deviceKey,
            localHasSSH: false,
            localHasTailnet: true,
            localHasIroh: false,
            remotes: [],
            shouldTrustSync: false,
            addLocalSSH: { _, _, done in routeScopedLocalCalls += 1; done(.added(replaced: false)) },
            trustLocalSync: { _, _, done in done(.success) },
            authorizeLocalIroh: { _, _, done in done(nil) },
            authorizeRemoteSSH: { _, _, done in done(.added) },
            authorizeRemoteIroh: { _, _, _, done in done(nil) },
            onMessage: { _ in },
            onClearInput: {},
            onRemoteResult: { _, _ in },
            onBusyChanged: { _ in }
        )
        XCTAssertEqual(routeScopedLocalCalls, 0, "route-scoped submitDeviceRegistration must stay route-scoped")

        // Dedicated optional SSH handler rejects non-SSH (Iroh-only) input.
        var invalidMsg: String?
        var invalidCleared = false
        PhonePairing.submitOptionalLocalSSHKey(
            text: "thurm-iroh:\(validIrohIdA) iPhone",
            addLocalSSH: { _, _, done in XCTFail("must not call addLocalSSH for non-SSH input"); done(.added(replaced: false)) },
            onMessage: { invalidMsg = $0 },
            onClearInput: { invalidCleared = true },
            onBusyChanged: { _ in }
        )
        XCTAssertNotNil(invalidMsg)
        XCTAssertFalse(invalidCleared)

        // Dedicated optional SSH handler installs the key into authorized_keys, clears input, and refreshes devices.
        var cleared = false
        var refreshed = false
        var busyHistory: [Bool] = []
        var message: String?
        PhonePairing.submitOptionalLocalSSHKey(
            text: deviceKey,
            addLocalSSH: { key, device, done in
                PhonePairing.addWithPushCleanup(
                    key: key,
                    device: device,
                    to: authKeys,
                    pendingStore: pendingStore,
                    daemonReady: { nil },
                    revokePhone: { _, revokeDone in revokeDone(.success) },
                    completion: done
                )
            },
            onMessage: { message = $0 },
            onClearInput: { cleared = true },
            onDevicesRefreshed: { refreshed = true },
            onBusyChanged: { busyHistory.append($0) }
        )
        XCTAssertTrue(cleared)
        XCTAssertTrue(refreshed)
        XCTAssertEqual(busyHistory, [true, false])
        XCTAssertTrue(message?.contains("Added iPhone on this Mac") == true, String(describing: message))
        XCTAssertEqual(PhonePairing.devices(in: authKeys).map(\.name), ["iPhone"])
    }

    @MainActor
    func testDirectRevokeFailureDoesNotLeaveFlushableDirectEntryWhenPinnedTargetExists() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let store = PhonePairing.PendingPushRevokesStore(file: dir.appendingPathComponent("pending.json"))
        let pinned = PhonePairing.PendingPushRevokesStore.PendingRevokeTarget(
            host: "studio",
            device: "iPhone",
            viaManagementRoute: true,
            expectedDaemonId: "daemon-old",
            expectedDaemonEndpointId: validIrohIdA,
            expectedJournalHostKey: "remote:studio\0me@old:22\0",
            expectedRemoteSocket: "/run/user/1000/old.sock"
        )
        try store.insert(pinned)
        XCTAssertTrue(try store.contains("iPhone", host: "studio"))
        XCTAssertFalse(try store.containsDirect("iPhone", host: "studio"))

        // Alias "studio" is now SSH-connected to a new daemon; direct revoke fails to remove key.
        var revokeRes: PhonePairing.RevokeResult?
        PhonePairing.revokeRemoteWithPushCleanup(
            host: "studio",
            device: "iPhone",
            managementTarget: nil,
            pendingStore: store,
            revokeRemoteKey: { _, _, done in
                done(.failure(NSError(domain: "Test", code: 1, userInfo: [NSLocalizedDescriptionKey: "ssh denied"])))
            },
            revokePhone: { _, _, _ in
                XCTFail("revokePhone must not be called when revokeRemoteKey fails")
            },
            completion: { revokeRes = $0 }
        )
        if case .failed = revokeRes {} else {
            XCTFail("expected .failed, got \(String(describing: revokeRes))")
        }

        // The old pinned target stays intact AND NO direct entry was left behind!
        XCTAssertEqual(store.managementTargets(for: "studio"), [pinned])
        XCTAssertEqual(store.directPending(for: "studio"), [])

        // Flushing when connected must NOT invoke direct revokePhone for the new daemon.
        var directCalls = 0
        var managementCalls = 0
        PhonePairing.flushPendingPushRevokes(
            for: "studio",
            pendingStore: store,
            isConnected: { _ in true },
            revokePhone: { _, _, done in
                directCalls += 1
                done(.success)
            },
            revokeViaManagement: { _, done in
                managementCalls += 1
                done(.failure("still pointed elsewhere"))
            },
            completion: {}
        )
        XCTAssertEqual(directCalls, 0, "failed direct key removal must never create a flushable direct entry")
        XCTAssertEqual(managementCalls, 1)
        XCTAssertEqual(store.managementTargets(for: "studio"), [pinned])
    }

    @MainActor
    func testManualIrohOnlyRemoteEntersPairingCodeAndShowsManualAuthorizeCommand() {
        let manualRemote = PhonePairing.RemoteHost(
            name: "studio-manual",
            address: "",
            port: 22,
            user: "",
            hostKeys: [],
            error: "studio-manual has no SSH management route",
            irohEndpointId: validIrohIdA,
            irohRelayUrl: "https://relay.example.com",
            canManageIroh: false
        )
        XCTAssertTrue(manualRemote.usable)
        XCTAssertTrue(manualRemote.inCode)
        XCTAssertEqual(PhonePairing.irohHosts([manualRemote]), [])
        XCTAssertEqual(PhonePairing.manualIrohHosts([manualRemote]), [manualRemote])

        var remoteResults: [String: PhonePairing.RemoteAuthResult] = [:]
        var autoIrohCalls = 0
        PhonePairing.submitDeviceRegistration(
            text: "thurm-iroh:\(validIrohIdB) iPhone",
            localHasSSH: false,
            localHasTailnet: false,
            localHasIroh: true,
            remotes: [manualRemote],
            shouldTrustSync: false,
            addLocalSSH: { _, _, _ in XCTFail("no local SSH") },
            trustLocalSync: { _, _, _ in XCTFail("no sync") },
            authorizeLocalIroh: { _, _, done in done(nil) },
            authorizeRemoteSSH: { _, _, _ in XCTFail("no remote SSH") },
            authorizeRemoteIroh: { _, _, _, done in
                autoIrohCalls += 1
                done("should not run")
            },
            onMessage: { _ in },
            onClearInput: {},
            onRemoteResult: { name, update in
                var current = remoteResults[name] ?? PhonePairing.RemoteAuthResult()
                update(&current)
                remoteResults[name] = current
            },
            onBusyChanged: { _ in }
        )
        XCTAssertEqual(autoIrohCalls, 0)
        if case .manual(_, let cmd) = remoteResults["studio-manual"]?.iroh {
            XCTAssertEqual(cmd, "thurm iroh authorize -- 'iPhone' \(validIrohIdB)")
        } else {
            XCTFail("expected .manual Iroh instructions, got \(String(describing: remoteResults["studio-manual"]?.iroh))")
        }
    }

    @MainActor
    func testManualIrohCommandsQuoteMetacharactersSingleQuotesAndLeadingDashes() {
        XCTAssertEqual(
            PhonePairing.manualIrohAuthorizeCommand(device: "iPhone $(id);rm", endpointId: validIrohIdB),
            "thurm iroh authorize -- 'iPhone $(id);rm' \(validIrohIdB)"
        )
        XCTAssertEqual(
            PhonePairing.manualIrohRevokeCommand(device: "--Nikola's $(id)"),
            "thurm iroh revoke -- '--Nikola'\\''s $(id)'"
        )

        // End-to-end manual authorize command through submitDeviceRegistration with shell metacharacters.
        let manualRemote = PhonePairing.RemoteHost(
            name: "studio-manual",
            address: "",
            port: 22,
            user: "",
            hostKeys: [],
            error: "no SSH",
            irohEndpointId: validIrohIdA,
            canManageIroh: false
        )
        var remoteResults: [String: PhonePairing.RemoteAuthResult] = [:]
        PhonePairing.submitDeviceRegistration(
            text: "thurm-iroh:\(validIrohIdB) --phone;id|echo",
            localHasSSH: false,
            localHasTailnet: true,
            localHasIroh: false,
            remotes: [manualRemote],
            shouldTrustSync: false,
            addLocalSSH: { _, _, _ in XCTFail("no local SSH") },
            trustLocalSync: { _, _, _ in XCTFail("no sync") },
            authorizeLocalIroh: { _, _, _ in XCTFail("no local Iroh") },
            authorizeRemoteSSH: { _, _, _ in XCTFail("no remote SSH") },
            authorizeRemoteIroh: { _, _, _, _ in XCTFail("no auto remote Iroh") },
            onMessage: { _ in },
            onClearInput: {},
            onRemoteResult: { name, update in
                var current = remoteResults[name] ?? PhonePairing.RemoteAuthResult()
                update(&current)
                remoteResults[name] = current
            },
            onBusyChanged: { _ in }
        )
        if case .manual(_, let cmd) = remoteResults["studio-manual"]?.iroh {
            XCTAssertEqual(cmd, "thurm iroh authorize -- '--phone;id|echo' \(validIrohIdB)")
        } else {
            XCTFail("expected quoted .manual command, got \(String(describing: remoteResults["studio-manual"]?.iroh))")
        }
    }

    @MainActor
    func testManualIrohHostShowsRegistrationInputAndEnforcesCombinedReadiness() {
        let manualRemote = PhonePairing.RemoteHost(
            name: "studio-manual",
            address: "",
            port: 22,
            user: "",
            hostKeys: [],
            error: "no SSH",
            irohEndpointId: validIrohIdA,
            canManageIroh: false
        )
        let sshKey = deviceKey
        let irohLine = "thurm-iroh:\(validIrohIdB) iPhone"
        let combined = "\(sshKey)\n\(irohLine)"

        // 1. Tailnet-only Mac + selected manual Iroh-only remote MUST show the Iroh registration input.
        XCTAssertTrue(PhonePairing.needsIrohRegistration(localHasIroh: false, remotes: [manualRemote]))
        XCTAssertTrue(PhonePairing.needsDeviceRegistration(localHasSSH: false, localHasIroh: false, remotes: [manualRemote]))

        let tailnetMacIrohOnly = PhonePairing.registrationReadiness(
            text: irohLine,
            localHasSSH: false,
            localHasTailnet: true,
            localHasIroh: false,
            remotes: [manualRemote]
        )
        XCTAssertTrue(tailnetMacIrohOnly.isReady)
        XCTAssertNil(tailnetMacIrohOnly.missingMessage)

        let tailnetMacSSHOnly = PhonePairing.registrationReadiness(
            text: sshKey,
            localHasSSH: false,
            localHasTailnet: true,
            localHasIroh: false,
            remotes: [manualRemote]
        )
        XCTAssertFalse(tailnetMacSSHOnly.isReady)
        XCTAssertNotNil(tailnetMacSSHOnly.missingMessage)

        // 2. SSH-only Mac + selected manual Iroh-only remote requires BOTH SSH (for Mac) and Iroh (for remote).
        let sshMacIrohOnly = PhonePairing.registrationReadiness(
            text: irohLine,
            localHasSSH: true,
            localHasTailnet: false,
            localHasIroh: false,
            remotes: [manualRemote]
        )
        XCTAssertFalse(sshMacIrohOnly.isReady)
        XCTAssertTrue(sshMacIrohOnly.missingMessage?.contains("this Mac") == true, String(describing: sshMacIrohOnly.missingMessage))

        let sshMacSSHOnly = PhonePairing.registrationReadiness(
            text: sshKey,
            localHasSSH: true,
            localHasTailnet: false,
            localHasIroh: false,
            remotes: [manualRemote]
        )
        XCTAssertFalse(sshMacSSHOnly.isReady)
        XCTAssertTrue(sshMacSSHOnly.missingMessage?.contains("studio-manual") == true, String(describing: sshMacSSHOnly.missingMessage))

        let sshMacCombined = PhonePairing.registrationReadiness(
            text: combined,
            localHasSSH: true,
            localHasTailnet: false,
            localHasIroh: false,
            remotes: [manualRemote]
        )
        XCTAssertTrue(sshMacCombined.isReady)
        XCTAssertNil(sshMacCombined.missingMessage)

        // Submitting combined paste installs local SSH AND renders the quoted manual Iroh command.
        var addedLocalSSH = false
        var remoteResults: [String: PhonePairing.RemoteAuthResult] = [:]
        PhonePairing.submitDeviceRegistration(
            text: combined,
            localHasSSH: true,
            localHasTailnet: false,
            localHasIroh: false,
            remotes: [manualRemote],
            shouldTrustSync: false,
            addLocalSSH: { _, _, done in
                addedLocalSSH = true
                done(.added(replaced: false))
            },
            trustLocalSync: { _, _, _ in XCTFail("no sync") },
            authorizeLocalIroh: { _, _, _ in XCTFail("no local Iroh") },
            authorizeRemoteSSH: { _, _, _ in XCTFail("no remote SSH") },
            authorizeRemoteIroh: { _, _, _, _ in XCTFail("no auto remote Iroh") },
            onMessage: { _ in },
            onClearInput: {},
            onRemoteResult: { name, update in
                var current = remoteResults[name] ?? PhonePairing.RemoteAuthResult()
                update(&current)
                remoteResults[name] = current
            },
            onBusyChanged: { _ in }
        )
        XCTAssertTrue(addedLocalSSH)
        if case .manual(_, let cmd) = remoteResults["studio-manual"]?.iroh {
            XCTAssertEqual(cmd, "thurm iroh authorize -- 'iPhone' \(validIrohIdB)")
        } else {
            XCTFail("expected manual Iroh command after local SSH succeeded")
        }
    }

    @MainActor
    func testRevokeRemoteIrohOnlyRequiresPeerRowSocketPinAndNeverRevokesDifferentSocketWithSharedDaemonId() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let store = PhonePairing.PendingPushRevokesStore(file: dir.appendingPathComponent("pending.json"))
        let sshHostWithoutSocket = PhonePairing.RemoteHost(
            name: "devbox",
            address: "devbox.local",
            port: 22,
            user: "me",
            hostKeys: ["SHA256:abc"],
            socket: nil,
            irohEndpointId: validIrohIdA,
            canManageIroh: true,
            managementKey: "remote:devbox\0me@devbox.local:22\0",
            daemonId: "shared-daemon-id",
            verifiedRemoteSocket: nil
        )

        // 1. A row without a verified socket from the peer-listing session MUST fail closed,
        //    request a refresh, and NEVER retroactively pin via DaemonId alone or send RevokePhone.
        var refreshCalls = 0
        var revokedTargets: [PhonePairing.PendingPushRevokesStore.PendingRevokeTarget] = []
        var unpinnedResult: PhonePairing.RevokeResult?
        PhonePairing.revokeRemoteIrohOnly(
            device: "iPhone",
            host: sshHostWithoutSocket,
            pinnedDaemonId: "shared-daemon-id",
            pinnedRemoteSocket: nil,
            pinnedEndpointId: validIrohIdA,
            pendingStore: store,
            onNeedsRefresh: { refreshCalls += 1 },
            revokePhone: { target, done in
                revokedTargets.append(target)
                done(.success)
            },
            completion: { unpinnedResult = $0 }
        )
        XCTAssertEqual(refreshCalls, 1, "missing socket pin must trigger a peer-list refresh")
        XCTAssertTrue(revokedTargets.isEmpty, "must never revoke a row without its source socket pin")
        XCTAssertEqual(store.managementTargets(for: "devbox"), [], "must not queue an unpinned revoke")
        if case .failed(let msg) = unpinnedResult {
            XCTAssertTrue(msg.contains("refreshing paired Iroh peers"), msg)
        } else {
            XCTFail("expected .failed when socket pin is missing, got \(String(describing: unpinnedResult))")
        }

        // 2. Peer was listed on socket A (`a.sock `) with shared DaemonId; even if host metadata
        //    was later refreshed from socket B (`b.sock`, same DaemonId, Iroh disabled), revoking
        //    the row listed on A MUST stay pinned to socket A so B rejects it and never revokes.
        let socketA = "/run/user/1000/a.sock "
        let socketB = "/run/user/1000/b.sock"
        let hostNowPointingAtB = PhonePairing.RemoteHost(
            name: "devbox",
            address: "devbox.local",
            port: 22,
            user: "me",
            hostKeys: ["SHA256:abc"],
            socket: socketB,
            irohEndpointId: nil,
            canManageIroh: true,
            managementKey: "remote:devbox\0me@devbox.local:22\0",
            daemonId: "shared-daemon-id",
            verifiedRemoteSocket: socketB
        )
        var revokesSentToB = 0
        var mismatchResult: PhonePairing.RevokeResult?
        PhonePairing.revokeRemoteIrohOnly(
            device: "iPhone",
            host: hostNowPointingAtB,
            pinnedDaemonId: "shared-daemon-id",
            pinnedRemoteSocket: socketA,
            pinnedEndpointId: validIrohIdA,
            pendingStore: store,
            onNeedsRefresh: { XCTFail("pinned row should not fail as unpinned") },
            revokePhone: { target, done in
                revokedTargets.append(target)
                if target.expectedRemoteSocket == socketB {
                    revokesSentToB += 1
                    done(.success)
                } else {
                    done(.failure("remote socket mismatch: devbox now points to \(socketB), expected \(socketA)"))
                }
            },
            completion: { mismatchResult = $0 }
        )
        XCTAssertEqual(revokesSentToB, 0, "daemon B with shared DaemonId and disabled Iroh must never receive RevokePhone")
        XCTAssertEqual(revokedTargets.count, 1)
        XCTAssertEqual(revokedTargets.first?.expectedRemoteSocket, socketA, "row pin must preserve exact source socket A")
        XCTAssertEqual(revokedTargets.first?.expectedDaemonEndpointId, validIrohIdA)
        if case .revokedKeyPushPending(let msg) = mismatchResult {
            XCTAssertTrue(msg.contains("remote socket mismatch"), msg)
        } else {
            XCTFail("expected .revokedKeyPushPending on socket mismatch, got \(String(describing: mismatchResult))")
        }
        // Pending retry stays pinned to socket A (never rewritten to socket B).
        XCTAssertEqual(store.managementTargets(for: "devbox").map(\.expectedRemoteSocket), [socketA])
    }

    @MainActor
    func testRequestRemoteDaemonIdentityAndManagementRevokePreserveTrailingWhitespaceSocket() {
        let exactSocket = "/run/user/1000/thurm.sock "
        XCTAssertNil(PhonePairing.nonBlankSocket(nil))
        XCTAssertNil(PhonePairing.nonBlankSocket("   \t\n "))
        XCTAssertEqual(PhonePairing.nonBlankSocket(exactSocket), exactSocket)

        let idExp = expectation(description: "identity preserves trailing space")
        var idOutcome: PhonePairing.RemoteDaemonIdentityOutcome?
        PhonePairing.requestRemoteDaemonIdentity(
            host: "ws-box",
            remoteCallRaw: { _ in
                #"{"daemon_id":"daemon-ws","remote_socket":"/run/user/1000/thurm.sock "}"#
            },
            done: { res in
                idOutcome = res
                idExp.fulfill()
            }
        )
        wait(for: [idExp], timeout: 2)
        XCTAssertEqual(idOutcome, .verified(daemonId: "daemon-ws", remoteSocket: exactSocket))

        let revExp = expectation(description: "revoke preserves trailing space")
        var sentReq: String?
        let target = PhonePairing.PendingPushRevokesStore.PendingRevokeTarget(
            host: "ws-box",
            device: "iPhone",
            viaManagementRoute: true,
            expectedDaemonId: "daemon-ws",
            expectedRemoteSocket: exactSocket
        )
        PhonePairing.requestRevokeRemotePhoneViaManagement(
            target: target,
            remoteCallRaw: { req in
                sentReq = req
                return #"{"ok":true}"#
            },
            done: { _ in revExp.fulfill() }
        )
        wait(for: [revExp], timeout: 2)
        let decoded = sentReq.flatMap(JSON.decode) as? [String: Any]
        XCTAssertEqual(decoded?["expected_remote_socket"] as? String, exactSocket)
    }

    @MainActor
    func testRequestRemoteDaemonIdentityFetchesDaemonIdAndSocketForOlderTailnetDaemon() {
        let exp = expectation(description: "remote daemon identity rpc")
        var capturedReqJSON: String?
        var capturedResult: PhonePairing.RemoteDaemonIdentityOutcome?
        PhonePairing.requestRemoteDaemonIdentity(
            host: "old-tailnet",
            remoteCallRaw: { req in
                capturedReqJSON = req
                return #"{"daemon_id":"old-daemon-1","remote_socket":"/run/user/1000/thurm.sock"}"#
            },
            done: { res in
                capturedResult = res
                exp.fulfill()
            }
        )
        wait(for: [exp], timeout: 2)
        let decoded = capturedReqJSON.flatMap(JSON.decode) as? [String: Any]
        XCTAssertEqual(decoded?["op"] as? String, "remote_daemon_identity")
        XCTAssertEqual(decoded?["name"] as? String, "old-tailnet")
        XCTAssertEqual(
            capturedResult,
            .verified(daemonId: "old-daemon-1", remoteSocket: "/run/user/1000/thurm.sock")
        )
    }
}
