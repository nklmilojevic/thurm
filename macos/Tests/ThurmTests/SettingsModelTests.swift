import Darwin
import XCTest
@testable import Thurm

final class SettingsModelTests: XCTestCase {
    private let sample = """
    {
      "config_path": "/Users/me/.config/thurm/config.toml",
      "overlay_path": "/Users/me/.config/thurm/settings.toml",
      "config_read_only": true,
      "overlay_exists": true,
      "sections": [
        {"id": "font", "label": "Font"},
        {"id": "window", "label": "Window"},
        {"id": "notifications", "label": "Notifications"}
      ],
      "settings": [
        {"key": "font.size", "section": "font", "label": "Size", "kind": "float",
         "value": 15.0, "default": 16.0, "source": "overlay", "doc": "Font size in points.",
         "min": 4.0, "max": 200.0},
        {"key": "font.family", "section": "font", "label": "Family", "kind": "font",
         "value": "Menlo", "default": "JetBrains Mono", "source": "file", "doc": ""},
        {"key": "window.tab_style", "section": "window", "label": "Tabs", "kind": "enum",
         "value": "sidebar", "default": "sidebar", "source": "default", "doc": "Tabs in the titlebar.",
         "options": ["native", "sidebar"]},
        {"key": "notifications.bell_badge", "section": "notifications", "label": "Bell badge",
         "kind": "bool", "value": true, "default": true, "source": "default", "doc": ""},
        {"key": "notifications.waiting.notify", "section": "notifications", "label": "Waiting: Notify",
         "kind": "bool", "value": false, "default": true, "source": "overlay", "doc": "",
         "row": "waiting", "column": "notify"},
        {"key": "notifications.waiting.sound", "section": "notifications", "label": "Waiting: Sound",
         "kind": "text", "value": "default", "default": "default", "source": "overlay", "doc": "",
         "row": "waiting", "column": "sound"}
      ],
      "warnings": ["settings.toml: font.famliy is not a setting, ignored"],
      "error": null
    }
    """

    private func document() throws -> SettingsDocument {
        try XCTUnwrap(SettingsDocument(json: sample))
    }

    func testDecodesTheFilesSectionsAndSettings() throws {
        let doc = try document()
        XCTAssertTrue(doc.configReadOnly)
        XCTAssertTrue(doc.overlayExists)
        XCTAssertEqual(doc.overlayPath, "/Users/me/.config/thurm/settings.toml")
        XCTAssertNil(doc.error)
        XCTAssertEqual(doc.warnings.count, 1)
        XCTAssertEqual(doc.sections.map(\.id), ["font", "window", "notifications"])
        XCTAssertEqual(doc.label(ofSection: "window"), "Window")
        XCTAssertEqual(doc.settings.count, 6)
    }

    func testValueSourcesAndOverrides() throws {
        let doc = try document()
        let size = try XCTUnwrap(doc.settings.first { $0.key == "font.size" })
        XCTAssertEqual(size.source, .overlay)
        XCTAssertEqual(size.source.label, "settings.toml")
        XCTAssertTrue(size.isOverridden)
        XCTAssertEqual(size.min, 4)
        XCTAssertEqual(size.max, 200)
        XCTAssertEqual(size.text, "15")

        let family = try XCTUnwrap(doc.settings.first { $0.key == "font.family" })
        XCTAssertEqual(family.source.label, "config.toml")
        XCTAssertFalse(family.isOverridden)
        XCTAssertEqual(family.text, "Menlo")

        let tabs = try XCTUnwrap(doc.settings.first { $0.key == "window.tab_style" })
        XCTAssertEqual(tabs.source.label, "Default")
        XCTAssertEqual(tabs.options, ["native", "sidebar"])
    }

    func testMatrixCellsKnowTheirRowAndColumn() throws {
        let doc = try document()
        let cell = try XCTUnwrap(doc.settings.first { $0.key == "notifications.waiting.notify" })
        XCTAssertEqual(cell.row, "waiting")
        XCTAssertEqual(cell.column, "notify")
        XCTAssertNil(doc.settings.first { $0.key == "font.size" }?.row)
    }

    func testSearchMatchesEveryWordAcrossLabelKeyCommentAndSection() throws {
        let doc = try document()
        func keys(_ query: String) -> [String] {
            SettingsSearch.matches(doc.settings, query: query, sectionLabel: doc.label(ofSection:)).map(\.key)
        }
        XCTAssertEqual(keys(""), doc.settings.map(\.key))
        XCTAssertEqual(keys("  "), doc.settings.map(\.key))
        XCTAssertEqual(keys("FONT"), ["font.size", "font.family"])
        XCTAssertEqual(keys("points"), ["font.size"])
        XCTAssertEqual(keys("tabs titlebar"), ["window.tab_style"])
        XCTAssertEqual(keys("tabs titlebar sidebar"), [])
        XCTAssertEqual(keys("waiting sound"), ["notifications.waiting.sound"])
        XCTAssertEqual(keys("notifications.bell"), ["notifications.bell_badge"])
    }

