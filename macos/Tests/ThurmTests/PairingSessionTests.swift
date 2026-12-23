import CryptoKit
import XCTest
@testable import Thurm

/// Stands in for the pairing endpoint: records commands, and lets a test play the phone.
private final class FakeChannel: PairingChannel, @unchecked Sendable {
    // Commands arrive on the session's queue, events from the test: both behind `lock`.
    private let lock = NSLock()
    private var sent: [PairingCommand] = []
    private var stops = 0
    private var answers = true
    private var onEvent: (@Sendable (PairingEvent) -> Void)?
    private var opened = 0
    private var calledOnMain = false

    private func locked<T>(_ body: () -> T) -> T {
        lock.lock()
        defer { lock.unlock() }
        return body()
    }

    var commands: [PairingCommand] { locked { sent } }
    var stopCount: Int { locked { stops } }
    var openCount: Int { locked { opened } }
    var ranOnMain: Bool { locked { calledOnMain } }

    func voidRequests() { locked { answers = false } }
    func emit(_ event: PairingEvent) { locked { onEvent }?(event) }

    func opener(relay: @escaping @Sendable (String?) -> Void = { _ in }) -> PairingChannelOpener {
        { url, onEvent in
            relay(url)
            self.locked {
                self.onEvent = onEvent
                self.opened += 1
                self.calledOnMain = self.calledOnMain || Thread.isMainThread
            }
            return self
        }
    }

    func send(_ command: PairingCommand) -> Bool {
        locked {
            sent.append(command)
            calledOnMain = calledOnMain || Thread.isMainThread
            switch command {
            case .ask, .approve, .decline, .nameTaken: return answers
            default: return true
            }
        }
    }

    func stop() {
        locked {
            stops += 1
            calledOnMain = calledOnMain || Thread.isMainThread
        }
    }
}

@MainActor
final class PairingSessionTests: XCTestCase {
    private let phoneId = String(repeating: "a1", count: 32)
    private let otherId = String(repeating: "b2", count: 32)

    private var routes = PhonePairing.Routes(
        macName: "MacBook", hasSSH: true, hasTailnet: false, hasIroh: true, remotes: [], trustSync: false)
    private var known: [PhonePairing.KnownDevice] = []
    private var registered: [PairingApproval] = []
    private var onHost: (@MainActor (PhonePairing.HostReport) -> Void)?
    private var onDone: (@MainActor ([PhonePairing.HostReport]) -> Void)?

    // MARK: Helpers

    private func ticket() -> PairingTicket {
        PairingTicket(json: ["id": phoneId, "secret": UUID().uuidString])!
    }

    private func keyLine(_ device: String) -> (key: String, line: String, sec1: String) {
        let point = P256.Signing.PrivateKey().publicKey.x963Representation
        var blob = Data()
        for part in [Data("ecdsa-sha2-nistp256".utf8), Data("nistp256".utf8), point] {
            withUnsafeBytes(of: UInt32(part.count).bigEndian) { blob.append(contentsOf: $0) }
            blob.append(part)
        }
        let key = "ecdsa-sha2-nistp256 \(blob.base64EncodedString())"
        return (key, "\(key) thurm-ios:\(device)", point.base64EncodedString())
    }

    private func request(_ id: UInt64 = 7, device: String = "iPhone", key: String? = nil,
                         replace: Bool = false) -> PairingRequest {
        let line = key ?? keyLine(device).line
        return PairingRequest(id: id, registration: "\(line)\nthurm-iroh:\(phoneId) \(device)",
                              replace: replace, endpointId: phoneId)
    }

    private func remote(_ name: String) -> PhonePairing.RemoteHost {
        PhonePairing.RemoteHost(name: name, address: "\(name).example", user: "me", hostKeys: ["SHA256:k"],
                                irohEndpointId: otherId, canManageIroh: true)
    }

    private func session(_ channel: FakeChannel) -> PairingSession {
        let session = PairingSession(patience: .milliseconds(50), open: channel.opener())
        session.start(relayURL: nil, host: .init(
            routes: { self.routes }, known: { self.known },
            register: { approval, onHost, onDone in
                self.registered.append(approval)
                self.onHost = onHost
                self.onDone = onDone
            }))
        return session
    }

