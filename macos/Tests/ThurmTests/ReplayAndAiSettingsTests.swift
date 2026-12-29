import AppKit
import Darwin
import XCTest
@testable import Thurm

final class ReplayExportTests: XCTestCase {
    private func makeTempDir() throws -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-replay-test-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    func testDefaultFilenameUsesPaneNumber() {
        XCTAssertEqual(ReplayExportHelper.defaultFilename(paneNumber: 42), "pane-42.cast")
    }

    func testReplayCastDecoding() throws {
        let okResp: [String: Any] = [
            "ReplayCast": [
                "pane": NSNumber(value: UInt64(7)),
                "cast": "{\"version\":2,\"width\":80,\"height\":24}\n[0.1,\"o\",\"hi\"]\n",
                "truncated": NSNumber(value: true),
            ]
        ]
        let decoded = try ReplayExportHelper.decode(response: okResp).get()
        XCTAssertEqual(decoded.pane, 7)
        XCTAssertTrue(decoded.truncated)
        XCTAssertTrue(decoded.cast.contains("\"version\":2"))

        XCTAssertEqual(
            ReplayExportHelper.decode(response: ["error": "not allowed over the tailnet"]),
            .failure(.daemonError("not allowed over the tailnet"))
        )
        XCTAssertEqual(
            ReplayExportHelper.decode(response: nil),
            .failure(.notConnected)
        )
        XCTAssertEqual(
            ReplayExportHelper.decode(response: ["Ok": NSNull()]),
            .failure(.unexpectedResponse)
        )
    }

    func testWriteSafelyEnforces0600AndRefusesSymlinksAndDirectories() throws {
        let dir = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let cast = "{\"version\":2,\"width\":100,\"height\":30}\n[0.05,\"o\",\"hello\\r\\n\"]\n"
        let dest = dir.appendingPathComponent("session.cast")

        // Pre-existing permissive regular file gets atomically replaced with 0o600.
        try "old".write(to: dest, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: dest.path)

        try ReplayExportHelper.writeSafely(cast: cast, to: dest)
        XCTAssertEqual(try String(contentsOf: dest, encoding: .utf8), cast)

        var st = stat()
        XCTAssertEqual(Darwin.lstat(dest.path, &st), 0)
        XCTAssertEqual(st.st_mode & S_IFMT, S_IFREG)
        XCTAssertEqual(st.st_mode & 0o777, 0o600)

        // Ensure no temporary files remain in the directory.
        let entries = try FileManager.default.contentsOfDirectory(atPath: dir.path)
        XCTAssertEqual(entries, ["session.cast"])

        // Live symlink target must be refused and target left untouched.
        let victim = dir.appendingPathComponent("victim.txt")
        try "untouched".write(to: victim, atomically: true, encoding: .utf8)
        let liveLink = dir.appendingPathComponent("live-link.cast")
        try FileManager.default.createSymbolicLink(at: liveLink, withDestinationURL: victim)
        XCTAssertThrowsError(try ReplayExportHelper.writeSafely(cast: cast, to: liveLink)) { err in
            guard case ReplayExportError.symlinkOrNonRegularFile = err else {
                XCTFail("expected symlinkOrNonRegularFile, got \(err)")
                return
            }
        }
        XCTAssertEqual(try String(contentsOf: victim, encoding: .utf8), "untouched")

        // Dangling symlink target must also be refused.
        let missing = dir.appendingPathComponent("missing.txt")
        let danglingLink = dir.appendingPathComponent("dangling-link.cast")
        try FileManager.default.createSymbolicLink(at: danglingLink, withDestinationURL: missing)
        XCTAssertThrowsError(try ReplayExportHelper.writeSafely(cast: cast, to: danglingLink)) { err in
            guard case ReplayExportError.symlinkOrNonRegularFile = err else {
                XCTFail("expected symlinkOrNonRegularFile, got \(err)")
                return
            }
        }
        XCTAssertFalse(FileManager.default.fileExists(atPath: missing.path))

        // Directory target must be refused.
        let subdir = dir.appendingPathComponent("subdir", isDirectory: true)
        try FileManager.default.createDirectory(at: subdir, withIntermediateDirectories: true)
        XCTAssertThrowsError(try ReplayExportHelper.writeSafely(cast: cast, to: subdir)) { err in
            guard case ReplayExportError.symlinkOrNonRegularFile = err else {
                XCTFail("expected symlinkOrNonRegularFile, got \(err)")
                return
            }
        }

        // Non-file URL must be refused.
        XCTAssertThrowsError(
            try ReplayExportHelper.writeSafely(cast: cast, to: URL(string: "https://example.com/a.cast")!)
        )
    }