    func testGroupsKeepSectionOrderAndDropEmptySections() throws {
        let doc = try document()
        XCTAssertEqual(doc.groups(matching: "").map(\.section.id), ["font", "window", "notifications"])
        XCTAssertEqual(doc.groups(matching: "badge").map(\.section.id), ["notifications"])
        XCTAssertTrue(doc.groups(matching: "zzz").isEmpty)
    }

    func testValuesAreEditedInTheFileThatSetsThem() throws {
        let doc = try document()
        let item = { (key: String) in try XCTUnwrap(doc.settings.first { $0.key == key }) }
        XCTAssertEqual(doc.editPath(for: try item("font.family")), doc.configPath)
        XCTAssertEqual(doc.editPath(for: try item("font.size")), doc.overlayPath)
        XCTAssertEqual(doc.editPath(for: try item("window.tab_style")), doc.overlayPath)
    }

    func testMalformedDocumentIsRefused() {
        XCTAssertNil(SettingsDocument(json: "[1, 2]"))
        XCTAssertNil(SettingsDocument(json: "not json"))
    }

    func testThemeSpecsParseLikeTheConfig() {
        var pair = ColorThemeSpec.parse("light:catppuccin-latte,dark:catppuccin-mocha")
        XCTAssertEqual(pair.light, "catppuccin-latte")
        XCTAssertEqual(pair.dark, "catppuccin-mocha")
        pair = ColorThemeSpec.parse("nord")
        XCTAssertEqual(pair.light, "nord")
        XCTAssertEqual(pair.dark, "nord")
        pair = ColorThemeSpec.parse("dark:dracula")
        XCTAssertEqual(pair.light, "dracula")
        XCTAssertEqual(pair.dark, "dracula")
        pair = ColorThemeSpec.parse("")
        XCTAssertEqual(pair.dark, "thurm")
        XCTAssertEqual(ColorThemeSpec.encode(light: "nord", dark: "nord"), "nord")
        XCTAssertEqual(ColorThemeSpec.encode(light: "a", dark: "b"), "light:a,dark:b")
    }

    func testNumbersTypedIntoFieldsParseOnlyWhenFinite() {
        XCTAssertEqual(SettingNumber.parse("0.125"), 0.125)
        XCTAssertEqual(SettingNumber.parse(" 2,5 "), 2.5)
        XCTAssertNil(SettingNumber.parse("inf"))
        XCTAssertNil(SettingNumber.parse("-inf"))
        XCTAssertNil(SettingNumber.parse("nan"))
        XCTAssertNil(SettingNumber.parse("1e400"))
        XCTAssertNil(SettingNumber.parse(""))
        XCTAssertNil(SettingNumber.parse("ten"))
    }

    func testFloatsKeepTwoDecimalsAndIntegersRound() throws {
        XCTAssertEqual(try XCTUnwrap(SettingNumber.value(0.4302884615384616, kind: .float)) as? Double, 0.43)
        XCTAssertEqual(try XCTUnwrap(SettingNumber.value(0.125, kind: .float)) as? Double, 0.13)
        XCTAssertEqual(try XCTUnwrap(SettingNumber.value(240, kind: .float)) as? Double, 240)
        XCTAssertEqual(try XCTUnwrap(SettingNumber.value(2.5, kind: .int)) as? Int, 3)
        XCTAssertEqual(try XCTUnwrap(SettingNumber.value(16, kind: .int)) as? Int, 16)
    }

    func testNumbersShowAtMostTwoDecimals() {
        XCTAssertEqual(SettingNumber.format(0.4302884615384616), "0.43")
        XCTAssertEqual(SettingNumber.format(0.5), "0.5")
        XCTAssertEqual(SettingNumber.format(16), "16")
        XCTAssertEqual(SettingNumber.format(239.996), "240")
        XCTAssertEqual(SettingNumber.format(-0.001), "0")
        XCTAssertEqual(SettingNumber.format(10_000_000), "10000000")
    }

    func testNumbersThatCannotBeSavedAreRefused() {
        XCTAssertNil(SettingNumber.value(.infinity, kind: .float))
        XCTAssertNil(SettingNumber.value(.nan, kind: .int))
        XCTAssertNil(SettingNumber.value(1e30, kind: .int))
        XCTAssertNil(SettingNumber.value(-1e30, kind: .int))
    }

    func testHexColorsParseAndFormat() throws {
        let color = try XCTUnwrap(HexColor.parse("#0e1116"))
        XCTAssertEqual(color.red, 0x0e)
        XCTAssertEqual(color.green, 0x11)
        XCTAssertEqual(color.blue, 0x16)
        XCTAssertEqual(try XCTUnwrap(HexColor.parse("0xffffff")).red, 255)
        XCTAssertEqual(try XCTUnwrap(HexColor.parse("#abc")).green, 0xbb)
        XCTAssertNil(HexColor.parse("#12345"))
        XCTAssertNil(HexColor.parse("red"))
        XCTAssertEqual(HexColor.format(red: 14, green: 17, blue: 22), "#0e1116")
    }

