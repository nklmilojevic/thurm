import AppKit
import XCTest
@testable import Thurm

@MainActor
final class IntegrationsTests: XCTestCase {
    private func runShell(_ script: String) throws -> Int32 {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/sh")
        p.arguments = ["-c", script]
        p.standardOutput = FileHandle.nullDevice
        p.standardError = FileHandle.nullDevice
        try p.run()
        p.waitUntilExit()
        return p.terminationStatus
    }

    func testGlobalInstallScriptGuardsRegularFilesAndPreservesUserNvim() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let cli = dir.appendingPathComponent("thurm-bin")
        let nvim = dir.appendingPathComponent("thurm-nvim-bin")
        try "cli".write(to: cli, atomically: true, encoding: .utf8)
        try "nvim".write(to: nvim, atomically: true, encoding: .utf8)

        let binDir = dir.appendingPathComponent("usr/local/bin")
        let global = binDir.appendingPathComponent("thurm")
        let globalNvim = binDir.appendingPathComponent("thurm-nvim")
        let script = Integrations.globalInstallScript(
            cli: cli.path, global: global.path, nvim: nvim.path, globalNvim: globalNvim.path
        )

        // (a) Empty directory: installs both symlinks cleanly.
        XCTAssertEqual(try runShell(script), 0)
        XCTAssertEqual(try FileManager.default.destinationOfSymbolicLink(atPath: global.path), cli.path)
        XCTAssertEqual(try FileManager.default.destinationOfSymbolicLink(atPath: globalNvim.path), nvim.path)

        // (b) Existing symlinks (even pointing to a directory): replaced cleanly.
        let dummyDir = dir.appendingPathComponent("dummy-dir")
        try FileManager.default.createDirectory(at: dummyDir, withIntermediateDirectories: true)
        try FileManager.default.removeItem(at: global)
        try FileManager.default.createSymbolicLink(at: global, withDestinationURL: dummyDir)
        XCTAssertEqual(try runShell(script), 0)
        XCTAssertEqual(try FileManager.default.destinationOfSymbolicLink(atPath: global.path), cli.path)
        XCTAssertTrue((try FileManager.default.contentsOfDirectory(atPath: dummyDir.path)).isEmpty)

        // (c) Regular file at `global`: refuses and exits non-zero without touching it.
        try FileManager.default.removeItem(at: global)
        try "user binary".write(to: global, atomically: true, encoding: .utf8)
        XCTAssertNotEqual(try runShell(script), 0)
        XCTAssertEqual(try String(contentsOf: global, encoding: .utf8), "user binary")

