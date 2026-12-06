import XCTest
@testable import Thurm

@MainActor
final class UsageLimitsTests: XCTestCase {
    func testClaudeUsage() throws {
        let json = """
        {"five_hour": {"utilization": 62.0, "resets_at": "2025-12-23T16:00:00.000Z"},
         "seven_day": {"utilization": 18, "resets_at": "2025-12-29T23:00:00+00:00"},
         "seven_day_opus": null, "extra_usage": {"is_enabled": false}}
        """
        let windows = try XCTUnwrap(UsageLimits.parseClaudeUsage(Data(json.utf8)))
        XCTAssertEqual(windows.map(\.label), ["5h", "wk"])
        XCTAssertEqual(windows.map(\.usedPercent), [62, 18])
        XCTAssertEqual(windows[0].resetsAt, Date(timeIntervalSince1970: 1_766_505_600))
        XCTAssertEqual(windows[1].resetsAt, Date(timeIntervalSince1970: 1_767_049_200))
    }

    /// A window without utilization (no use yet on a new plan) is left out, not shown as full.
    func testClaudeUsageSkipsEmptyWindows() throws {
        let json = #"{"five_hour": null, "seven_day": {"utilization": 4, "resets_at": null}}"#
        let windows = try XCTUnwrap(UsageLimits.parseClaudeUsage(Data(json.utf8)))
        XCTAssertEqual(windows, [UsageWindow(minutes: 10080, usedPercent: 4, resetsAt: nil)])
        XCTAssertNil(UsageLimits.parseClaudeUsage(Data("[]".utf8)))
    }