    func testSummariesKeepTheFirstSentenceAndCutLongOnes() {
        XCTAssertEqual(SettingText.summary("Font size in points. Larger values read better."), "Font size in points.")
        XCTAssertEqual(SettingText.summary("  No period here  "), "No period here")
        XCTAssertEqual(SettingText.summary(""), "")
        let long = String(repeating: "word ", count: 40)
        let cut = SettingText.summary(long)
        XCTAssertTrue(cut.hasSuffix("word\u{2026}"))
        XCTAssertLessThanOrEqual(cut.count, SettingText.summaryLimit + 1)
    }

    func testOptionTitlesReadAsLabels() {
        XCTAssertEqual(SettingText.optionTitle("copy-paste"), "Copy paste")
        XCTAssertEqual(SettingText.optionTitle("sidebar"), "Sidebar")
    }

    func testSubgroupsFollowTheKeysTables() throws {
        let appearance = [
            item("cursor.style", section: "appearance"),
            item("colors.theme", section: "appearance"),
            item("colors.foreground", section: "appearance"),
            item("window.opacity", section: "appearance"),
        ]
        let groups = SettingGroups.split(appearance)
        XCTAssertEqual(groups.map(\.heading), [nil, "Theme", "Colors", "Cursor"])
        XCTAssertEqual(groups[0].items.map(\.key), ["window.opacity"])
        XCTAssertEqual(groups[1].items.map(\.key), ["colors.theme"])
        let notifications = try document().settings.filter { $0.section == "notifications" }
        let matrixGroups = SettingGroups.split(notifications)
        XCTAssertEqual(matrixGroups.map(\.heading), [nil, "States"])
        XCTAssertFalse(matrixGroups[0].isMatrix)
        XCTAssertTrue(matrixGroups[1].isMatrix)
    }

    func testEverySectionHasAnIcon() {
        for id in ["appearance", "font", "window", "terminal", "session", "security", "notifications",
                   "agents", "ai", "programs", "updates", "quick_terminal", "keys", "remotes"] {
            XCTAssertNotEqual(SettingsSectionIcons.symbol(for: id), "gearshape", id)
        }
        XCTAssertEqual(SettingsSectionIcons.symbol(for: "unknown"), "gearshape")
    }

    func testSystemSoundsAreTheSoundFilesByName() throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-sounds-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        for file in ["Glass.aiff", "Basso.aiff", "Ping.WAV", ".DS_Store", "README.txt"] {
            FileManager.default.createFile(atPath: directory.appendingPathComponent(file).path, contents: nil)
        }
        try FileManager.default.createDirectory(at: directory.appendingPathComponent("Pack.aiff"),
                                                withIntermediateDirectories: false)
        XCTAssertEqual(SystemSounds.names(in: [directory.path]), ["Basso", "Glass", "Ping"])
    }

    func testListsWithACommaInAnItemAreNotEditedAsText() {
        XCTAssertEqual(SettingList.parse(" a, b ,,c "), ["a", "b", "c"])
        XCTAssertTrue(SettingList.isEditableAsText(["a", "b"]))
        XCTAssertFalse(SettingList.isEditableAsText(["a,b", "c"]))
        XCTAssertFalse(SettingList.isEditableAsText([" a", "b"]))
        XCTAssertFalse(SettingList.isEditableAsText(["a", "", "b"]))
        XCTAssertTrue(SettingList.isEditableAsText(nil))
    }

    func testAnItemKnowsWhatConfigTomlSetsForIt() throws {
        let items = try XCTUnwrap(SettingsDocument(json: """
        {"config_path": "", "overlay_path": "", "config_read_only": false, "overlay_exists": true,
         "sections": [{"id": "appearance", "label": "Appearance"}],
         "settings": [
           {"key": "colors.cursor", "section": "appearance", "label": "Cursor", "kind": "color",
            "value": "#ff0000", "default": null, "source": "overlay", "file_value": "#00ff00", "doc": ""},
           {"key": "colors.background", "section": "appearance", "label": "Background", "kind": "color",
            "value": null, "default": null, "source": "default", "file_value": null, "doc": ""}
         ], "warnings": [], "error": null}
        """)).settings
        XCTAssertEqual(items[0].fileValue as? String, "#00ff00")
        XCTAssertNil(items[1].fileValue)
    }

    func testNoticeSaysWhatTheFilesMean() throws {
        let doc = try document()
        let notice = try XCTUnwrap(doc.notice)
        XCTAssertFalse(notice.isError)
        XCTAssertTrue(notice.text.contains("read-only"))
        XCTAssertTrue(notice.text.contains("font.famliy"))
        let broken = try XCTUnwrap(SettingsDocument(json: """
        {"config_path": "", "overlay_path": "", "config_read_only": false, "overlay_exists": false,
         "sections": [], "settings": [], "warnings": [], "error": "bad line"}
        """))
        XCTAssertEqual(broken.notice?.isError, true)
        let clean = try XCTUnwrap(SettingsDocument(json: """
        {"config_path": "", "overlay_path": "", "config_read_only": false, "overlay_exists": false,
         "sections": [], "settings": [], "warnings": [], "error": null}
        """))
        XCTAssertNil(clean.notice)
    }

    private func item(_ key: String, section: String) -> SettingItem {
        SettingItem(json: ["key": key, "section": section, "label": key, "kind": "text",
                           "value": "", "default": "", "source": "default", "doc": ""])!
    }
}

