import CThurm
import Foundation

/// `pair` in a pairing code: how the phone reaches this sheet's own endpoint, and the one-time
/// secret that proves it saw the code.
struct PairingTicket: Equatable, Sendable, CustomStringConvertible {
    var id: String
    var relay: String?
    var secret: String

    var json: [String: Any] {
        var d: [String: Any] = ["id": id, "secret": secret]
        if let relay { d["relay"] = relay }
        return d
    }

    var description: String { "PairingTicket(\(id.prefix(8)))" }

    /// Encodes the compact pairing link through the Rust core (`thurm_pair_short_code`).
    func shortCode(name: String) -> String? {
        guard let data = try? JSONSerialization.data(withJSONObject: json, options: [.sortedKeys]),
              let pairJSON = String(data: data, encoding: .utf8)
        else { return nil }
        var err: UnsafeMutablePointer<CChar>?
        let raw = thurm_pair_short_code(name, pairJSON, &err)
        defer { thurm_string_free(err) }
        guard let raw else { return nil }
        defer { thurm_string_free(raw) }
        return String(cString: raw)
    }

    init?(json: Any?) {
        guard let d = json as? [String: Any], let id = jsonString(d["id"]), !id.isEmpty,
              let secret = jsonString(d["secret"]), !secret.isEmpty
        else { return nil }
        self.id = id
        self.secret = secret
        relay = jsonString(d["relay"])
    }
}

/// What the pairing endpoint reports (`thurm_pair_host_start` in `thurm.h`).
enum PairingEvent: Equatable, Sendable {
    enum End: String, Sendable { case offline, refused, twoDevices = "two_devices", broken }

    /// `relayRefused`: the user's relay did not let the endpoint in, so this code uses n0's.
    case code(PairingTicket, shownFor: TimeInterval, relayRefused: Bool = false)
    /// The code shown stopped working before its time. Another one or `ended` follows.
    case withdrawn
    /// A phone presented the code. `offer` is the id of the payload it was sent.
    case connected(offer: UInt64?)
    case request(PairingRequest)
    /// It left before approval. `connected` (it is back) or a new code follows.
    case disconnected
    /// Another device presented the code after a phone was approved with it.
    case secondDevice
    case ended(End)

    init?(json text: String) {
        guard let d = JSON.decode(text) as? [String: Any] else { return nil }
        switch jsonString(d["event"]) {
        case "code":
            guard let ticket = PairingTicket(json: d["pair"]) else { return nil }
            self = .code(ticket, shownFor: TimeInterval(jsonInt(d["shown_for"]) ?? 240),
                         relayRefused: jsonBool(d["relay_refused"]) ?? false)
        case "withdrawn": self = .withdrawn
        case "connected": self = .connected(offer: (d["offer"] as? NSNumber)?.uint64Value)
        case "request":
            guard let id = (d["request"] as? NSNumber)?.uint64Value,
                  let registration = jsonString(d["registration"]),
                  let endpointId = jsonString(d["endpoint_id"])
            else { return nil }
            self = .request(PairingRequest(id: id, registration: registration,
                                           replace: jsonBool(d["replace"]) ?? false, endpointId: endpointId))
        case "disconnected": self = .disconnected
        case "second_device": self = .secondDevice
        case "ended": self = .ended(jsonString(d["reason"]).flatMap(End.init(rawValue:)) ?? .broken)
        default: return nil
        }
    }
}

/// A phone asking to be added.
struct PairingRequest: Equatable, Sendable {
    var id: UInt64
    var registration: String
    /// The user chose, on the phone, to replace the device with its name.
    var replace: Bool
    /// The connection proved this Iroh id.
    var endpointId: String
}

enum PairingCommand: Equatable, Sendable {
    case newCode
    /// The payload (a JSON object) that the phone gets when it connects.
    case offer(UInt64, String)
    case ask(UInt64)
    case nameTaken(UInt64, suggested: String)
    case approve(UInt64)
    case decline(UInt64)
    case progress(UInt64, PhonePairing.HostReport)
    case done(UInt64, [PhonePairing.HostReport])
    case fail(UInt64, String)