    @MainActor
    func testExportReplayMenuItemAndKeybinding() throws {
        _ = NSApplication.shared
        let main = MainMenu.build()
        defer { MainMenu.applyKeys([:], commands: [], in: main) }

        let item = try XCTUnwrap(MainMenu.item(forAction: "export_replay", in: main))
        XCTAssertEqual(item.title, "Export Session Replay…")
        XCTAssertEqual(item.action, #selector(TerminalView.exportSessionReplay(_:)))

        let warnings = MainMenu.applyKeys(["cmd+shift+r": "export_replay"], commands: [], in: main)
        XCTAssertEqual(warnings, [])
        XCTAssertEqual(
            MainMenu.keyedItem("r", [.command, .shift], in: main)?.identifier,
            MainMenu.actionIdentifier("export_replay")
        )
    }
}

final class AiSettingsModelTests: XCTestCase {
    private func aiDocumentJSON(apiKeyValue: String, source: String = "overlay") -> String {
        """
        {
          "config_path": "/Users/me/.config/thurm/config.toml",
          "overlay_path": "/Users/me/.config/thurm/settings.toml",
          "config_read_only": false,
          "overlay_exists": true,
          "sections": [
            {"id": "ai", "label": "AI"}
          ],
          "settings": [
            {"key": "ai.enabled", "section": "ai", "label": "AI features", "kind": "bool",
             "value": true, "default": false, "source": "overlay", "doc": ""},
            {"key": "ai.provider", "section": "ai", "label": "Provider", "kind": "enum",
             "value": "openai_compatible", "default": "apple", "source": "overlay", "doc": "",
             "options": ["apple", "ollama", "mlx", "openai_compatible"]},
            {"key": "ai.api_key", "section": "ai", "label": "API key", "kind": "text",
             "value": \(apiKeyValue), "default": null, "source": "\(source)", "doc": ""}
          ],
          "warnings": [],
          "error": null
        }
        """
    }

    func testAiProviderDecodingAndLabels() throws {
        let doc = try XCTUnwrap(SettingsDocument(json: aiDocumentJSON(apiKeyValue: "null", source: "default")))
        let provider = try XCTUnwrap(doc.setting(forKey: "ai.provider"))
        XCTAssertEqual(provider.kind, .enum)
        XCTAssertEqual(provider.options, ["apple", "ollama", "mlx", "openai_compatible"])
        XCTAssertEqual(provider.text, "openai_compatible")
        XCTAssertEqual(AiSettingsRules.providerLabel("apple"), "Apple Intelligence")
        XCTAssertEqual(AiSettingsRules.providerLabel("ollama"), "Ollama")
        XCTAssertEqual(AiSettingsRules.providerLabel("mlx"), "MLX")
        XCTAssertEqual(AiSettingsRules.providerLabel("openai_compatible"), "OpenAI Compatible")
    }

    func testAiApiKeyNeverPrefillsRedactedAndValidatesInput() throws {
        let redactedDoc = try XCTUnwrap(
            SettingsDocument(json: aiDocumentJSON(apiKeyValue: "\"[REDACTED]\"", source: "overlay"))
        )
        let redactedItem = try XCTUnwrap(redactedDoc.setting(forKey: "ai.api_key"))
        XCTAssertEqual(redactedItem.text, "[REDACTED]")
        XCTAssertEqual(AiSettingsRules.initialDraft(for: redactedItem), "")
        XCTAssertTrue(AiSettingsRules.hasConfiguredKey(redactedItem))
        XCTAssertEqual(AiSettingsRules.placeholder(for: redactedItem), "Configured (hidden)")
        XCTAssertTrue(AiSettingsRules.canClear(item: redactedItem))

        let fileDoc = try XCTUnwrap(
            SettingsDocument(json: aiDocumentJSON(apiKeyValue: "\"[REDACTED]\"", source: "file"))
        )
        let fileItem = try XCTUnwrap(fileDoc.setting(forKey: "ai.api_key"))
        XCTAssertEqual(AiSettingsRules.initialDraft(for: fileItem), "")
        XCTAssertTrue(AiSettingsRules.hasConfiguredKey(fileItem))
        XCTAssertFalse(AiSettingsRules.canClear(item: fileItem))

        let emptyDoc = try XCTUnwrap(
            SettingsDocument(json: aiDocumentJSON(apiKeyValue: "null", source: "default"))
        )
        let emptyItem = try XCTUnwrap(emptyDoc.setting(forKey: "ai.api_key"))
        XCTAssertEqual(AiSettingsRules.initialDraft(for: emptyItem), "")
        XCTAssertFalse(AiSettingsRules.hasConfiguredKey(emptyItem))
        XCTAssertEqual(AiSettingsRules.placeholder(for: emptyItem), "Enter API key")
        XCTAssertFalse(AiSettingsRules.canClear(item: emptyItem))

        // Validation rules.
        XCTAssertEqual(AiSettingsRules.validatedKeyForSave(""), .failure(.empty))
        XCTAssertEqual(AiSettingsRules.validatedKeyForSave("   \t "), .failure(.empty))
        XCTAssertEqual(AiSettingsRules.validatedKeyForSave("[REDACTED]"), .failure(.redactedSentinel))
        XCTAssertEqual(AiSettingsRules.validatedKeyForSave(" [REDACTED] "), .failure(.redactedSentinel))
        XCTAssertEqual(AiSettingsRules.validatedKeyForSave("sk-abc\ndef"), .failure(.controlCharacters))
        XCTAssertEqual(AiSettingsRules.validatedKeyForSave("sk-abc\u{2028}def"), .failure(.controlCharacters))
        XCTAssertEqual(AiSettingsRules.validatedKeyForSave("sk-live-secret-123"), .success("sk-live-secret-123"))
    }

    @MainActor
    func testAiSectionIconIsNotGearshape() {
        XCTAssertNotEqual(SettingsSectionIcons.symbol(for: "ai"), "gearshape")
        XCTAssertNotEqual(SettingsSectionIcons.resolvedSymbol(for: "ai"), "gearshape")
    }
}
