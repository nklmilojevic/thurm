import AppKit
import Metal
import XCTest
@testable import Thurm

@MainActor
final class ProgramResumePickerTests: XCTestCase {
    private func requireMetal() throws {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        _ = try XCTUnwrap(MetalContext.shared, "Metal pipeline initialization failed")
    }

    private func makePaneInfo(
        id: UInt64 = 7,
        host: HostId = localHost,
        alive: Bool = true,
        foregroundName: String? = "zsh",
        restored: Bool = true
    ) throws -> PaneInfo {
        var dict: [String: Any] = [
            "id": id,
            "title": "shell",
            "alive": alive,
            "restored": restored,
        ]
        if let foregroundName {
            dict["foreground"] = ["name": foregroundName]
        }
        return try XCTUnwrap(PaneInfo(json: dict, host: host))
    }

    private func makeRecord(
        pid: UInt32 = 0,
        processName: String = "nvim",
        argv: [String] = ["nvim", "src/lib.rs"],
        cwd: String? = "/tmp/repo",
        trusted: Bool = true,
        rule: String? = "editors",
        untrustedReason: String? = nil,
        detected: Bool = false,
        envKeys: [String] = ["EDITOR"]
    ) -> ProgramResumeRecord {
        ProgramResumeRecord(
            pid: pid,
            processName: processName,
            argv: argv,
            cwd: cwd,
            cwdFromReport: true,
            firstProcess: true,
            reportedAt: 1_700_000_000,
            chosen: true,
            trusted: trusted,
            rule: rule,
            untrustedReason: untrustedReason,
            detected: detected,
            envKeys: envKeys
        )
    }

    func testDecodeResumeRecordsV2AndClamping() throws {
        let jsonString = """
        {
          "ResumeRecordsV2": [
            {
              "pane": 12,
              "records": [
                {
                  "pid": -5,
                  "process_name": "nvim",
                  "argv": ["nvim", "main.rs"],
                  "cwd": "/tmp/project",
                  "cwd_from_report": true,
                  "first_process": true,
                  "reported_at": -42,
                  "chosen": true,
                  "trusted": true,
                  "rule": "editors",
                  "untrusted_reason": null,
                  "detected": false,
                  "env_keys": ["EDITOR", "TERM"]
                },
                {
                  "pid": 5000000000,
                  "process_name": "claude",
                  "argv": ["claude", "--resume", "abc"],
                  "cwd": "/tmp/project",
                  "cwd_from_report": false,
                  "first_process": false,
                  "reported_at": 18446744073709551615,
                  "chosen": false,
                  "trusted": false,
                  "rule": null,
                  "untrusted_reason": "no_rule",
                  "detected": true,
                  "env_keys": []
                }
              ]
            }
          ]
        }
        """
        let obj = try XCTUnwrap(JSON.decode(jsonString))
        let panes = try XCTUnwrap(PaneProgramResumeRecords.decodeList(from: obj, host: localHost))
        XCTAssertEqual(panes.count, 1)
        XCTAssertEqual(panes[0].pane, PaneKey.local(12))
        XCTAssertEqual(panes[0].records.count, 2)

        let first = panes[0].records[0]
        XCTAssertEqual(first.pid, 0)
        XCTAssertEqual(first.reportedAt, 0)
        XCTAssertEqual(first.processName, "nvim")
        XCTAssertEqual(first.argv, ["nvim", "main.rs"])
        XCTAssertEqual(first.cwd, "/tmp/project")
        XCTAssertTrue(first.trusted)
        XCTAssertEqual(first.rule, "editors")
        XCTAssertFalse(first.detected)
        XCTAssertEqual(first.envKeys, ["EDITOR", "TERM"])

        let second = panes[0].records[1]
        XCTAssertEqual(second.pid, UInt32.max)
        XCTAssertEqual(second.reportedAt, UInt64.max)
        XCTAssertFalse(second.trusted)
        XCTAssertEqual(second.untrustedReason, "no_rule")
        XCTAssertTrue(second.detected)

        // Error or unrelated responses return nil.
        XCTAssertNil(PaneProgramResumeRecords.decodeList(from: ["error": "not allowed"]))
        XCTAssertNil(PaneProgramResumeRecords.decodeList(from: nil))

        // Booleans must not decode as numeric PIDs.
        XCTAssertNil(ProgramResumeJSON.clampUInt32(true))
        XCTAssertNil(ProgramResumeJSON.clampUInt64(false))
        XCTAssertEqual(ProgramResumeJSON.clampUInt32(1e20), UInt32.max)
        XCTAssertEqual(ProgramResumeJSON.clampUInt64(1e30), UInt64.max)
    }