    var json: String {
        func host(_ report: PhonePairing.HostReport) -> [String: Any] {
            var d: [String: Any] = ["host": report.name, "state": report.state.rawValue]
            if let message = report.message { d["message"] = message }
            return d
        }
        switch self {
        case .newCode: return JSON.encode(["cmd": "new_code"])
        case .offer(let id, let payload): return #"{"cmd":"offer","id":\#(id),"payload":\#(payload)}"#
        case .ask(let id): return JSON.encode(["cmd": "ask", "request": id])
        case .nameTaken(let id, let suggested):
            return JSON.encode(["cmd": "name_taken", "request": id, "suggested": suggested])
        case .approve(let id): return JSON.encode(["cmd": "approve", "request": id])
        case .decline(let id): return JSON.encode(["cmd": "decline", "request": id])
        case .progress(let id, let report):
            return JSON.encode(host(report).merging(["cmd": "progress", "request": id]) { $1 })
        case .done(let id, let reports):
            return JSON.encode(["cmd": "done", "request": id, "hosts": reports.map(host)])
        case .fail(let id, let message):
            return JSON.encode(["cmd": "fail", "request": id, "message": message])
        }
    }
}

/// The endpoint behind a pairing code. Both calls can block: never on the main thread.
protocol PairingChannel: Sendable {
    /// False when the request it names is void.
    func send(_ command: PairingCommand) -> Bool
    /// What was sent still reaches the phone. No event arrives after this returns.
    func stop()
}

typealias PairingChannelOpener = @Sendable (
    _ relayURL: String?, _ onEvent: @escaping @Sendable (PairingEvent) -> Void
) -> PairingChannel?

/// `thurm_pair_host_*`.
final class FFIPairingChannel: PairingChannel, @unchecked Sendable {
    // `host` never changes; `PairingSession` makes every call on its one queue, `stop` last.
    private let host: OpaquePointer
    private let handler: Unmanaged<Handler>

    private final class Handler: Sendable {
        let onEvent: @Sendable (PairingEvent) -> Void
        init(_ onEvent: @escaping @Sendable (PairingEvent) -> Void) { self.onEvent = onEvent }
    }

    init?(relayURL: String?, onEvent: @escaping @Sendable (PairingEvent) -> Void) {
        let handler = Unmanaged.passRetained(Handler(onEvent))
        var config: [String: Any] = [:]
        if let relayURL { config["relay_url"] = relayURL }
        var err: UnsafeMutablePointer<CChar>?
        let host = thurm_pair_host_start(JSON.encode(config), { ctx, json in
            guard let ctx, let json, let event = PairingEvent(json: String(cString: json)) else { return }
            Unmanaged<Handler>.fromOpaque(ctx).takeUnretainedValue().onEvent(event)
        }, handler.toOpaque(), &err)
        if let err {
            tlog("pairing did not start: \(String(cString: err))")
            thurm_string_free(err)
        }
        guard let host else {
            handler.release()
            return nil
        }
        self.host = host
        self.handler = handler
    }

    func send(_ command: PairingCommand) -> Bool {
        thurm_pair_host_command(host, command.json)
    }

    func stop() {
        thurm_pair_host_stop(host)
        handler.release()
    }
}

/// The question the user answers, and exactly what a yes does.
struct PairingApproval: Equatable, Sendable {
    var request: UInt64
    var device: String
    var registration: String
    var routes: PhonePairing.Routes
    /// The user chose, on the phone, to replace the device with its name.
    var replace = false
    /// Where another device with this name is replaced.
    var replaces: Set<PhonePairing.Place> = []
    /// Where the paired devices could not be read, so another one may have the name.
    var unread: Set<PhonePairing.Place> = []
    /// What the phone could already use.
    var held: [PhonePairing.Place: PhonePairing.Access] = [:]

    /// Whether the user agreed to replace a device there.
    func mayReplace(_ place: PhonePairing.Place) -> Bool {
        replaces.contains(place) || (replace && unread.contains(place))
    }
}

/// How taking a phone off again went.
struct PairingRemoval: Equatable, Sendable {
    var device: String
    var failures: [String] = []
    /// The hosts to try again.
    var left: [PhonePairing.HostReport] = []
    /// It reaches a host over the tailnet, whatever is removed here.
    var keepsTailnet = false
    /// It was paired before, and that stays.
    var keepsEarlier = false

    /// `reports`: all hosts of the pairing, also those with nothing to remove.
    init(device: String, reports: [PhonePairing.HostReport] = []) {
        self.device = device
        keepsTailnet = reports.contains(where: \.tailnet)
        keepsEarlier = reports.contains { !$0.held.isEmpty }
    }

    mutating func failed(_ report: PhonePairing.HostReport, _ why: String) {
        failures.append(why)
        left.append(report)
    }
}

