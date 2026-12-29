import CryptoKit
import Network
import SwiftUI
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
    private var refusesOffers = false
    private var gate: (holds: @Sendable (PairingCommand) -> Bool, open: DispatchSemaphore)?

    private func locked<T>(_ body: () -> T) -> T {
        lock.lock()
        defer { lock.unlock() }
        return body()
    }

    /// Without the offers.
    var commands: [PairingCommand] {
        locked { sent.filter { if case .offer = $0 { return false } else { return true } } }
    }

    var offers: [PairingCommand] {
        locked { sent.filter { if case .offer = $0 { return true } else { return false } } }
    }

    var stopCount: Int { locked { stops } }
    var openCount: Int { locked { opened } }
    var ranOnMain: Bool { locked { calledOnMain } }

    /// Answers to matching commands wait for `release`.
    func hold(_ holds: @escaping @Sendable (PairingCommand) -> Bool) {
        locked { gate = (holds, DispatchSemaphore(value: 0)) }
    }

    func release() { locked { gate }?.open.signal() }
    func refuseOffers() { locked { refusesOffers = true } }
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
        let gate = locked {
            sent.append(command)
            return self.gate
        }
        if let gate, gate.holds(command) { gate.open.wait() }
        return locked {
            calledOnMain = calledOnMain || Thread.isMainThread
            switch command {
            case .offer: return !refusesOffers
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
    private var known = PhonePairing.KnownDevices()
    private var registered: [PairingApproval] = []
    private var onHost: (@MainActor (PhonePairing.HostReport) -> Void)?
    private var onDone: (@MainActor ([PhonePairing.HostReport]) -> Void)?

    // MARK: Helpers

    private func ticket() -> PairingTicket {
        let secret = Data((0..<16).map { _ in UInt8.random(in: 0...255) })
            .base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
        return PairingTicket(json: ["id": phoneId, "secret": secret])!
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
            known: { _, _ in self.known },
            register: { approval, onHost, onDone in
                self.registered.append(approval)
                self.onHost = onHost
                self.onDone = onDone
            }))
        session.offer("{}", routes: routes)
        return session
    }

    private func wait(_ what: String, until done: () -> Bool, file: StaticString = #filePath, line: UInt = #line) async {
        for _ in 0..<400 where !done() { try? await Task.sleep(for: .milliseconds(5)) }
        XCTAssertTrue(done(), "timed out waiting for \(what)", file: file, line: line)
    }

    /// Returns once everything queued on the main queue so far ran.
    private func drainMain() async {
        await withCheckedContinuation { done in DispatchQueue.main.async { done.resume() } }
    }

    private func toApproval(_ session: PairingSession, _ channel: FakeChannel,
                            _ request: PairingRequest? = nil) async -> PairingApproval? {
        await wait("the endpoint", until: { channel.openCount > 0 })
        channel.emit(.code(ticket(), shownFor: 240))
        channel.emit(.connected(offer: 1))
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
            XCTAssertEqual(open.after(.connected(offer: 1)), .connected())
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
            .removed(PairingRemoval(device: "iPhone")), .problem(.twoDevices),
        ]
        for phase in settled {
            for event in [.code(next, shownFor: 200), .connected(offer: 1), .disconnected, .ended(.offline)] as [PairingEvent] {
                XCTAssertEqual(phase.after(event, now: now), phase)
            }
        }
        XCTAssertEqual(PairingPhase.reconnecting.screen, PairingPhase.connected().screen, "no flash while it is back")
    }

    func testEventsDecodeAsDocumented() {
        let secret = UUID().uuidString
        let code = JSON.encode(["event": "code", "pair": ["id": phoneId, "relay": "https://r.example/", "secret": secret],
                                "shown_for": 240])
        guard case .code(let ticket, 240, relayRefused: false)? = PairingEvent(json: code) else { return XCTFail("no code") }
        XCTAssertEqual(ticket.json as? [String: String], ["id": phoneId, "relay": "https://r.example/", "secret": secret])
        XCTAssertFalse("\(ticket)".contains(secret))
        XCTAssertEqual(PairingEvent(json: #"{"event":"connected","offer":3}"#), .connected(offer: 3))
        XCTAssertEqual(PairingEvent(json: #"{"event":"connected","offer":null}"#), .connected(offer: nil))
        XCTAssertEqual(PairingEvent(json: #"{"event":"disconnected"}"#), .disconnected)
        XCTAssertEqual(PairingEvent(json: #"{"event":"withdrawn"}"#), .withdrawn)
        XCTAssertEqual(PairingEvent(json: #"{"event":"second_device"}"#), .secondDevice)
        XCTAssertEqual(PairingEvent(json: #"{"event":"ended","reason":"two_devices"}"#), .ended(.twoDevices))
        XCTAssertEqual(PairingEvent(json: #"{"event":"ended","reason":"offline"}"#), .ended(.offline))
        XCTAssertEqual(PairingEvent(json: #"{"event":"ended","reason":"refused"}"#), .ended(.refused))
        let refused = JSON.encode(["event": "code", "pair": ["id": phoneId, "secret": secret], "relay_refused": true])
        guard case .code(_, _, relayRefused: true)? = PairingEvent(json: refused) else { return XCTFail("not refused") }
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
        XCTAssertEqual(decoded(.offer(3, #"{"v":1}"#)), ["cmd": "offer", "id": 3, "payload": ["v": 1]])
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
        let fixed = try XCTUnwrap(PairingTicket(json: [
            "id": "030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122",
            "relay": "https://euw1-1.relay.n0.iroh.link./",
            "secret": "oKGio6SlpqeoqaqrrK2urw",
        ]))
        XCTAssertEqual(
            fixed.shortCode(name: "studio"),
            "THURM://PAIR/AMBQIBIGA4EASCQLBQGQ4DYQCEJBGFAVCYLRQGI2DMOB2HQ7EAQSFIFBUKR2JJNGU6UKTKVLVSW25LY2MV2XOMJNGEXHEZLMMF4S43RQFZUXE33IFZWGS3TLFZZXI5LENFXQ"
        )
        let bad = try XCTUnwrap(PairingTicket(json: ["id": "not-an-id", "secret": "bad"]))
        XCTAssertNil(bad.shortCode(name: "studio"))
    }

    func testTheOfferReachesEveryEndpointBeforeACodeCanShow() async {
        let channel = FakeChannel()
        let session = PairingSession(open: channel.opener())
        session.offer(#"{"v":1}"#, routes: routes)
        XCTAssertFalse(session.hasOffer)
        session.start(relayURL: nil, host: .init(known: { _, _ in .init() }, register: { _, _, _ in }))
        await wait("the offer") { session.hasOffer }
        session.offer(#"{"v":1}"#, routes: routes)
        session.offer(#"{"v":1,"name":"Mac"}"#, routes: routes)
        await wait("the change") { channel.offers.count == 2 }
        XCTAssertEqual(channel.offers, [.offer(1, #"{"v":1}"#), .offer(2, #"{"v":1,"name":"Mac"}"#)])
        channel.hold { if case .offer = $0 { return true } else { return false } }
        channel.emit(.ended(.offline))
        await wait("offline") { session.phase == .offline }
        session.restart()
        await wait("the offer again") { channel.offers.count == 3 }
        XCTAssertEqual(channel.offers.last, .offer(2, #"{"v":1,"name":"Mac"}"#))
        channel.emit(.code(ticket(), shownFor: 240))
        await wait("the code") { session.phase.ticket != nil }
        XCTAssertFalse(session.hasOffer, "the new endpoint has not taken it yet")
        channel.release()
        await wait("the new endpoint's answer") { session.hasOffer }
    }

    func testARefusingRelayIsToldAndThePhoneIsNamedForItsAllowlist() async {
        for refused in [true, false] {
            let channel = FakeChannel()
            let session = session(channel)
            session.offer(#"{"v":1}"#, routes: routes)
            channel.emit(.code(ticket(), shownFor: 240, relayRefused: refused))
            await wait("the code") { session.phase.ticket != nil && session.hasOffer }
            XCTAssertEqual(session.relayRefused, refused)
            channel.emit(.connected(offer: 1))
            channel.emit(.request(request()))
            await wait("the question") { if case .approval = session.phase { return true } else { return false } }
            onDone = nil
            session.allow()
            await wait("adding") { self.onDone != nil }
            XCTAssertNil(session.phoneToList, "not added yet")
            onDone?([.init(name: "MacBook", isMac: true, ssh: .added, iroh: .added)])
            XCTAssertEqual(session.phoneToList, refused ? phoneId : nil)
            session.restart()
            XCTAssertNil(session.phoneToList)
        }
    }

    func testAWithdrawnCodeIsGoneBeforeTheNextOneCame() async {
        let channel = FakeChannel()
        let session = session(channel)
        channel.emit(.code(ticket(), shownFor: 240))
        await wait("the code") { session.phase.ticket != nil }
        channel.emit(.withdrawn)
        await wait("no code") { session.phase == .preparing() }
        XCTAssertNil(session.linkTicket)
        channel.emit(.code(ticket(), shownFor: 240, relayRefused: true))
        await wait("the next code") { session.phase.ticket != nil }
    }

    func testARefusingRelayWithoutPublicOnesFallsBackToPasting() async {
        let channel = FakeChannel()
        let session = session(channel)
        await wait("the endpoint") { channel.openCount == 1 }
        channel.emit(.ended(.refused))
        await wait("offline") { session.phase == .offline }
        XCTAssertTrue(session.relayRefused)
        XCTAssertTrue(session.phase.announcement(secondDevice: false, relayRefused: true).contains("does not let pairing in"))
        XCTAssertFalse(session.phase.announcement(secondDevice: false, relayRefused: true).contains("The pairing relay could not"))
        session.restart()
        XCTAssertFalse(session.relayRefused, "the next attempt tries the user's relay again")
        channel.emit(.code(ticket(), shownFor: 240, relayRefused: true))
        await wait("the code") { session.phase.ticket != nil }
        XCTAssertTrue(session.phase.announcement(secondDevice: false, relayRefused: true).contains(PairingPhase.publicRelays))
        XCTAssertFalse(session.phase.announcement(secondDevice: false).contains(PairingPhase.publicRelays))
    }

    func testARefusedOfferIsKnownOnceTheCodeArrives() async {
        let channel = FakeChannel()
        channel.refuseOffers()
        let session = session(channel)
        await wait("the refusal") { session.offerRefused }
        channel.emit(.code(ticket(), shownFor: 240))
        await wait("the code") { session.phase.ticket != nil }
        XCTAssertTrue(session.offerRefused)
        XCTAssertFalse(session.hasOffer)
    }

    func testALinkLeavesOutTheEndpointThatRefusedItsPayload() async {
        let channel = FakeChannel()
        let session = session(channel)
        let ticket = ticket()
        channel.emit(.code(ticket, shownFor: 240))
        await wait("the offer") { session.hasOffer && session.phase.ticket != nil }
        XCTAssertEqual(session.linkTicket, ticket)
        channel.refuseOffers()
        session.offer(#"{"v":1,"name":"too long"}"#, routes: routes)
        await wait("the refusal") { session.offerRefused }
        XCTAssertNil(session.linkTicket, "the endpoint still has the payload before")
    }

    func testOnlyARenewedShortCodeKeepsTheLastImage() {
        var cache = PairPhoneQRCache()
        cache.store(NSImage(size: NSSize(width: 1, height: 1)), for: PairPhoneQRKey(payload: "old", remoteCount: 0, endpoint: phoneId))
        let next = PairPhoneQRKey(payload: "new", remoteCount: 0, endpoint: phoneId)
        guard case .loading = PairPhoneSheet.image(of: next, in: cache) else { return XCTFail("shows the old options") }
        guard case .image = PairPhoneSheet.image(of: next, in: cache, renewing: true) else { return XCTFail("flashes") }
        let moved = PairPhoneQRKey(payload: "new", remoteCount: 0, endpoint: otherId)
        guard case .loading = PairPhoneSheet.image(of: moved, in: cache, renewing: true) else {
            return XCTFail("shows a code whose endpoint is gone")
        }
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

        channel.hold { $0 == .approve(7) }
        session.allow()
        session.allow()
        await wait("the endpoint to be asked") { channel.commands.last == .approve(7) }
        await drainMain()
        XCTAssertTrue(registered.isEmpty, "the endpoint has not agreed yet")
        channel.release()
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
        XCTAssertEqual(session.phase.title, "The phone disconnected")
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

    func testAQuestionTheEndpointDoesNotTakeEndsInANewCode() async {
        let channel = FakeChannel()
        channel.voidRequests()
        let session = session(channel)
        await wait("the endpoint") { channel.openCount > 0 }
        channel.emit(.connected(offer: 1))
        channel.emit(.request(request()))
        await wait("a new code") { channel.commands.last == .newCode }
        XCTAssertEqual(channel.commands, [.ask(7), .newCode])
        XCTAssertEqual(session.phase, .preparing(.phoneLeft))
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
        XCTAssertEqual(session.phase.removable, [added])
        let tailnet = PhonePairing.HostReport(name: "MacBook", isMac: true, tailnet: true)
        XCTAssertEqual(PairingPhase.joined(device: "iPhone", hosts: [tailnet]).secondDeviceWarning,
                       "Another device used the same code. Check that iPhone is yours.", "there is nothing to remove")
    }

    func testASecondDeviceBeforeTheEndpointAgreedIsAnnouncedWithTheNextScreen() async {
        let channel = FakeChannel()
        let session = session(channel)
        _ = await toApproval(session, channel)
        channel.emit(.secondDevice)
        await wait("the second device") { session.secondDevice }
        XCTAssertNil(session.phase.secondDeviceWarning)
        session.allow()
        await wait("registration") { !registered.isEmpty }
        XCTAssertTrue(session.phase.announcement(secondDevice: session.secondDevice)
            .contains("Another device used the same code."))
        XCTAssertFalse(session.phase.announcement(secondDevice: false).contains("Another device"))
    }

    // MARK: Remove

    func testRemoveTakesOnlyWhatThisPairingAdded() {
        let new = PhonePairing.HostReport(name: "MacBook", isMac: true, ssh: .added, iroh: .added, sync: .added)
        XCTAssertEqual(new.added, [.ssh, .iroh, .sync])
        var again = new
        again.held = [.ssh, .sync]
        XCTAssertEqual(again.added, .iroh)
        again.held = [.ssh, .iroh, .sync]
        XCTAssertFalse(again.canRemove, "the phone was already paired")
        let synced = PhonePairing.HostReport(name: "MacBook", isMac: true, tailnet: true, sync: .added)
        XCTAssertTrue(synced.canRemove, "host sync alone can be taken back")
        XCTAssertFalse(PhonePairing.HostReport(name: "MacBook", isMac: true, tailnet: true, sync: .failed("no")).canRemove)
    }

    func testAKeyThatWorksNowhereCanStillBeRemovedAndRetried() async {
        let channel = FakeChannel()
        let session = session(channel)
        _ = await toApproval(session, channel)
        session.allow()
        await wait("registration") { !registered.isEmpty }
        let stored = PhonePairing.HostReport(name: "MacBook", isMac: true, ssh: .added, sshOff: true)
        let failed = PhonePairing.HostReport(name: "devbox", ssh: .failed("no answer"))
        onDone?([stored, failed])
        XCTAssertEqual(session.phase, .problem(.notAdded(device: "iPhone", hosts: [stored, failed])))
        XCTAssertEqual(session.phase.removable, [stored])
        XCTAssertEqual(session.phase.secondDeviceWarning,
                       "Another device used the same code. If iPhone is not yours, remove it.")
        XCTAssertNil(PairingPhase.problem(.notAdded(device: "iPhone", hosts: [failed])).secondDeviceWarning)

        var removal = PairingRemoval(device: "iPhone", reports: [stored])
        removal.failed(stored, "no")
        session.removed(removal)
        XCTAssertEqual(session.phase.title, "iPhone was not removed everywhere")
        XCTAssertEqual(session.phase.removable, [stored], "to try again")
        session.removed(PairingRemoval(device: "iPhone", reports: [stored]))
        XCTAssertEqual(session.phase.title, "iPhone was removed")
        XCTAssertEqual(session.phase.removable, [])
        XCTAssertEqual(session.phase.detail, [])
    }

    func testRemoveSaysWhatItLeaves() {
        var report = PhonePairing.HostReport(name: "MacBook", isMac: true, tailnet: true, iroh: .added)
        XCTAssertEqual(PairingPhase.removed(PairingRemoval(device: "iPhone", reports: [report])).detail,
                       ["Access over Tailscale stays until your tailnet policy changes."])
        report.tailnet = false
        report.held = .ssh
        XCTAssertEqual(PairingPhase.removed(PairingRemoval(device: "iPhone", reports: [report])).detail,
                       ["It keeps the access it had before."])
    }

    func testRemoveSaysWhatStaysOnHostsItDoesNotTouchAlsoAfterARetry() throws {
        let added = PhonePairing.HostReport(name: "MacBook", isMac: true, ssh: .added)
        let tailnet = PhonePairing.HostReport(name: "devbox", tailnet: true)
        var earlier = PhonePairing.HostReport(name: "studio", ssh: .added)
        earlier.held = .ssh
        let joined = PairingPhase.joined(device: "iPhone", hosts: [added, tailnet, earlier])
        XCTAssertEqual(joined.removable, [added])
        var first = try XCTUnwrap(joined.removal)
        first.failed(added, "no")
        let retry = try XCTUnwrap(PairingPhase.removed(first).removal)
        XCTAssertEqual(retry.left, [])
        XCTAssertEqual(PairingPhase.removed(retry).detail, [
            "It keeps the access it had before.", "Access over Tailscale stays until your tailnet policy changes.",
        ])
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
        channel.emit(.connected(offer: 1))
        channel.emit(.request(request(8, device: "iPhone-2")))
        await wait("the new question") {
            if case .approval(let approval, _) = session.phase { return approval.request == 8 } else { return false }
        }
        session.allow()
        await wait("registration") { !registered.isEmpty }
        XCTAssertEqual(registered.map(\.device), ["iPhone-2"])
    }

    /// The hosts a yes adds the phone to, when the hosts change before the session hears that a
    /// phone connected with `offer`.
    private func granted(offer: UInt64?) async -> [String]? {
        registered = []
        routes.remotes = [remote("devbox")]
        let channel = FakeChannel()
        let session = session(channel)
        routes.remotes.append(remote("late"))
        session.offer("{}", routes: routes)
        await wait("both offers") { channel.offers.count == 2 }
        channel.emit(.code(ticket(), shownFor: 240))
        channel.emit(.connected(offer: offer))
        await wait("the phone") { session.phase == .connected() }
        routes.remotes.append(remote("later"))
        session.offer("{}", routes: routes)
        channel.emit(.request(request()))
        await wait("approval") { if case .approval = session.phase { return true } else { return false } }
        session.allow()
        await wait("registration") { !registered.isEmpty }
        return registered.first?.routes.remoteNames
    }

    func testAYesGrantsWhatThePhoneWasSent() async {
        let first = await granted(offer: 1), second = await granted(offer: 2), link = await granted(offer: nil)
        XCTAssertEqual(first, ["devbox"], "sent before the change")
        XCTAssertEqual(second, ["devbox", "late"])
        XCTAssertEqual(link, ["devbox", "late"], "it went by a link")
    }

    func testAWithdrawnOrUnknownOfferGrantsNothing() async {
        for offer in [1, 9, nil] as [UInt64?] {
            let channel = FakeChannel()
            let session = session(channel)
            await wait("the offer") { session.hasOffer }
            if offer != 9 { session.withdrawOffer() }
            channel.emit(.connected(offer: offer))
            channel.emit(.request(request()))
            await wait("the failure") { channel.commands.count == 1 }
            guard case .problem(.refused(let why)) = session.phase else { return XCTFail("\(session.phase)") }
            XCTAssertEqual(channel.commands, [.fail(7, why)])
        }
    }

    func testAPhoneUnderReviewKeepsWhatItWasSentWhenTheOfferIsWithdrawn() async {
        let channel = FakeChannel()
        let session = session(channel)
        let approval = await toApproval(session, channel)
        session.withdrawOffer()
        session.allow()
        await wait("registration") { !registered.isEmpty }
        XCTAssertEqual(registered, [approval].compactMap { $0 })
    }

    func testARemoteKeyIsReplacedOnlyWhenTheUserAgreed() throws {
        let line = keyLine("iPhone").line
        for agreed in [true, false] {
            let request = JSON.decode(PhonePairing.remoteSSHRequest(line: line, on: "devbox", mayReplace: agreed))
            XCTAssertEqual(request as? NSDictionary,
                           ["op": "authorize_device", "name": "devbox", "key": line, "replace": agreed])
        }
        func outcome(_ json: String?, replaces: Bool = false) -> PhonePairing.RemoteSSHAuthOutcome {
            PhonePairing.remoteSSHOutcome(json.flatMap(JSON.decode), line: line, on: "devbox", replaces: replaces)
        }
        XCTAssertEqual(outcome(#"{"error":"another key has the name","would_replace":true}"#),
                       .failed(PhonePairing.nameTaken("iPhone", on: "devbox")))
        XCTAssertEqual(outcome(#"{"device":"iPhone","replaced":false}"#), .added)
        XCTAssertEqual(outcome(#"{"device":"iPhone","warning":"later"}"#), .cleanupPending("later"))
        XCTAssertEqual(outcome(#"{"error":"no route"}"#), .failed("no route"))
        XCTAssertEqual(outcome(nil), .failed("no answer"))
        XCTAssertEqual(outcome(#"{"error":"read-only","not_writable":true,"line":"L","nixos":null}"#, replaces: true),
                       .manual("Its authorized_keys is read-only. Replace the key that has this name with it.", text: "L"))
        XCTAssertEqual(outcome(#"{"error":"read-only","not_writable":true,"line":"L","nixos":"N"}"#),
                       .manual("Its keys are managed by its NixOS configuration. Add the key there.", text: "N"))
    }

    func testAPhoneKnownUnderAnotherNameDoesNotOwnTheNameItAsksFor() {
        let request = PairingRequest(id: 7, registration: "thurm-iroh:\(phoneId) iPhone", replace: false, endpointId: phoneId)
        known.devices = [.init(name: "WorkPhone", credential: .iroh(phoneId)),
                         .init(name: "iPhone", credential: .ssh(keyLine("iPhone").key))]
        XCTAssertEqual(PhonePairing.review(request, routes: routes, known: known),
                       .nameTaken(device: "iPhone", suggested: "iPhone-2"))
        known.devices[0].name = "iPhone"
        guard case .ask = PhonePairing.review(request, routes: routes, known: known) else {
            return XCTFail("its own endpoint has the name")
        }
    }

    func testATakenNameIsSettledOnThePhone() async {
        known.devices = [.init(name: "iPhone", credential: .iroh(otherId))]
        let channel = FakeChannel()
        let session = session(channel)
        await wait("the endpoint") { channel.openCount > 0 }
        channel.emit(.connected(offer: 1))
        channel.emit(.request(request()))
        await wait("the name") { session.phase == .connected(nameTaken: "iPhone") }
        await wait("the suggestion") { !channel.commands.isEmpty }
        XCTAssertEqual(channel.commands, [.nameTaken(7, suggested: "iPhone-2")])
        channel.emit(.request(request(8, replace: true)))
        await wait("approval") { if case .approval = session.phase { return true } else { return false } }
        guard case .approval(let approval, _) = session.phase else { return }
        XCTAssertEqual(approval.replaces, [.mac])
    }

    func testAnUnreadableRequestFailsOnBothSides() async {
        let channel = FakeChannel()
        let session = session(channel)
        await wait("the endpoint") { channel.openCount > 0 }
        channel.emit(.connected(offer: 1))
        channel.emit(.request(PairingRequest(id: 7, registration: "ssh-rsa AAAA me", replace: false, endpointId: phoneId)))
        await wait("the failure") { channel.commands.count == 1 }
        guard case .problem(.refused(let why)) = session.phase else { return XCTFail("\(session.phase)") }
        XCTAssertEqual(channel.commands, [.fail(7, why)])
    }

    func testWithoutAnEndpointTheOldCodeShows() async {
        let session = PairingSession(open: { _, _ in nil })
        session.start(relayURL: nil, host: .init(known: { _, _ in .init() }, register: { _, _, _ in }))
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
        channel.emit(.connected(offer: 1))
        await drainMain()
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

    private func approval(_ request: PairingRequest, file: StaticString = #filePath, line: UInt = #line) -> PairingApproval? {
        guard case .ask(let approval) = review(request) else {
            XCTFail("\(review(request))", file: file, line: line)
            return nil
        }
        return approval
    }

    func testTheSamePhoneAgainIsNoConflictAndKeepsWhatItHad() {
        routes.remotes = [remote("devbox")]
        let key = keyLine("iPhone")
        known.devices = [
            .init(name: "iPhone", credential: .ssh(key.key)),
            .init(name: "iPhone", credential: .sync(key.sec1)),
            .init(name: "Old name", credential: .iroh(phoneId)),
            .init(place: .remote("devbox"), name: "iPhone", credential: .ssh(key.key)),
            .init(name: "iPad", credential: .iroh(otherId)),
        ]
        let approval = approval(request(key: key.line))
        XCTAssertEqual(approval?.warnings, [])
        XCTAssertEqual(approval?.held, [.mac: [.ssh, .sync, .iroh], .remote("devbox"): .ssh])
    }

    func testPairedDevicesReadsKeys() {
        let key = keyLine("iPhone").key
        let read = PhonePairing.RemoteKey(json: ["device": "iPhone", "key": key])
        XCTAssertEqual(read?.device, "iPhone")
        XCTAssertEqual(read?.key, key)
        XCTAssertNil(PhonePairing.RemoteKey(json: "iPad"))
    }

    func testAnotherPhoneWithTheNameIsAConflictWhereverItIs() {
        routes.remotes = [remote("devbox")]
        let taken = PhonePairing.RequestReview.nameTaken(device: "iPhone", suggested: "iPhone-2")
        let elsewhere: [PhonePairing.KnownDevice] = [
            .init(name: "iPhone", credential: .ssh(keyLine("iPhone").key)),
            .init(name: "iPhone", credential: .sync(keyLine("iPhone").sec1)),
            .init(name: "iPhone", credential: .iroh(otherId)),
            .init(place: .remote("devbox"), name: "iPhone", credential: .iroh(otherId)),
            .init(place: .remote("devbox"), name: "iPhone", credential: .ssh(keyLine("iPhone").key)),
        ]
        for device in elsewhere {
            known.devices = [device]
            XCTAssertEqual(review(request()), taken, "\(device)")
            XCTAssertEqual(approval(request(replace: true))?.replaces, [device.place])
        }
        // A host left out of the code is not touched, so its names do not matter.
        known.devices = [.init(place: .remote("devbox"), name: "iPhone", credential: .iroh(otherId))]
        routes.remotes[0].included = false
        XCTAssertNotNil(approval(request()))
    }

    func testReplacingOnARemoteNamedLikeThisMacLeavesThisMacAlone() {
        routes.remotes = [remote("MacBook")]
        known.devices = [.init(place: .remote("MacBook"), name: "iPhone", credential: .iroh(otherId))]
        let approval = approval(request(replace: true))
        XCTAssertEqual(approval?.replaces, [.remote("MacBook")])
        XCTAssertEqual(approval?.mayReplace(.mac), false)
        XCTAssertEqual(approval?.mayReplace(.remote("MacBook")), true)
        XCTAssertEqual(approval?.warnings, ["This replaces the other iPhone on MacBook."])
        known.devices = [.init(name: "iPhone", credential: .iroh(otherId))]
        XCTAssertEqual(self.approval(request(replace: true))?.warnings, ["This replaces the other iPhone on this Mac."])
    }

    func testAnOldSSHKeyIsAConflictForAPhoneThatSendsOnlyIroh() {
        known.devices = [.init(name: "iPhone", credential: .ssh(keyLine("iPhone").key))]
        let irohOnly = PairingRequest(id: 7, registration: "thurm-iroh:\(phoneId) iPhone", replace: true, endpointId: phoneId)
        let approval = approval(irohOnly)
        XCTAssertEqual(approval?.replaces, [.mac])
        XCTAssertEqual(approval?.routes.writes(irohOnly.registration), [.mac: .iroh],
                       "no key is written over the old one, so it has to be revoked")
    }

    func testAnUnreadDeviceListIsNotAnEmptyOne() {
        routes.remotes = [remote("devbox")]
        known.unread = [.remote("devbox"): .ssh, .remote("other"): .ssh, .mac: .sync]
        let first = approval(request())
        XCTAssertEqual(first?.unread, [.remote("devbox")], "only where something is written")
        XCTAssertEqual(first?.mayReplace(.remote("devbox")), false)
        XCTAssertEqual(first?.warnings, [])
        XCTAssertEqual(first?.detail.last,
                       "devbox did not list its devices yet. If another iPhone is there, this one is not added.")
        let replacing = approval(request(replace: true))
        XCTAssertEqual(replacing?.mayReplace(.remote("devbox")), true)
        XCTAssertEqual(replacing?.mayReplace(.mac), false)
        XCTAssertEqual(replacing?.warnings, ["Any other device named iPhone on devbox is replaced."])
        routes.remotes = []
        known.unread = [.mac: .iroh]
        XCTAssertEqual(approval(request())?.detail.last,
                       "This Mac did not list its devices yet. If another iPhone is there, this one is not added.")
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
        replacesKey: Bool = false,
        sync: PhonePairing.CleanupResult = .success,
        remoteSSH: @escaping (PhonePairing.RemoteHost) -> PhonePairing.RemoteSSHAuthOutcome = { _ in .added },
        trace: @escaping (String) -> Void = { _ in }
    ) -> [PhonePairing.HostReport]? {
        var result: [PhonePairing.HostReport]?
        PhonePairing.submitDeviceRegistration(
            text: request().registration, macName: "MacBook", localHasSSH: true, localHasTailnet: false,
            localHasIroh: true, remotes: remotes, shouldTrustSync: true,
            prepare: { host, done in
                trace("namesake \(host?.name ?? "mac")")
                done(namesake(host).map { .failure(RemoteCallError($0)) } ?? .success(.init(held: host == nil ? .iroh : [], replacesKey: replacesKey)))
            },
            addLocalSSH: { _, _, done in trace("ssh mac"); done(local) },
            trustLocalSync: { _, _, done in trace("sync"); done(sync) },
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
        XCTAssertEqual(reports?.map(\.added), [[.ssh, .sync], [.ssh, .iroh], []], "the Mac already had its Iroh peer")
    }

    func testAReadOnlyKeyFileLeavesOneStepAndIrohStillWorks() {
        let reports = submit(remotes: [], local: .manual("read-only", text: "the line"))
        XCTAssertEqual(reports?.map(\.state), [.added])
        XCTAssertEqual(reports?.first?.manualText, "the line")
        XCTAssertEqual(reports?.first?.message, "SSH: read-only")
        let both = submit(remotes: [], local: .manual("read-only", text: "the line"), sync: .failure("no answer"))
        XCTAssertEqual(both?.first?.message, "SSH: read-only\nHost sync is off: no answer")
    }

    func testAReadOnlyFileWithAnotherPhonesKeyLeavesThatPhoneWhole() {
        var steps: [String] = []
        let reports = submit(remotes: [remote("devbox")], local: .manual("read-only", text: "the line"), replacesKey: true,
                             remoteSSH: { _ in .manual("read-only", text: "the line") }, trace: { steps.append($0) })
        XCTAssertEqual(steps, ["namesake mac", "ssh mac", "namesake devbox", "ssh devbox"], "no second phone under the name")
        XCTAssertEqual(reports?.map(\.state), [.manual, .manual])
        XCTAssertEqual(reports?.map(\.manualText), ["the line", "the line"])
        XCTAssertEqual(reports?.map(\.canRemove), [false, false])
    }

    func testAKeyThatWasWrittenCanBeRemovedWhenItsCleanupFailed() {
        var steps: [String] = []
        let reports = submit(remotes: [remote("devbox")], local: .cleanupPending("no answer"), trace: { steps.append($0) })
        XCTAssertEqual(steps, ["namesake mac", "ssh mac"], "the cleanup would undo the rest")
        XCTAssertEqual(reports?.first?.added, .ssh)
        XCTAssertEqual(reports?.map(\.canRemove), [true, false])
        XCTAssertEqual(reports?.first?.needsAnotherTry, true, "a pasted key stays, to finish the cleanup")
        XCTAssertEqual(submit(remotes: [])?.first?.needsAnotherTry, false)
    }

    private func settle(
        _ request: PairingRequest, now: PhonePairing.KnownDevices, letGo: @escaping () -> String? = { nil }
    ) async -> Result<PhonePairing.SettledName, RemoteCallError>? {
        guard let approval = approval(request) else { return nil }
        return await PhonePairing.settleName(for: approval, at: .mac, hostName: "this Mac", read: { now }, letGo: { letGo() })
    }

    func testAllowLooksAgainForAnotherPhoneWithTheName() async {
        let other = PhonePairing.KnownDevices(devices: [.init(name: "iPhone", credential: .iroh(otherId))])
        let taken = RemoteCallError(PhonePairing.nameTaken("iPhone", on: "this Mac"))
        var removals = 0
        for replace in [false, true] {
            let late = await settle(request(replace: replace), now: other) { removals += 1; return nil }
            XCTAssertEqual(late, .failure(taken), "it came after the question")
        }
        XCTAssertEqual(removals, 0)
        let unread = await settle(request(), now: .init(unread: [.mac: .iroh]))
        XCTAssertEqual(unread, .failure(RemoteCallError("The devices paired with this Mac could not be read.")))
        let gone = await settle(request(), now: .init())
        XCTAssertEqual(gone, .success(.init()))

        known = other
        let agreed = await settle(request(replace: true), now: other) { removals += 1; return nil }
        XCTAssertEqual(agreed, .success(.init()))
        XCTAssertEqual(removals, 1)
        let kept = await settle(request(replace: true), now: other) { "still there" }
        XCTAssertEqual(kept, .failure(RemoteCallError("still there")))
    }

    func testAFailedReadOfTheSyncDevicesIsNotAnswerEnough() async {
        routes.trustSync = true
        var writers = PhonePairing.SyncWriters()
        func reread() async -> Result<PhonePairing.SettledName, RemoteCallError>? {
            var now = PhonePairing.KnownDevices()
            writers.add(to: &now)
            return await settle(request(), now: now)
        }
        let iPad = PhonePairing.TrustedSyncWriter(name: "iPad", pubkey: keyLine("iPad").sec1)
        writers.take(.success([iPad]))
        let fresh = await reread()
        XCTAssertEqual(fresh, .success(.init()))
        writers.take(.failure(RemoteCallError("no answer")))
        XCTAssertEqual(writers.list, [iPad], "still shown")
        let failed = await reread()
        XCTAssertEqual(failed, .failure(RemoteCallError("The devices paired with this Mac could not be read.")))
    }

    func testAPhoneWithAKeyIsRevokedOnlyOnceItsKeyIsReplaced() async {
        known.devices = [.init(name: "iPhone", credential: .ssh(keyLine("iPhone").key)),
                         .init(name: "iPhone", credential: .iroh(otherId))]
        let withKey = await settle(request(replace: true), now: known) { XCTFail("too early"); return nil }
        XCTAssertEqual(withKey, .success(.init(replacesKey: true)))
        // No key of this phone is written, so nothing else would revoke the old one.
        var removals = 0
        let irohOnly = PairingRequest(id: 7, registration: "thurm-iroh:\(phoneId) iPhone", replace: true, endpointId: phoneId)
        let without = await settle(irohOnly, now: known) { removals += 1; return nil }
        XCTAssertEqual(without, .success(.init()))
        XCTAssertEqual(removals, 1)
    }

    func testTheOtherPhonesRemovalSettlesBeforeAHostIsDone() {
        var tailnet = remote("devbox")
        tailnet.setTailnet("wss://devbox.tail1234.ts.net/v1/connect")
        var answer: ((Result<PhonePairing.SettledName, RemoteCallError>) -> Void)?
        var result: [PhonePairing.HostReport]?
        PhonePairing.submitDeviceRegistration(
            text: request().registration, localHasSSH: false, localHasTailnet: false, localHasIroh: false,
            remotes: [tailnet], shouldTrustSync: false, prepare: { _, done in answer = { done($0) } },
            addLocalSSH: { _, _, _ in XCTFail("no Mac") }, trustLocalSync: { _, _, _ in XCTFail("no sync") },
            authorizeLocalIroh: { _, _, _ in XCTFail("no Mac") },
            authorizeRemoteSSH: { _, _, _ in XCTFail("the other phone is still there") },
            authorizeRemoteIroh: { _, _, _, _ in XCTFail("the other phone is still there") },
            completion: { result = $0 })
        XCTAssertNil(result, "served over the tailnet, but not settled")
        answer?(.failure(RemoteCallError("still there")))
        XCTAssertEqual(result?.first?.state, .added)
        XCTAssertEqual(result?.first?.message, "SSH: still there")
    }

    func testAnotherKeyIsOnlyReplacedWhenTheUserAgreed() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let file = dir.appendingPathComponent("authorized_keys")
        let store = PhonePairing.PendingPushRevokesStore(file: dir.appendingPathComponent("pending.json"))
        let old = keyLine("iPhone"), new = keyLine("iPhone")
        _ = try PhonePairing.add(key: old.key, device: "iPhone", to: file)
        func add(replace: Bool) -> PhonePairing.LocalKeyAddResult? {
            var result: PhonePairing.LocalKeyAddResult?
            PhonePairing.addWithPushCleanup(key: new.key, device: "iPhone", replace: replace, to: file, pendingStore: store,
                                            daemonReady: { nil }, revokePhone: { _, done in done(.success) },
                                            completion: { result = $0 })
            return result
        }
        XCTAssertEqual(add(replace: false), .failed(PhonePairing.nameTaken("iPhone", on: "this Mac")))
        XCTAssertEqual(PhonePairing.devices(in: file).map(\.line), ["\(PhonePairing.keyOptions) \(old.line)"])
        XCTAssertFalse(try store.contains("iPhone"))
        XCTAssertEqual(add(replace: true), .added(replaced: true))
        XCTAssertEqual(PhonePairing.devices(in: file).map(\.line), ["\(PhonePairing.keyOptions) \(new.line)"])
    }

    func testAPastedKeyDoesOnlyWhatItsButtonSays() {
        let all = PhonePairing.Routes(macName: "MacBook", hasSSH: false, hasTailnet: true, hasIroh: false,
                                      remotes: [remote("devbox")], trustSync: true)
        let line = keyLine("iPhone").line
        XCTAssertEqual(PhonePairing.PasteAction.addSSHKey.routes(all).writes(line), [.mac: .ssh])
        XCTAssertEqual(PhonePairing.PasteAction.syncHosts.routes(all).writes(line), [.mac: .sync])
        var noWayIn = all
        noWayIn.hasTailnet = false
        XCTAssertEqual(PhonePairing.PasteAction.syncHosts.routes(noWayIn).writes(line), [.mac: .sync],
                       "the list of hosts needs no way in to this Mac")
        let ready = PhonePairing.RegistrationReadiness(isReady: true)
        XCTAssertTrue(PhonePairing.PasteAction.addSSHKey.accepts(line, readiness: ready))
        XCTAssertFalse(PhonePairing.PasteAction.addSSHKey.accepts("thurm-iroh:\(phoneId) iPhone", readiness: ready))
        XCTAssertTrue(PhonePairing.PasteAction.addDevice.accepts("thurm-iroh:\(phoneId) iPhone", readiness: ready))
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
        guard case .manual(let step, let line)? = add() else { return XCTFail("no line to add") }
        XCTAssertTrue(step.contains("Add this line"), step)
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: managed.path)
        try Data((line + "\n").utf8).write(to: managed)
        try FileManager.default.setAttributes([.posixPermissions: 0o444], ofItemAtPath: managed.path)
        XCTAssertEqual(add(), .added(replaced: false))

        // Another key under the name: nothing changed, so no cleanup may be left to run later.
        let other = keyLine("iPhone")
        PhonePairing.addWithPushCleanup(key: other.key, device: "iPhone", to: link, pendingStore: store,
                                        daemonReady: { nil }, revokePhone: { _, _ in XCTFail("nothing was replaced") },
                                        completion: {
            guard case .manual(let step, _) = $0 else { return XCTFail("\($0)") }
            XCTAssertTrue(step.contains("Replace iPhone's line with this one"), step)
        })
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
        XCTAssertEqual(PairingReach.evaluate(hasTailnet: false, hasIroh: false, hasSSH: true, remoteLogin: false,
                                             cliReady: true, customAddress: true, loading: false), .unconfirmed)
        XCTAssertEqual(PairingReach.evaluate(hasTailnet: true, hasIroh: false, hasSSH: true, remoteLogin: true,
                                             cliReady: true, awaitingRelay: true, loading: false), .checking)
    }

    func testWithoutDiscoveryIrohIsOfferedOnlyWithItsRelay() {
        var status = IrohStatusModel(enabled: true, running: true, endpointId: phoneId)
        XCTAssertNotNil(status.pairingRoute(discovery: true))
        XCTAssertNil(status.pairingRoute(discovery: false))
        status.relayUrl = "https://relay.example.com/"
        XCTAssertEqual(status.pairingRoute(discovery: false)?.relayUrl, "https://relay.example.com/")
    }

    func testTheSheetOffersIrohAgainWhenItsRelayAppearsOrMoves() async {
        var relay: String?
        let iroh = IrohService(isConnected: { _ in true }, connectionEpoch: { _ in 1 }, sendRequest: { _, _, _, done in
            done(["IrohStatus": ["enabled": true, "running": true, "endpoint_id": self.phoneId, "relay_url": relay ?? NSNull()] as [String: Any]])
        }, loadClientEndpointId: { .failure(RemoteCallError("none")) })
        iroh.refreshStatus()
        let channel = FakeChannel()
        let session = PairingSession(open: channel.opener())
        session.start(relayURL: nil, host: .init(known: { _, _ in .init() }, register: { _, _, _ in }))
        let loader = PairPhoneLoader(
            loadLocalData: { .init(devices: [], hostKeys: ["SHA256:k"], localizedName: "MacBook") },
            loadDefaultHostName: { "macbook.example.com" }, loadRemoteHosts: { [] })
        let view = NSHostingView(rootView: PairPhoneSheet(
            remotes: RemoteHosts(), loader: loader, runAppearanceTasks: false, irohDiscovery: false, session: session, iroh: iroh))
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: view.fittingSize), styleMask: .titled,
                              backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = view
        defer { window.contentView = nil }
        try? await Task.sleep(for: .milliseconds(300))
        XCTAssertEqual(channel.offers, [], "a phone could not find the endpoint")

        func offered(_ url: String) -> UInt64? {
            guard case .offer(let id, let payload)? = channel.offers.last,
                  payload.replacingOccurrences(of: "\\/", with: "/").contains(url) else { return nil }
            return id
        }
        relay = "https://one.example.com/"
        iroh.pollStatus()
        await wait("the relay") { offered("one.example.com") != nil }
        let first = offered("one.example.com")
        relay = "https://two.example.com/"
        iroh.pollStatus()
        await wait("the move") { offered("two.example.com") != nil }
        let second = offered("two.example.com")
        XCTAssertNotEqual(second, first)

        await wait("the endpoint to take it") { session.hasOffer }
        relay = nil
        iroh.pollStatus()
        await wait("the withdrawal") { !session.hasOffer }
        relay = "https://two.example.com/"
        iroh.pollStatus()
        await wait("the return") { session.hasOffer }
        XCTAssertNotEqual(offered("two.example.com"), second, "a new offer, not the withdrawn one")
    }

    /// A remote host that can be switched off, and counts what it is asked.
    private final class FakeRemote: @unchecked Sendable {
        private let lock = NSLock()
        private var isUp = false
        private var asked: [String: Int] = [:]
        private let status: String

        init(status: String) { self.status = status }

        func start() { lock.withLock { isUp = true } }
        func count(_ op: String) -> Int { lock.withLock { asked[op] ?? 0 } }

        func call(_ request: String) -> String? {
            guard let op = jsonString((JSON.decode(request) as? [String: Any])?["op"]) else { return nil }
            return lock.withLock {
                asked[op, default: 0] += 1
                if op == "paired_devices" { return "[]" }
                return isUp ? status : #"{"error":"connection refused"}"#
            }
        }
    }

    func testARemoteThatComesBackWhileTheCodeShowsIsOfferedWithIroh() async {
        let devbox = FakeRemote(status: JSON.encode([
            "daemon_id": "d1", "remote_socket": "/run/thurm.sock",
            "status": ["enabled": true, "running": true, "endpoint_id": otherId] as [String: Any],
        ]))
        let id = phoneId
        let iroh = IrohService(isConnected: { _ in true }, connectionEpoch: { _ in 1 }, sendRequest: { _, _, _, done in
            done(["IrohStatus": ["enabled": true, "running": true, "endpoint_id": id] as [String: Any]])
        }, loadClientEndpointId: { .failure(RemoteCallError("none")) })
        iroh.refreshStatus()
        let channel = FakeChannel()
        let session = PairingSession(open: channel.opener())
        session.start(relayURL: nil, host: .init(known: { _, _ in .init() }, register: { _, _, _ in }))
        let host = PhonePairing.RemoteHost(name: "devbox", address: "devbox.example", user: "me", hostKeys: ["SHA256:k"])
        let loader = PairPhoneLoader(
            loadLocalData: { .init(devices: [], hostKeys: ["SHA256:k"], localizedName: "MacBook") },
            loadDefaultHostName: { "macbook.example.com" }, loadRemoteHosts: { [host] },
            remoteCall: { devbox.call($0) })
        let view = NSHostingView(rootView: PairPhoneSheet(
            remotes: RemoteHosts(), loader: loader, runAppearanceTasks: false, remoteRetry: .milliseconds(100),
            session: session, iroh: iroh))
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: view.fittingSize), styleMask: .titled,
                              backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = view
        defer { window.contentView = nil }

        await wait("another try") { devbox.count("remote_iroh_status") >= 3 }
        await wait("the offer") { session.hasOffer }
        guard case .offer(let first, let payload)? = channel.offers.last else { return XCTFail("no offer") }
        XCTAssertTrue(payload.contains("devbox"))
        XCTAssertFalse(payload.contains(otherId))

        channel.emit(.connected(offer: first))
        await wait("the phone") { session.phase == .connected() }
        try? await Task.sleep(for: .milliseconds(150))
        let asked = devbox.count("remote_iroh_status")
        try? await Task.sleep(for: .milliseconds(400))
        XCTAssertEqual(devbox.count("remote_iroh_status"), asked, "not while a phone is under review")

        devbox.start()
        channel.emit(.code(ticket(), shownFor: 240))
        await wait("the route") {
            if case .offer(let id, let payload)? = channel.offers.last { return id > first && payload.contains(otherId) }
            return false
        }
        let answered = devbox.count("remote_iroh_status")
        try? await Task.sleep(for: .milliseconds(400))
        XCTAssertEqual(devbox.count("remote_iroh_status"), answered, "it answered")
        XCTAssertEqual(devbox.count("paired_devices"), 1, "that read did not fail")
    }

    private func show(_ sheet: PairPhoneSheet) -> NSWindow {
        let view = NSHostingView(rootView: sheet)
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: view.fittingSize), styleMask: .titled,
                              backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = view
        return window
    }

    private func irohService(on: Bool) -> IrohService {
        let id = phoneId
        let iroh = IrohService(isConnected: { _ in true }, connectionEpoch: { _ in 1 }, sendRequest: { _, _, _, done in
            done(["IrohStatus": ["enabled": on, "running": on, "endpoint_id": id] as [String: Any]])
        }, loadClientEndpointId: { .failure(RemoteCallError("none")) })
        iroh.refreshStatus()
        return iroh
    }

    /// Values from any thread.
    private final class Box<T: Sendable>: @unchecked Sendable {
        private let lock = NSLock()
        private var stored: T
        init(_ value: T) { stored = value }
        var value: T { lock.withLock { stored } }
        func change(_ body: (inout T) -> Void) { lock.withLock { body(&stored) } }
    }

    func testTheCodeAppearsOnceRemoteLoginIsOn() async {
        let channel = FakeChannel()
        let session = PairingSession(open: channel.opener())
        session.start(relayURL: nil, host: .init(known: { _, _ in .init() }, register: { _, _, _ in }))
        let isOn = Box(false), asked = Box(0)
        let loader = PairPhoneLoader(
            loadLocalData: { .init(devices: [], hostKeys: ["SHA256:k"], localizedName: "MacBook") },
            loadDefaultHostName: { "macbook.example.com" },
            answers: { port in
                XCTAssertEqual(port, 22)
                asked.change { $0 += 1 }
                return isOn.value
            })
        let window = show(PairPhoneSheet(
            remotes: RemoteHosts(), loader: loader, runAppearanceTasks: false, remoteLoginRetry: .milliseconds(50),
            session: session, iroh: irohService(on: false)))
        defer { window.contentView = nil }
        await wait("a second look") { asked.value >= 2 }
        XCTAssertEqual(channel.offers, [])
        isOn.change { $0 = true }
        await wait("the offer") { session.hasOffer }
        try? await Task.sleep(for: .milliseconds(100))
        let settled = asked.value
        try? await Task.sleep(for: .milliseconds(200))
        XCTAssertEqual(asked.value, settled, "no more looking")
    }

    func testThePortCheckKnowsAnOpenPortFromAClosedOne() async throws {
        let listener = try NWListener(using: .tcp)
        listener.newConnectionHandler = { $0.cancel() }
        listener.start(queue: .global())
        await wait("a port") { (listener.port?.rawValue ?? 0) != 0 }
        let port = try XCTUnwrap(listener.port?.rawValue)
        let open = await PairPhoneLoader.live.answers(port)
        XCTAssertTrue(open)
        let stopped = Box(false)
        listener.stateUpdateHandler = { if case .cancelled = $0 { stopped.change { $0 = true } } }
        listener.cancel()
        await wait("the port to close") { stopped.value }
        let closed = await PairPhoneLoader.live.answers(port)
        XCTAssertFalse(closed)
    }

    func testTheShortCodeIsDrawnOnlyOnceTheEndpointHasThePayload() async throws {
        let channel = FakeChannel()
        channel.hold { if case .offer = $0 { return true } else { return false } }
        let session = PairingSession(open: channel.opener())
        session.start(relayURL: nil, host: .init(known: { _, _ in .init() }, register: { _, _, _ in }))
        let drawn = Box<[String]>([])
        let loader = PairPhoneLoader(
            loadLocalData: { .init(devices: [], hostKeys: ["SHA256:k"], localizedName: "MacBook") },
            loadDefaultHostName: { "macbook.example.com" },
            renderQR: { key in
                drawn.change { $0.append(key.payload) }
                return PhonePairing.qrCGImage(key.payload, remotes: key.remoteCount)
            })
        let window = show(PairPhoneSheet(
            remotes: RemoteHosts(), loader: loader, runAppearanceTasks: false, session: session, iroh: irohService(on: true)))
        defer { window.contentView = nil }
        await wait("the offer") { !channel.offers.isEmpty }
        let ticket = ticket()
        channel.emit(.code(ticket, shownFor: 240))
        await wait("the code") { session.phase.ticket != nil }
        try? await Task.sleep(for: .milliseconds(200))
        XCTAssertEqual(drawn.value, [])
        channel.release()
        await wait("the image") { !drawn.value.isEmpty }
        XCTAssertEqual(drawn.value, [try XCTUnwrap(ticket.shortCode(name: "MacBook"))])
    }

    func testAnUnencodableTicketFallsBackToTheFullCode() async throws {
        let channel = FakeChannel()
        let session = PairingSession(open: channel.opener())
        session.start(relayURL: nil, host: .init(known: { _, _ in .init() }, register: { _, _, _ in }))
        let drawn = Box<[String]>([])
        let loader = PairPhoneLoader(
            loadLocalData: { .init(devices: [], hostKeys: ["SHA256:k"], localizedName: "MacBook") },
            loadDefaultHostName: { "macbook.example.com" },
            renderQR: { key in
                drawn.change { $0.append(key.payload) }
                return PhonePairing.qrCGImage(key.payload, remotes: key.remoteCount)
            })
        let window = show(PairPhoneSheet(
            remotes: RemoteHosts(), loader: loader, runAppearanceTasks: false, session: session, iroh: irohService(on: true)))
        defer { window.contentView = nil }
        await wait("the offer") { !channel.offers.isEmpty }
        let bad = try XCTUnwrap(PairingTicket(json: ["id": "not-an-id", "secret": "bad"]))
        channel.emit(.code(bad, shownFor: 240))
        await wait("the fallback image") { !drawn.value.isEmpty }
        let payload = try decode(XCTUnwrap(drawn.value.first))
        XCTAssertEqual(payload["v"] as? Int, 1)
        XCTAssertEqual(payload["name"] as? String, "MacBook")
        XCTAssertEqual(payload["host"] as? String, "macbook.example.com")
        XCTAssertNil(payload["pair"])
    }

    func testPollingFollowsTheRelayAndKeepsAFailureOnDisplay() {
        var answers: [@MainActor @Sendable (Any?) -> Void] = []
        let iroh = IrohService(isConnected: { _ in true }, connectionEpoch: { _ in 1 },
                               sendRequest: { _, _, _, done in answers.append(done) },
                               loadClientEndpointId: { .failure(RemoteCallError("none")) })
        func answer(relay: String) {
            answers.last?(["IrohStatus": ["enabled": true, "running": true, "endpoint_id": phoneId, "relay_url": relay]])
        }
        iroh.refreshStatus()
        iroh.pollStatus()
        XCTAssertEqual(answers.count, 1, "a slow answer is not given up for a newer question")
        answer(relay: "https://one.example.com/")
        iroh.failure = "Could not revoke iPhone."
        iroh.pollStatus()
        answer(relay: "https://two.example.com/")
        XCTAssertEqual(iroh.status?.relayUrl, "https://two.example.com/")
        XCTAssertEqual(iroh.failure, "Could not revoke iPhone.")
        iroh.pollStatus()
        answers.last?(["error": "timed out"])
        XCTAssertEqual(iroh.statusError, "timed out")
        XCTAssertEqual(iroh.failure, "Could not revoke iPhone.", "a failed poll says nothing about it")
        iroh.pollStatus()
        answer(relay: "https://two.example.com/")
        XCTAssertNil(iroh.statusError)
        XCTAssertEqual(iroh.failure, "Could not revoke iPhone.")
        iroh.refreshStatus()
        answer(relay: "https://two.example.com/")
        XCTAssertNil(iroh.failure)
    }

    func testACodeNeedsOneWayInAnywhere() {
        XCTAssertTrue(PairingReach.unconfirmed.allowsCode(canPair: true, loading: false, remotes: false))
        XCTAssertFalse(PairingReach.unreachable.allowsCode(canPair: true, loading: false, remotes: false))
        XCTAssertTrue(PairingReach.unreachable.allowsCode(canPair: false, loading: false, remotes: true))
        XCTAssertFalse(PairingReach.unreachable.allowsCode(canPair: false, loading: true, remotes: true))
        XCTAssertFalse(PairingReach.checking.allowsCode(canPair: true, loading: false, remotes: true))
    }

    func testWithNoWayToThisMacARemoteHostLeadsThePayload() {
        func payload(hostKeys: [String]) -> [String: Any] {
            PhonePairing.payloadObject(name: "MacBook", host: "mac.local", port: 22, user: "me", hostKeys: hostKeys,
                                       relay: "https://push.example", code: nil, remotes: [remote("devbox"), remote("studio")],
                                       syncKey: "k", daemonID: "mac-id")
        }
        let remotesOnly = payload(hostKeys: [])
        XCTAssertEqual(remotesOnly["name"] as? String, "devbox")
        XCTAssertEqual(remotesOnly["host"] as? String, "devbox.example")
        XCTAssertEqual((remotesOnly["remotes"] as? [[String: Any]])?.map { $0["name"] as? String }, ["studio"])
        XCTAssertNil(remotesOnly["sync_key"], "that one is this Mac's")
        XCTAssertNil(remotesOnly["daemon_id"])
        XCTAssertEqual(remotesOnly["relay"] as? String, "https://push.example")
        XCTAssertEqual(payload(hostKeys: ["SHA256:k"])["name"] as? String, "MacBook")
    }
}