@MainActor
final class SettingsStoreNavigationTests: XCTestCase {
    func testPickingASectionLeavesTheSearch() {
        let store = SettingsStore()
        store.selectedSection = "font"
        store.query = "blink"
        XCTAssertNil(store.selectedSection)
        store.selectedSection = "font"
        XCTAssertEqual(store.query, "")
        XCTAssertEqual(store.selectedSection, "font")
    }

    func testClearingTheSearchReturnsToTheSectionBeforeIt() {
        let store = SettingsStore()
        store.selectedSection = "window"
        store.query = "size"
        store.query = ""
        XCTAssertEqual(store.selectedSection, "window")
    }
}

final class RemoteHostEntryTests: XCTestCase {
    func testEntriesReadTheRemoteValueWithItsDefaults() {
        let value = JSON.decode("""
        [{"name": "devbox", "host": "me@devbox", "enabled": false, "clipboard_read": "never"},
         {"name": "pi", "host": "pi"},
         {"host": "nameless"}]
        """)
        XCTAssertEqual(RemoteHostEntry.entries(value), [
            RemoteHostEntry(name: "devbox", target: "me@devbox", enabled: false, clipboardRead: "never"),
            RemoteHostEntry(name: "pi", target: "pi"),
        ])
    }

    func testAnUnsetValueHasNoHosts() {
        XCTAssertEqual(RemoteHostEntry.entries(NSNull()), [])
        XCTAssertEqual(RemoteHostEntry.entries(nil), [])
    }

    func testATailnetHostKeepsItsAddress() {
        let value = JSON.decode("""
        [{"name": "bastion", "host": "bastion", "tailnet": "wss://bastion.tail1234.ts.net/v1/connect"}]
        """)
        XCTAssertEqual(RemoteHostEntry.entries(value), [
            RemoteHostEntry(name: "bastion", target: "bastion", tailnet: "wss://bastion.tail1234.ts.net/v1/connect"),
        ])
    }

    func testATailnetOnlyHostHasNoSSHTarget() {
        let value = JSON.decode("""
        [{"name": "bastion", "tailnet": "wss://bastion.tail2177a1.ts.net/v1/connect"}]
        """)
        XCTAssertEqual(RemoteHostEntry.entries(value), [
            RemoteHostEntry(name: "bastion", target: "", tailnet: "wss://bastion.tail2177a1.ts.net/v1/connect"),
        ])
    }

    func testIconIsDecodedAndBlankIsDefault() {
        let value = JSON.decode("""
        [{"name": "studio", "host": "me@studio", "icon": "mac-studio"},
         {"name": "mini", "host": "me@mini", "icon": "  "},
         {"name": "box", "host": "me@box"}]
        """)
        XCTAssertEqual(RemoteHostEntry.entries(value), [
            RemoteHostEntry(name: "studio", target: "me@studio", icon: "mac-studio"),
            RemoteHostEntry(name: "mini", target: "me@mini", icon: nil),
            RemoteHostEntry(name: "box", target: "me@box", icon: nil),
        ])
    }
}

@MainActor
final class RemoteIconTests: XCTestCase {
    func testAllPresetSymbolsExistOnMacOS() {
        for preset in RemoteIcon.presets {
            XCTAssertNotNil(NSImage(systemSymbolName: preset.symbol, accessibilityDescription: nil),
                            "missing SF Symbol \(preset.symbol) for preset \(preset.id)")
        }
    }

    func testResolvesPresetsRawSymbolsAndFallback() {
        XCTAssertEqual(RemoteIcon.symbol(for: nil), "globe")
        XCTAssertEqual(RemoteIcon.symbol(for: ""), "globe")
        XCTAssertEqual(RemoteIcon.symbol(for: "mac-studio"), "macstudio")
        XCTAssertEqual(RemoteIcon.symbol(for: "mac-mini"), "macmini")
        XCTAssertEqual(RemoteIcon.symbol(for: "server"), "server.rack")
        XCTAssertEqual(RemoteIcon.symbol(for: "xserve"), "xserve")
        XCTAssertEqual(RemoteIcon.symbol(for: "not.a.real.symbol.xyz", symbolExists: { _ in false }), "globe")

        XCTAssertEqual(RemoteIcon.presetId(for: nil), "")
        XCTAssertEqual(RemoteIcon.presetId(for: ""), "")
        XCTAssertEqual(RemoteIcon.presetId(for: "globe"), "")
        XCTAssertEqual(RemoteIcon.presetId(for: "mac-studio"), "mac-studio")
        XCTAssertEqual(RemoteIcon.presetId(for: "macstudio"), "mac-studio")
        XCTAssertNil(RemoteIcon.presetId(for: "xserve"))
    }

