import XCTest
@testable import Thurm

final class ExternalRouteTests: XCTestCase {
    private let items: [String: ItemKind] = [
        "/Users/me/code": .directory,
        "/Users/me/code/notes.txt": .file,
        "/Users/me/Project Files": .directory,
    ]

    private func kind(_ path: String) -> ItemKind? { items[path] }

    private func parse(_ string: String) -> ExternalRequest? {
        guard let url = URL(string: string) else { return nil }
        return ExternalRoute.parse(url, kind: kind)
    }

    func testOpenRoutes() {
        XCTAssertEqual(parse("thurm://open?path=/Users/me/code"), .tab(cwd: "/Users/me/code"))
        XCTAssertEqual(parse("thurm://open"), .tab(cwd: nil))
        XCTAssertEqual(parse("thurm://new-workspace?path=/Users/me/code"), .newWorkspace(cwd: "/Users/me/code"))
        XCTAssertEqual(parse("thurm://new-workspace"), .newWorkspace(cwd: nil))
        XCTAssertNil(parse("thurm://new-window?path=/Users/me/code"))
        XCTAssertNil(parse("thurm://new-workspace?path=/Users/me/missing"))
    }

    func testSplitRoutes() {
        XCTAssertEqual(parse("thurm://split?path=/Users/me/code&direction=down"),
                       .split(cwd: "/Users/me/code", direction: .down))
        XCTAssertEqual(parse("thurm://split?path=/Users/me/code"),
                       .split(cwd: "/Users/me/code", direction: .right))
        XCTAssertEqual(parse("thurm://split?direction=right"), .split(cwd: nil, direction: .right))
        XCTAssertNil(parse("thurm://split?direction=left"))
        XCTAssertNil(parse("thurm://split?direction=up"))
    }

    func testSettingsAndWorkspaceRoutes() {
        XCTAssertEqual(parse("thurm://settings"), .settings)
        XCTAssertNil(parse("thurm://settings?path=/Users/me/code"))
        XCTAssertEqual(parse("thurm://workspace/Project%20Files"), .workspace(name: "Project Files"))
        XCTAssertNil(parse("thurm://workspace"))
        XCTAssertNil(parse("thurm://workspace/"))
        XCTAssertNil(parse("thurm://workspace/a/b"))
    }

    func testPathMustBeAbsoluteExistingDirectory() {
        XCTAssertNil(parse("thurm://open?path=Users/me/code"))
        XCTAssertNil(parse("thurm://open?path="))
        XCTAssertNil(parse("thurm://open?path=/Users/me/missing"))
        XCTAssertNil(parse("thurm://open?path=/Users/me/code/notes.txt"))
        XCTAssertNil(parse("thurm://split?path=/Users/me/missing&direction=down"))
    }

    func testCommandsAndUnknownPartsAreRefused() {
        XCTAssertNil(parse("thurm://open?path=/Users/me/code&cmd=rm%20-rf%20~"))
        XCTAssertNil(parse("thurm://open?cmd=ls"))
        XCTAssertNil(parse("thurm://new-workspace?path=/Users/me/code&cmd=ls"))
        XCTAssertNil(parse("thurm://split?path=/Users/me/code&input=ls"))
        XCTAssertNil(parse("thurm://open?path=/Users/me/code&path=/Users/me/code"))
        XCTAssertNil(parse("thurm://open/extra?path=/Users/me/code"))
        XCTAssertNil(parse("thurm://open#fragment"))
        XCTAssertNil(parse("thurm://run?cmd=ls"))
        XCTAssertNil(parse("thurm://"))
    }

    func testOtherSchemesAreRefused() {
        XCTAssertNil(parse("https://open?path=/Users/me/code"))
        XCTAssertNil(parse("rex://open?path=/Users/me/code"))
    }

    func testSchemeIsCaseInsensitive() {
        XCTAssertEqual(parse("THURM://settings"), .settings)
    }

