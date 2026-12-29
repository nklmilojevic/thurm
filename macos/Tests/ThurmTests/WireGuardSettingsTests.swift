import XCTest
@testable import Thurm

final class WireGuardSettingsTests: XCTestCase {
    private let validPriv = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE="
    private let validPub = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI="
    private let validPsk = "AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM="

    func testParsesWireGuardProfilesFromStructuredSummariesAndRedactsSecrets() throws {
        let json = """
        {
          "config_path": "/tmp/config.toml",
          "overlay_path": "/tmp/settings.toml",
          "config_read_only": true,
          "overlay_exists": true,
          "sections": [
            {"id": "remotes", "label": "Remotes"}
          ],
          "settings": [
            {
              "key": "wireguard",
              "section": "remotes",
              "label": "WireGuard tunnels",
              "kind": "table",
              "value": {
                "home": {
                  "endpoint": "vpn.example.com:51820",
                  "server_public_key": "\(validPub)",
                  "private_key": "[REDACTED]",
                  "preshared_key": "[REDACTED]",
                  "address": "10.0.10.2/24",
                  "mtu": 1380,
                  "persistent_keepalive_secs": 25,
                  "allowed_ips": ["10.0.10.0/24", "fd00:10::/64"]
                },
                "unifi": {
                  "config_file": "~/.config/thurm/unifi.conf"
                }
              },
              "default": {},
              "source": "overlay",
              "file_value": {
                "unifi": {
                  "config_file": "~/.config/thurm/unifi.conf"
                }
              },
              "overlay_value": {
                "home": {
                  "endpoint": "vpn.example.com:51820",
                  "private_key": "[REDACTED]"
                }
              },
              "profiles": [
                {
                  "name": "home",
                  "source": "overlay",
                  "in_file": false,
                  "in_overlay": true,
                  "endpoint": "vpn.example.com:51820",
                  "server_public_key": "\(validPub)",
                  "address": "10.0.10.2/24",
                  "config_file": null,
                  "private_key_file": null,
                  "preshared_key_file": null,
                  "mtu": 1380,
                  "persistent_keepalive": 25,
                  "allowed_ips": ["10.0.10.0/24", "fd00:10::/64"],
                  "has_private_key": true,
                  "has_preshared_key": true
                },
                {
                  "name": "unifi",
                  "source": "file",
                  "in_file": true,
                  "in_overlay": false,
                  "endpoint": null,
                  "server_public_key": null,
                  "address": null,
                  "config_file": "~/.config/thurm/unifi.conf",
                  "private_key_file": null,
                  "preshared_key_file": null,
                  "mtu": null,
                  "persistent_keepalive": null,
                  "allowed_ips": null,
                  "has_private_key": false,
                  "has_preshared_key": false
                }
              ],
              "doc": "WireGuard tunnels"
            }
          ],
          "warnings": [],
          "error": null
        }
        """
        let doc = try XCTUnwrap(SettingsDocument(json: json))
        let profiles = doc.wireguardProfiles
        XCTAssertEqual(profiles.count, 2)

        let home = try XCTUnwrap(profiles.first { $0.name == "home" })
        XCTAssertEqual(home.endpoint, "vpn.example.com:51820")
        XCTAssertEqual(home.serverPublicKey, validPub)
        XCTAssertEqual(home.address, "10.0.10.2/24")
        XCTAssertNil(home.configFile)
        XCTAssertEqual(home.mtu, 1380)
        XCTAssertEqual(home.persistentKeepalive, 25)
        XCTAssertEqual(home.allowedIPs, ["10.0.10.0/24", "fd00:10::/64"])
        XCTAssertTrue(home.hasPrivateKey)
        XCTAssertTrue(home.hasPresharedKey)
        XCTAssertEqual(home.source, .overlay)
        XCTAssertFalse(home.fromReadOnlyBase)
        XCTAssertEqual(WireGuardProfileRules.subtitle(for: home), "vpn.example.com:51820 · 10.0.10.2/24")

        let unifi = try XCTUnwrap(profiles.first { $0.name == "unifi" })
        XCTAssertTrue(unifi.isLinkedConfigFile)
        XCTAssertEqual(unifi.configFile, "~/.config/thurm/unifi.conf")
        XCTAssertEqual(unifi.source, .file)
        XCTAssertTrue(unifi.fromReadOnlyBase)
        XCTAssertEqual(WireGuardProfileRules.subtitle(for: unifi), "~/.config/thurm/unifi.conf")

        // Verify building an edit payload from a redacted profile NEVER populates "[REDACTED]".
        let editPayload = WireGuardProfileRules.buildSavePayload(
            isEditing: true,
            configFile: home.configFile ?? "",
            endpoint: "vpn2.example.com:51820",
            serverPublicKey: home.serverPublicKey ?? "",
            address: home.address ?? "",
            privateKey: "",
            presharedKey: "",
            clearPresharedKey: false,
            allowedIPs: home.allowedIPs?.joined(separator: ", ") ?? "",
            mtu: "1400",
            persistentKeepalive: "30"
        )
        XCTAssertNil(editPayload["private_key"])
        XCTAssertNil(editPayload["preshared_key"])
        XCTAssertNil(editPayload["clear_preshared_key"])
        XCTAssertEqual(editPayload["endpoint"] as? String, "vpn2.example.com:51820")
        XCTAssertEqual(editPayload["mtu"] as? Int, 1400)
        XCTAssertEqual(editPayload["persistent_keepalive_secs"] as? Int, 30)

        // Even if someone passes "[REDACTED]" directly, buildSavePayload strips it out.
        let sanitizedPayload = WireGuardProfileRules.buildSavePayload(
            isEditing: true,
            configFile: "",
            endpoint: "vpn.example.com:51820",
            serverPublicKey: validPub,
            address: "10.0.10.2/24",
            privateKey: "[REDACTED]",
            presharedKey: "[REDACTED]",
            clearPresharedKey: false,
            allowedIPs: "",
            mtu: "",
            persistentKeepalive: ""
        )
        XCTAssertNil(sanitizedPayload["private_key"])
        XCTAssertNil(sanitizedPayload["preshared_key"])

        // Clearing preshared key on edit emits explicit clear_preshared_key flag.
        let clearedPskPayload = WireGuardProfileRules.buildSavePayload(
            isEditing: true,
            configFile: "",
            endpoint: "vpn.example.com:51820",
            serverPublicKey: validPub,
            address: "10.0.10.2/24",
            privateKey: "",
            presharedKey: validPsk,
            clearPresharedKey: true,
            allowedIPs: "",
            mtu: "",
            persistentKeepalive: ""
        )
        XCTAssertEqual(clearedPskPayload["clear_preshared_key"] as? Bool, true)
        XCTAssertNil(clearedPskPayload["preshared_key"])
    }

