import CryptoKit
import SwiftUI
import XCTest
@testable import Thurm

/// Lays out the pairing sheet in every phase. With `THURM_PAIRING_SHOTS` set to a directory, each
/// one is also written there as a PNG, light and dark.
@MainActor
final class PairingPanelTests: XCTestCase {
    private typealias Report = PhonePairing.HostReport

    private let endpoint = String(repeating: "a1", count: 32)
    private let mac = Report(name: "MacBook Pro", isMac: true, ssh: .added, iroh: .added)

    private var remotes: [PhonePairing.RemoteHost] {
        [
            .init(name: "devbox", address: "devbox.example.com", user: "me", hostKeys: ["SHA256:k"],
                  irohEndpointId: endpoint, canManageIroh: true),
            .init(name: "studio", address: "10.0.0.7", user: "me", hostKeys: ["SHA256:k"], proxy: "ProxyJump gate"),
            .init(name: "nas", address: "", user: "me", hostKeys: [], error: "no known host key"),
        ]
    }

    private func approval(_ device: String = "Nikola-iPhone", remotes: [PhonePairing.RemoteHost] = [],
                          replaced: Set<PhonePairing.Place> = [], unread: Set<PhonePairing.Place> = [],
                          sync: Bool = false) -> PairingPhase {
        .approval(PairingApproval(
            request: 1, device: device, registration: "",
            routes: .init(macName: "MacBook Pro", hasSSH: true, hasTailnet: false, hasIroh: true,
                          remotes: remotes, trustSync: sync),
            replace: !replaced.isEmpty, replaces: replaced, unread: unread))
    }

    private func sheet(_ phase: PairingPhase, iroh on: Bool = true, remotes: [PhonePairing.RemoteHost] = [],
                       relay: String? = nil, options: Bool = false, manual: Bool = false,
                       devices: Bool = false, secondDevice: Bool = false,
                       relayRefused: Bool = false, phoneToList: String? = nil) -> some View {
        let status = IrohStatusModel(enabled: on, running: on, endpointId: on ? endpoint : nil)
        let payload: [String: Any] = ["IrohStatus": [
            "enabled": status.enabled, "running": status.running, "endpoint_id": status.endpointId ?? NSNull(),
            "paired_peers": [["name": "Nikola-iPad", "endpoint_id": endpoint, "source": "paired"]],
        ] as [String: Any]]
        let iroh = IrohService(isConnected: { _ in true }, connectionEpoch: { _ in 1 },
                               sendRequest: { _, _, _, done in done(payload) },
                               loadClientEndpointId: { .success(String(repeating: "c3", count: 32)) })
        iroh.refreshStatus()
        let loader = PairPhoneLoader(
            loadLocalData: { .init(devices: [], hostKeys: ["SHA256:k"], localizedName: "MacBook Pro") },
            loadDefaultHostName: { "macbook.example.com" },
            loadRemoteHosts: { remotes })
        return PairPhoneSheet(
            remotes: RemoteHosts(), loader: loader, runAppearanceTasks: false, relayURL: relay,
            session: PairingSession(phase: phase, secondDevice: secondDevice, hasOffer: true,
                                    relayRefused: relayRefused, phoneToList: phoneToList, open: { _, _ in nil }), iroh: iroh,
            showOptions: options, showManual: manual, showDevices: devices)
    }

    private func ready(_ notice: PairingPhase.Notice? = nil) -> PairingPhase {
        let ticket = PairingTicket(json: ["id": endpoint, "relay": "https://relay.example.com/",
                                          "secret": UUID().uuidString])!
        return .ready(ticket, until: Date().addingTimeInterval(170), shownFor: 240, notice: notice)
    }