    /// An answer without either window is a failed read, not an empty one.
    func testClaudeUsageWithoutWindowsFails() {
        XCTAssertNil(UsageLimits.parseClaudeUsage(Data("{}".utf8)))
        XCTAssertNil(UsageLimits.parseClaudeUsage(Data(#"{"five_hour": null, "seven_day": {"resets_at": null}}"#.utf8)))
        let one = #"{"five_hour": {"utilization": 9, "resets_at": null}}"#
        XCTAssertEqual(UsageLimits.parseClaudeUsage(Data(one.utf8))?.map(\.label), ["5h"])
    }

    func testClaudeCredentials() throws {
        let json = #"{"claudeAiOauth": {"accessToken": "t0k", "expiresAt": 1766505600000}}"#
        let c = try XCTUnwrap(UsageLimits.parseClaudeCredentials(Data(json.utf8)))
        XCTAssertEqual(c.token, "t0k")
        XCTAssertEqual(c.expiresAt, Date(timeIntervalSince1970: 1_766_505_600))
        // `security -w` prints hex for a value it takes for binary.
        let hex = Data(json.utf8).map { String(format: "%02x", $0) }.joined() + "\n"
        XCTAssertEqual(UsageLimits.parseClaudeCredentials(Data(hex.utf8))?.token, "t0k")
        // Only an MCP sign-in: nothing for usage.
        XCTAssertNil(UsageLimits.parseClaudeCredentials(Data(#"{"mcpOAuth": {}}"#.utf8)))
    }

    func testCodexSnapshotTakesTheLastOne() throws {
        let log = """
        {"timestamp":"2026-10-19T10:00:00.000Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":"codex","primary":{"used_percent":10.0,"window_minutes":300,"resets_at":1792876939},"secondary":{"used_percent":40.0,"window_minutes":10080,"resets_at":1793000000}}}}
        {"timestamp":"2026-10-19T10:01:00.000Z","type":"response_item","payload":{"type":"message"}}
        {"timestamp":"2026-10-19T10:02:00.000Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":"codex","primary":{"used_percent":12.5,"window_minutes":300,"resets_at":1792876939},"secondary":{"used_percent":41.0,"window_minutes":10080,"resets_at":1793000000}}}}
        {"timestamp":"2026-10-19T10:03:00.000Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":"codex_other","primary":{"used_percent":99.0,"window_minutes":300}}}}
        {"timestamp":"2026-10-19T10:04:00.000Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":null}}
        {"timestamp":"2026-10-19T10:05:00.000Z","type":"event_msg","payload":{"type":"agent_message","message":"\\"rate_limits\\""}}
        {"truncated
        """
        let report = try XCTUnwrap(UsageLimits.codexSnapshot(Data(log.utf8)))
        XCTAssertEqual(report.windows, [
            UsageWindow(minutes: 300, usedPercent: 12.5, resetsAt: Date(timeIntervalSince1970: 1_792_876_939)),
            UsageWindow(minutes: 10080, usedPercent: 41, resetsAt: Date(timeIntervalSince1970: 1_793_000_000)),
        ])
        XCTAssertEqual(report.updated, Date(timeIntervalSince1970: 1_792_404_120))
    }

    /// Plans with one weekly window, and older Codex's `resets_in_seconds`.
    func testCodexSnapshotWeeklyOnlyAndRelativeReset() throws {
        let log = """
        {"timestamp":"2026-10-19T10:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":17.0,"window_minutes":10080,"resets_in_seconds":3600},"secondary":null}}}
        """
        let report = try XCTUnwrap(UsageLimits.codexSnapshot(Data(log.utf8)))
        XCTAssertEqual(report.windows.map(\.label), ["wk"])
        XCTAssertEqual(report.windows[0].resetsAt, Date(timeIntervalSince1970: 1_792_404_000 + 3600))
        XCTAssertNil(UsageLimits.codexSnapshot(Data("{}\n".utf8)))
    }

    func testWindowLabels() {
        XCTAssertEqual(UsageWindow(minutes: 300, usedPercent: 0).label, "5h")
        XCTAssertEqual(UsageWindow(minutes: 10080, usedPercent: 0).label, "wk")
        XCTAssertEqual(UsageWindow(minutes: 1440 * 30, usedPercent: 0).label, "30d")
        XCTAssertEqual(UsageWindow(minutes: 45, usedPercent: 0).label, "45m")
        XCTAssertEqual(UsageWindow(minutes: 300, usedPercent: 0).title, "5-hour")
        XCTAssertEqual(UsageWindow(minutes: 10080, usedPercent: 0).title, "Weekly")
    }

    func testLeftIsFullAfterTheReset() {
        let now = Date()
        let w = UsageWindow(minutes: 300, usedPercent: 62, resetsAt: now.addingTimeInterval(60))
        XCTAssertEqual(w.leftPercent(at: now), 38)
        XCTAssertEqual(w.leftPercent(at: now.addingTimeInterval(61)), 100)
        XCTAssertEqual(UsageWindow(minutes: 300, usedPercent: 130).leftPercent(at: now), 0)
    }

    /// Every chosen provider gets a row, with or without a report; others none.
    func testPanelRowsForChosenProviders() {
        let now = Date()
        let signedOut = UsageReport(windows: [], updated: nil, problem: "No Claude Code sign-in found")
        let rows = UsagePanel.models(selected: [.claude, .codex], reports: [.claude: signedOut], now: now)
        XCTAssertEqual(rows.map(\.provider), [.claude, .codex])
        XCTAssertEqual(rows.map(\.gauges), [[], []])
        XCTAssertTrue(rows[0].stale)
        XCTAssertNil(rows[0].tightestLeft)
        XCTAssertEqual(rows[0].problem, "No Claude Code sign-in found")
        XCTAssertFalse(rows[1].stale, "not read yet")
        XCTAssertTrue(rows[1].windows.isEmpty)
        XCTAssertNil(rows[1].problem)
        let codexOnly = UsagePanel.models(selected: [.codex], reports: [.claude: signedOut], now: now)
        XCTAssertEqual(codexOnly.map(\.provider), [.codex])
        XCTAssertTrue(UsagePanel.models(selected: [], reports: [.claude: signedOut], now: now).isEmpty)
    }

    func testRowModel() {
        let now = Date()
        let report = UsageReport(windows: [UsageWindow(minutes: 300, usedPercent: 62.4,
                                                       resetsAt: now.addingTimeInterval(3600)),
                                           UsageWindow(minutes: 10080, usedPercent: 18)],
                                 updated: now, problem: "Anthropic answered 500")
        let m = UsageRowModel(provider: .claude, report: report, now: now)
        XCTAssertEqual(m.gauges, [.init(label: "5h", left: 37), .init(label: "wk", left: 82)])
        XCTAssertEqual(m.tightestLeft, 37)
        XCTAssertEqual(m.updatedText, "just now")
        XCTAssertEqual(m.windows.count, 2)
        XCTAssertEqual(m.windows[0].title, "5-hour")
        XCTAssertEqual(m.windows[0].left, 37)
        XCTAssertEqual(m.windows[0].resetText, "resets in 1h")
        XCTAssertEqual(m.windows[1].title, "Weekly")
        XCTAssertEqual(m.windows[1].left, 82)
        XCTAssertNil(m.windows[1].resetText)
        XCTAssertTrue(m.stale)
        XCTAssertEqual(m.problem, "Anthropic answered 500")
    }

    func testEmptyConfigDirAndCodexHomeFallBackToHomeDefaults() {
        let home = URL(fileURLWithPath: "/Users/testuser")
        XCTAssertEqual(UsageLimits.claudeConfigDir(environment: [:], home: home).path, "/Users/testuser/.claude")
        XCTAssertEqual(UsageLimits.claudeConfigDir(environment: ["CLAUDE_CONFIG_DIR": ""], home: home).path,
                       "/Users/testuser/.claude")
        XCTAssertEqual(UsageLimits.claudeConfigDir(environment: ["CLAUDE_CONFIG_DIR": "/custom/claude"], home: home).path,
                       "/custom/claude")

        XCTAssertEqual(UsageLimits.codexHomeDir(environment: [:], home: home).path, "/Users/testuser/.codex")
        XCTAssertEqual(UsageLimits.codexHomeDir(environment: ["CODEX_HOME": ""], home: home).path,
                       "/Users/testuser/.codex")
        XCTAssertEqual(UsageLimits.codexHomeDir(environment: ["CODEX_HOME": "/custom/codex"], home: home).path,
                       "/custom/codex")
    }

    func testRunProcessOutputTimesOutPromptlyOnHungProcess() {
        let start = ProcessInfo.processInfo.systemUptime
        let result = UsageLimits.runProcessOutput(executable: "/bin/sleep", arguments: ["10"], timeout: 0.2)
        let elapsed = ProcessInfo.processInfo.systemUptime - start
        XCTAssertNil(result)
        // BoundedProcess waits up to 0.2s + 0.1s SIGTERM + 0.2s SIGKILL + 0.2s pipe drain (~0.7s);
        // allow headroom under heavy parallel test load while still proving we cut off /bin/sleep 10.
        XCTAssertLessThan(elapsed, 5.0)

        let ok = UsageLimits.runProcessOutput(executable: "/bin/echo", arguments: ["hello"], timeout: 2)
        XCTAssertEqual(ok, Data("hello\n".utf8))
    }

    func testBoundedProcessPipeSetsCloseOnExecAndDoesNotHangUnderConcurrentSpawns() {
        let pipe = BoundedProcess.makeCloseOnExecPipe()
        defer {
            try? pipe.fileHandleForReading.close()
            try? pipe.fileHandleForWriting.close()
        }
        let readFlags = Darwin.fcntl(pipe.fileHandleForReading.fileDescriptor, F_GETFD)
        let writeFlags = Darwin.fcntl(pipe.fileHandleForWriting.fileDescriptor, F_GETFD)
        XCTAssertGreaterThanOrEqual(readFlags, 0)
        XCTAssertGreaterThanOrEqual(writeFlags, 0)
        XCTAssertNotEqual(readFlags & FD_CLOEXEC, 0, "pipe read FD must have FD_CLOEXEC set")
        XCTAssertNotEqual(writeFlags & FD_CLOEXEC, 0, "pipe write FD must have FD_CLOEXEC set")

        // Spawn long-lived sibling subprocesses concurrently with BoundedProcess.run: without
        // FD_CLOEXEC on Pipe(), a sibling spawned between Pipe() and Process.run() inherits the
        // write end and keeps Darwin.read() blocked until timeout even after /bin/echo exits.
        final class SiblingStore: @unchecked Sendable {
            private let lock = NSLock()
            private var processes: [Process] = []
            func append(_ process: Process) -> Int {
                lock.lock()
                defer { lock.unlock() }
                processes.append(process)
                return processes.count
            }
            func drain() -> [Process] {
                lock.lock()
                defer { lock.unlock() }
                let out = processes
                processes.removeAll()
                return out
            }
        }
        let siblings = SiblingStore()
        let stop = DispatchSemaphore(value: 0)
        let spawnerDone = DispatchSemaphore(value: 0)
        // Use a dedicated Thread rather than DispatchQueue.global so the test never stalls if
        // preceding headless AppKit tests saturate libdispatch's global worker pool.
        Thread.detachNewThread {
            defer { spawnerDone.signal() }
            while stop.wait(timeout: .now()) == .timedOut {
                let sleeper = Process()
                sleeper.executableURL = URL(fileURLWithPath: "/bin/sleep")
                sleeper.arguments = ["10"]
                sleeper.standardInput = FileHandle.nullDevice
                sleeper.standardOutput = FileHandle.nullDevice
                sleeper.standardError = FileHandle.nullDevice
                if (try? sleeper.run()) != nil {
                    if siblings.append(sleeper) >= 24 {
                        break
                    }
                }
                usleep(5_000)
            }
        }
        defer {
            stop.signal()
            spawnerDone.wait()
            for proc in siblings.drain() {
                if proc.isRunning {
                    proc.terminate()
                }
                proc.waitUntilExit()
            }
        }

        for i in 0..<25 {
            let out = UsageLimits.runProcessOutput(
                executable: "/bin/echo",
                arguments: ["ok-\(i)"],
                timeout: 1.5
            )
            XCTAssertEqual(out, Data("ok-\(i)\n".utf8), "iteration \(i) timed out or lost output")
        }

        // Verify outputLimitExceeded and launchFailed paths cleanly under kqueue.
        let capped = BoundedProcess.run(
            executable: "/bin/echo",
            arguments: ["0123456789"],
            timeout: 1.5,
            maxBytes: 4
        )
        XCTAssertEqual(capped, .outputLimitExceeded)

        let exactCap = BoundedProcess.run(
            executable: "/bin/echo",
            arguments: ["123"],
            timeout: 1.5,
            maxBytes: 4
        )
        XCTAssertEqual(exactCap, .exited(status: 0, output: Data("123\n".utf8)))

        if case .launchFailed = BoundedProcess.run(
            executable: "/nonexistent/thurm-bounded-process-test",
            arguments: [],
            timeout: 1.0
        ) {
            // expected
        } else {
            XCTFail("missing executable must report launchFailed")
        }
    }

    func testAgyUsageParsesGroupsAndSelectsTightestWindows() throws {
        let json = """
        {
          "status": "SUCCESS",
          "command": {
            "name": "usage",
            "data": {
              "groups": [
                {
                  "name": "Gemini Models",
                  "buckets": [
                    {
                      "id": "gemini-weekly",
                      "window": "weekly",
                      "remaining_fraction": 0.484978944,
                      "reset_time": "2026-12-08T08:56:45Z"
                    },
                    {
                      "id": "gemini-5h",
                      "window": "5h",
                      "remaining_fraction": 0.919702053,
                      "reset_time": "2026-12-05T14:08:10Z"
                    }
                  ]
                },
                {
                  "name": "Claude and GPT models",
                  "buckets": [
                    {
                      "id": "3p-weekly",
                      "window": "weekly",
                      "remaining_fraction": 1,
                      "reset_time": "1970-01-01T00:00:00Z"
                    },
                    {
                      "id": "3p-5h",
                      "window": "5h",
                      "remaining_fraction": 0.75,
                      "reset_time": "2026-12-05T15:00:00Z"
                    }
                  ]
                }
              ]
            }
          }
        }
        """
        let now = Date(timeIntervalSince1970: 1_796_472_000) // 2026-12-05T12:00:00Z
        let parsed = try XCTUnwrap(UsageLimits.parseAgyUsage(Data(json.utf8), now: now))
        // Tightest 5h is Claude/GPT (75% left), tightest weekly is Gemini (48.498% left).
        XCTAssertEqual(parsed.windows.map(\.label), ["5h", "wk"])
        XCTAssertEqual(parsed.windows[0].leftPercent(at: now), 75, accuracy: 0.01)
        XCTAssertEqual(parsed.windows[1].leftPercent(at: now), 48.498, accuracy: 0.01)
        XCTAssertEqual(parsed.groups.count, 2)
        // Epoch 0 reset_time is treated as nil (no active window reset).
        XCTAssertNil(parsed.groups[1].windows[1].resetsAt)
        XCTAssertNotNil(parsed.groups[0].windows[0].resetsAt)

        let report = UsageReport(windows: parsed.windows, groups: parsed.groups, updated: now, problem: nil)
        let row = UsageRowModel(provider: .agy, report: report, now: now)
        XCTAssertEqual(row.gauges, [.init(label: "5h", left: 75), .init(label: "wk", left: 48)])
        XCTAssertEqual(row.tightestLeft, 48)
        XCTAssertEqual(row.groups.count, 2)
        XCTAssertEqual(row.groups[0].name, "Gemini Models")
        XCTAssertEqual(row.groups[0].windows.map(\.title), ["5-hour", "Weekly"])
        XCTAssertEqual(row.groups[0].windows.map(\.left), [91, 48])
        XCTAssertNotNil(row.groups[0].windows[0].resetText)
        XCTAssertNotNil(row.groups[0].windows[1].resetText)
        XCTAssertEqual(row.groups[1].name, "Claude and GPT models")
        XCTAssertEqual(row.groups[1].windows.map(\.title), ["5-hour", "Weekly"])
        XCTAssertEqual(row.groups[1].windows.map(\.left), [75, 100])
        XCTAssertNotNil(row.groups[1].windows[0].resetText)
        XCTAssertNil(row.groups[1].windows[1].resetText)
    }

    func testAgyUsageRejectsErrorsAndMalformedPayloads() {
        XCTAssertNil(UsageLimits.parseAgyUsage(Data(#"{"status":"ERROR","command":{"data":{"groups":[]}}}"#.utf8)))
        XCTAssertNil(UsageLimits.parseAgyUsage(Data(#"{"status":"SUCCESS","command":{"data":{"groups":[]}}}"#.utf8)))
        XCTAssertNil(UsageLimits.parseAgyUsage(Data(
            #"{"status":"SUCCESS","command":{"data":{"groups":[{"name":"G","buckets":[{"window":"5h","remaining_fraction":true}]}]}}}"#.utf8
        )))
        XCTAssertEqual(UsageLimits.parseAgyError(Data(#"{"error":"not signed in"}"#.utf8)), "not signed in")
        XCTAssertNil(UsageLimits.parseAgyError(Data("not json".utf8)))
    }

    func testAgyWindowMinutes() {
        XCTAssertEqual(UsageLimits.parseAgyWindowMinutes("5h"), 300)
        XCTAssertEqual(UsageLimits.parseAgyWindowMinutes("weekly"), 10080)
        XCTAssertEqual(UsageLimits.parseAgyWindowMinutes("daily"), 1440)
        XCTAssertEqual(UsageLimits.parseAgyWindowMinutes("3d"), 4320)
        XCTAssertEqual(UsageLimits.parseAgyWindowMinutes("45m"), 45)
        XCTAssertEqual(UsageLimits.parseAgyWindowMinutes("2w"), 20160)
        XCTAssertNil(UsageLimits.parseAgyWindowMinutes("0h"))
        XCTAssertNil(UsageLimits.parseAgyWindowMinutes("soon"))
    }

    func testFindExecutableSearchesPathAndCommonDirs() {
        let home = URL(fileURLWithPath: "/Users/testuser")
        let foundInNix = UsageLimits.findExecutable(
            named: "agy",
            environment: ["PATH": "/usr/bin:/bin:."],
            home: home,
            isExecutable: { $0 == "/Users/testuser/.nix-profile/bin/agy" }
        )
        XCTAssertEqual(foundInNix, "/Users/testuser/.nix-profile/bin/agy")

        // Relative PATH entries must never be searched.
        let skippedRelative = UsageLimits.findExecutable(
            named: "agy",
            environment: ["PATH": ".:relative/bin"],
            home: home,
            isExecutable: { $0.contains("relative") || $0.hasPrefix("./") }
        )
        XCTAssertNil(skippedRelative)

        // PATH takes precedence over fallback dirs.
        let pathWins = UsageLimits.findExecutable(
            named: "agy",
            environment: ["PATH": "/custom/bin:/usr/bin"],
            home: home,
            isExecutable: { $0 == "/custom/bin/agy" || $0 == "/opt/homebrew/bin/agy" }
        )
        XCTAssertEqual(pathWins, "/custom/bin/agy")

        // Reject names containing path separators.
        XCTAssertNil(UsageLimits.findExecutable(named: "../agy", environment: ["PATH": "/usr/bin"], home: home, isExecutable: { _ in true }))
    }

    func testUsagePanelHasNoSeparatorBox() {
        let panel = UsagePanel()
        XCTAssertFalse(panel.subviews.contains { $0 is NSBox })
    }

    func testResetAndUpdatedFormatting() {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        XCTAssertNil(UsageRowModel.formatReset(at: now.addingTimeInterval(-1), now: now))
        XCTAssertNil(UsageRowModel.formatReset(at: now, now: now))
        XCTAssertEqual(UsageRowModel.formatReset(at: now.addingTimeInterval(30), now: now), "resets soon")
        XCTAssertEqual(UsageRowModel.formatReset(at: now.addingTimeInterval(45 * 60), now: now), "resets in 45m")
        XCTAssertEqual(UsageRowModel.formatReset(at: now.addingTimeInterval(2 * 3600), now: now), "resets in 2h")
        XCTAssertEqual(UsageRowModel.formatReset(at: now.addingTimeInterval(2 * 3600 + 15 * 60), now: now), "resets in 2h 15m")
        XCTAssertEqual(UsageRowModel.formatReset(at: now.addingTimeInterval(3 * 86400), now: now), "resets in 3d")
        XCTAssertEqual(UsageRowModel.formatReset(at: now.addingTimeInterval(3 * 86400 + 8 * 3600), now: now), "resets in 3d 8h")

        XCTAssertEqual(UsageRowModel.formatUpdated(at: now.addingTimeInterval(-10), now: now), "just now")
        XCTAssertEqual(UsageRowModel.formatUpdated(at: now.addingTimeInterval(-5 * 60), now: now), "5m ago")
        XCTAssertEqual(UsageRowModel.formatUpdated(at: now.addingTimeInterval(-2 * 3600), now: now), "2h ago")
        XCTAssertEqual(UsageRowModel.formatUpdated(at: now.addingTimeInterval(-3 * 86400), now: now), "3d ago")
    }

    func testFoldedUsagePanelShowsCompactBadgesWithoutInlineLabels() {
        let now = Date()
        let models = [
            UsageRowModel(provider: .claude,
                          report: UsageReport(windows: [UsageWindow(minutes: 300, usedPercent: 5),
                                                        UsageWindow(minutes: 10080, usedPercent: 6)],
                                              updated: now),
                          now: now),
            UsageRowModel(provider: .agy,
                          report: UsageReport(windows: [UsageWindow(minutes: 300, usedPercent: 6),
                                                        UsageWindow(minutes: 10080, usedPercent: 56)],
                                              updated: now),
                          now: now),
        ]
        let config = AppConfig()
        let panel = UsagePanel()
        XCTAssertTrue(panel.isHidden)
        XCTAssertEqual(panel.badgeCount, 0)

        panel.apply(models: models, theme: config.theme, chrome: config.chrome, sidebarColor: config.sidebarColor)
        XCTAssertFalse(panel.isHidden)
        XCTAssertEqual(panel.badgeCount, 2)

        func textFields(in view: NSView) -> [NSTextField] {
            var found: [NSTextField] = []
            if let field = view as? NSTextField { found.append(field) }
            for sub in view.subviews { found += textFields(in: sub) }
            return found
        }
        XCTAssertTrue(textFields(in: panel).isEmpty, "folded strip must not show inline percentage text")
        XCTAssertEqual(panel.triggerView.accessibilityLabel(), "Usage limits: Claude 94% left, Antigravity 44% left")

        panel.apply(models: [], theme: config.theme, chrome: config.chrome, sidebarColor: config.sidebarColor)
        XCTAssertTrue(panel.isHidden)
        XCTAssertEqual(panel.badgeCount, 0)
    }

    func testUsageCardPlacementPrefersAboveAndClampsToScreen() {
        let visible = NSRect(x: 0, y: 0, width: 1440, height: 900)
        let cardSize = NSSize(width: 280, height: 220)

        // Normal bottom-left sidebar footer: sits directly above the pill, leading-aligned.
        let bottomLeft = NSRect(x: 10, y: 12, width: 62, height: 30)
        let above = UsageHoverCard.placement(anchor: bottomLeft, cardSize: cardSize, visibleFrame: visible)
        XCTAssertEqual(above.minX, 10)
        XCTAssertEqual(above.minY, bottomLeft.maxY + UsageHoverCard.spacing)

        // Near right edge of screen: clamped horizontally within visibleFrame.
        let rightEdge = NSRect(x: 1350, y: 12, width: 62, height: 30)
        let clampedX = UsageHoverCard.placement(anchor: rightEdge, cardSize: cardSize, visibleFrame: visible)
        XCTAssertEqual(clampedX.maxX, visible.maxX - 4)
        XCTAssertEqual(clampedX.minY, rightEdge.maxY + UsageHoverCard.spacing)

        // Near top edge of screen: falls back below the pill.
        let nearTop = NSRect(x: 10, y: 800, width: 62, height: 30)
        let below = UsageHoverCard.placement(anchor: nearTop, cardSize: cardSize, visibleFrame: visible)
        XCTAssertEqual(below.maxY, nearTop.minY - UsageHoverCard.spacing)

        // Too tall to fit above or below: falls back to the right of the pill.
        let tightVisible = NSRect(x: 0, y: 0, width: 1440, height: 300)
        let midAnchor = NSRect(x: 10, y: 130, width: 62, height: 30)
        let beside = UsageHoverCard.placement(anchor: midAnchor, cardSize: cardSize, visibleFrame: tightVisible)
        XCTAssertEqual(beside.minX, midAnchor.maxX + UsageHoverCard.spacing)
        XCTAssertGreaterThanOrEqual(beside.minY, tightVisible.minY + 4)
        XCTAssertLessThanOrEqual(beside.maxY, tightVisible.maxY - 4)
    }

    func testUsageHoverCardHoverPinAndToggleLifecycle() {
        let now = Date()
        let healthy = UsageRowModel(provider: .claude,
                                    report: UsageReport(windows: [UsageWindow(minutes: 300, usedPercent: 10)],
                                                        updated: now),
                                    now: now)
        let stale = UsageRowModel(provider: .codex,
                                  report: UsageReport(windows: [], updated: nil, problem: "No Codex session yet"),
                                  now: now)
        XCTAssertFalse(UsageHoverCard.shouldRefreshOnPin([healthy]))
        XCTAssertTrue(UsageHoverCard.shouldRefreshOnPin([healthy, stale]))

        let window = NSWindow(contentRect: NSRect(x: 100, y: 100, width: 400, height: 300),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let panel = UsagePanel()
        let config = AppConfig()
        panel.apply(models: [healthy, stale], theme: config.theme, chrome: config.chrome,
                    sidebarColor: config.sidebarColor)
        window.contentView?.addSubview(panel)
        panel.frame = NSRect(x: 0, y: 8, width: 220, height: 34)
        panel.layoutSubtreeIfNeeded()
        let pill = panel.triggerView as! UsageTriggerPill

        var refreshCount = 0
        let card = UsageHoverCard(modelsProvider: { [healthy, stale] }, refreshAction: { refreshCount += 1 })
        defer { card.dismiss() }

        XCTAssertEqual(card.mode, .hidden)
        XCTAssertFalse(card.isVisible)

        // Hover preview shows card without triggering refresh.
        card.showHoverPreview(for: pill)
        XCTAssertEqual(card.mode, .hovering)
        XCTAssertTrue(card.isVisible)
        XCTAssertEqual(pill.cardMode, .hovering)
        XCTAssertEqual(refreshCount, 0)

        // Clicking while hovering upgrades to pinned and refreshes stale provider.
        card.togglePin(pill)
        XCTAssertEqual(card.mode, .pinned)
        XCTAssertTrue(card.isVisible)
        XCTAssertEqual(pill.cardMode, .pinned)
        XCTAssertEqual(refreshCount, 1)

        // Hover exit and hover-only dismiss do not close a pinned card.
        card.hoverExit(pill)
        card.dismissIfHovering()
        XCTAssertEqual(card.mode, .pinned)
        XCTAssertTrue(card.isVisible)

        // Clicking again unpins and suppresses immediate hover reopen until pointer exits.
        card.togglePin(pill)
        XCTAssertEqual(card.mode, .hidden)
        XCTAssertFalse(card.isVisible)
        XCTAssertEqual(pill.cardMode, .hidden)
        XCTAssertTrue(pill.suppressHoverUntilExit)

        // Dismissing hover preview via dismissIfHovering closes it.
        card.showHoverPreview(for: pill)
        XCTAssertEqual(card.mode, .hovering)
        card.dismissIfHovering()
        XCTAssertEqual(card.mode, .hidden)
        XCTAssertFalse(card.isVisible)
    }

    func testUsageCardViewRespectsWidthAndMaxHeightCap() {
        let now = Date()
        let groups = (1...6).map { i in
            UsageGroup(name: "Model Group \(i)", windows: [
                UsageWindow(minutes: 300, usedPercent: Double(i * 10), resetsAt: now.addingTimeInterval(3600)),
                UsageWindow(minutes: 10080, usedPercent: Double(i * 12), resetsAt: now.addingTimeInterval(86400 * 3)),
            ])
        }
        let models = [
            UsageRowModel(provider: .claude,
                          report: UsageReport(windows: [UsageWindow(minutes: 300, usedPercent: 5)], updated: now),
                          now: now),
            UsageRowModel(provider: .agy,
                          report: UsageReport(windows: groups[0].windows, groups: groups, updated: now),
                          now: now),
            UsageRowModel(provider: .codex,
                          report: UsageReport(windows: [], updated: nil, problem: "No Codex session yet"),
                          now: now),
        ]
        let cardView = UsageCardView()
        let chrome = AppConfig().chrome
        let uncapped = cardView.show(models, chrome: chrome, maxHeight: 1200, preserveScroll: false)
        XCTAssertEqual(uncapped.width, UsageCardView.width)
        XCTAssertGreaterThan(uncapped.height, 260)

        let capped = cardView.show(models, chrome: chrome, maxHeight: 240, preserveScroll: false)
        XCTAssertEqual(capped.width, UsageCardView.width)
        XCTAssertLessThanOrEqual(capped.height, 240)
    }
}