    func testFallbackParsingFromValueMapWithoutProfilesArray() throws {
        let json = """
        {
          "config_path": "/tmp/config.toml",
          "overlay_path": "/tmp/settings.toml",
          "config_read_only": true,
          "overlay_exists": false,
          "sections": [{"id": "remotes", "label": "Remotes"}],
          "settings": [
            {
              "key": "wireguard",
              "section": "remotes",
              "label": "WireGuard tunnels",
              "kind": "table",
              "value": {
                "basevpn": {
                  "endpoint": "203.0.113.10:51820",
                  "server_public_key": "\(validPub)",
                  "private_key": "[REDACTED]",
                  "client_ip": "10.20.0.2/24"
                }
              },
              "default": {},
              "source": "file",
              "file_value": {
                "basevpn": {
                  "endpoint": "203.0.113.10:51820",
                  "private_key": "[REDACTED]"
                }
              },
              "doc": ""
            }
          ],
          "warnings": [],
          "error": null
        }
        """
        let doc = try XCTUnwrap(SettingsDocument(json: json))
        let profiles = doc.wireguardProfiles
        XCTAssertEqual(profiles.count, 1)
        let p = profiles[0]
        XCTAssertEqual(p.name, "basevpn")
        XCTAssertEqual(p.address, "10.20.0.2/24")
        XCTAssertTrue(p.hasPrivateKey)
        XCTAssertFalse(p.hasPresharedKey)
        XCTAssertTrue(p.fromReadOnlyBase)
    }