    func testEveryPhaseKeepsTheSheetsSize() async throws {
        let line = "restrict,port-forwarding ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBCX3gCbaYfg5u9YLs2Wl thurm-ios:Nikola-iPhone"
        let many = (1...12).map {
            PhonePairing.RemoteHost(name: "host-\($0)", address: "host-\($0).example.com", user: "me",
                                    hostKeys: keys($0), irohEndpointId: endpoint)
        }
        let served = Report(name: "MacBook Pro", isMac: true, tailnet: true, iroh: .added)
        var partly = PairingRemoval(device: "Nikola-iPhone", reports: [mac])
        partly.failed(mac, "Could not revoke Nikola-iPhone now; queued cleanup to retry when connected (this Mac's Thurm daemon is not connected).")
        let phases: [(String, AnyView)] = [
            ("01-preparing", AnyView(sheet(.preparing()))),
            ("02-ready", AnyView(sheet(ready()))),
            ("03-ready-remotes", AnyView(sheet(ready(), remotes: remotes, relay: "https://relay.example.com/"))),
            ("04-phone-left", AnyView(sheet(ready(.phoneLeft)))),
            ("05-options", AnyView(sheet(ready(), remotes: remotes, options: true))),
            ("05-options-end", AnyView(sheet(ready(), remotes: remotes, options: true))),
            ("06-too-many-end", AnyView(sheet(ready(), remotes: many, manual: true))),
            ("07-offline-too-many", AnyView(sheet(.offline, remotes: many, manual: true))),
            ("06-manual-end", AnyView(sheet(ready(), manual: true, devices: true))),
            ("06-manual", AnyView(sheet(ready(), manual: true, devices: true))),
            ("07-offline", AnyView(sheet(.offline, manual: true))),
            ("07-offline-refused", AnyView(sheet(.offline, relay: "https://relay.example.com/", manual: true, relayRefused: true))),
            ("03-ready-refused", AnyView(sheet(ready(), relay: "https://relay.example.com/", relayRefused: true))),
            ("18-joined-refused", AnyView(sheet(.joined(device: "Nikola-iPhone", hosts: [mac]),
                                               relayRefused: true, phoneToList: endpoint))),
            ("08-unreachable", AnyView(PairingPanel(phase: ready(), code: .unreachable, reach: .unreachable,
                                                   canTurnOnIroh: true) { _ in EmptyView() })),
            ("09-turning-on-iroh", AnyView(PairingPanel(phase: ready(), code: .unreachable, reach: .unreachable,
                                                       turningOnIroh: true) { _ in EmptyView() })),
            ("09-no-relay", AnyView(PairingPanel(phase: ready(), code: .unreachable, reach: .unreachable,
                                                irohError: PairPhoneSheet.noRelay) { _ in EmptyView() })),
            ("10-needs-cli", AnyView(PairingPanel(phase: ready(), code: .image(qr()), reach: .needsCLI) { _ in EmptyView() })),
            ("10-unconfirmed", AnyView(PairingPanel(phase: ready(), code: .image(qr()), reach: .unconfirmed) { _ in EmptyView() })),
            ("11-connected", AnyView(sheet(.connected()))),
            ("12-name-taken", AnyView(sheet(.connected(nameTaken: "iPhone")))),
            ("13-approval", AnyView(sheet(approval()))),
            ("14-approval-remotes", AnyView(sheet(approval(remotes: remotes, sync: true)))),
            ("15-approval-replaces", AnyView(sheet(approval(
                "iPhone", remotes: remotes, replaced: [.mac], unread: [.remote("studio")], sync: true)))),
            ("15-approval-unread", AnyView(sheet(approval(remotes: remotes, unread: [.remote("studio")], sync: true)))),
            ("16-approval-long-name", AnyView(sheet(approval(String(repeating: "Long-Phone-Name-", count: 8))))),
            ("17-adding", AnyView(sheet(.adding(device: "Nikola-iPhone", hosts: [
                mac, .init(name: "devbox", ssh: .adding), .init(name: "studio", ssh: .added)])))),
            ("18-joined", AnyView(sheet(.joined(device: "Nikola-iPhone", hosts: [mac])))),
            ("19-joined-partly", AnyView(sheet(.joined(device: "Nikola-iPhone", hosts: [
                mac, .init(name: "devbox", ssh: .failed("ssh: connect to host devbox.example.com port 22: Operation timed out")),
                .init(name: "studio", ssh: .added)])))),
            ("20-joined-by-hand", AnyView(sheet(.joined(device: "Nikola-iPhone", hosts: [
                .init(name: "MacBook Pro", isMac: true,
                      ssh: .manual("This Mac's ~/.ssh/authorized_keys is read-only. Add this line where you manage it.", text: line))])))),
            ("26-second-device", AnyView(sheet(.joined(device: "Nikola-iPhone", hosts: [mac]), secondDevice: true))),
            ("21-removed", AnyView(sheet(.removed(PairingRemoval(device: "Nikola-iPhone"))))),
            ("21-removed-tailnet", AnyView(sheet(.removed(PairingRemoval(device: "Nikola-iPhone", reports: [served]))))),
            ("21-removed-partly", AnyView(sheet(.removed(partly)))),
            ("22-declined", AnyView(sheet(.problem(.declined(device: "Nikola-iPhone"))))),
            ("23-two-devices", AnyView(sheet(.problem(.twoDevices)))),
            ("24-not-added", AnyView(sheet(.problem(.notAdded(device: "Nikola-iPhone", hosts: [
                .init(name: "MacBook Pro", isMac: true, iroh: .failed("This Mac's Thurm daemon is not connected."))]))))),
            ("24-not-added-stored", AnyView(sheet(.problem(.notAdded(device: "Nikola-iPhone", hosts: [
                .init(name: "MacBook Pro", isMac: true, ssh: .added, sshOff: true)]))))),
            ("25-broken", AnyView(sheet(.problem(.broken)))),
        ]
        let shots = ProcessInfo.processInfo.environment["THURM_PAIRING_SHOTS"].map(URL.init(fileURLWithPath:))
        for (name, view) in phases {
            for dark in [false, true] {
                let theme = SettingsTheme.from(theme: dark ? .fallback : Self.light)
                let host = NSHostingView(rootView: view.environment(\.settingsTheme, theme)
                    .environment(\.colorScheme, dark ? .dark : .light))
                host.appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
                XCTAssertEqual(host.fittingSize, PairingPanel<EmptyView>.size, name)
                guard let shots else { continue }
                try await shoot(host, to: shots.appendingPathComponent("\(name)-\(dark ? "dark" : "light").png"))
            }
        }
    }