    func testConfigHostSymbolUsesRemoteIcon() {
        let cfg = AppConfig()
        cfg.apply([
            "config": [
                "remote": [
                    ["name": "studio", "host": "studio", "icon": "mac-studio"],
                    ["name": "mini", "host": "mini", "icon": "mac-mini"],
                    ["name": "devbox", "host": "devbox"],
                ],
            ],
        ])
        XCTAssertEqual(cfg.hostSymbol(for: localHost), "laptopcomputer")
        XCTAssertEqual(cfg.hostSymbol(for: "studio"), "macstudio")
        XCTAssertEqual(cfg.hostSymbol(for: "mini"), "macmini")
        XCTAssertEqual(cfg.hostSymbol(for: "devbox"), "globe")
        XCTAssertEqual(cfg.hostSymbol(for: "unknown"), "globe")
    }
}

final class HostNameSuggestionTests: XCTestCase {
    func testANameFromTheAddress() {
        XCTAssertEqual(HostNameSuggestion.from("me@devbox.example.org"), "devbox")
        XCTAssertEqual(HostNameSuggestion.from("bastion.tail2177a1.ts.net"), "bastion")
        XCTAssertEqual(HostNameSuggestion.from("ssh://me@mini:2222"), "mini")
        XCTAssertEqual(HostNameSuggestion.from("wss://build-01.tail1.ts.net/v1/connect"), "build-01")
        XCTAssertEqual(HostNameSuggestion.from(" pi "), "pi")
        XCTAssertEqual(HostNameSuggestion.from("ws://100.64.0.1:7297"), "100-64-0-1")
        XCTAssertEqual(HostNameSuggestion.from("nkl@10.50.0.24"), "10-50-0-24")
        // None a `[[remote]]` could have: the name is asked for.
        XCTAssertEqual(HostNameSuggestion.from("local"), "")
        XCTAssertEqual(HostNameSuggestion.from(""), "")
    }
}