    func testRemoteHostEntryDecodesWireGuardField() {
        let entries = RemoteHostEntry.entries([
            ["name": "homelab", "host": "me@10.0.10.5", "wireguard": "home"],
            ["name": "trimmed", "host": "me@10.0.10.6", "wireguard": "  office  "],
            ["name": "blank", "host": "me@devbox", "wireguard": "   "],
            ["name": "direct", "host": "me@direct"],
        ])
        XCTAssertEqual(entries.count, 4)
        XCTAssertEqual(entries[0].wireguard, "home")
        XCTAssertEqual(entries[1].wireguard, "office")
        XCTAssertNil(entries[2].wireguard)
        XCTAssertNil(entries[3].wireguard)
    }

    func testNameSuggestionFromConfFilename() {
        XCTAssertEqual(WireGuardProfileRules.suggestName(fromConfFilename: "/Users/me/Downloads/unifi-home.conf"), "unifi-home")
        XCTAssertEqual(WireGuardProfileRules.suggestName(fromConfFilename: "Home Office (UniFi).conf"), "home-office-unifi")
        XCTAssertEqual(WireGuardProfileRules.suggestName(fromConfFilename: "My.VPN_01.CONF"), "my-vpn_01")
        XCTAssertEqual(WireGuardProfileRules.suggestName(fromConfFilename: "---leading---.conf"), "leading")
        XCTAssertEqual(WireGuardProfileRules.suggestName(fromConfFilename: "!!!.conf"), "")
        XCTAssertEqual(
            WireGuardProfileRules.suggestName(fromConfFilename: String(repeating: "a", count: 40) + ".conf").count,
            32
        )

        XCTAssertEqual(
            WireGuardProfileRules.uniqueSuggestedName(fromConfFilename: "home.conf", existing: ["home", "home-2"]),
            "home-3"
        )
    }