    func testRemoteFocusNeverReceivesLocalPath() {
        XCTAssertEqual(placement(.tab(cwd: "/Users/me/code"), remote: true),
                       .tab(cwd: "/Users/me/code", local: true))
        XCTAssertEqual(placement(.tab(cwd: nil), remote: true), .tab(cwd: nil, local: false))
        XCTAssertEqual(placement(.split(cwd: "/Users/me/code", direction: .down), remote: true),
                       .tab(cwd: "/Users/me/code", local: true))
        XCTAssertEqual(placement(.split(cwd: nil, direction: .right), remote: true),
                       .split(cwd: nil, direction: .right))
    }

    func testLocalFocusSplitsAndTabs() {
        XCTAssertEqual(placement(.tab(cwd: "/Users/me/code"), remote: false),
                       .tab(cwd: "/Users/me/code", local: true))
        XCTAssertEqual(placement(.split(cwd: "/Users/me/code", direction: .right), remote: false),
                       .split(cwd: "/Users/me/code", direction: .right))
    }

    func testNoWindowOpensATab() {
        XCTAssertEqual(ExternalRoute.placement(for: .split(cwd: "/Users/me/code", direction: .down),
                                               focusedIsRemote: false, hasWindow: false),
                       .tab(cwd: "/Users/me/code", local: true))
    }

    func testNewWorkspaceAndSettingsPlacement() {
        XCTAssertEqual(placement(.newWorkspace(cwd: "/Users/me/code"), remote: true),
                       .newWorkspace(cwd: "/Users/me/code"))
        XCTAssertEqual(placement(.settings, remote: true), .settings)
        XCTAssertEqual(placement(.workspace(name: "Work"), remote: false), .workspace(name: "Work"))
    }

    private func placement(_ request: ExternalRequest, remote: Bool) -> Placement {
        ExternalRoute.placement(for: request, focusedIsRemote: remote, hasWindow: true)
    }

    func testDirectoryForOpenedItems() {
        XCTAssertEqual(ExternalRoute.directory(forOpened: URL(fileURLWithPath: "/Users/me/code"), kind: kind),
                       "/Users/me/code")
        XCTAssertEqual(ExternalRoute.directory(forOpened: URL(fileURLWithPath: "/Users/me/code/notes.txt"),
                                               kind: kind),
                       "/Users/me/code")
        XCTAssertNil(ExternalRoute.directory(forOpened: URL(fileURLWithPath: "/Users/me/missing"), kind: kind))
        XCTAssertNil(ExternalRoute.directory(forOpened: URL(string: "https://example.com/code")!, kind: kind))
    }