final class RemoteStatusTests: XCTestCase {
    func testTransportReadWithItsDefault() {
        let ssh = RemoteStatus(json: JSON.decode(#"{"name": "devbox", "phase": "connected"}"#))
        XCTAssertEqual(ssh?.transport, "ssh")
        XCTAssertEqual(ssh?.transportLabel, "SSH")
        let tailnet = RemoteStatus(json: JSON.decode(#"{"name": "bastion", "transport": "tailnet", "via": "node"}"#))
        XCTAssertEqual(tailnet?.via, "node")
        XCTAssertEqual(tailnet?.transportLabel, "Tailscale, through Thurm's own node")
        let wg = RemoteStatus(json: JSON.decode(#"{"name": "unifi", "transport": "wireguard"}"#))
        XCTAssertEqual(wg?.transport, "wireguard")
        XCTAssertEqual(wg?.transportLabel, "WireGuard")
    }
}

final class SshAgentProbeTests: XCTestCase {
    private func makeTempDir(_ name: String) throws -> String {
        // Keep path short enough for macOS sockaddr_un.sun_path (104 bytes).
        let raw = "/tmp/thurm-swift-\(name)-\(getpid())-\(UUID().uuidString.prefix(8))"
        try FileManager.default.createDirectory(atPath: raw, withIntermediateDirectories: true)
        guard let canonical = Darwin.realpath(raw, nil) else {
            return raw
        }
        defer { Darwin.free(canonical) }
        return String(cString: canonical)
    }

    private func bindUnixSocket(at path: String, mode: mode_t) throws -> Int32 {
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        XCTAssertGreaterThanOrEqual(fd, 0, "socket() failed")
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8CString)
        XCTAssertLessThanOrEqual(bytes.count, MemoryLayout.size(ofValue: addr.sun_path))
        withUnsafeMutableBytes(of: &addr.sun_path) { rawBuf in
            bytes.withUnsafeBytes { src in
                rawBuf.copyBytes(from: src)
            }
        }
        let len = socklen_t(MemoryLayout<sa_family_t>.size + bytes.count)
        let rc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sa in
                Darwin.bind(fd, sa, len)
            }
        }
        XCTAssertEqual(rc, 0, "bind(\(path)) failed with errno \(errno)")
        XCTAssertEqual(Darwin.chmod(path, mode), 0)
        return fd
    }

    func testProbeAcceptsValidSocketAndLaunchdStyleSocket() throws {
        let dir = try makeTempDir("ok")
        defer { try? FileManager.default.removeItem(atPath: dir) }
        XCTAssertEqual(Darwin.chmod(dir, 0o700), 0)

        let sock = "\(dir)/agent.sock"
        let fd = try bindUnixSocket(at: sock, mode: 0o600)
        defer { Darwin.close(fd) }

        let env = SshAgentEnvironment(homeDirectory: dir, xdgRuntimeDir: nil, sshAuthSock: sock)
        XCTAssertEqual(
            SshAgentProbe.probe(agent: .system, customSocket: "", environment: env),
            .available(path: sock)
        )

        // 0o666 inside a 0o700 user-owned directory (macOS launchd style) is safe.
        let launchdSock = "\(dir)/Listeners"
        let fd2 = try bindUnixSocket(at: launchdSock, mode: 0o666)
        defer { Darwin.close(fd2) }
        XCTAssertEqual(
            SshAgentProbe.probe(agent: .custom, customSocket: "~/Listeners", environment: env),
            .available(path: launchdSock)
        )
    }

    func testProbeRejectsMissingRegularFileAndWorldWritableInOpenDir() throws {
        let dir = try makeTempDir("bad")
        defer { try? FileManager.default.removeItem(atPath: dir) }
        XCTAssertEqual(Darwin.chmod(dir, 0o755), 0)

        let env = SshAgentEnvironment(homeDirectory: dir, xdgRuntimeDir: nil, sshAuthSock: nil)
        XCTAssertEqual(
            SshAgentProbe.probe(agent: .system, customSocket: "", environment: env),
            .notFound(path: nil)
        )

        let missing = "\(dir)/missing.sock"
        XCTAssertEqual(
            SshAgentProbe.probe(agent: .custom, customSocket: missing, environment: env),
            .notFound(path: missing)
        )

        let regular = "\(dir)/plain.txt"
        FileManager.default.createFile(atPath: regular, contents: Data("hi".utf8))
        let fileRes = SshAgentProbe.probe(agent: .custom, customSocket: regular, environment: env)
        guard case .unsafePermissions(let path, _) = fileRes else {
            return XCTFail("Expected unsafePermissions for regular file, got \(fileRes)")
        }
        XCTAssertEqual(path, regular)

        let badSock = "\(dir)/open.sock"
        let fd = try bindUnixSocket(at: badSock, mode: 0o666)
        defer { Darwin.close(fd) }
        let openRes = SshAgentProbe.probe(agent: .custom, customSocket: badSock, environment: env)
        guard case .unsafePermissions = openRes else {
            return XCTFail("Expected unsafePermissions for 0o666 socket in 0o755 dir, got \(openRes)")
        }

        // Empty custom socket reports neutral notConfigured rather than invalid.
        XCTAssertEqual(
            SshAgentProbe.probe(agent: .custom, customSocket: "", environment: env),
            .notConfigured(reason: "Enter a custom SSH agent socket path")
        )

        // World-writable non-sticky ancestor (0o777) must be rejected even with 0o600 socket.
        let worldAnc = "\(dir)/world_anc"
        let privChild = "\(worldAnc)/priv"
        try FileManager.default.createDirectory(atPath: privChild, withIntermediateDirectories: true)
        XCTAssertEqual(Darwin.chmod(privChild, 0o700), 0)
        let nestedSock = "\(privChild)/nested.sock"
        let fdNested = try bindUnixSocket(at: nestedSock, mode: 0o600)
        defer { Darwin.close(fdNested) }
        XCTAssertEqual(Darwin.chmod(worldAnc, 0o777), 0)
        if case .unsafePermissions = SshAgentProbe.probe(agent: .custom, customSocket: nestedSock, environment: env) {
        } else {
            XCTFail("Expected unsafePermissions for 0o777 non-sticky ancestor")
        }
        XCTAssertEqual(Darwin.chmod(worldAnc, 0o1777), 0)
        XCTAssertEqual(
            SshAgentProbe.probe(agent: .custom, customSocket: nestedSock, environment: env),
            .available(path: nestedSock)
        )

        // Symlink loop must fail closed with bounded hops.
        let loopA = "\(dir)/loop_a"
        let loopB = "\(dir)/loop_b"
        XCTAssertEqual(Darwin.symlink(loopB, loopA), 0)
        XCTAssertEqual(Darwin.symlink(loopA, loopB), 0)
        if case .unsafePermissions = SshAgentProbe.probe(agent: .custom, customSocket: loopA, environment: env) {
        } else {
            XCTFail("Expected unsafePermissions for symlink loop")
        }
    }

    func testCustomPathExpansionAndUnsafeScalarRejection() {
        let env = SshAgentEnvironment(homeDirectory: "/Users/alice", xdgRuntimeDir: "/run/user/501", sshAuthSock: nil)
        XCTAssertEqual(
            SshAgentProbe.expandCustomSocket("~/my/agent.sock", homeDirectory: "/Users/alice"),
            .success("/Users/alice/my/agent.sock")
        )
        for bad in [
            "relative.sock",
            "~/",
            "~//agent.sock",
            "~other/agent.sock",
            "/tmp/${AWS_SECRET_ACCESS_KEY}/agent.sock",
            "/tmp/$HOME/agent.sock",
            "/tmp/back\\slash.sock",
            "/tmp/bad\"quote.sock",
            "/tmp/bad\nline.sock",
            "/tmp/bad\u{0600}scalar.sock",
            "/tmp/bad\u{200B}zwsp.sock",
        ] {
            if case .success = SshAgentProbe.expandCustomSocket(bad, homeDirectory: env.homeDirectory) {
                XCTFail("Expected rejection for \(bad.debugDescription)")
            }
        }
        if case .success(let list) = SshAgentProbe.candidates(for: .onePassword, customSocket: "", environment: env) {
            XCTAssertEqual(list, ["/Users/alice/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock"])
        } else {
            XCTFail("Expected 1password candidate")
        }
        if case .success(let yk) = SshAgentProbe.candidates(for: .yubikeyAgent, customSocket: "", environment: env) {
            XCTAssertTrue(yk.contains("/run/user/501/yubikey-agent/yubikey-agent.sock"))
            XCTAssertTrue(yk.contains("/run/user/501/yubikey-agent.sock"))
        } else {
            XCTFail("Expected yubikey candidates")
        }
        // Non-absolute XDG_RUNTIME_DIR is ignored per XDG spec.
        let relXdgEnv = SshAgentEnvironment(homeDirectory: "/Users/alice", xdgRuntimeDir: "rel/xdg", sshAuthSock: nil)
        if case .success(let gpg) = SshAgentProbe.candidates(for: .gpgAgent, customSocket: "", environment: relXdgEnv) {
            XCTAssertEqual(gpg, ["/Users/alice/.gnupg/S.gpg-agent.ssh"])
        } else {
            XCTFail("Expected gpg fallback without relative XDG_RUNTIME_DIR")
        }
    }

    @MainActor
    func testStatusModelCancellationAndRapidSwitchGeneration() async throws {
        let dir = try makeTempDir("async")
        defer { try? FileManager.default.removeItem(atPath: dir) }
        XCTAssertEqual(Darwin.chmod(dir, 0o700), 0)
        let sock = "\(dir)/agent.sock"
        let fd = try bindUnixSocket(at: sock, mode: 0o600)
        defer { Darwin.close(fd) }

        let env = SshAgentEnvironment(homeDirectory: dir, xdgRuntimeDir: nil, sshAuthSock: sock)
        let model = SshAgentStatusModel()

        // Rapidly switch from a valid system socket to an empty custom socket; final generation wins.
        model.refresh(agentRaw: "system", customSocket: "", environment: env)
        model.refresh(agentRaw: "custom", customSocket: "", environment: env)
        try await Task.sleep(nanoseconds: 100_000_000)
        XCTAssertEqual(model.availability, .notConfigured(reason: "Enter a custom SSH agent socket path"))
        XCTAssertFalse(model.isChecking)

        // Cancel suppresses in-flight updates.
        model.refresh(agentRaw: "system", customSocket: "", environment: env)
        model.cancel()
        try await Task.sleep(nanoseconds: 100_000_000)
        XCTAssertEqual(model.availability, .notConfigured(reason: "Enter a custom SSH agent socket path"))
        XCTAssertFalse(model.isChecking)
    }

    func testSettingsModelDecodesAndGroupsSshAgentSettings() throws {
        let json = """
        {
          "config_path": "/Users/me/.config/thurm/config.toml",
          "overlay_path": "/Users/me/.config/thurm/settings.toml",
          "config_read_only": false,
          "overlay_exists": true,
          "sections": [{"id": "remotes", "label": "Remotes"}],
          "settings": [
            {"key": "remote", "section": "remotes", "label": "Remote hosts", "kind": "table",
             "value": [], "default": [], "source": "default", "doc": "Remote hosts."},
            {"key": "ssh_agent", "section": "remotes", "label": "SSH agent", "kind": "enum",
             "value": "1password", "default": "system", "source": "overlay", "doc": "SSH agent.",
             "options": ["system", "1password", "secretive", "bitwarden", "yubikey_agent", "gpg_agent", "custom"]},
            {"key": "ssh_agent_socket", "section": "remotes", "label": "Custom socket path", "kind": "text",
             "value": "~/agent.sock", "default": "", "source": "overlay", "doc": "Custom socket."}
          ],
          "warnings": [],
          "error": null
        }
        """
        let doc = try XCTUnwrap(SettingsDocument(json: json))
        let agent = try XCTUnwrap(doc.settings.first { $0.key == "ssh_agent" })
        XCTAssertEqual(agent.text, "1password")
        XCTAssertEqual(agent.options.count, 7)
        XCTAssertTrue(agent.isOverridden)
        let groups = SettingGroups.split(doc.settings)
        XCTAssertEqual(groups.map(\.heading), ["Remote Hosts", "SSH Agent"])
        XCTAssertEqual(groups[1].items.map(\.key), ["ssh_agent", "ssh_agent_socket"])
    }
}

final class DirectHostModelAndValidationTests: XCTestCase {
    func testDirectRemoteHostEntryDecodesAllFieldsAndSuppressesForwardLinks() throws {
        let json = JSON.decode("""
        [
          {
            "name": "lab",
            "host": "me@lab.example.com:2222",
            "mode": "direct",
            "transport": "mosh_only",
            "user": "deploy",
            "identity_file": "~/.ssh/id_ed25519",
            "host_keys": ["SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU"],
            "mosh_server": "/opt/homebrew/bin/mosh-server",
            "mosh_ports": "60000:60100",
            "forward_links": true
          },
          {
            "name": "bastion",
            "host": "bastion",
            "mode": "direct"
          }
        ]
        """)
        let entries = RemoteHostEntry.entries(json)
        XCTAssertEqual(entries.count, 2)

        let lab = entries[0]
        XCTAssertEqual(lab.mode, .direct)
        XCTAssertTrue(lab.isDirect)
        XCTAssertEqual(lab.transport, .moshOnly)
        XCTAssertEqual(lab.effectiveTransport, .moshOnly)
        XCTAssertEqual(lab.directBadgeLabel, "Direct · Mosh Only")
        XCTAssertEqual(lab.user, "deploy")
        XCTAssertEqual(lab.identityFile, "~/.ssh/id_ed25519")
        XCTAssertEqual(lab.hostKeys, ["SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU"])
        XCTAssertEqual(lab.moshServer, "/opt/homebrew/bin/mosh-server")
        XCTAssertEqual(lab.moshPorts, "60000:60100")
        XCTAssertFalse(lab.forwardLinks)
        XCTAssertFalse(lab.effectiveForwardLinks)

        let bastion = entries[1]
        XCTAssertEqual(bastion.mode, .direct)
        XCTAssertNil(bastion.transport)
        XCTAssertEqual(bastion.effectiveTransport, .mosh)
        XCTAssertEqual(bastion.directBadgeLabel, "Direct · Mosh")
        XCTAssertFalse(bastion.forwardLinks)
        XCTAssertFalse(bastion.effectiveForwardLinks)
    }

    func testDirectHostValidationRules() {
        XCTAssertNil(DirectHostValidation.validateCombination(
            transport: .mosh, wireguard: "wg0", moshServer: "/usr/bin/mosh-server", moshPorts: "60000:60010"
        ))
        XCTAssertNil(DirectHostValidation.validateCombination(
            transport: .moshOnly, wireguard: "wg0", moshServer: "/usr/bin/mosh-server", moshPorts: "60000:60010"
        ))
        XCTAssertNil(DirectHostValidation.validateCombination(
            transport: .ssh, wireguard: "wg0", moshServer: nil, moshPorts: nil
        ))

        // SSH only must reject mosh_server and mosh_ports.
        XCTAssertNotNil(DirectHostValidation.validateCombination(
            transport: .ssh, wireguard: nil, moshServer: "/usr/bin/mosh-server"
        ))
        XCTAssertNotNil(DirectHostValidation.validateCombination(
            transport: .ssh, wireguard: nil, moshPorts: "60001"
        ))

        // Mosh ports validation
        XCTAssertNil(DirectHostValidation.validateMoshPorts("60001"))
        XCTAssertNil(DirectHostValidation.validateMoshPorts("60000:60100"))
        XCTAssertNotNil(DirectHostValidation.validateMoshPorts("0"))
        XCTAssertNotNil(DirectHostValidation.validateMoshPorts("60100:60000"))
        XCTAssertNotNil(DirectHostValidation.validateMoshPorts("60000:60100:60200"))
        XCTAssertNotNil(DirectHostValidation.validateMoshPorts("abc"))

        // Mosh server validation
        XCTAssertNil(DirectHostValidation.validateMoshServer("~/bin/mosh-server"))
        XCTAssertNotNil(DirectHostValidation.validateMoshServer("../mosh-server"))
        XCTAssertNotNil(DirectHostValidation.validateMoshServer("/usr/bin/../mosh-server"))
        XCTAssertNotNil(DirectHostValidation.validateMoshServer("mosh-server;id"))

        // Host key fingerprint validation (padded and unpadded 32-byte SHA-256)
        XCTAssertNil(DirectHostValidation.validateHostKeyFingerprint("SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU"))
        XCTAssertNil(DirectHostValidation.validateHostKeyFingerprint("SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="))
        XCTAssertNotNil(DirectHostValidation.validateHostKeyFingerprint("MD5:aa:bb"))
        XCTAssertNotNil(DirectHostValidation.validateHostKeyFingerprint("SHA256:YWJj"))
        XCTAssertNotNil(DirectHostValidation.validateHostKeyFingerprint("SHA256:bad key"))

        // User validation
        XCTAssertNil(DirectHostValidation.validateUser("deploy"))
        XCTAssertNotNil(DirectHostValidation.validateUser("-oProxyCommand=id"))
        XCTAssertNotNil(DirectHostValidation.validateUser("me@host"))
        XCTAssertNotNil(DirectHostValidation.validateUser("me host"))
    }
}