    func testValidationRulesRejectBadInputsAndRedactedSentinel() {
        XCTAssertNil(WireGuardProfileRules.validateName("home_vpn-1"))
        XCTAssertNotNil(WireGuardProfileRules.validateName(""))
        XCTAssertNotNil(WireGuardProfileRules.validateName("bad name"))
        XCTAssertNotNil(WireGuardProfileRules.validateName("bad/name"))
        XCTAssertNotNil(WireGuardProfileRules.validateName("a\u{0301}"))
        XCTAssertNotNil(WireGuardProfileRules.validateName("a\u{0600}"))
        XCTAssertNotNil(WireGuardProfileRules.validateName(String(repeating: "x", count: 33)))

        // Valid create draft
        XCTAssertNil(WireGuardProfileRules.validateDraft(
            name: "home",
            isEditing: false,
            configFile: "",
            endpoint: "[2001:db8::1]:51820",
            serverPublicKey: validPub,
            address: "10.0.10.2/24, fd00::2/64",
            privateKey: validPriv,
            presharedKey: validPsk,
            allowedIPs: "10.0.10.0/24, fd00::/64",
            mtu: "1380",
            persistentKeepalive: "25"
        ))

        // Valid edit draft with blank secrets (preserved by Rust when existing key exists)
        XCTAssertNil(WireGuardProfileRules.validateDraft(
            name: "home",
            isEditing: true,
            hasExistingPrivateKey: true,
            configFile: "",
            endpoint: "vpn.example.com:51820",
            serverPublicKey: validPub,
            address: "10.0.10.2/24",
            privateKey: "",
            presharedKey: "",
            allowedIPs: "",
            mtu: "",
            persistentKeepalive: "0"
        ))

        // Clearing config_file on edit when hasExistingPrivateKey == false MUST require privateKey
        let clearedConfMissingPriv = WireGuardProfileRules.validateDraft(
            name: "unifi",
            isEditing: true,
            hasExistingPrivateKey: false,
            configFile: "",
            endpoint: "vpn.example.com:51820",
            serverPublicKey: validPub,
            address: "10.0.10.2/24",
            privateKey: "",
            presharedKey: "",
            allowedIPs: "",
            mtu: "",
            persistentKeepalive: ""
        )
        XCTAssertNotNil(clearedConfMissingPriv)
        XCTAssertTrue(clearedConfMissingPriv?.contains("Private key") == true)

        // Clearing config_file on edit succeeds once a valid private key is provided
        XCTAssertNil(WireGuardProfileRules.validateDraft(
            name: "unifi",
            isEditing: true,
            hasExistingPrivateKey: false,
            configFile: "",
            endpoint: "vpn.example.com:51820",
            serverPublicKey: validPub,
            address: "10.0.10.2/24",
            privateKey: validPriv,
            presharedKey: "",
            allowedIPs: "",
            mtu: "",
            persistentKeepalive: ""
        ))

        // Reject missing private key on create
        XCTAssertNotNil(WireGuardProfileRules.validateDraft(
            name: "home",
            isEditing: false,
            hasExistingPrivateKey: false,
            configFile: "",
            endpoint: "vpn.example.com:51820",
            serverPublicKey: validPub,
            address: "10.0.10.2/24",
            privateKey: "",
            presharedKey: "",
            allowedIPs: "",
            mtu: "",
            persistentKeepalive: ""
        ))

        // Reject "[REDACTED]" sentinel in private or preshared key
        XCTAssertNotNil(WireGuardProfileRules.validateBase64Key32("[REDACTED]", label: "Private key"))
        // Reject all-zero key
        XCTAssertNotNil(WireGuardProfileRules.validateBase64Key32("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=", label: "Private key"))

        // Reject bad MTU, zero port, invalid CIDR
        XCTAssertNotNil(WireGuardProfileRules.validateDraft(
            name: "home", isEditing: true, hasExistingPrivateKey: true, configFile: "",
            endpoint: "vpn.example.com:51820", serverPublicKey: validPub,
            address: "10.0.10.2/24", privateKey: "", presharedKey: "",
            allowedIPs: "", mtu: "500", persistentKeepalive: ""
        ))
        XCTAssertNotNil(WireGuardProfileRules.validateDraft(
            name: "home", isEditing: true, hasExistingPrivateKey: true, configFile: "",
            endpoint: "vpn.example.com:0", serverPublicKey: validPub,
            address: "10.0.10.2/24", privateKey: "", presharedKey: "",
            allowedIPs: "", mtu: "", persistentKeepalive: ""
        ))
        XCTAssertNotNil(WireGuardProfileRules.validateDraft(
            name: "home", isEditing: true, hasExistingPrivateKey: true, configFile: "",
            endpoint: "vpn.example.com:51820", serverPublicKey: validPub,
            address: "10.0.10.2", privateKey: "", presharedKey: "",
            allowedIPs: "", mtu: "", persistentKeepalive: ""
        ))

        // Tailnet address detection
        XCTAssertTrue(WireGuardProfileRules.isTailnetAddress("wss://bastion.tail1234.ts.net"))
        XCTAssertTrue(WireGuardProfileRules.isTailnetAddress("ws://100.64.0.1:7297"))
        XCTAssertTrue(WireGuardProfileRules.isTailnetAddress("bastion.tail1234.ts.net"))
        XCTAssertFalse(WireGuardProfileRules.isTailnetAddress("me@bastion.tail1234.ts.net"))
        XCTAssertFalse(WireGuardProfileRules.isTailnetAddress("me@10.0.10.5"))
        XCTAssertFalse(WireGuardProfileRules.isTailnetAddress("ssh://me@10.0.10.5:2222"))
    }