        // (d) User-owned regular file at `globalNvim`: succeeds and preserves `globalNvim`.
        try FileManager.default.removeItem(at: global)
        try FileManager.default.removeItem(at: globalNvim)
        try "user nvim".write(to: globalNvim, atomically: true, encoding: .utf8)
        XCTAssertEqual(try runShell(script), 0)
        XCTAssertEqual(try FileManager.default.destinationOfSymbolicLink(atPath: global.path), cli.path)
        XCTAssertEqual(try String(contentsOf: globalNvim, encoding: .utf8), "user nvim")
    }

    func testMigrateLaunchAgentMigratesOldPathIgnoresUnrelatedAndRefusesSymlink() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let oldExec = dir.appendingPathComponent("Contents/Helpers/thurmd").path
        let newExec = dir.appendingPathComponent("thurmd-new")
        try "#!/bin/sh\n".write(to: newExec, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: newExec.path)

        func writePlist(_ args: [String], to url: URL) throws {
            let plist: [String: Any] = ["Label": "com.thurm.daemon", "ProgramArguments": args]
            let data = try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
            try data.write(to: url)
        }

        // 1. Migrates old flat path and adds AssociatedBundleIdentifiers.
        let agent = dir.appendingPathComponent("com.thurm.daemon.plist")
        try writePlist([oldExec, "--foreground"], to: agent)
        Integrations.shared.migrateLaunchAgentIfNeeded(
            oldPath: oldExec, newPath: newExec.path, launchAgent: agent, bundleId: "com.thurm.test"
        )
        let migratedData = try Data(contentsOf: agent)
        let migrated = try XCTUnwrap(PropertyListSerialization.propertyList(from: migratedData, format: nil) as? [String: Any])
        XCTAssertEqual(migrated["ProgramArguments"] as? [String], [newExec.path, "--foreground"])
        XCTAssertEqual(migrated["AssociatedBundleIdentifiers"] as? [String], ["com.thurm.test"])

        // 2. Ignores unrelated plist.
        let unrelated = dir.appendingPathComponent("unrelated.plist")
        try writePlist(["/opt/other/thurmd"], to: unrelated)
        let unrelatedBefore = try Data(contentsOf: unrelated)
        Integrations.shared.migrateLaunchAgentIfNeeded(
            oldPath: oldExec, newPath: newExec.path, launchAgent: unrelated, bundleId: "com.thurm.test"
        )
        XCTAssertEqual(try Data(contentsOf: unrelated), unrelatedBefore)

        // 3. Refuses symlinked LaunchAgent plist.
        let target = dir.appendingPathComponent("target.plist")
        try writePlist([oldExec], to: target)
        let targetBefore = try Data(contentsOf: target)
        let symlink = dir.appendingPathComponent("symlink.plist")
        try FileManager.default.createSymbolicLink(at: symlink, withDestinationURL: target)
        Integrations.shared.migrateLaunchAgentIfNeeded(
            oldPath: oldExec, newPath: newExec.path, launchAgent: symlink, bundleId: "com.thurm.test"
        )
        let attrs = try FileManager.default.attributesOfItem(atPath: symlink.path)
        XCTAssertEqual(attrs[.type] as? FileAttributeType, .typeSymbolicLink)
        XCTAssertEqual(try Data(contentsOf: target), targetBefore)
    }

    func testMenuNeedsUpdateIsNonBlocking() {
        let menu = NSMenu(title: "Integrations")
        let start = Date()
        Integrations.shared.menuNeedsUpdate(menu)
        let elapsed = Date().timeIntervalSince(start)
        Integrations.shared.menuDidClose(menu)
        XCTAssertLessThan(elapsed, 0.2)
        XCTAssertFalse(menu.items.isEmpty)
        let setupItem = menu.items.first { $0.title == "Setup Assistant…" }
        XCTAssertNotNil(setupItem)
        XCTAssertNotNil(setupItem?.action)
        XCTAssertTrue(setupItem?.isEnabled == true)
    }

    func testDecodeHookAgentsAndSkillTargets() throws {
        let hooksJSON = """
        [
          {"agent":"claude","name":"Claude Code","installed":6,"total":6,"present":true,"path":"/Users/u/.claude/settings.json"},
          {"agent":"opencode","name":"OpenCode","installed":0,"total":6,"present":true,"path":"/Users/u/.config/opencode/plugins/thurm.js"},
          {"agent":"codex","name":"Codex","installed":0,"total":3,"present":false,"path":"/Users/u/.codex/hooks.json"}
        ]
        """
        let hooks = Integrations.decodeHookAgents(from: Data(hooksJSON.utf8))
        XCTAssertEqual(hooks.count, 3)
        XCTAssertEqual(hooks[0].kind, "claude")
        XCTAssertEqual(hooks[0].installed, 6)
        XCTAssertEqual(hooks[1].kind, "opencode")
        XCTAssertTrue(hooks[1].present)
        XCTAssertEqual(hooks[2].present, false)

        let skillsJSON = """
        [
          {"name":"Claude Code","present":true,"state":"current"},
          {"name":"Codex, OpenCode, Pi","present":true,"state":"missing"},
          {"name":"Antigravity","present":false,"state":"missing"}
        ]
        """
        let skills = Integrations.decodeSkillTargets(from: Data(skillsJSON.utf8))
        XCTAssertEqual(skills.count, 3)
        XCTAssertEqual(skills[0].state, "current")
        XCTAssertEqual(skills[1].name, "Codex, OpenCode, Pi")
        XCTAssertEqual(skills[1].state, "missing")
        XCTAssertFalse(skills[2].present)

        XCTAssertTrue(Integrations.decodeHookAgents(from: Data("not-json".utf8)).isEmpty)
        XCTAssertTrue(Integrations.decodeSkillTargets(from: Data("{}".utf8)).isEmpty)
    }

    func testShouldPresentOnboardingLogic() {
        let completeHook = Integrations.HookAgent(
            kind: "claude", name: "Claude Code", installed: 6, total: 6, present: true, path: "/a"
        )
        let missingHook = Integrations.HookAgent(
            kind: "opencode", name: "OpenCode", installed: 0, total: 6, present: true, path: "/b"
        )
        let absentHook = Integrations.HookAgent(
            kind: "codex", name: "Codex", installed: 0, total: 3, present: false, path: "/c"
        )
        let currentSkill = Integrations.SkillTarget(name: "Claude Code", present: true, state: "current")
        let otherSkill = Integrations.SkillTarget(name: "Custom", present: true, state: "other")
        let missingSkill = Integrations.SkillTarget(name: "OpenCode", present: true, state: "missing")
        let absentSkill = Integrations.SkillTarget(name: "Antigravity", present: false, state: "missing")

        XCTAssertFalse(Integrations.shouldPresentOnboarding(
            cliInstalled: true,
            hooks: [completeHook, absentHook],
            skills: [currentSkill, otherSkill, absentSkill]
        ))
        XCTAssertTrue(Integrations.shouldPresentOnboarding(
            cliInstalled: false,
            hooks: [completeHook],
            skills: [currentSkill]
        ))
        XCTAssertTrue(Integrations.shouldPresentOnboarding(
            cliInstalled: true,
            hooks: [completeHook, missingHook],
            skills: [currentSkill]
        ))
        XCTAssertTrue(Integrations.shouldPresentOnboarding(
            cliInstalled: true,
            hooks: [completeHook],
            skills: [currentSkill, missingSkill]
        ))
    }

    func testReadAgentSessionTitles() {
        XCTAssertTrue(Integrations.readAgentSessionTitles(from: "{}"))
        XCTAssertTrue(Integrations.readAgentSessionTitles(from: "invalid"))
        XCTAssertTrue(Integrations.readAgentSessionTitles(from: #"{"config":{"agents":{"session_titles":true}}}"#))
        XCTAssertFalse(Integrations.readAgentSessionTitles(from: #"{"config":{"agents":{"session_titles":false}}}"#))
        XCTAssertFalse(Integrations.readAgentSessionTitles(from: #"{"agents":{"session_titles":false}}"#))
    }
}