    func testSessionURLRoundTripLocalAndRemote() throws {
        let localPane = PaneKey.local(42)
        let localURL = try XCTUnwrap(ExternalRoute.sessionURL(for: localPane))
        XCTAssertEqual(localURL.absoluteString, "thurm://session?pane=42")
        XCTAssertEqual(ExternalRoute.parse(localURL, kind: kind), .session(SessionLinkTarget(localPane)))

        let uid = "0123456789abcdef0123456789abcdef"
        let localUIDURL = try XCTUnwrap(ExternalRoute.sessionURL(for: localPane, uid: uid))
        XCTAssertEqual(localUIDURL.absoluteString, "thurm://session?pane=42&uid=\(uid)")
        XCTAssertEqual(
            ExternalRoute.parse(localUIDURL, kind: kind),
            .session(SessionLinkTarget(localPane, uid: uid))
        )

        let largePane = PaneKey.local(UInt64(UInt32.max) + 9)
        let largeURL = try XCTUnwrap(ExternalRoute.sessionURL(for: largePane))
        XCTAssertEqual(ExternalRoute.parse(largeURL, kind: kind), .session(SessionLinkTarget(largePane)))

        let maxPane = PaneKey.local(UInt64.max)
        let maxURL = try XCTUnwrap(ExternalRoute.sessionURL(for: maxPane))
        XCTAssertEqual(ExternalRoute.parse(maxURL, kind: kind), .session(SessionLinkTarget(maxPane)))

        let remotePane = PaneKey("devbox", 7)
        let remoteURL = try XCTUnwrap(ExternalRoute.sessionURL(for: remotePane))
        XCTAssertEqual(remoteURL.absoluteString, "thurm://session?host=devbox&pane=7")
        XCTAssertEqual(ExternalRoute.parse(remoteURL, kind: kind), .session(SessionLinkTarget(remotePane)))

        let remoteUIDURL = try XCTUnwrap(ExternalRoute.sessionURL(for: remotePane, uid: uid))
        XCTAssertEqual(remoteUIDURL.absoluteString, "thurm://session?host=devbox&pane=7&uid=\(uid)")
        XCTAssertEqual(
            ExternalRoute.parse(remoteUIDURL, kind: kind),
            .session(SessionLinkTarget(remotePane, uid: uid))
        )

        let dottedRemote = PaneKey("build-01_prod.internal", 1024)
        let dottedURL = try XCTUnwrap(ExternalRoute.sessionURL(for: dottedRemote))
        XCTAssertEqual(ExternalRoute.parse(dottedURL, kind: kind), .session(SessionLinkTarget(dottedRemote)))

        // Legacy remote names like `LOCAL` and `Local` preserve exact case rather than collapsing
        // into `localHost`; omitted host or exact `local` selects the local daemon.
        let legacyUpper = PaneKey("LOCAL", 42)
        let legacyUpperURL = try XCTUnwrap(ExternalRoute.sessionURL(for: legacyUpper))
        XCTAssertEqual(legacyUpperURL.absoluteString, "thurm://session?host=LOCAL&pane=42")
        XCTAssertEqual(ExternalRoute.parse(legacyUpperURL, kind: kind), .session(SessionLinkTarget(legacyUpper)))
        let legacyTitle = PaneKey("Local", 42)
        let legacyTitleURL = try XCTUnwrap(ExternalRoute.sessionURL(for: legacyTitle))
        XCTAssertEqual(ExternalRoute.parse(legacyTitleURL, kind: kind), .session(SessionLinkTarget(legacyTitle)))

        // Configured host aliases with interior ASCII spaces (e.g. from iOS direct hosts) round-trip
        // through percent-encoded query values while leading/trailing/non-ASCII whitespace stays rejected.
        let spacedHost = PaneKey("Work Mac", 42)
        let spacedURL = try XCTUnwrap(ExternalRoute.sessionURL(for: spacedHost, uid: uid))
        XCTAssertEqual(spacedURL.absoluteString, "thurm://session?host=Work%20Mac&pane=42&uid=\(uid)")
        XCTAssertEqual(ExternalRoute.parse(spacedURL, kind: kind), .session(SessionLinkTarget(spacedHost, uid: uid)))

        XCTAssertEqual(parse("thurm://session?host=local&pane=42"), .session(SessionLinkTarget(.local(42))))
        XCTAssertEqual(
            parse("thurm://session?uid=\(uid)&pane=7&host=devbox"),
            .session(SessionLinkTarget(PaneKey("devbox", 7), uid: uid))
        )
        XCTAssertEqual(parse("THURM://SESSION?pane=9"), .session(SessionLinkTarget(.local(9))))

        // Builder rejects sentinel pane id 0, invalid host names, and invalid UIDs.
        XCTAssertNil(ExternalRoute.sessionURL(for: .local(0)))
        XCTAssertNil(ExternalRoute.sessionURL(for: PaneKey("", 1)))
        XCTAssertNil(ExternalRoute.sessionURL(for: PaneKey("bad/host", 1)))
        XCTAssertNil(ExternalRoute.sessionURL(for: PaneKey("bad\\host", 1)))
        XCTAssertNil(ExternalRoute.sessionURL(for: PaneKey("bad:host", 1)))
        XCTAssertNil(ExternalRoute.sessionURL(for: PaneKey(" badhost", 1)))
        XCTAssertNil(ExternalRoute.sessionURL(for: PaneKey("badhost ", 1)))
        XCTAssertNil(ExternalRoute.sessionURL(for: PaneKey("bad\u{00A0}host", 1)))
        XCTAssertNil(ExternalRoute.sessionURL(for: PaneKey("bad\nhost", 1)))
        XCTAssertNil(ExternalRoute.sessionURL(for: PaneKey("bad\u{200B}host", 1)))
        XCTAssertNil(ExternalRoute.sessionURL(for: PaneKey(String(repeating: "a", count: 254), 1)))
        XCTAssertNil(ExternalRoute.sessionURL(for: localPane, uid: ""))
        XCTAssertNil(ExternalRoute.sessionURL(for: localPane, uid: "bad/uid"))
        XCTAssertNil(ExternalRoute.sessionURL(for: localPane, uid: "bad uid"))
        XCTAssertNil(ExternalRoute.sessionURL(for: localPane, uid: String(repeating: "a", count: 65)))
    }