    func testReadOnlyBaseAndHostReferenceGuards() throws {
        let overlayProfile = WireGuardProfileEntry(
            name: "home",
            endpoint: "203.0.113.10:51820",
            address: "10.0.10.2/24",
            hasPrivateKey: true,
            source: .overlay,
            inFile: false,
            inOverlay: true,
            inReadOnlyBase: false
        )
        let readOnlyProfile = WireGuardProfileEntry(
            name: "corp",
            configFile: "~/.config/thurm/corp.conf",
            source: .file,
            inFile: true,
            inOverlay: false,
            inReadOnlyBase: true
        )
        let hosts = [
            RemoteHostEntry(name: "homelab", target: "me@10.0.10.5", wireguard: "home"),
            RemoteHostEntry(name: "nas", target: "me@10.0.10.6", wireguard: "home"),
            RemoteHostEntry(name: "devbox", target: "me@devbox", wireguard: nil),
        ]

        let refs = WireGuardProfileRules.referencingHosts(for: "home", in: hosts)
        XCTAssertEqual(refs, ["homelab", "nas"])

        // Referenced overlay profile can still be edited, but cannot be deleted.
        XCTAssertNil(WireGuardProfileRules.editDisabledReason(profile: overlayProfile))
        let delRefReason = WireGuardProfileRules.deleteDisabledReason(profile: overlayProfile, referencingHosts: refs)
        XCTAssertNotNil(delRefReason)
        XCTAssertTrue(delRefReason?.contains("homelab, nas") == true)

        // Unreferenced overlay profile can be both edited and deleted.
        XCTAssertNil(WireGuardProfileRules.deleteDisabledReason(profile: overlayProfile, referencingHosts: []))

        // Read-only base profile (not overridden) cannot be edited or deleted in place.
        XCTAssertTrue(readOnlyProfile.inReadOnlyBase)
        XCTAssertTrue(readOnlyProfile.fromReadOnlyBase)
        XCTAssertFalse(readOnlyProfile.isReadOnlyOverride)
        let roEditReason = WireGuardProfileRules.editDisabledReason(profile: readOnlyProfile)
        XCTAssertNotNil(roEditReason)
        XCTAssertTrue(roEditReason?.contains("read-only") == true)
        let roDelReason = WireGuardProfileRules.deleteDisabledReason(profile: readOnlyProfile, referencingHosts: [])
        XCTAssertNotNil(roDelReason)
        XCTAssertTrue(roDelReason?.contains("read-only") == true)

        // Read-only base profile OVERRIDDEN in settings.toml (inFile: true, inOverlay: true, configReadOnly: true):
        // decoded from JSON with inReadOnlyBase = true, isReadOnlyOverride = true, fromReadOnlyBase = false,
        // and reset override stays enabled even while hosts reference the tunnel.
        let overrideJSON = """
        {
          "config_path": "/tmp/config.toml",
          "overlay_path": "/tmp/settings.toml",
          "config_read_only": true,
          "overlay_exists": true,
          "sections": [{"id": "remotes", "label": "Remotes"}],
          "settings": [
            {
              "key": "wireguard",
              "section": "remotes",
              "label": "WireGuard tunnels",
              "kind": "table",
              "value": {},
              "default": {},
              "source": "overlay",
              "profiles": [
                {
                  "name": "home",
                  "source": "overlay",
                  "in_file": true,
                  "in_overlay": true,
                  "endpoint": "203.0.113.88:51820",
                  "server_public_key": "\(validPub)",
                  "address": "10.0.10.2/24",
                  "has_private_key": true,
                  "has_preshared_key": false
                }
              ],
              "doc": ""
            }
          ],
          "warnings": [],
          "error": null
        }
        """
        let overrideDoc = try XCTUnwrap(SettingsDocument(json: overrideJSON))
        let overrideEntry = try XCTUnwrap(overrideDoc.wireguardProfiles.first)
        XCTAssertTrue(overrideEntry.inFile)
        XCTAssertTrue(overrideEntry.inOverlay)
        XCTAssertTrue(overrideEntry.inReadOnlyBase)
        XCTAssertTrue(overrideEntry.isReadOnlyOverride)
        XCTAssertFalse(overrideEntry.fromReadOnlyBase)
        XCTAssertNil(WireGuardProfileRules.editDisabledReason(profile: overrideEntry))
        XCTAssertNil(WireGuardProfileRules.deleteDisabledReason(profile: overrideEntry, referencingHosts: refs))
    }

    func testDirectMoshOnlyWithWireGuardIsAllowedInUIValidation() {
        let entry = RemoteHostEntry(
            name: "lab",
            target: "me@10.10.0.5",
            wireguard: "home",
            mode: .direct,
            transport: .moshOnly
        )
        let err = DirectHostValidation.validateCombination(
            transport: entry.effectiveTransport,
            wireguard: entry.wireguard
        )
        XCTAssertNil(err)

        XCTAssertNil(DirectHostValidation.validateCombination(
            transport: .mosh,
            wireguard: "home"
        ))
        XCTAssertNil(DirectHostValidation.validateCombination(
            transport: .ssh,
            wireguard: "home"
        ))
        XCTAssertNotNil(DirectHostValidation.validateCombination(
            transport: .ssh,
            wireguard: "home",
            moshServer: "/usr/bin/mosh-server"
        ))
    }
}