    func testSanitizedStripsControlFormatBidiAndSeparators() {
        let dirty = "nvim\t--flag\nfile\r" +
            "\u{0000}\u{001B}[31m" +
            "\u{007F}\u{0085}\u{009B}" +
            "\u{0600}\u{200C}\u{200D}" +
            "\u{202A}a\u{202E}b\u{2066}c\u{2069}" +
            "\u{2028}line\u{2029}para" +
            " cafe\u{0301}"
        let clean = ProgramResumeDisplay.sanitized(dirty)
        XCTAssertEqual(clean, "nvim --flag file [31mabclinepara cafe\u{0301}")
        XCTAssertFalse(clean.unicodeScalars.contains { ProgramResumeDisplay.isRejectedScalar($0) })
    }

    func testSafeShellCommandValidationAndQuoting() {
        // Empty / invalid argv[0] rejected.
        XCTAssertNil(ProgramResumeDisplay.safeShellCommand(argv: []))
        XCTAssertNil(ProgramResumeDisplay.safeShellCommand(argv: [""]))
        XCTAssertNil(ProgramResumeDisplay.safeShellCommand(argv: ["-rf", "/"]))
        XCTAssertNil(ProgramResumeDisplay.safeShellCommand(argv: ["-\u{0301}rf", "/"]))
        XCTAssertNil(ProgramResumeDisplay.safeShellCommand(argv: ["--resume"]))
        XCTAssertNil(ProgramResumeDisplay.safeShellCommand(argv: ["."]))
        XCTAssertNil(ProgramResumeDisplay.safeShellCommand(argv: [".."]))

        // Unsafe scalars & UAX #29 grapheme-cluster bypass attempts rejected everywhere.
        let unsafeInputs: [[String]] = [
            ["nvim", "file\nrm -rf /"],
            ["nvim", "file\r"],
            ["nvim", "\u{001B}[201~"],
            ["nvim", "arg\u{009B}x"],
            ["nvim", "arg\u{0600};id"],
            ["nvim\u{0600}", "ok"],
            ["nvim", "ok\u{202E}"],
            ["nvim", "ok\u{200D}x"],
            ["nvim", "ok\u{2028}x"],
            ["nvim", "ok\u{2029}x"],
        ]
        for argv in unsafeInputs {
            XCTAssertNil(ProgramResumeDisplay.safeShellCommand(argv: argv, shellPath: nil), "should reject \(argv)")
            XCTAssertNil(ProgramResumeDisplay.safeShellCommand(argv: argv, shellPath: "/opt/homebrew/bin/fish"), "should reject \(argv) in fish")
        }

        // Combining mark next to metacharacter is NOT bypassed (iterates unicodeScalars, not Character).
        let combiningArg = ProgramResumeDisplay.safeShellCommand(argv: ["nvim", "a\u{0301};id"], shellPath: nil)
        XCTAssertEqual(combiningArg, "nvim a\\\u{0301}\\;id")

        // When shellPath == nil (or POSIX shell), uses TerminalTextInputLogic.shellEscape (never POSIX '...').
        let nilShellCmd = ProgramResumeDisplay.safeShellCommand(argv: ["nvim", "my file.txt", "it's", "$HOME", ""], shellPath: nil)
        XCTAssertEqual(nilShellCmd, "nvim my\\ file.txt it\\'s \\$HOME ''")

        let zshCmd = ProgramResumeDisplay.safeShellCommand(argv: ["nvim", "two words", "a'b\\c"], shellPath: "/bin/zsh")
        XCTAssertEqual(zshCmd, "nvim two\\ words a\\'b\\\\c")

        // Non-fish basename must not select fish quoting even if parent directory is named "fish".
        let dirFishCmd = ProgramResumeDisplay.safeShellCommand(argv: ["nvim", "two words", "a'b\\c"], shellPath: "/tmp/fish/zsh")
        XCTAssertEqual(dirFishCmd, "nvim two\\ words a\\'b\\\\c")

        // Known fish shell uses fish single-quoting (\ -> \\, ' -> \').
        let fishCmd = ProgramResumeDisplay.safeShellCommand(
            argv: ["nvim", "plain.txt", "two words", "it's\\here", "$HOME", ""],
            shellPath: "/opt/homebrew/bin/fish"
        )
        XCTAssertEqual(fishCmd, "nvim plain.txt 'two words' 'it\\'s\\\\here' '$HOME' ''")
    }