/// What the pairing sheet shows.
enum PairingPhase: Equatable, Sendable {
    enum Notice: Equatable, Sendable { case phoneLeft }

    enum Problem: Equatable, Sendable {
        case twoDevices
        case broken
        case declined(device: String)
        /// The phone's request could not be used.
        case refused(String)
        case notAdded(device: String, hosts: [PhonePairing.HostReport])
    }

    case preparing(Notice? = nil)
    case ready(PairingTicket, until: Date, shownFor: TimeInterval, notice: Notice? = nil)
    /// No relay answered: the code carries no `pair`, and the phone's key is pasted.
    case offline
    case connected(nameTaken: String? = nil)
    /// The phone dropped off: it is back in a moment, or a new code follows. Looks like `connected`.
    case reconnecting
    case approval(PairingApproval, deciding: Bool = false)
    case adding(device: String, hosts: [PhonePairing.HostReport])
    case joined(device: String, hosts: [PhonePairing.HostReport])
    /// The user took the phone off again right after pairing.
    case removed(PairingRemoval)
    case problem(Problem)

    /// The phase after `event`. A phone's request changes nothing until it was reviewed.
    func after(_ event: PairingEvent, now: Date = Date()) -> PairingPhase {
        // Once the user allowed the phone, or there is nothing left to wait for, the endpoint has no say.
        switch self {
        case .offline, .adding, .joined, .removed, .problem: return self
        case .preparing, .ready, .connected, .reconnecting, .approval: break
        }
        switch event {
        case .code(let ticket, let shownFor, _):
            var notice: Notice?
            switch self {
            case .preparing(let n), .ready(_, _, _, let n): notice = n
            case .reconnecting: notice = .phoneLeft
            default: break
            }
            return .ready(ticket, until: now.addingTimeInterval(shownFor), shownFor: shownFor, notice: notice)
        case .withdrawn:
            if case .ready(_, _, _, let notice) = self { return .preparing(notice) }
            return self
        case .connected: return .connected()
        case .request, .secondDevice: return self
        case .disconnected: return .reconnecting
        case .ended(.offline), .ended(.refused): return .offline
        case .ended(.twoDevices): return .problem(.twoDevices)
        case .ended(.broken): return .problem(.broken)
        }
    }

    /// The phase after the hosts are settled.
    static func finished(device: String, hosts: [PhonePairing.HostReport]) -> PairingPhase {
        hosts.contains { $0.state == .added || $0.state == .manual }
            ? .joined(device: device, hosts: hosts)
            : .problem(.notAdded(device: device, hosts: hosts))
    }

    /// The phone that was added, or partly.
    var device: String? {
        switch self {
        case .joined(let device, _), .problem(.notAdded(let device, _)): return device
        case .removed(let removal): return removal.device
        default: return nil
        }
    }

    /// The hosts where Remove has something to take away. A pairing that worked nowhere may still
    /// have stored a key.
    var removable: [PhonePairing.HostReport] {
        switch self {
        case .joined(_, let hosts), .problem(.notAdded(_, let hosts)): return hosts.filter(\.canRemove)
        case .removed(let removal): return removal.left
        default: return []
        }
    }

    /// A removal to fill in: what the phone keeps is known, how it went is not.
    var removal: PairingRemoval? {
        switch self {
        case .joined(let device, let hosts), .problem(.notAdded(let device, let hosts)):
            return PairingRemoval(device: device, reports: hosts)
        case .removed(var removal):
            removal.failures = []
            removal.left = []
            return removal
        default: return nil
        }
    }

    /// `pair` for the code on screen.
    var ticket: PairingTicket? {
        if case .ready(let ticket, _, _, _) = self { return ticket }
        return nil
    }

    var showsCode: Bool {
        switch self {
        case .preparing, .ready, .offline: return true
        default: return false
        }
    }
}

/// Runs one pairing code: follows its endpoint, asks the sheet about the phone, and writes nothing
/// before the endpoint confirmed the user's Allow.
@MainActor
final class PairingSession: ObservableObject {
    /// What the sheet does for the session.
    struct Host {
        /// Devices the user already paired with the hosts of these routes.
        var known: @MainActor (_ registration: String, PhonePairing.Routes) async -> PhonePairing.KnownDevices
        var register: @MainActor (
            PairingApproval,
            _ onHost: @escaping @MainActor (PhonePairing.HostReport) -> Void,
            _ completion: @escaping @MainActor ([PhonePairing.HostReport]) -> Void
        ) -> Void
    }