    private func wait(_ what: String, until done: () -> Bool, file: StaticString = #filePath, line: UInt = #line) async {
        for _ in 0..<400 where !done() { try? await Task.sleep(for: .milliseconds(5)) }
        XCTAssertTrue(done(), "timed out waiting for \(what)", file: file, line: line)
    }

    private func toApproval(_ session: PairingSession, _ channel: FakeChannel,
                            _ request: PairingRequest? = nil) async -> PairingApproval? {
        await wait("the endpoint", until: { channel.openCount > 0 })
        channel.emit(.code(ticket(), shownFor: 240))
        channel.emit(.connected)
        channel.emit(.request(request ?? self.request()))
        await wait("approval") { if case .approval = session.phase { return true } else { return false } }
        guard case .approval(let approval, _) = session.phase else { return nil }
        return approval
    }

    // MARK: Transitions

    func testEveryEventFromEveryPhase() {
        let first = ticket(), next = ticket()
        let now = Date(timeIntervalSince1970: 1_000)
        let ready = PairingPhase.ready(first, until: now, shownFor: 240)
        let approval = PairingPhase.approval(PairingApproval(request: 7, device: "iPhone", registration: "", routes: routes))
        let renewed = PairingPhase.ready(next, until: now.addingTimeInterval(200), shownFor: 200)
        let left = PairingPhase.ready(next, until: now.addingTimeInterval(200), shownFor: 200, notice: .phoneLeft)

        for open in [.preparing(), ready, .connected(), .reconnecting, approval] as [PairingPhase] {
            XCTAssertEqual(open.after(.code(next, shownFor: 200), now: now), open == .reconnecting ? left : renewed)
            XCTAssertEqual(open.after(.connected), .connected())
            XCTAssertEqual(open.after(.disconnected), .reconnecting)
            XCTAssertEqual(open.after(.secondDevice), open)
            XCTAssertEqual(open.after(.ended(.offline)), .offline)
            XCTAssertEqual(open.after(.ended(.twoDevices)), .problem(.twoDevices))
            XCTAssertEqual(open.after(.ended(.broken)), .problem(.broken))
            XCTAssertEqual(open.after(.request(request())), open, "a request shows only once it was reviewed")
        }
        // The user already allowed the phone, or nothing works until they act: nothing swaps the screen.
        let settled: [PairingPhase] = [
            .offline, .adding(device: "iPhone", hosts: []), .joined(device: "iPhone", hosts: []),
            .removed(device: "iPhone", failures: []), .problem(.twoDevices),
        ]
        for phase in settled {
            for event in [.code(next, shownFor: 200), .connected, .disconnected, .ended(.offline)] as [PairingEvent] {
                XCTAssertEqual(phase.after(event, now: now), phase)
            }
        }
        XCTAssertEqual(PairingPhase.reconnecting.screen, PairingPhase.connected().screen, "no flash while it is back")
    }