    func testSessionRouteRefusesMalformedAndHostileURLs() {
        let hostile: [String] = [
            // Missing or empty pane
            "thurm://session",
            "thurm://session?host=devbox",
            "thurm://session?pane=",
            "thurm://session?pane",
            // Invalid pane IDs
            "thurm://session?pane=0",
            "thurm://session?pane=-1",
            "thurm://session?pane=+1",
            "thurm://session?pane=1a",
            "thurm://session?pane=1.5",
            "thurm://session?pane=%201",
            "thurm://session?pane=1%20",
            "thurm://session?pane=18446744073709551616",
            "thurm://session?pane=%D9%A1",       // Arabic-Indic digit ١
            "thurm://session?pane=%E0%A5%A7",    // Devanagari digit १
            "thurm://session?PANE=1",
            // Unknown or duplicate query parameters
            "thurm://session?pane=1&cmd=ls",
            "thurm://session?host=devbox&pane=1&cmd=rm%20-rf%20~",
            "thurm://session?pane=1&input=echo%20hi",
            "thurm://session?pane=1&extra=1",
            "thurm://session?pane=1&pane=2",
            "thurm://session?host=a&host=b&pane=1",
            "thurm://session?pane=1&uid=a&uid=b",
            "thurm://session?pane=1&uid=",
            "thurm://session?pane=1&uid",
            "thurm://session?pane=1&uid=bad%20uid",
            "thurm://session?pane=1&uid=bad%2Fuid",
            "thurm://session?pane=1&uid=bad%0Auid",
            "thurm://session?pane=1&uid=\(String(repeating: "a", count: 65))",
            "thurm://session?pane=1&",
            // Invalid host names
            "thurm://session?host=&pane=1",
            "thurm://session?host&pane=1",
            "thurm://session?host=dev/box&pane=1",
            "thurm://session?host=dev%2Fbox&pane=1",
            "thurm://session?host=dev%5Cbox&pane=1",
            "thurm://session?host=dev:box&pane=1",
            "thurm://session?host=%20devbox&pane=1",
            "thurm://session?host=devbox%20&pane=1",
            "thurm://session?host=dev%C2%A0box&pane=1",
            "thurm://session?host=dev%09box&pane=1",
            "thurm://session?host=dev%0Abox&pane=1",
            "thurm://session?host=dev%0Dbox&pane=1",
            "thurm://session?host=dev%00box&pane=1",
            "thurm://session?host=dev%1Bbox&pane=1",
            "thurm://session?host=dev%E2%80%8Bbox&pane=1",
            "thurm://session?host=\(String(repeating: "a", count: 254))&pane=1",
            // Disallowed URL components
            "thurm://user@session?pane=1",
            "thurm://user:pass@session?pane=1",
            "thurm://session:8080?pane=1",
            "thurm://session?pane=1#frag",
            "thurm://session/1",
            "thurm://session/?pane=1",
            "thurm://session/extra?pane=1",
            // Wrong scheme
            "https://session?pane=1",
        ]
        for raw in hostile {
            XCTAssertNil(parse(raw), "Expected \(raw) to be rejected")
        }
    }