    @Published private(set) var phase: PairingPhase
    /// Another device used the code of the phone the user allowed, so it may be the wrong one.
    @Published private(set) var secondDevice: Bool
    /// The endpoint has the payload that the short code leaves out.
    @Published private(set) var hasOffer = false
    /// The payload is too long for the endpoint; only a link can carry it.
    @Published private(set) var offerRefused = false
    /// The user's relay does not let pairing in, so it goes through n0's.
    @Published private(set) var relayRefused: Bool
    /// The Iroh id of the phone just allowed, which that relay may not know either.
    @Published private(set) var phoneToList: String?
    private var offered: Offer?
    private var lastOffer: UInt64 = 0
    /// The routes in every payload a phone may have been sent, by offer id. Not the withdrawn ones.
    private var offers: [UInt64: PhonePairing.Routes] = [:]
    /// How long a phone that dropped off may take to be back, or its new code to come.
    private let patience: Duration
    private let open: PairingChannelOpener
    private let queue = DispatchQueue(label: "thurm.pairing", qos: .userInitiated)
    private let channel = ChannelBox()
    private var host: Host?
    private var relayURL: String?
    /// The routes in the payload the phone was sent: what it confirmed, and what a yes grants.
    private var routes: PhonePairing.Routes?
    private var request: UInt64?
    /// Events of an endpoint that was replaced are ignored.
    private var generation = 0
    private var closed = false

    private struct Offer {
        var id: UInt64
        var payload: String
        var routes: PhonePairing.Routes
    }

    /// Set and read on `queue` only.
    private final class ChannelBox: @unchecked Sendable { var channel: PairingChannel? }

    init(phase: PairingPhase = .preparing(), secondDevice: Bool = false, hasOffer: Bool = false,
         relayRefused: Bool = false, phoneToList: String? = nil, patience: Duration = .seconds(3),
         open: @escaping PairingChannelOpener = { FFIPairingChannel(relayURL: $0, onEvent: $1) }) {
        self.phase = phase
        self.secondDevice = secondDevice
        self.hasOffer = hasOffer
        self.relayRefused = relayRefused
        self.phoneToList = phoneToList
        self.patience = patience
        self.open = open
    }

    deinit {
        let box = channel
        queue.async { box.channel?.stop(); box.channel = nil }
    }

    func start(relayURL: String?, host: Host) {
        guard self.host == nil else { return }
        self.host = host
        self.relayURL = relayURL
        openChannel()
    }