    func testEventsDecodeAsDocumented() {
        let secret = UUID().uuidString
        let code = JSON.encode(["event": "code", "pair": ["id": phoneId, "relay": "https://r.example/", "secret": secret],
                                "shown_for": 240])
        guard case .code(let ticket, 240)? = PairingEvent(json: code) else { return XCTFail("no code") }
        XCTAssertEqual(ticket.json as? [String: String], ["id": phoneId, "relay": "https://r.example/", "secret": secret])
        XCTAssertFalse("\(ticket)".contains(secret))
        XCTAssertEqual(PairingEvent(json: #"{"event":"connected"}"#), .connected)
        XCTAssertEqual(PairingEvent(json: #"{"event":"disconnected"}"#), .disconnected)
        XCTAssertEqual(PairingEvent(json: #"{"event":"second_device"}"#), .secondDevice)
        XCTAssertEqual(PairingEvent(json: #"{"event":"ended","reason":"two_devices"}"#), .ended(.twoDevices))
        XCTAssertEqual(PairingEvent(json: #"{"event":"ended","reason":"offline"}"#), .ended(.offline))
        XCTAssertEqual(
            PairingEvent(json: JSON.encode(["event": "request", "request": 7, "registration": "r", "replace": true,
                                            "endpoint_id": phoneId])),
            .request(PairingRequest(id: 7, registration: "r", replace: true, endpointId: phoneId)))
        XCTAssertNil(PairingEvent(json: #"{"event":"unheard_of"}"#))
        XCTAssertNil(PairingEvent(json: "nonsense"))
    }

    func testCommandsEncodeAsDocumented() {
        func decoded(_ command: PairingCommand) -> NSDictionary? { JSON.decode(command.json) as? NSDictionary }
        XCTAssertEqual(decoded(.newCode), ["cmd": "new_code"])
        XCTAssertEqual(decoded(.offer(#"{"v":1}"#)), ["cmd": "offer", "payload": ["v": 1]])
        XCTAssertEqual(decoded(.ask(7)), ["cmd": "ask", "request": 7])
        XCTAssertEqual(decoded(.approve(7)), ["cmd": "approve", "request": 7])
        XCTAssertEqual(decoded(.decline(7)), ["cmd": "decline", "request": 7])
        XCTAssertEqual(decoded(.nameTaken(7, suggested: "iPhone-2")),
                       ["cmd": "name_taken", "request": 7, "suggested": "iPhone-2"])
        XCTAssertEqual(decoded(.fail(7, "no")), ["cmd": "fail", "request": 7, "message": "no"])
        let failed = PhonePairing.HostReport(name: "devbox", ssh: .failed("no answer"))
        XCTAssertEqual(decoded(.progress(7, failed)),
                       ["cmd": "progress", "request": 7, "host": "devbox", "state": "failed", "message": "no answer"])
        XCTAssertEqual(decoded(.done(7, [.init(name: "MacBook", isMac: true, iroh: .added), failed])), [
            "cmd": "done", "request": 7,
            "hosts": [["host": "MacBook", "state": "added"],
                      ["host": "devbox", "state": "failed", "message": "no answer"]],
        ])
    }

    private func decode(_ link: String) throws -> [String: Any] {
        var text = try XCTUnwrap(link.components(separatedBy: "thurm://pair?d=").last)
            .replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        while text.count % 4 != 0 { text += "=" }
        let data = try XCTUnwrap(Data(base64Encoded: text))
        return try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    func testTheShortCodeSaysOnlyWhereToPair() throws {
        let ticket = ticket()
        let link = PhonePairing.shortCode(name: "MacBook", pair: ticket)
        XCTAssertEqual(try decode(link) as NSDictionary,
                       ["v": 2, "name": "MacBook", "pair": ["id": ticket.id, "secret": ticket.secret]])
    }

    func testTheOfferReachesEveryEndpointBeforeACodeCanShow() async {
        let channel = FakeChannel()
        let session = PairingSession(open: channel.opener())
        session.offer(#"{"v":1}"#)
        XCTAssertFalse(session.hasOffer)
        session.start(relayURL: nil, host: .init(routes: { self.routes }, known: { [] }, register: { _, _, _ in }))
        await wait("the offer") { session.hasOffer }
        session.offer(#"{"v":1}"#)
        session.offer(#"{"v":1,"name":"Mac"}"#)
        await wait("the change") { channel.commands.count == 2 }
        XCTAssertEqual(channel.commands, [.offer(#"{"v":1}"#), .offer(#"{"v":1,"name":"Mac"}"#)])
        channel.emit(.ended(.offline))
        await wait("offline") { session.phase == .offline }
        session.restart()
        await wait("the offer again") { channel.commands.count == 3 }
        XCTAssertEqual(channel.commands.last, .offer(#"{"v":1,"name":"Mac"}"#))
    }

    func testTheLinkCarriesPairOnlyWhenAskedTo() throws {
        func payload(_ pair: PairingTicket?) throws -> [String: Any] {
            try decode(PhonePairing.payload(name: "MacBook", host: "mac.local", port: 22, user: "me",
                                            hostKeys: ["SHA256:k"], relay: nil, code: nil, pair: pair))
        }
        let ticket = ticket()
        XCTAssertEqual(try payload(ticket)["pair"] as? [String: String], ["id": ticket.id, "secret": ticket.secret])
        XCTAssertNil(try payload(nil)["pair"])
    }

    // MARK: The session

    func testAllowAddsThePhoneOnceTheEndpointAgrees() async {
        let channel = FakeChannel()
        let session = session(channel)
        let approval = await toApproval(session, channel)
        XCTAssertEqual(approval?.device, "iPhone")
        XCTAssertTrue(registered.isEmpty, "nothing is written before Allow")
        XCTAssertEqual(channel.commands, [.ask(7)])

        session.allow()
        session.allow()
        await wait("registration") { !registered.isEmpty }
        XCTAssertEqual(registered, [approval].compactMap { $0 }, "exactly what was shown is added, once")
        XCTAssertEqual(channel.commands.filter { $0 == .approve(7) }.count, 1)

        let adding = PhonePairing.HostReport(name: "MacBook", isMac: true, iroh: .adding)
        let added = PhonePairing.HostReport(name: "MacBook", isMac: true, iroh: .added)
        onHost?(adding)
        XCTAssertEqual(session.phase, .adding(device: "iPhone", hosts: [adding]))
        onHost?(added)
        onDone?([added])
        XCTAssertEqual(session.phase, .joined(device: "iPhone", hosts: [added]))
        await wait("done") { channel.commands.last == .done(7, [added]) }
        XCTAssertEqual(channel.commands.dropFirst(2), [.progress(7, adding), .progress(7, added), .done(7, [added])])
        XCTAssertFalse(channel.ranOnMain, "the endpoint can block")
    }

    func testAPhoneThatLeftIsNotAdded() async {
        let channel = FakeChannel()
        let session = session(channel)
        _ = await toApproval(session, channel)
        channel.voidRequests()
        session.allow()
        let next = ticket()
        channel.emit(.disconnected)
        channel.emit(.code(next, shownFor: 240))
        await wait("the code to return") { session.phase.ticket == next }
        XCTAssertEqual(session.phase.title, "The phone disconnected. Scan again.")
        XCTAssertTrue(registered.isEmpty)
    }

    func testAVoidRequestWithNoWordFromTheEndpointStillReturnsToACode() async {
        let channel = FakeChannel()
        let session = session(channel)
        _ = await toApproval(session, channel)
        channel.voidRequests()
        session.allow()
        await wait("a new code") { channel.commands.last == .newCode }
        XCTAssertEqual(session.phase, .preparing(.phoneLeft))
        XCTAssertTrue(registered.isEmpty)
    }

    func testASecondDeviceAfterAllowIsWarnedAbout() async {
        let channel = FakeChannel()
        let session = session(channel)
        _ = await toApproval(session, channel)
        session.allow()
        await wait("registration") { !registered.isEmpty }
        channel.emit(.secondDevice)
        await wait("the warning") { session.secondDevice }
        let added = PhonePairing.HostReport(name: "MacBook", isMac: true, iroh: .added)
        onDone?([added])
        XCTAssertEqual(session.phase.secondDeviceWarning,
                       "Another device used the same code. If iPhone is not yours, remove it.")
        XCTAssertTrue(added.canRemove)
    }

    func testDontAllowDeclinesAndOffersANewCode() async {
        let channel = FakeChannel()
        let session = session(channel)
        _ = await toApproval(session, channel)
        session.decline()
        session.allow()
        XCTAssertEqual(session.phase, .problem(.declined(device: "iPhone")))
        session.restart()
        await wait("a new code") { channel.commands.last == .newCode }
        XCTAssertEqual(channel.commands, [.ask(7), .decline(7), .newCode])
        XCTAssertEqual(channel.openCount, 1)
        XCTAssertTrue(registered.isEmpty)
    }

    func testAPhoneThatComesBackIsAskedAboutAgain() async {
        let channel = FakeChannel()
        let session = session(channel)
        _ = await toApproval(session, channel)
        channel.emit(.disconnected)
        await wait("the drop") { session.phase == .reconnecting }
        channel.emit(.connected)
        channel.emit(.request(request(8, device: "iPhone-2")))
        await wait("the new question") {
            if case .approval(let approval, _) = session.phase { return approval.request == 8 } else { return false }
        }
        session.allow()
        await wait("registration") { !registered.isEmpty }
        XCTAssertEqual(registered.map(\.device), ["iPhone-2"])
    }

    func testAYesGrantsWhatTheCodeHeldWhenThePhoneConnected() async {
        routes.remotes = [remote("devbox")]
        let channel = FakeChannel()
        let session = session(channel)
        await wait("the endpoint") { channel.openCount > 0 }
        channel.emit(.code(ticket(), shownFor: 240))
        channel.emit(.connected)
        await wait("the phone") { session.phase == .connected() }
        routes.remotes.append(remote("late"))
        channel.emit(.request(request()))
        await wait("approval") { if case .approval = session.phase { return true } else { return false } }
        session.allow()
        await wait("registration") { !registered.isEmpty }
        XCTAssertEqual(registered.first?.routes.remoteNames, ["devbox"])
    }

    func testATakenNameIsSettledOnThePhone() async {
        known = [.init(name: "iPhone", credential: .iroh(otherId))]
        let channel = FakeChannel()
        let session = session(channel)
        await wait("the endpoint") { channel.openCount > 0 }
        channel.emit(.connected)
        channel.emit(.request(request()))
        await wait("the name") { session.phase == .connected(nameTaken: "iPhone") }
        await wait("the suggestion") { !channel.commands.isEmpty }
        XCTAssertEqual(channel.commands, [.nameTaken(7, suggested: "iPhone-2")])
        channel.emit(.request(request(8, replace: true)))
        await wait("approval") { if case .approval = session.phase { return true } else { return false } }
        guard case .approval(let approval, _) = session.phase else { return }
        XCTAssertEqual(approval.replacedOn, ["MacBook"])
    }

    func testAnUnreadableRequestFailsOnBothSides() async {
        let channel = FakeChannel()
        let session = session(channel)
        await wait("the endpoint") { channel.openCount > 0 }
        channel.emit(.connected)
        channel.emit(.request(PairingRequest(id: 7, registration: "ssh-rsa AAAA me", replace: false, endpointId: phoneId)))
        await wait("the failure") { channel.commands.count == 1 }
        guard case .problem(.refused(let why)) = session.phase else { return XCTFail("\(session.phase)") }
        XCTAssertEqual(channel.commands, [.fail(7, why)])
    }

    func testWithoutAnEndpointTheOldCodeShows() async {
        let session = PairingSession(open: { _, _ in nil })
        session.start(relayURL: nil, host: .init(routes: { self.routes }, known: { [] }, register: { _, _, _ in }))
        await wait("the fallback") { session.phase == .offline }
        XCTAssertNil(session.phase.ticket)
    }

    func testTryAgainAfterOfflineOpensANewEndpoint() async {
        let channel = FakeChannel()
        let session = session(channel)
        await wait("the endpoint") { channel.openCount == 1 }
        channel.emit(.ended(.offline))
        await wait("offline") { session.phase == .offline }
        session.restart()
        await wait("a new endpoint") { channel.openCount == 2 }
        XCTAssertEqual(channel.stopCount, 1)
    }

    func testClosingStopsTheEndpointAndIgnoresWhatFollows() async {
        let channel = FakeChannel()
        let session = session(channel)
        _ = await toApproval(session, channel)
        session.close()
        session.close()
        await wait("stop") { channel.stopCount == 1 }
        let shown = session.phase
        channel.emit(.connected)
        try? await Task.sleep(for: .milliseconds(30))
        XCTAssertEqual(session.phase, shown)
        XCTAssertTrue(registered.isEmpty)
        XCTAssertFalse(channel.ranOnMain)
    }

    func testClosingAfterAllowStillAddsThePhoneAndTellsIt() async {
        let channel = FakeChannel()
        var session: PairingSession? = session(channel)
        _ = await toApproval(session!, channel)
        session?.allow()
        session?.close()
        session = nil
        await wait("registration") { registered.count == 1 }
        XCTAssertEqual(channel.stopCount, 0)
        let added = PhonePairing.HostReport(name: "MacBook", isMac: true, iroh: .added)
        onDone?([added])
        await wait("done") { channel.commands.last == .done(7, [added]) }
        onHost = nil
        onDone = nil
        await wait("stop") { channel.stopCount == 1 }
    }

    func testOnlyAPairingThatWorkedNowhereIsAProblem() {
        let mac = PhonePairing.HostReport(name: "MacBook", isMac: true, iroh: .added)
        let bad = PhonePairing.HostReport(name: "devbox", ssh: .failed("no answer"))
        XCTAssertEqual(PairingPhase.finished(device: "iPhone", hosts: [mac, bad]), .joined(device: "iPhone", hosts: [mac, bad]))
        XCTAssertEqual(PairingPhase.finished(device: "iPhone", hosts: [bad]), .problem(.notAdded(device: "iPhone", hosts: [bad])))
        XCTAssertEqual(PairingPhase.finished(device: "iPhone", hosts: []), .problem(.notAdded(device: "iPhone", hosts: [])))
    }

    // MARK: Names

    private func review(_ request: PairingRequest) -> PhonePairing.RequestReview {
        PhonePairing.review(request, routes: routes, known: known)
    }

    func testTheSamePhoneAgainIsNoConflict() {
        routes.remotes = [remote("devbox")]
        let key = keyLine("iPhone")
        known = [
            .init(name: "iPhone", credential: .ssh(key.key)),
            .init(name: "iPhone", credential: .sync(key.sec1)),
            .init(name: "iPhone", credential: .iroh(phoneId)),
            .init(host: "devbox", name: "iPhone", credential: .unreadSSH),
            .init(name: "iPad", credential: .iroh(otherId)),
        ]
        guard case .ask(let approval) = review(request(key: key.line)) else { return XCTFail("a conflict") }
        XCTAssertEqual(approval.replacedOn, [])
        XCTAssertEqual(approval.maybeReplacedOn, ["devbox"], "its key there was not compared, and the user is told")

        known[3].credential = .ssh(key.key)
        guard case .ask(let compared) = review(request(key: key.line)) else { return XCTFail("a conflict") }
        XCTAssertEqual(compared.warnings, [], "the same key there replaces nothing")
        known = [known[3]]
        guard case .ask(let first) = review(request(key: key.line)) else { return XCTFail("a conflict") }
        XCTAssertEqual(first.warnings, [], "known from the remote alone")
    }

    func testPairedDevicesReadsKeysAndBareNames() {
        let key = keyLine("iPhone").key
        let read = [["device": "iPhone", "key": key] as Any, "iPad", 7].map(PhonePairing.RemoteKey.init(json:))
        XCTAssertEqual(read[0]?.device, "iPhone")
        XCTAssertEqual(read[0]?.key, key)
        XCTAssertEqual(read[1]?.device, "iPad")
        XCTAssertNil(read[1]?.key)
        XCTAssertNil(read[2])
    }

    func testAnotherPhoneWithTheNameIsAConflictWhereverItIs() {
        routes.remotes = [remote("devbox")]
        let taken = PhonePairing.RequestReview.nameTaken(device: "iPhone", suggested: "iPhone-2")
        let elsewhere: [PhonePairing.KnownDevice] = [
            .init(name: "iPhone", credential: .ssh(keyLine("iPhone").key)),
            .init(name: "iPhone", credential: .sync(keyLine("iPhone").sec1)),
            .init(name: "iPhone", credential: .iroh(otherId)),
            .init(host: "devbox", name: "iPhone", credential: .iroh(otherId)),
            .init(host: "devbox", name: "iPhone", credential: .unreadSSH),
            .init(host: "devbox", name: "iPhone", credential: .ssh(keyLine("iPhone").key)),
        ]
        for device in elsewhere {
            known = [device]
            XCTAssertEqual(review(request()), taken, "\(device)")
            guard case .ask(let approval) = review(request(replace: true)) else { return XCTFail("\(device)") }
            XCTAssertEqual(approval.replacedOn + approval.maybeReplacedOn, [device.host ?? "MacBook"])
        }
        // A host left out of the code is not touched, so its names do not matter.
        known = [.init(host: "devbox", name: "iPhone", credential: .iroh(otherId))]
        routes.remotes[0].included = false
        guard case .ask = review(request()) else { return XCTFail("a conflict on a host that is not in the code") }
    }

    func testTheSuggestedNameIsFreeEverywhereAndValid() {
        XCTAssertEqual(PhonePairing.freeName("iPhone", taken: ["iPhone", "iPhone-2", "iPhone-3"]), "iPhone-4")
        let long = String(repeating: "é", count: 64)
        let name = PhonePairing.freeName(long, taken: [long])
        XCTAssertTrue(PhonePairing.isValidDeviceName(name))
        XCTAssertTrue(name.hasSuffix("-2"))
    }

    func testARequestNamingAnotherIrohIdIsRefused() {
        var asked = request()
        asked.endpointId = otherId
        guard case .refuse = review(asked) else { return XCTFail("accepted another phone's id") }
    }

    // MARK: Registration

    private func submit(
        remotes: [PhonePairing.RemoteHost],
        local: PhonePairing.LocalKeyAddResult = .added(replaced: false),
        namesake: @escaping (PhonePairing.RemoteHost?) -> String? = { _ in nil },
        remoteSSH: @escaping (PhonePairing.RemoteHost) -> PhonePairing.RemoteSSHAuthOutcome = { _ in .added },
        trace: @escaping (String) -> Void = { _ in }
    ) -> [PhonePairing.HostReport]? {
        var result: [PhonePairing.HostReport]?
        PhonePairing.submitDeviceRegistration(
            text: request().registration, macName: "MacBook", localHasSSH: true, localHasTailnet: false,
            localHasIroh: true, remotes: remotes, shouldTrustSync: true,
            revokeNamesake: { host, _, done in trace("namesake \(host?.name ?? "mac")"); done(namesake(host)) },
            addLocalSSH: { _, _, done in trace("ssh mac"); done(local) },
            trustLocalSync: { _, _, done in trace("sync"); done(.success) },
            authorizeLocalIroh: { _, _, done in trace("iroh mac"); done(nil) },
            authorizeRemoteSSH: { h, _, done in trace("ssh \(h.name)"); done(remoteSSH(h)) },
            authorizeRemoteIroh: { h, _, _, done in trace("iroh \(h.name)"); done(nil) },
            completion: { XCTAssertNil(result, "completion came twice"); result = $0 })
        return result
    }

    func testRegistrationReportsEveryHostOnceSettled() {
        var steps: [String] = []
        let reports = submit(remotes: [remote("devbox"), remote("studio")],
                             remoteSSH: { $0.name == "studio" ? .failed("no answer") : .added },
                             trace: { steps.append($0) })
        XCTAssertEqual(reports?.map(\.name), ["MacBook", "devbox", "studio"])
        XCTAssertEqual(reports?.map(\.state), [.added, .added, .failed])
        XCTAssertEqual(reports?.last?.message, "no answer")
        XCTAssertFalse(steps.contains("iroh studio"))
        XCTAssertEqual(steps.prefix(2), ["namesake mac", "ssh mac"], "the other phone goes first")
    }

    func testAReadOnlyKeyFileLeavesOneStepAndIrohStillWorks() {
        let reports = submit(remotes: [], local: .manual("read-only", text: "the line"))
        XCTAssertEqual(reports?.map(\.state), [.added])
        XCTAssertEqual(reports?.first?.manualText, "the line")
        XCTAssertEqual(reports?.first?.message, "SSH: read-only")
    }

    func testFailedMeansNoWayIn() {
        // SSH failed, but the user can still allow Iroh there by hand.
        var unmanaged = remote("devbox")
        unmanaged.canManageIroh = false
        let byHand = submit(remotes: [unmanaged], remoteSSH: { _ in .failed("no answer") })?.last
        XCTAssertEqual(byHand?.state, .manual)
        XCTAssertEqual(byHand?.message, "Run this on devbox.")

        // Served over the tailnet, it is reachable whatever became of its keys.
        var tailnet = remote("devbox")
        tailnet.setTailnet("wss://devbox.tail1234.ts.net/v1/connect")
        let served = submit(remotes: [tailnet], remoteSSH: { _ in .failed("no answer") })?.last
        XCTAssertEqual(served?.state, .added)
        XCTAssertEqual(served?.message, "SSH: no answer")

        // An SSH key is no way in while Remote Login is off.
        var mac = PhonePairing.HostReport(name: "MacBook", isMac: true, ssh: .added, iroh: .failed("no"), sshOff: true)
        XCTAssertEqual(mac.state, .failed)
        XCTAssertEqual(mac.message, "Remote Login is off on this Mac.")
        mac.iroh = .added
        XCTAssertEqual(mac.state, .added)
        XCTAssertNil(mac.message)
    }

    func testAMacThatFailedStopsTheRest() {
        var steps: [String] = []
        let reports = submit(remotes: [remote("devbox")], local: .failed("no"), trace: { steps.append($0) })
        XCTAssertEqual(reports?.map(\.state), [.failed, .failed])
        XCTAssertEqual(steps, ["namesake mac", "ssh mac"])
    }

    func testAnotherPhoneThatCannotBeRemovedIsNotJoinedByThisOne() {
        var steps: [String] = []
        let reports = submit(remotes: [remote("devbox")], namesake: { $0 == nil ? nil : "still there" },
                             trace: { steps.append($0) })
        XCTAssertEqual(reports?.map(\.state), [.added, .failed])
        XCTAssertFalse(steps.contains("ssh devbox"))
    }

    func testAReadOnlyAuthorizedKeysAsksForTheLineUntilItIsThere() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let managed = dir.appendingPathComponent("managed"), link = dir.appendingPathComponent("authorized_keys")
        try Data().write(to: managed)
        try FileManager.default.setAttributes([.posixPermissions: 0o444], ofItemAtPath: managed.path)
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: managed)
        let store = PhonePairing.PendingPushRevokesStore(file: dir.appendingPathComponent("pending.json"))
        let key = keyLine("iPhone")
        func add() -> PhonePairing.LocalKeyAddResult? {
            var result: PhonePairing.LocalKeyAddResult?
            PhonePairing.addWithPushCleanup(key: key.key, device: "iPhone", to: link, pendingStore: store,
                                            daemonReady: { nil }, revokePhone: { _, done in done(.success) },
                                            completion: { result = $0 })
            return result
        }
        guard case .manual(_, let line)? = add() else { return XCTFail("no line to add") }
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: managed.path)
        try Data((line + "\n").utf8).write(to: managed)
        try FileManager.default.setAttributes([.posixPermissions: 0o444], ofItemAtPath: managed.path)
        XCTAssertEqual(add(), .added(replaced: false))

        // Another key under the name: nothing changed, so no cleanup may be left to run later.
        let other = keyLine("iPhone")
        PhonePairing.addWithPushCleanup(key: other.key, device: "iPhone", to: link, pendingStore: store,
                                        daemonReady: { nil }, revokePhone: { _, _ in XCTFail("nothing was replaced") },
                                        completion: { _ in })
        XCTAssertFalse(try store.contains("iPhone"))
    }

    // MARK: Reach

    func testReachNamesOnlyWhatStopsThePhone() {
        func reach(tailnet: Bool = false, iroh: Bool = false, ssh: Bool = true, login: Bool? = true,
                   cli: Bool? = true, loading: Bool = false) -> PairingReach {
            .evaluate(hasTailnet: tailnet, hasIroh: iroh, hasSSH: ssh, remoteLogin: login, cliReady: cli, loading: loading)
        }
        XCTAssertEqual(reach(), .reachable)
        XCTAssertEqual(reach(login: false), .unreachable)
        XCTAssertEqual(reach(login: nil), .checking)
        XCTAssertEqual(reach(login: false, loading: true), .checking)
        XCTAssertEqual(reach(cli: false), .needsCLI)
        XCTAssertEqual(reach(iroh: true, login: false, cli: false), .reachable, "SSH is not needed")
        XCTAssertEqual(reach(tailnet: true, ssh: false, login: false), .reachable)
    }
}