    func testSessionPlacementAndResolution() {
        let localPane = PaneKey.local(5)
        let remotePane = PaneKey("devbox", 12)
        let localTarget = SessionLinkTarget(localPane)
        let remoteTarget = SessionLinkTarget(remotePane)
        let pinnedTarget = SessionLinkTarget(localPane, uid: "abc123")

        XCTAssertEqual(
            ExternalRoute.placement(for: .session(localTarget), focusedIsRemote: true, hasWindow: false),
            .session(localTarget)
        )
        XCTAssertEqual(
            ExternalRoute.placement(for: .session(remoteTarget), focusedIsRemote: false, hasWindow: true),
            .session(remoteTarget)
        )

        XCTAssertEqual(
            ExternalRoute.resolveSession(localTarget, hasPane: true, liveUID: nil, isHostConfigured: true, isHostConnected: true),
            .focus(localPane)
        )
        XCTAssertEqual(
            ExternalRoute.resolveSession(pinnedTarget, hasPane: true, liveUID: "abc123", isHostConfigured: true, isHostConnected: true),
            .focus(localPane)
        )
        XCTAssertEqual(
            ExternalRoute.resolveSession(pinnedTarget, hasPane: true, liveUID: "different-uid", isHostConfigured: true, isHostConnected: true),
            .notFound(message: "Session not found")
        )
        XCTAssertEqual(
            ExternalRoute.resolveSession(pinnedTarget, hasPane: true, liveUID: nil, isHostConfigured: true, isHostConnected: true),
            .notFound(message: "Session not found")
        )
        let pinnedRemote = SessionLinkTarget(remotePane, uid: "abc123")
        XCTAssertEqual(
            ExternalRoute.resolveSession(pinnedRemote, hasPane: true, liveUID: nil, isHostConfigured: true, isHostConnected: false),
            .notFound(message: "Host \"devbox\" is not connected")
        )
        XCTAssertEqual(
            ExternalRoute.resolveSession(pinnedRemote, hasPane: true, liveUID: "abc123", isHostConfigured: true, isHostConnected: false),
            .notFound(message: "Host \"devbox\" is not connected")
        )
        XCTAssertEqual(
            ExternalRoute.resolveSession(pinnedRemote, hasPane: true, liveUID: nil, isHostConfigured: false, isHostConnected: false),
            .notFound(message: "Host \"devbox\" is not configured")
        )
        XCTAssertEqual(
            ExternalRoute.resolveSession(pinnedRemote, hasPane: true, liveUID: "abc123", isHostConfigured: false, isHostConnected: false),
            .notFound(message: "Host \"devbox\" is not configured")
        )
        XCTAssertEqual(
            ExternalRoute.resolveSession(remoteTarget, hasPane: true, liveUID: nil, isHostConfigured: true, isHostConnected: false),
            .focus(remotePane)
        )
        XCTAssertEqual(
            ExternalRoute.resolveSession(localTarget, hasPane: false, liveUID: nil, isHostConfigured: true, isHostConnected: true),
            .notFound(message: "Session not found")
        )
        XCTAssertEqual(
            ExternalRoute.resolveSession(remoteTarget, hasPane: false, liveUID: nil, isHostConfigured: false, isHostConnected: false),
            .notFound(message: "Host \"devbox\" is not configured")
        )
        XCTAssertEqual(
            ExternalRoute.resolveSession(remoteTarget, hasPane: false, liveUID: nil, isHostConfigured: true, isHostConnected: false),
            .notFound(message: "Host \"devbox\" is not connected")
        )
        XCTAssertEqual(
            ExternalRoute.resolveSession(remoteTarget, hasPane: false, liveUID: nil, isHostConfigured: true, isHostConnected: true),
            .notFound(message: "Session not found")
        )

        let longHost = SessionLinkTarget(PaneKey(String(repeating: "x", count: 80), 3))
        if case .notFound(let msg) = ExternalRoute.resolveSession(
            longHost, hasPane: false, liveUID: nil, isHostConfigured: false, isHostConnected: false
        ) {
            XCTAssertTrue(msg.contains("…"))
            XCTAssertLessThan(msg.count, 90)
        } else {
            XCTFail("Expected notFound resolution for unconfigured long host")
        }
    }
}