    private func openChannel() {
        generation += 1
        hasOffer = false
        offerRefused = false
        let gen = generation
        let onEvent: @Sendable (PairingEvent) -> Void = { [weak self] event in
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    guard let self, self.generation == gen else { return }
                    self.handle(event)
                }
            }
        }
        let (box, open, relayURL) = (channel, open, relayURL)
        queue.async {
            box.channel?.stop()
            box.channel = open(relayURL, onEvent)
            // Without an endpoint the phone's key can still be pasted.
            if box.channel == nil { onEvent(.ended(.offline)) }
        }
        sendOffer()
    }

    /// Sets what a phone learns about the hosts when it connects, and the routes that stands for.
    func offer(_ payload: String, routes: PhonePairing.Routes) {
        guard payload != offered?.payload || routes != offered?.routes, !closed else { return }
        lastOffer += 1
        let offer = Offer(id: lastOffer, payload: payload, routes: routes)
        offers[offer.id] = routes
        offered = offer
        sendOffer()
    }

    /// `pair` for a link. An endpoint that refused the payload would send the phone an older one.
    var linkTicket: PairingTicket? { offerRefused ? nil : phase.ticket }

    /// No route is left. The endpoint still has the payload, so a phone that gets it from now on is
    /// refused; one that connected before keeps the routes it was sent.
    func withdrawOffer() {
        offered = nil
        offers = [:]
        hasOffer = false
        offerRefused = false
    }

    private func sendOffer() {
        guard let offered, host != nil else { return }
        send(.offer(offered.id, offered.payload)) { [weak self] ok in
            guard let self, self.offered?.id == offered.id else { return }
            self.hasOffer = ok
            self.offerRefused = !ok
        }
    }

    private func send(_ command: PairingCommand, then: (@MainActor @Sendable (Bool) -> Void)? = nil) {
        let box = channel
        queue.async {
            let ok = box.channel?.send(command) ?? false
            guard let then else { return }
            DispatchQueue.main.async { MainActor.assumeIsolated { then(ok) } }
        }
    }

    private func handle(_ event: PairingEvent) {
        guard !closed else { return }
        switch event {
        case .code(_, _, let refused): relayRefused = refused
        case .ended(let end): relayRefused = end == .refused
        default: break
        }
        phase = phase.after(event)
        switch event {
        case .connected(let offer):
            request = nil
            // Without an offer it went by a link, which carries the payload itself.
            if let offer { routes = offers[offer] } else { routes = offered?.routes }
        case .request(let request): review(request)
        case .code, .withdrawn, .disconnected, .ended: request = nil
        case .secondDevice: secondDevice = true
        }
    }

    private func review(_ asked: PairingRequest) {
        guard case .connected = phase else { return }
        phase = .connected()
        request = asked.id
        guard let host else { return }
        guard let routes else {
            request = nil
            let why = "The phone has no way to reach this Mac or its hosts right now. Try again with a new code."
            phase = .problem(.refused(why))
            return send(.fail(asked.id, why))
        }
        Task {
            let known = await host.known(asked.registration, routes)
            guard request == asked.id, !closed else { return }
            switch PhonePairing.review(asked, routes: routes, known: known) {
            case .ask(let approval):
                send(.ask(asked.id)) { [self] ok in
                    guard request == asked.id, !closed else { return }
                    if ok { phase = .approval(approval) } else { awaitReturn() }
                }
            case .nameTaken(let device, let suggested):
                request = nil
                phase = .connected(nameTaken: device)
                send(.nameTaken(asked.id, suggested: suggested))
            case .refuse(let why):
                request = nil
                phase = .problem(.refused(why))
                send(.fail(asked.id, why))
            }
        }
    }

    func allow() {
        guard case .approval(let approval, deciding: false) = phase, let host else { return }
        phase = .approval(approval, deciding: true)
        // Holds on to the session: a phone the user allowed is added even when the sheet closes.
        send(.approve(approval.request)) { [self] approved in
            guard approved else {
                if closed { return stopChannel() }
                if case .approval(approval, _) = phase { awaitReturn() }
                return
            }
            request = nil
            phase = .adding(device: approval.device, hosts: [])
            host.register(approval, { [self] report in
                guard case .adding(let device, var hosts) = self.phase else { return }
                if let i = hosts.firstIndex(where: { $0.id == report.id }) {
                    guard hosts[i] != report else { return }
                    hosts[i] = report
                } else {
                    hosts.append(report)
                }
                self.phase = .adding(device: device, hosts: hosts)
                self.send(.progress(approval.request, report))
            }, { [self] hosts in
                if self.relayRefused, hosts.contains(where: { $0.isMac && $0.iroh?.isAdded == true }) {
                    self.phoneToList = PhonePairing.parseDeviceRegistration(approval.registration)?.irohEndpointId
                }
                self.phase = .finished(device: approval.device, hosts: hosts)
                self.send(.done(approval.request, hosts))
                if self.closed { self.stopChannel() }
            })
        }
    }

    /// The request was void: the endpoint says next whether the phone is back. If it says nothing,
    /// a new code gets the user out of here.
    private func awaitReturn() {
        phase = .reconnecting
        Task {
            try? await Task.sleep(for: patience)
            if phase == .reconnecting && !closed { restart(.phoneLeft) }
        }
    }

    func decline() {
        guard case .approval(let approval, deciding: false) = phase else { return }
        request = nil
        phase = .problem(.declined(device: approval.device))
        send(.decline(approval.request))
    }

    func removed(_ removal: PairingRemoval) {
        guard phase.device == removal.device else { return }
        phase = .removed(removal)
    }

    /// New Code and Try Again.
    func restart(_ notice: PairingPhase.Notice? = nil) {
        let reopen = phase == .offline || phase == .problem(.broken)
        request = nil
        secondDevice = false
        phoneToList = nil
        relayRefused = false
        phase = .preparing(notice)
        if reopen { openChannel() } else { send(.newCode) }
    }

    /// The sheet went away. A phone the user allowed is still added, and hears how that went.
    func close() {
        guard !closed else { return }
        closed = true
        switch phase {
        case .approval(_, deciding: true), .adding: break
        default: stopChannel()
        }
    }

    private func stopChannel() {
        let box = channel
        queue.async {
            box.channel?.stop()
            box.channel = nil
        }
    }
}
