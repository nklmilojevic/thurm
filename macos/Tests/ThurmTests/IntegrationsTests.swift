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
    }
}