    func testPostRebootResumeBannerStateLifecycle() throws {
        var state = PostRebootResumeBannerState()
        let localPane = PaneKey.local(4)
        let remotePane = PaneKey("devbox", 4)
        let restoredLocal = try makePaneInfo(id: 4, host: localHost, alive: true, restored: true)
        let freshLocal = try makePaneInfo(id: 4, host: localHost, alive: true, restored: false)
        let restoredRemote = try makePaneInfo(id: 4, host: "devbox", alive: true, restored: true)

        XCTAssertTrue(state.shouldShowBanner(for: localPane, info: restoredLocal))
        XCTAssertFalse(state.shouldShowBanner(for: localPane, info: freshLocal))
        XCTAssertFalse(state.shouldShowBanner(for: localPane, info: nil))
        XCTAssertFalse(state.shouldShowBanner(for: remotePane, info: restoredRemote))
        XCTAssertEqual(state.bannerText(for: localPane), "Session restored")

        state.recordFetchResult(pane: localPane, records: [makeRecord()])
        XCTAssertTrue(state.hasFetched(localPane))
        XCTAssertEqual(state.bannerText(for: localPane), "Session restored \u{00B7} 1 resumable program")

        state.recordFetchResult(pane: localPane, records: [makeRecord(), makeRecord(processName: "claude", argv: ["claude"])])
        XCTAssertEqual(state.bannerText(for: localPane), "Session restored \u{00B7} 2 resumable programs")

        state.dismiss(pane: localPane)
        XCTAssertTrue(state.isDismissed(localPane))
        XCTAssertFalse(state.shouldShowBanner(for: localPane, info: restoredLocal))

        state.clearPane(localPane)
        XCTAssertFalse(state.isDismissed(localPane))
        XCTAssertFalse(state.hasFetched(localPane))
        XCTAssertTrue(state.shouldShowBanner(for: localPane, info: restoredLocal))

        state.dismiss(pane: localPane)
        state.clearHost(localHost)
        XCTAssertFalse(state.isDismissed(localPane))
    }