    func testReturnNeverAllowsOrRemovesAPhoneAndNoKeyLeavesARemoval() throws {
        func press(_ phase: PairingPhase, removing: Bool = false, key: String = "\r") throws -> [String] {
            var pressed: [String] = []
            let panel = PairingPanel(phase: phase, removing: removing, actions: .init(
                allow: { pressed.append("allow") }, decline: { pressed.append("decline") },
                restart: { pressed.append("new code") },
                remove: { pressed.append("remove") },
                close: { pressed.append("close") })) { _ in EmptyView() }
            let window = NSWindow(contentRect: NSRect(origin: .zero, size: PairingPanel<EmptyView>.size),
                                  styleMask: .titled, backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            defer { window.close() }
            window.contentView = NSHostingView(rootView: panel)
            window.layoutIfNeeded()
            let event = try XCTUnwrap(NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: window.windowNumber,
                context: nil, characters: key, charactersIgnoringModifiers: key, isARepeat: false, keyCode: key == "\r" ? 36 : 53))
            _ = window.performKeyEquivalent(with: event)
            return pressed
        }
        let joined = PairingPhase.joined(device: "iPhone", hosts: [mac])
        XCTAssertEqual(try press(joined), ["close"], "Return does press a default button")
        XCTAssertEqual(try press(joined, removing: true), [])
        XCTAssertEqual(try press(approval()), [])
        let stored = PairingPhase.problem(.notAdded(device: "iPhone", hosts: [
            .init(name: "MacBook Pro", isMac: true, ssh: .added, sshOff: true)]))
        XCTAssertEqual(try press(stored), ["new code"])
        XCTAssertEqual(try press(stored, key: "\u{1b}"), ["close"])
        XCTAssertEqual(try press(stored, removing: true, key: "\u{1b}"), [])
        XCTAssertEqual(try press(stored, removing: true), [], "the result is still to come")
    }