    func testExecutionGuardAndSubPickerActions() throws {
        let pane = PaneKey.local(7)
        let idleShellInfo = try makePaneInfo(id: 7, alive: true, foregroundName: "zsh", restored: true)
        let idleFishLoginInfo = try makePaneInfo(id: 7, alive: true, foregroundName: "-fish", restored: true)
        let busyInfo = try makePaneInfo(id: 7, alive: true, foregroundName: "nvim", restored: true)
        let deadInfo = try makePaneInfo(id: 7, alive: false, foregroundName: "zsh", restored: true)

        let trusted = makeRecord(argv: ["nvim", "src/lib.rs"], trusted: true)
        let untrusted = makeRecord(argv: ["nvim", "src/lib.rs"], trusted: false, rule: nil, untrustedReason: "no_rule")
        let unsafeArgv = makeRecord(argv: ["nvim", "bad\u{0600}arg"], trusted: true)

        XCTAssertTrue(ProgramResumeDisplay.canRunInPane(record: trusted, info: idleShellInfo))
        XCTAssertTrue(ProgramResumeDisplay.canRunInPane(record: trusted, info: idleFishLoginInfo))
        XCTAssertFalse(ProgramResumeDisplay.canRunInPane(record: trusted, info: busyInfo))
        XCTAssertFalse(ProgramResumeDisplay.canRunInPane(record: trusted, info: deadInfo))
        XCTAssertFalse(ProgramResumeDisplay.canRunInPane(record: trusted, info: nil))
        XCTAssertFalse(ProgramResumeDisplay.canRunInPane(record: untrusted, info: idleShellInfo))
        XCTAssertFalse(ProgramResumeDisplay.canRunInPane(record: unsafeArgv, info: idleShellInfo))

        // Untrusted record NEVER exposes a Run action.
        let untrustedItems = ProgramResumePickerLogic.subPickerItems(
            pane: pane,
            record: untrusted,
            paneInfo: idleShellInfo,
            openSettings: {},
            focusPane: {},
            copyCommand: { _ in },
            pasteCommand: { _, _ in XCTFail("untrusted record must never paste") },
            sendEnter: { _, _ in XCTFail("untrusted record must never send Enter") }
        )
        XCTAssertEqual(untrustedItems.map(\.title), ["Focus Pane 7", "Copy Resume Command"])

        // Busy or dead pane NEVER exposes a Run action.
        let busyItems = ProgramResumePickerLogic.subPickerItems(
            pane: pane,
            record: trusted,
            paneInfo: busyInfo,
            openSettings: {},
            focusPane: {},
            copyCommand: { _ in },
            pasteCommand: { _, _ in },
            sendEnter: { _, _ in }
        )
        XCTAssertEqual(busyItems.map(\.title), ["Focus Pane 7", "Copy Resume Command"])

        let deadItems = ProgramResumePickerLogic.subPickerItems(
            pane: pane,
            record: trusted,
            paneInfo: deadInfo,
            openSettings: {},
            focusPane: {},
            copyCommand: { _ in },
            pasteCommand: { _, _ in },
            sendEnter: { _, _ in }
        )
        XCTAssertEqual(deadItems.map(\.title), ["Focus Pane 7", "Copy Resume Command"])

        // Unsafe argv omits both Copy and Run.
        let unsafeItems = ProgramResumePickerLogic.subPickerItems(
            pane: pane,
            record: unsafeArgv,
            paneInfo: idleShellInfo,
            openSettings: {},
            focusPane: {},
            copyCommand: { _ in },
            pasteCommand: { _, _ in },
            sendEnter: { _, _ in }
        )
        XCTAssertEqual(unsafeItems.map(\.title), ["Focus Pane 7"])

        // Trusted record on idle alive pane exposes Run and invokes paste followed by separate \r sendInput.
        var events: [String] = []
        let runnableItems = ProgramResumePickerLogic.subPickerItems(
            pane: pane,
            record: trusted,
            paneInfo: idleShellInfo,
            openSettings: {},
            focusPane: { events.append("focus") },
            copyCommand: { events.append("copy:\($0)") },
            pasteCommand: { key, cmd in
                XCTAssertEqual(key, pane)
                XCTAssertFalse(cmd.contains("\r"))
                XCTAssertFalse(cmd.contains("\n"))
                events.append("paste:\(cmd)")
            },
            sendEnter: { key, data in
                XCTAssertEqual(key, pane)
                XCTAssertEqual(data, Data("\r".utf8))
                events.append("enter")
            }
        )
        XCTAssertEqual(runnableItems.map(\.title), ["Focus Pane 7", "Copy Resume Command", "Run in Pane 7"])
        runnableItems[2].action()
        XCTAssertEqual(events, ["focus", "paste:nvim src/lib.rs", "enter"])
    }

    func testRestoredBannerViewNonFocusStealingAndOverlayStacking() throws {
        try requireMetal()
        _ = NSApplication.shared
        let tv = TerminalView(pane: PaneKey.local(1))
        tv.frame = NSRect(x: 0, y: 0, width: 640, height: 400)

        let banner = RestoredBannerView(onOpenPicker: {}, onDismiss: {})
        XCTAssertFalse(banner.acceptsFirstResponder)
        banner.update(
            text: "Session restored \u{00B7} 1 resumable program",
            showAction: true,
            chrome: SessionManager.shared.config.chrome,
            maxWidth: 600
        )
        XCTAssertGreaterThan(banner.frame.width, 140)
        XCTAssertGreaterThan(banner.frame.height, 16)

        tv.addSubview(banner)
        tv.restoredBannerView = banner
        tv.showToast("Copied")
        tv.layoutOverlays()

        let toast = try XCTUnwrap(tv.toastView)
        XCTAssertLessThanOrEqual(toast.frame.maxY, banner.frame.minY)
    }

    func testSupportsProgramResumeV2DefaultsFalseWhenDisconnectedAndForRemoteHosts() {
        XCTAssertFalse(Core.shared.supportsProgramResumeV2())
        XCTAssertFalse(Core.shared.supportsProgramResumeV2(host: "devbox"))
    }
}