    /// A code as the sheet draws it on a Retina display, `side` points wide, read back.
    private func reads(_ link: String, remotes: Int = 0, side: Int = 308) throws -> Bool? {
        guard let code = PhonePairing.qrCGImage(link, remotes: remotes) else { return nil }
        let pixels = side * 2
        let drawn = try XCTUnwrap(CGContext(data: nil, width: pixels, height: pixels, bitsPerComponent: 8, bytesPerRow: 0,
                                            space: CGColorSpaceCreateDeviceRGB(),
                                            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue))
        drawn.setFillColor(.white)
        drawn.fill(CGRect(x: 0, y: 0, width: pixels, height: pixels))
        drawn.interpolationQuality = .none
        drawn.draw(code, in: CGRect(x: 28, y: 28, width: pixels - 56, height: pixels - 56))
        let detector = CIDetector(ofType: CIDetectorTypeQRCode, context: nil,
                                  options: [CIDetectorAccuracy: CIDetectorAccuracyHigh])
        let found = detector?.features(in: CIImage(cgImage: try XCTUnwrap(drawn.makeImage()))) ?? []
        return found.contains { ($0 as? CIQRCodeFeature)?.messageString == link }
    }

    /// As varied as real fingerprints, and the same in every run.
    private func keys(_ host: Int = 0) -> [String] {
        (0..<3).map { "SHA256:" + Data(SHA256.hash(data: Data("\(host)/\($0)".utf8))).base64EncodedString().dropLast() }
    }

    func testCodesReadFromTheScreen() throws {
        let secret = Data(SHA256.hash(data: Data("ticket".utf8))).prefix(16)
            .base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
        let ticket = try XCTUnwrap(PairingTicket(json: ["id": endpoint, "secret": secret]))
        let short = try XCTUnwrap(ticket.shortCode(name: "MacBook Pro"))
        XCTAssertTrue(short.hasPrefix("THURM://PAIR/"))
        XCTAssertEqual(try reads(short), true)
        for (count, iroh) in [(0, false), (3, true), (4, true), (6, false)] {
            let remotes = (1..<(count + 1)).map {
                PhonePairing.RemoteHost(name: "host-\($0)", address: "host-\($0).example.com", user: "someone", hostKeys: keys($0),
                                        irohEndpointId: iroh ? endpoint : nil)
            }
            let link = PhonePairing.payload(name: "MacBook Pro", host: "macbook.example.com", port: 22, user: "someone",
                                            hostKeys: keys(), relay: nil, code: nil, remotes: remotes, irohEndpointId: endpoint)
            let offline = Int(PairingCode.compactSide(try XCTUnwrap(PhonePairing.qrImage(link, remotes: count))))
            if count == 0 { XCTAssertEqual(offline, 232) }
            for side in [308, offline] {
                XCTAssertEqual(try reads(link, remotes: count, side: side), true, "\(count) remotes, Iroh \(iroh), \(side) points")
            }
        }
    }

    private static let light: Theme = {
        var theme = Theme.fallback
        (theme.background, theme.foreground) = (0xFFFFFF, 0x1F2328)
        return theme
    }()

    private func qr() -> NSImage { PhonePairing.qrImage("thurm://pair?d=example")! }

    private func shoot(_ host: NSView, to file: URL) async throws {
        host.frame = NSRect(origin: .zero, size: PairingPanel<EmptyView>.size)
        let window = NSWindow(contentRect: host.frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        // The sheet loads its data and draws the code in tasks.
        for _ in 0..<12 {
            host.layoutSubtreeIfNeeded()
            try await Task.sleep(for: .milliseconds(25))
        }
        if file.lastPathComponent.contains("-end-") {
            func scrollViews(_ view: NSView) -> [NSScrollView] {
                view.subviews.flatMap { ($0 as? NSScrollView).map { [$0] } ?? scrollViews($0) }
            }
            for scroll in scrollViews(host) {
                scroll.contentView.scroll(to: NSPoint(x: 0, y: scroll.documentView!.frame.height - scroll.contentView.bounds.height))
            }
            try await Task.sleep(for: .milliseconds(50))
        }
        let rep = try XCTUnwrap(NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: Int(host.bounds.width) * 2, pixelsHigh: Int(host.bounds.height) * 2,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0))
        rep.size = host.bounds.size
        host.cacheDisplay(in: host.bounds, to: rep)
        try XCTUnwrap(rep.representation(using: .png, properties: [:])).write(to: file)
        window.close()
    }
}
