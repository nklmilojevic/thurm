import AppKit
import ImageIO
import Network
import QuartzCore
import CThurm

// Remote workspaces (specs/remote-workspaces.md): `thurmd` on other machines, reached through
// a supervised `ssh -L` tunnel per `[[remote]]` host, or a relay over the tailnet for a host
// with `tailnet` (Rust: crates/thurm-remote). Each host
// connects as its own client; its panes live in remote workspaces next to local ones. While a
// host is unreachable its tabs keep their last frame under a "reconnecting" overlay.

/// A host's tunnel state, as `thurm_remotes_start` reports it.
struct RemoteStatus: Sendable {
    var name: String
    var host: String
    /// connecting, connected, reconnecting, needs_attention, not_installed, upgrade_needed,
    /// disabled, stopped.
    var phase: String
    var message: String?
    var socket: String
    var retryAt: Date?
    var remoteBuild: String?
    var upgradeAvailable: Bool
    var os: String?
    var arch: String?
    var linger: String?
    /// "ssh", "tailnet", or "wireguard".
    var transport: String
    /// For a tailnet host once connected: "node" (Thurm's own Tailscale) or "system".
    var via: String?

    init(
        name: String,
        host: String,
        phase: String,
        message: String? = nil,
        socket: String = "",
        retryAt: Date? = nil,
        remoteBuild: String? = nil,
        upgradeAvailable: Bool = false,
        os: String? = nil,
        arch: String? = nil,
        linger: String? = nil,
        transport: String = "ssh",
        via: String? = nil
    ) {
        self.name = name
        self.host = host
        self.phase = phase
        self.message = message
        self.socket = socket
        self.retryAt = retryAt
        self.remoteBuild = remoteBuild
        self.upgradeAvailable = upgradeAvailable
        self.os = os
        self.arch = arch
        self.linger = linger
        self.transport = transport
        self.via = via
    }

    init?(json: Any?) {
        guard let d = json as? [String: Any], let name = jsonString(d["name"]) else { return nil }
        self.name = name
        host = jsonString(d["host"]) ?? name
        phase = jsonString(d["phase"]) ?? "connecting"
        message = jsonString(d["message"])
        socket = jsonString(d["socket"]) ?? ""
        retryAt = jsonDouble(d["retry_at"]).map { Date(timeIntervalSince1970: $0) }
        remoteBuild = jsonString(d["remote_build"])
        upgradeAvailable = jsonBool(d["upgrade_available"]) ?? false
        os = jsonString(d["os"])
        arch = jsonString(d["arch"])
        linger = jsonString(d["linger"])
        transport = jsonString(d["transport"]) ?? "ssh"
        via = jsonString(d["via"])
    }

    /// How the host is reached, for its details.
    var transportLabel: String {
        if transport == "direct" { return "Direct SSH / Mosh" }
        if transport == "wireguard" { return "WireGuard" }
        guard transport == "tailnet" else { return "SSH" }
        switch via {
        case "node": return "Tailscale, through Thurm's own node"
        case "system": return "Tailscale, through this Mac's Tailscale app"
        default: return "Tailscale"
        }
    }

    var label: String {
        switch phase {
        case "needs_attention": return "needs attention"
        case "not_installed": return "not installed"
        case "upgrade_needed": return "upgrade needed"
        default: return phase
        }
    }
}

/// What a cmd-click on a link does, as `policy::link` answers.
enum LinkAction: Equatable, Sendable {
    case open
    /// Through a forward of `port` from the pane's host.
    case forward(port: Int?)
    case reveal(path: String?)
    case ask
    case copyPath(path: String?)
    case ignore

    init(json: Any?) {
        let d = json as? [String: Any]
        switch jsonString(d?["action"]) {
        case "open": self = .open
        case "forward": self = .forward(port: jsonInt(d?["port"]))
        case "reveal": self = .reveal(path: jsonString(d?["path"]))
        case "ask": self = .ask
        case "copy_path": self = .copyPath(path: jsonString(d?["path"]))
        default: self = .ignore
        }
    }
}

/// A handoff (`thurm handoff`), as the registry keeps it.
struct HandoffInfo: Sendable {
    var id: String
    var host: String
    /// The local repository.
    var repo: String
    var branch: String
    var worktree: String
    var pane: UInt64?
    var fetched: String?
    var fetchError: String?
    var pendingCleanup: Bool

    init?(json: Any?) {
        guard let d = json as? [String: Any], let id = jsonString(d["id"]),
              let host = jsonString(d["host"]), let repo = jsonString(d["repo"]) else { return nil }
        self.id = id
        self.host = host
        self.repo = repo
        branch = jsonString(d["branch"]) ?? ""
        worktree = jsonString(d["worktree"]) ?? ""
        pane = jsonUInt64(d["pane"])
        fetched = jsonString(d["fetched"])
        fetchError = jsonString(d["fetch_error"])
        pendingCleanup = jsonBool(d["pending_cleanup"]) ?? false
    }
}

private let remoteStatusCallback: thurm_remote_status_cb = { _, json in
    guard let json else { return }
    let text = String(cString: json)
    DispatchQueue.main.async {
        MainActor.assumeIsolated { Remotes.shared.statusChanged(JSON.decode(text)) }
    }
}

/// Detects sleep gaps by comparing `ContinuousClock` (which advances while the machine sleeps)
/// against `SuspendingClock` (which pauses during sleep), immune to wall-clock NTP jumps and
/// active CPU load delays.
struct SleepGapDetector: Sendable {
    let threshold: Duration
    let cooldown: Duration
    private var lastContinuous: ContinuousClock.Instant
    private var lastSuspending: SuspendingClock.Instant
    private var lastTrigger: ContinuousClock.Instant?

    init(
        threshold: Duration = .seconds(3),
        cooldown: Duration = .seconds(2),
        continuousNow: ContinuousClock.Instant = .now,
        suspendingNow: SuspendingClock.Instant = .now
    ) {
        self.threshold = threshold
        self.cooldown = cooldown
        self.lastContinuous = continuousNow
        self.lastSuspending = suspendingNow
    }

    mutating func check(
        continuousNow: ContinuousClock.Instant = .now,
        suspendingNow: SuspendingClock.Instant = .now
    ) -> Duration? {
        let continuousDelta = continuousNow - lastContinuous
        let suspendingDelta = suspendingNow - lastSuspending
        lastContinuous = continuousNow
        lastSuspending = suspendingNow

        let sleepDelta = continuousDelta - suspendingDelta
        guard sleepDelta >= threshold else { return nil }
        if let lastTrigger, (continuousNow - lastTrigger) < cooldown {
            return nil
        }
        lastTrigger = continuousNow
        return sleepDelta
    }
}

/// Every remote host's state in the app. Main thread only.
@MainActor
final class Remotes {
    static let shared = Remotes()

    /// The hosts whose clipboard question is on screen: one at a time each.
    private var asking = AskGate()

    private(set) var statuses: [HostId: RemoteStatus] = [:]
    /// Agent presets of each connected host (its own config decides what runs there).
    var presets: [HostId: [AgentPreset]] = [:]
    /// Panes closed while their host was offline, by number with the pid of their process
    /// (0 when unknown): closed there once it is back, while that number still runs that
    /// process (a daemon that lost its session numbers new panes from 1 again). Kept across
    /// launches, or a pane closed before quitting would come back as an unknown tab.
    var pendingCloses: [HostId: [UInt64: UInt32]] = Remotes.loadPendingCloses() {
        didSet {
            let plist = pendingCloses.filter { !$0.value.isEmpty }.mapValues { closes in
                Dictionary(uniqueKeysWithValues: closes.map { (String($0.key), NSNumber(value: $0.value)) })
            }
            UserDefaults.standard.set(plist, forKey: Remotes.pendingClosesKey)
        }
    }
    private static let pendingClosesKey = "PendingRemotePaneCloses"

    private static func loadPendingCloses() -> [HostId: [UInt64: UInt32]] {
        let saved = UserDefaults.standard.dictionary(forKey: pendingClosesKey) as? [String: [String: NSNumber]] ?? [:]
        return saved.mapValues { closes in
            Dictionary(uniqueKeysWithValues: closes.compactMap { k, v in UInt64(k).map { ($0, v.uint32Value) } })
        }
    }

    /// Prunes stale keys from `pendingCloses[host]` (keys present in `snapshot` that are not in
    /// `matchedIds`), preserving any keys added outside `snapshot` and clearing the host entry if empty.
    func prunePendingCloses(for host: HostId, snapshot: [UInt64: UInt32], keeping matchedIds: Set<UInt64>) {
        guard var current = pendingCloses[host] else { return }
        for key in snapshot.keys where !matchedIds.contains(key) {
            current.removeValue(forKey: key)
        }
        pendingCloses[host] = current.isEmpty ? nil : current
    }

    /// Updates `pendingCloses[host]` for one `ClosePane` reply without clobbering concurrent closes
    /// or other in-flight entries.
    func applyPendingCloseResult(
        for host: HostId,
        pane paneId: UInt64,
        expectedPid: UInt32,
        resolvedPid: UInt32?,
        succeeded: Bool
    ) {
        guard var current = pendingCloses[host], let storedPid = current[paneId] else { return }
        guard storedPid == expectedPid else { return }
        if succeeded {
            current.removeValue(forKey: paneId)
            pendingCloses[host] = current.isEmpty ? nil : current
        } else {
            let nextPid = resolvedPid ?? expectedPid
            if nextPid != storedPid {
                current[paneId] = nextPid
                pendingCloses[host] = current
            }
        }
    }
    private(set) var handoffs: [String: HandoffInfo] = [:]
    /// Every open forward (`forwardsChanged`).
    var forwards: [ForwardInfo] = []
    /// The last fetch of a handoff failed (shown on its tab until the next one succeeds).
    var handoffErrors: [String: String] = [:]

    private var countdown: Timer?
    /// Latest structured attention error per direct host (e.g. `passphrase_required`,
    /// `host_key_changed`, `unsafe_agent_socket`) so retry storms halt and UI offers recovery.
    private(set) var directAttentionErrors: [HostId: DirectHostConnectError] = [:]
    /// Pending backoff retry tokens exposed for unit verification.
    private(set) var connectRetries: [HostId: Int] = [:]
    /// Failed connects in a row through a tunnel that is up, and the hosts waiting to retry.
    private var connectFailures: [HostId: Int] = [:]
    private var nextRetryToken = 0
    private var pathMonitor: NWPathMonitor?
    private var sawInitialPath = false
    private var started = false
    private var wakeObserver: NSObjectProtocol?
    private var activeObserver: NSObjectProtocol?
    private var sleepCheckTimer: Timer?
    private var sleepGapDetector = SleepGapDetector()

    private init() {}

    func attentionError(for host: HostId) -> DirectHostConnectError? {
        directAttentionErrors[host]
    }

    func start() {
        guard !started else { return }
        started = true
        sleepGapDetector = SleepGapDetector()
        reloadHandoffs()
        Core.shared.refreshDirectHostsFromConfig()
        thurm_remotes_start(remoteStatusCallback, nil)
        // After sleep or on another network, a tunnel may look alive and be dead: check now
        // rather than after ssh's keepalive gives up.
        wakeObserver = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didWakeNotification,
            object: nil,
            queue: .main
        ) { _ in
            MainActor.assumeIsolated { Remotes.shared.checkSleepGap(reason: "wake", force: true) }
        }
        activeObserver = NotificationCenter.default.addObserver(
            forName: NSApplication.didBecomeActiveNotification,
            object: nil,
            queue: .main
        ) { _ in
            MainActor.assumeIsolated { Remotes.shared.checkSleepGap(reason: "active") }
        }
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { _ in
            DispatchQueue.main.async {
                MainActor.assumeIsolated { Remotes.shared.handlePathUpdate() }
            }
        }
        monitor.start(queue: DispatchQueue.global(qos: .utility))
        pathMonitor = monitor
        syncSleepCheckTimer()
    }

    private func handlePathUpdate() {
        if !sawInitialPath {
            sawInitialPath = true
            return
        }
        thurm_remote_kick(nil, true)
        Core.shared.wakeDirectHosts()
        checkSleepGap(reason: "path")
    }

    private func checkSleepGap(reason: String, force: Bool = false) {
        let gap = sleepGapDetector.check()
        guard force || gap != nil else { return }
        if let gap {
            tlog("sleep gap detected (\(reason)): \(gap)")
        }
        thurm_remote_kick(nil, true)
        Core.shared.wakeDirectHosts()
        for host in Core.shared.connectedRemotes {
            let epoch = Core.shared.connectionEpoch(for: host)
            let start = CACurrentMediaTime()
            Core.shared.requestAsync(object: "Ping", host: host, timeout: 4) { resp in
                let elapsedMs = max(0, (CACurrentMediaTime() - start) * 1000)
                let ok = resp != nil && (resp as? [String: Any])?["error"] == nil
                DiagnosticsCollector.shared.recordRPC(
                    host: host, method: "Ping", durationMs: elapsedMs,
                    isError: !ok,
                    summary: ok ? "sleep-check ok" : "sleep-check failed"
                )
                guard Core.shared.isConnected(host),
                      Core.shared.connectionEpoch(for: host) == epoch
                else { return }
                DiagnosticsCollector.shared.recordNetworkSample(
                    host: host, state: ok ? .connected : .reconnecting,
                    rttMs: ok ? elapsedMs : nil, isError: !ok
                )
                if resp == nil {
                    Remotes.shared.connectionLost(host)
                }
            }
        }
    }

    private func syncSleepCheckTimer() {
        let needed = started && !statuses.isEmpty
        if needed, sleepCheckTimer == nil {
            let timer = Timer.scheduledTimer(withTimeInterval: 5, repeats: true) { _ in
                MainActor.assumeIsolated { Remotes.shared.checkSleepGap(reason: "timer") }
            }
            timer.tolerance = 2
            sleepCheckTimer = timer
        } else if !needed, let timer = sleepCheckTimer {
            timer.invalidate()
            sleepCheckTimer = nil
        }
    }

    func stop() {
        started = false
        if let obs = wakeObserver {
            NSWorkspace.shared.notificationCenter.removeObserver(obs)
            wakeObserver = nil
        }
        if let obs = activeObserver {
            NotificationCenter.default.removeObserver(obs)
            activeObserver = nil
        }
        sleepCheckTimer?.invalidate()
        sleepCheckTimer = nil
        pathMonitor?.cancel()
        pathMonitor = nil
        countdown?.invalidate()
        countdown = nil
        thurm_remotes_stop()
    }

    func configChanged() {
        guard started else { return }
        Core.shared.refreshDirectHostsFromConfig()
        thurm_remotes_sync()
        let names = Set(SessionManager.shared.config.remoteNames)
        for host in statuses.keys where !names.contains(host) {
            statuses.removeValue(forKey: host)
            // A host added again under this name starts afresh (its pending retry does nothing).
            connectRetries[host] = nil
            connectFailures[host] = nil
            directAttentionErrors.removeValue(forKey: host)
            Core.shared.setDirectHost(host, isDirect: false)
            SessionManager.shared.resetRemoteLayoutState(for: host)
            Core.shared.disconnect(host)
            HandoffCoordinator.shared.refreshFromSession()
            Core.shared.clearRetained(host: host)
        }
        syncCountdown()
        syncSleepCheckTimer()
        RemoteHosts.shared.reload()
        Notices.shared.refresh()
    }

    func phaseLabel(_ host: HostId) -> String {
        if Core.shared.isConnected(host) { return "connected" }
        return statuses[host]?.label ?? "connecting"
    }

    // MARK: Tunnel state

    fileprivate func statusChanged(_ json: Any?) {
        if let d = json as? [String: Any], let list = d["forwards"] as? [Any] {
            forwardsChanged(list, change: d["change"] as? [String: Any])
            return
        }
        guard let s = RemoteStatus(json: json) else { return }
        let before = statuses[s.name]
        statuses[s.name] = s
        let host = s.name
        Core.shared.setDirectHost(host, isDirect: s.transport == "direct")
        let transport: TransportKind
        switch s.transport {
        case "tailnet": transport = .tailnet
        case "ssh": transport = .ssh
        case "direct": transport = .direct
        default: transport = .unknown
        }
        let healthState: ConnectionHealthState = s.phase == "connected"
            ? .connected
            : ((s.phase == "connecting" || s.phase == "reconnecting") ? .reconnecting : .disconnected)
        if before?.phase != s.phase {
            let phaseErr = ["needs_attention", "upgrade_needed", "not_installed"].contains(s.phase)
            DiagnosticsCollector.shared.recordEvent(
                direction: .event, host: host, kind: "RemoteStatus",
                isError: phaseErr, summary: "phase=\(s.phase) transport=\(s.transport)"
            )
            DiagnosticsCollector.shared.recordNetworkSample(host: host, transport: transport, state: healthState)
        }
        if s.transport == "direct" {
            switch s.phase {
            case "connected":
                directAttentionErrors.removeValue(forKey: host)
                if !Core.shared.isConnected(host), !Core.shared.isConnecting(host), connectRetries[host] == nil {
                    connectDirectHost(host)
                }
            case "connecting":
                if Core.shared.isConnected(host) {
                    connectionLost(host)
                }
            case "needs_attention":
                connectRetries[host] = nil
                connectFailures[host] = nil
                if directAttentionErrors[host] == nil, !Core.shared.isConnecting(host), let msg = s.message {
                    directAttentionErrors[host] = DirectHostConnectError(
                        kind: .authFailed,
                        message: msg,
                        fingerprint: nil,
                        url: nil
                    )
                }
                if Core.shared.isConnected(host) {
                    connectionLost(host)
                }
            case "disabled", "stopped":
                connectRetries[host] = nil
                directAttentionErrors.removeValue(forKey: host)
                if Core.shared.isConnected(host) {
                    connectionLost(host)
                } else if Core.shared.isConnecting(host) {
                    Core.shared.disconnect(host)
                    HandoffCoordinator.shared.refreshFromSession()
                }
            default:
                if Core.shared.isConnected(host) {
                    connectionLost(host)
                }
            }
        } else if s.phase == "connected" {
            if !Core.shared.isConnected(host), connectRetries[host] == nil {
                let targetSocket = s.socket
                let connectStart = CACurrentMediaTime()
                Core.shared.connectRemoteAsync(host, socket: targetSocket) { err in
                    let elapsedMs = max(0, (CACurrentMediaTime() - connectStart) * 1000)
                    DiagnosticsCollector.shared.recordRPC(
                        host: host, method: "ConnectRemote", durationMs: elapsedMs,
                        isError: err != nil, summary: err == nil ? "connected" : "failed"
                    )
                    let remotes = Remotes.shared
                    guard remotes.statuses[host]?.phase == "connected",
                          remotes.statuses[host]?.socket == targetSocket,
                          remotes.connectRetries[host] == nil
                    else { return }
                    if let err {
                        remotes.connectFailed(host, err)
                    } else {
                        DiagnosticsCollector.shared.recordNetworkSample(
                            host: host, transport: transport, state: .connected, rttMs: elapsedMs
                        )
                        SessionManager.shared.remoteConnected(host)
                        remotes.updateOverlays(host)
                        remotes.syncCountdown()
                        RemoteHosts.shared.reload()
                        SessionManager.shared.refreshSidebars()
                        Notices.shared.refresh()
                    }
                }
            }
        } else {
            // A tunnel set up again (or a daemon upgraded meanwhile) is tried straight away. The
            // failure count stays until a connect succeeds: the retry's own kick takes the tunnel
            // down and up, which must not start the backoff over.
            connectRetries[host] = nil
            if Core.shared.isConnected(host) {
                connectionLost(host)
            } else if Core.shared.isConnecting(host) {
                Core.shared.disconnect(host)
                HandoffCoordinator.shared.refreshFromSession()
            }
        }
        if before?.phase != s.phase, ["needs_attention", "upgrade_needed", "not_installed"].contains(s.phase) {
            tlog("\(host): \(s.label): \(s.message ?? "")")
        }
        updateOverlays(host)
        syncCountdown()
        syncSleepCheckTimer()
        RemoteHosts.shared.reload()
        SessionManager.shared.refreshSidebars()
        Notices.shared.refresh()
    }

    func connectDirectHost(_ host: HostId, passphrase: String? = nil) {
        if passphrase != nil {
            connectRetries[host] = nil
            connectFailures[host] = nil
            directAttentionErrors.removeValue(forKey: host)
        }
        let connectStart = CACurrentMediaTime()
        Core.shared.connectDirectAsync(host, passphrase: passphrase) { err in
            let elapsedMs = max(0, (CACurrentMediaTime() - connectStart) * 1000)
            DiagnosticsCollector.shared.recordRPC(
                host: host, method: "ConnectDirect", durationMs: elapsedMs,
                isError: err != nil, summary: err == nil ? "connected" : (err?.kind.rawValue ?? "failed")
            )
            let remotes = Remotes.shared
            let phase = remotes.statuses[host]?.phase
            guard phase != "disabled", phase != "stopped", remotes.connectRetries[host] == nil else {
                if err == nil {
                    Core.shared.disconnect(host)
                }
                return
            }
            if let err {
                remotes.connectDirectFailed(host, err)
            } else {
                remotes.directAttentionErrors.removeValue(forKey: host)
                remotes.connectFailures[host] = nil
                remotes.connectRetries[host] = nil
                if var st = remotes.statuses[host] {
                    st.phase = "connected"
                    st.message = nil
                    remotes.statuses[host] = st
                }
                DiagnosticsCollector.shared.recordNetworkSample(
                    host: host, transport: .direct, state: .connected, rttMs: elapsedMs
                )
                SessionManager.shared.remoteConnected(host)
                remotes.updateOverlays(host)
                remotes.syncCountdown()
                RemoteHosts.shared.reload()
                SessionManager.shared.refreshSidebars()
                Notices.shared.refresh()
            }
        }
    }

    func markConnected(_ host: HostId) {
        connectFailures[host] = nil
        directAttentionErrors.removeValue(forKey: host)
    }

    func clearRetryState(_ host: HostId) {
        connectRetries[host] = nil
        connectFailures[host] = nil
        directAttentionErrors.removeValue(forKey: host)
    }

    /// `host`'s connection dropped (the daemon went away or the tunnel did).
    func connectionLost(_ host: HostId) {
        DiagnosticsCollector.shared.recordEvent(
            direction: .event, host: host, kind: "Disconnected",
            isError: true, summary: "connection lost"
        )
        DiagnosticsCollector.shared.recordNetworkSample(
            host: host, state: .reconnecting, incrementReconnect: true
        )
        let isDirect = Core.shared.isDirectHost(host)
        SessionManager.shared.clipboardSpool.cancel(host: host)
        PendingPermissionStore.shared.evictHost(host)
        SessionManager.shared.resetRemoteLayoutState(for: host)
        Core.shared.disconnect(host)
        HandoffCoordinator.shared.refreshFromSession()
        SessionManager.shared.remotePortsUnknown(host)
        updateOverlays(host)
        syncCountdown()
        SessionManager.shared.refreshSidebars()
        if isDirect {
            // Never clear NeedsAttention automatically after a drop; transient drops kick with restart = false.
            if statuses[host]?.phase != "needs_attention" {
                thurm_remote_kick(host, false)
            }
        } else {
            // The tunnel may still look alive; have it checked and replaced now.
            thurm_remote_kick(host, true)
        }
    }

    /// Handles a failed `connectDirectAsync` attempt. Attention-class failures (`unknown_host_key`,
    /// `host_key_changed`, `passphrase_required`, `auth_failed`, etc.) halt retry storms immediately;
    /// transient network failures schedule bounded backoff and kick with `restart = false`.
    func connectDirectFailed(
        _ host: HostId,
        _ err: DirectHostConnectError,
        scheduleRetry: ((HostId, TimeInterval, Int) -> Void)? = nil
    ) {
        DiagnosticsCollector.shared.recordEvent(
            direction: .event, host: host, kind: "ConnectDirectFailed",
            isError: true, summary: err.kind.requiresAttention ? "needs_attention:\(err.kind.rawValue)" : "retry scheduled"
        )
        DiagnosticsCollector.shared.recordNetworkSample(
            host: host,
            transport: .direct,
            state: err.kind.requiresAttention ? .disconnected : .reconnecting,
            incrementReconnect: !err.kind.requiresAttention
        )
        SessionManager.shared.resetRemoteLayoutState(for: host)
        Core.shared.disconnect(host)
        HandoffCoordinator.shared.refreshFromSession()
        SessionManager.shared.remotePortsUnknown(host)

        if err.kind.requiresAttention {
            directAttentionErrors[host] = err
            connectRetries.removeValue(forKey: host)
            connectFailures.removeValue(forKey: host)
            if var s = statuses[host] {
                s.phase = "needs_attention"
                s.message = err.message
                statuses[host] = s
            } else {
                statuses[host] = RemoteStatus(
                    name: host,
                    host: host,
                    phase: "needs_attention",
                    message: err.message,
                    transport: "direct"
                )
            }
            tlog("direct host \(host) needs attention (\(err.kind.rawValue)): \(err.message)")
            updateOverlays(host)
            syncCountdown()
            RemoteHosts.shared.reload()
            SessionManager.shared.refreshSidebars()
            return
        }

        directAttentionErrors.removeValue(forKey: host)
        let failures = (connectFailures[host] ?? 0) + 1
        connectFailures[host] = failures
        let delay = min(60, pow(2, Double(failures - 1)))
        nextRetryToken += 1
        let token = nextRetryToken
        connectRetries[host] = token
        tlog("connecting to direct host \(host): \(err.message); again in \(Int(delay)) s")
        updateOverlays(host)
        RemoteHosts.shared.reload()
        SessionManager.shared.refreshSidebars()
        if let scheduleRetry {
            scheduleRetry(host, delay, token)
        } else {
            DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
                MainActor.assumeIsolated {
                    guard Remotes.shared.connectRetries[host] == token else { return }
                    Remotes.shared.connectRetries[host] = nil
                    thurm_remote_kick(host, false)
                }
            }
        }
    }

    /// Connecting to `host`'s daemon through a tunnel that is up failed (or its panes could not
    /// be listed): try again after a growing delay, not straight away, which against a daemon
    /// this build cannot talk to would loop on the main thread.
    func connectFailed(_ host: HostId, _ why: String) {
        DiagnosticsCollector.shared.recordEvent(
            direction: .event, host: host, kind: "ConnectFailed",
            isError: true, summary: "retry scheduled"
        )
        DiagnosticsCollector.shared.recordNetworkSample(
            host: host, state: .reconnecting, incrementReconnect: true
        )
        SessionManager.shared.resetRemoteLayoutState(for: host)
        Core.shared.disconnect(host)
        HandoffCoordinator.shared.refreshFromSession()
        SessionManager.shared.remotePortsUnknown(host)
        let failures = (connectFailures[host] ?? 0) + 1
        connectFailures[host] = failures
        let delay = min(60, pow(2, Double(failures - 1)))
        nextRetryToken += 1
        let token = nextRetryToken
        connectRetries[host] = token
        tlog("connecting to \(host) through its tunnel: \(why); again in \(Int(delay)) s")
        updateOverlays(host)
        SessionManager.shared.refreshSidebars()
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            MainActor.assumeIsolated {
                guard Remotes.shared.connectRetries[host] == token else { return }
                Remotes.shared.connectRetries[host] = nil
                thurm_remote_kick(host, true)
            }
        }
    }

    private func tick() {
        for host in statuses.keys where !Core.shared.isConnected(host) {
            updateOverlays(host)
        }
        syncCountdown()
    }

    /// The 1 s timer only runs while a disconnected host shows a reconnect countdown.
    private func syncCountdown() {
        let needed = started && statuses.contains { !Core.shared.isConnected($0.key) && $0.value.retryAt != nil }
        if needed, countdown == nil {
            countdown = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { _ in
                MainActor.assumeIsolated { Remotes.shared.tick() }
            }
        } else if !needed, let timer = countdown {
            timer.invalidate()
            countdown = nil
        }
    }

    private func updateOverlays(_ host: HostId) {
        let message = offlineMessage(host)
        for view in SessionManager.shared.views(of: host) {
            view.setOffline(message)
        }
    }

    /// What a disconnected host's panes show; nil while connected.
    func offlineMessage(_ host: HostId) -> String? {
        if Core.shared.isConnected(host) { return nil }
        guard let s = statuses[host] else { return "Connecting to \(host)…" }
        let detail = s.message.map { "\n" + ($0.split(separator: "\n").first.map(String.init) ?? $0) } ?? ""
        switch s.phase {
        case "connected":
            if connectRetries[host] == nil {
                return "Connecting to \(host)…"
            }
            return "Disconnected — reconnecting…" + detail
        case "connecting":
            return "Connecting to \(host)…"
        case "needs_attention":
            return "\(host) needs attention\(s.message.map { "\n" + $0 } ?? "")\nThurm › Remotes… to retry"
        case "not_installed":
            return "Thurm is not installed on \(host).\nThurm › Remotes… to install it."
        case "upgrade_needed":
            return "\(host) runs another version of Thurm\(detail)\nThurm › Remotes… to upgrade it."
        case "disabled":
            return "\(host) is disabled (enabled = false in its [[remote]])."
        default:
            var line = "Disconnected — reconnecting"
            if let at = s.retryAt {
                let secs = Int(at.timeIntervalSinceNow.rounded(.up))
                line += secs > 0 ? " in \(secs) s…" : "…"
            } else {
                line += "…"
            }
            return line + detail
        }
    }

    // MARK: Policy (clipboard)

    /// The most an OSC 52 read returns: 16 MiB (its base64-encoded reply stays well within
    /// `clipMax` / frame limits).
    static let osc52ClipMax = 16 * 1024 * 1024

    static func osc52ClipboardText(_ pb: NSPasteboard, allowed: Bool,
                                   maxBytes: Int = osc52ClipMax) -> String {
        guard allowed, let text = PasteboardCache.shared.string(pb),
              text.utf8.count <= maxBytes
        else { return "" }
        return text
    }

    /// OSC 52 read: this Mac's panes as before; a remote pane asks (per `clipboard_read`).
    func clipboardRequest(_ key: PaneKey) {
        let epoch = Core.shared.connectionEpoch(for: key.host)
        let allowed = clipboardReadAllowed(key, asker: "OSC 52")
        guard Core.shared.connectionEpoch(for: key.host) == epoch else { return }
        let text = Self.osc52ClipboardText(NSPasteboard.general, allowed: allowed)
        Core.shared.send(object: ["ClipboardReply": ["pane": key.number, "text": text]], host: key.host)
    }

    /// What a read of this Mac's clipboard from a pane gets, an OSC 52 read and a clipboard tool's
    /// paste alike.
    enum ClipboardRead: Equatable { case allow, ask, deny }

    /// The decision for a read: `policy` is `policy::clipboard_read` for a remote pane's host
    /// ("allow", "ask" or "deny": this Mac's `terminal.osc52` must allow pastes, then the host's
    /// `clipboard_read` decides), nil for this Mac's own panes, whose daemon applied this Mac's
    /// `terminal.osc52` already. Listing the types (`listing`) is not asked about, but is refused
    /// where reads are.
    static func clipboardRead(policy: String?, listing: Bool) -> ClipboardRead {
        guard let policy else { return .allow }
        switch policy {
        case "allow": return .allow
        case "ask": return listing ? .allow : .ask
        default: return .deny
        }
    }

    /// `policy::clipboard_read` for `key`'s host; nil for this Mac's own panes.
    private func clipboardReadPolicy(_ key: PaneKey) -> String? {
        guard key.isRemote else { return nil }
        return Core.shared.remoteCall(["op": "clipboard_read", "host": key.host]) as? String ?? "deny"
    }

    /// Whether a program in `key`'s pane may read this Mac's clipboard (see ``clipboardRead``),
    /// asking first when the policy says so. `asker` says how the program asked, in the question.
    private func clipboardReadAllowed(_ key: PaneKey, asker: String) -> Bool {
        switch Self.clipboardRead(policy: clipboardReadPolicy(key), listing: false) {
        case .allow:
            return true
        case .ask:
            // One question on screen per host: another read from it meanwhile is refused, not
            // stacked behind it.
            guard let token = asking.begin(key.host) else { return false }
            defer { asking.end(key.host, token) }
            let epoch = Core.shared.connectionEpoch(for: key.host)
            let alert = NSAlert()
            alert.messageText = "\(key.host) wants to read your clipboard"
            alert.informativeText = "A program in a pane on \(key.host) asked for the contents of this Mac's "
                + "clipboard (\(asker))."
            alert.addButton(withTitle: "Allow Once")
            alert.addButton(withTitle: "Always for \(key.host)")
            alert.addButton(withTitle: "Deny")
            // Gone before the daemon stops waiting for the answer: unanswered, it is a Deny.
            // Only this alert's own session is ended: while another modal is on top of it, the
            // timer tries again until it is the one in front. Expired, it no longer holds the
            // host's turn, so a later read from that host can ask though it is still up.
            let alertWindow = alert.window
            let timer = Timer(timeInterval: Self.askTimeout, repeats: false) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.asking.end(key.host, token)
                    Self.abortWhenFront(alertWindow)
                }
            }
            RunLoop.main.add(timer, forMode: .modalPanel)
            defer { timer.invalidate() }
            let deadline = Date().addingTimeInterval(Self.askTimeout)
            switch Self.questionAnswer(alert.runModal(), deadline: deadline) {
            case .once:
                return Core.shared.connectionEpoch(for: key.host) == epoch
            case .always:
                guard Core.shared.connectionEpoch(for: key.host) == epoch else { return false }
                if let e = (Core.shared.remoteCall(["op": "allow_clipboard", "name": key.host]) as? [String: Any])?["error"] {
                    tlog("could not save the clipboard permission: \(e)")
                }
                return true
            case .deny:
                return false
            }
        case .deny:
            return false
        }
    }

    /// How long a clipboard question stays up: less than the 30 s a host's daemon waits for the
    /// answer, so it is never answered after nobody waits for it.
    static let askTimeout: TimeInterval = 25

    /// What the user answered a clipboard question with.
    enum QuestionAnswer: Equatable { case once, always, deny }

    /// The answer `response` gives, taken at `now`: a Deny once `deadline` has passed, whichever
    /// button it was. A question kept up behind another modal past its time is answered for a
    /// request the daemon has given up on, and must not allow, or save, anything.
    static func questionAnswer(_ response: NSApplication.ModalResponse, deadline: Date,
                               now: Date = Date()) -> QuestionAnswer {
        guard now <= deadline else { return .deny }
        switch response {
        case .alertFirstButtonReturn: return .once
        case .alertSecondButtonReturn: return .always
        default: return .deny
        }
    }

    /// Ends the modal session of `window`, once it is the one in front.
    private static func abortWhenFront(_ window: NSWindow) {
        // Answered or closed meanwhile: nothing to end.
        guard window.isVisible, NSApp?.modalWindow != nil else { return }
        if NSApp?.modalWindow === window {
            NSApp?.abortModal()
            return
        }
        let retry = Timer(timeInterval: 0.5, repeats: false) { _ in
            MainActor.assumeIsolated { abortWhenFront(window) }
        }
        RunLoop.main.add(retry, forMode: .modalPanel)
    }

    /// The hosts with a live question on screen: one each. A question's turn ends when it is
    /// answered or when it expires, whichever comes first; its token makes sure the end of an
    /// expired one never ends the turn of a question asked after it.
    struct AskGate {
        private(set) var open: [HostId: UInt64] = [:]
        private var next: UInt64 = 0

        /// A token for `host`'s question, or nil while its last one is still live.
        mutating func begin(_ host: HostId) -> UInt64? {
            guard open[host] == nil else { return nil }
            next += 1
            open[host] = next
            return next
        }

        /// The question `token` is answered or expired: `host` may ask again.
        mutating func end(_ host: HostId, _ token: UInt64) {
            if open[host] == token { open[host] = nil }
        }
    }

    /// A clipboard tool in `key`'s pane (pbpaste, xclip -o, wl-paste) asks for this Mac's
    /// clipboard: decided as an OSC 52 read is (``clipboardRead``). Listing the types it holds
    /// asks nothing, unless reads from that host are refused.
    func clipboardQuery(_ key: PaneKey, id: UInt64, mime: String) {
        let pb = NSPasteboard.general
        let answer = { (data: Data?) in Core.shared.clipboardAnswer(host: key.host, id: id, data: data) }
        if mime == Self.clipTargets {
            let read = Self.clipboardRead(policy: clipboardReadPolicy(key), listing: true)
            answer(read == .deny ? nil : Data(Self.clipboardTypes(pb).map { $0 + "\n" }.joined().utf8))
            return
        }
        let epoch = Core.shared.connectionEpoch(for: key.host)
        let tool = mime == Self.clipPNG ? "an image, through a clipboard tool" : "a clipboard tool such as xclip or pbpaste"
        let allowed = clipboardReadAllowed(key, asker: tool)
        guard Core.shared.connectionEpoch(for: key.host) == epoch else { return }
        answer(allowed ? Self.clipboardData(pb, mime: mime) : nil)
    }

    static let clipText = "text/plain"
    static let clipPNG = "image/png"
    static let clipTargets = "TARGETS"
    /// The most a clipboard tool gets (the daemon refuses more).
    static let clipMax = 32 * 1024 * 1024

    /// A clipboard tool's copy (`text`) or clear (nil) from `key`'s pane: done when this Mac's
    /// policy lets that host write its clipboard (``clipboardWriteAllowed``), and answered
    /// either way, so the tool hears whether it was.
    func clipboardWrite(_ key: PaneKey, id: UInt64, text: String?) {
        let done = Self.clipboardWrite(NSPasteboard.general, text: text,
                                       allowed: clipboardWriteAllowed(key.host))
        Core.shared.clipboardAnswer(host: key.host, id: id, data: done ? Data() : nil)
    }

    /// Puts `text` on `pb` (through `put`, `setString` but in tests), or clears it when nil
    /// (nothing left, no empty text a later paste would find), if `allowed`. Whether it did: a
    /// copy the pasteboard refused is not one.
    static func clipboardWrite(_ pb: NSPasteboard, text: String?, allowed: Bool,
                               put: ((NSPasteboard, String) -> Bool)? = nil) -> Bool {
        guard allowed else { return false }
        // A pasteboard takes new contents only once cleared, so a copy it then refuses (which
        // `setString` hardly ever does) leaves it empty; the tool hears it was not done. What it
        // held is not read beforehand to put back: a host allowed to write the clipboard is not
        // one allowed to make the app fetch every item on it.
        PasteboardCache.shared.invalidate(pb)
        pb.clearContents()
        // Empty text is a clear: no text type left that a type listing would show.
        guard let text, !text.isEmpty else {
            PasteboardCache.shared.invalidate(pb)
            return true
        }
        let ok = (put ?? { $0.setString($1, forType: .string) })(pb, text)
        PasteboardCache.shared.invalidate(pb)
        return ok
    }

    /// The types a clipboard tool can paste from `pb`, without reading them: a large or lazily
    /// provided clipboard is fetched only for a paste the user allowed.
    static func clipboardTypes(_ pb: NSPasteboard) -> [String] {
        let summary = PasteboardCache.shared.typesSummary(pb)
        var types: [String] = []
        if summary.hasString { types.append(clipText) }
        if summary.hasImage { types.append(clipPNG) }
        return types
    }

    /// `pb`'s contents as `mime`: UTF-8 text (empty when there is none), or a PNG (converted from
    /// TIFF, as screenshots copy). Nil for an image when it holds none, or more than ``clipMax``.
    static func clipboardData(_ pb: NSPasteboard, mime: String) -> Data? {
        let data: Data?
        switch mime {
        case clipText:
            // The pasteboard hands over the whole string; measured before a second copy is made.
            // No text is empty text, as pbpaste prints nothing and succeeds on a Mac.
            let text = PasteboardCache.shared.string(pb) ?? ""
            data = text.utf8.count <= clipMax ? Data(text.utf8) : nil
        case clipPNG:
            // NSPasteboard tells no item's size before handing it over, so an image over the cap
            // is let go here, before the answer: one at a time, as queries come on the main
            // thread, the app never holds more than the one image the user copied.
            data = PasteboardCache.shared.pngData(pb).flatMap { $0.count <= clipMax ? $0 : nil }
        default:
            data = nil
        }
        return data.flatMap { $0.count <= clipMax ? $0 : nil }
    }

    /// The largest TIFF a tool's image paste converts, and the most pixels it decodes: 64 MP,
    /// 256 MiB at four bytes each. Beyond that a paste gets nothing rather than the app holding
    /// a decoded image of any size.
    static let clipMaxTIFF = 256 * 1024 * 1024
    static let clipMaxPixels = 64 * 1024 * 1024

    /// `tiff` as a PNG, for a screenshot's paste: its size and its pixel count (from the file's
    /// header, nothing decoded) checked first, then converted by ImageIO without keeping the
    /// decoded image. Nil when either is over its limit, or it is no image.
    static func pngFromTIFF(_ tiff: Data, maxBytes: Int = clipMaxTIFF, maxPixels: Int = clipMaxPixels) -> Data? {
        let noCache = [kCGImageSourceShouldCache: false] as CFDictionary
        guard tiff.count <= maxBytes,
              let source = CGImageSourceCreateWithData(tiff as CFData, noCache),
              CGImageSourceGetCount(source) > 0,
              let props = CGImageSourceCopyPropertiesAtIndex(source, 0, noCache) as? [CFString: Any],
              let width = props[kCGImagePropertyPixelWidth] as? Int,
              let height = props[kCGImagePropertyPixelHeight] as? Int,
              width > 0, height > 0
        else { return nil }
        let (pixels, overflow) = width.multipliedReportingOverflow(by: height)
        guard !overflow, pixels <= maxPixels else { return nil }
        let out = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(out, "public.png" as CFString, 1, nil) else { return nil }
        CGImageDestinationAddImageFromSource(dest, source, 0, noCache)
        guard CGImageDestinationFinalize(dest) else { return nil }
        return out as Data
    }

    /// OSC 52 write, or a clipboard tool's copy or clear, from `host`: follows this Mac's
    /// `terminal.osc52`.
    func clipboardWriteAllowed(_ host: HostId) -> Bool {
        guard host != localHost else { return true }
        return Core.shared.remoteCall(["op": "clipboard_write", "host": host]) as? String == "allow"
    }

    // MARK: Handoffs

    func reloadHandoffs() {
        let list = Core.shared.remoteCall(["op": "handoff_list"]) as? [Any] ?? []
        handoffs = Dictionary(list.compactMap { HandoffInfo(json: $0) }.map { ($0.id, $0) }) { a, _ in a }
        for (id, h) in handoffs {
            if let e = h.fetchError { handoffErrors[id] = e } else { handoffErrors.removeValue(forKey: id) }
        }
    }

    /// The handoff running in `host`'s `pane` (re-read: `thurm handoff` records it).
    func handoff(host: HostId, pane: UInt64) -> HandoffInfo? {
        reloadHandoffs()
        return handoffs.values.first { $0.host == host && $0.pane == pane }
    }

    /// An agent reached Done or NeedsInput: a handoff's committed work comes back.
    func agentSettled(_ key: PaneKey) {
        guard key.isRemote else { return }
        let id = SessionManager.shared.tab(for: key)?.handoffID
            ?? handoffs.values.first { $0.host == key.host && $0.pane == key.id }?.id
        if let id { SessionManager.shared.fetchHandoff(id, quiet: true) }
    }
}

extension SessionManager {
    /// The daemon new tabs of the front window run on.
    var currentHost: HostId {
        guard let c = currentController, !c.isQuick else { return localHost }
        return workspace(c.workspaceID)?.host ?? c.host
    }

    /// Launch presets for `host`: this Mac's config, or the host's own.
    func presets(for host: HostId) -> [AgentPreset] {
        host == localHost ? config.agentPresets : Remotes.shared.presets[host] ?? []
    }

    func offlineMessage(for host: HostId) -> String? {
        Remotes.shared.offlineMessage(host)
    }

    // MARK: Connecting

    private func isCurrentConnection(_ host: HostId, epoch: Int) -> Bool {
        Core.shared.isConnected(host) && Core.shared.connectionEpoch(for: host) == epoch
    }

    /// Joins the parallel `ListPanes` and `GetLayoutVersioned`/`GetLayout` connect queries.
    @MainActor
    private final class RemoteConnectBarrier {
        var panesResp: Any?
        var panesDone = false
        var layoutResp: Any?
        var layoutDone = false
    }

    static let directCreatePaneTimeout: TimeInterval = 35

    static func shouldShowGonePanesToast(gone: Int, isDirectHost: Bool, fetchedCount: Int) -> Bool {
        gone > 0 && !(isDirectHost && fetchedCount == 0)
    }

    static func paletteEligibleDaemonHosts(
        connectedRemotes: [HostId],
        isDirect: (HostId) -> Bool
    ) -> [HostId] {
        connectedRemotes.filter { !isDirect($0) }
    }

    static func shouldShowForwardPortInPalette(
        focusedHost: HostId,
        connectedRemotes: [HostId],
        isDirect: (HostId) -> Bool
    ) -> Bool {
        if focusedHost != localHost {
            return !isDirect(focusedHost)
        }
        return connectedRemotes.contains { !isDirect($0) }
    }

    /// `host` connected (again): its panes attach, its layout reconciles (splits, floating cards,
    /// tabs, workspaces), vanished panes close with a notice, truly orphaned panes open as new
    /// tabs in its workspace, and the current agent state shows (no missed notifications are replayed).
    func remoteConnected(_ host: HostId) {
        let epoch = Core.shared.connectionEpoch(for: host)
        guard isCurrentConnection(host, epoch: epoch) else { return }
        Extensions.shared.connected(host: host)
        sendAppearance(to: host)
        resetRemoteLayoutState(for: host)
        let isDirect = Core.shared.isDirectHost(host)
        if !isDirect {
            remoteLayoutStates[host] = RemoteLayoutSyncState(fetchInFlight: true)
        }
        let versioned = !isDirect && Core.shared.hasCapability(host, "layout-sync")
        let barrier = RemoteConnectBarrier()

        let maybeFinish: @MainActor () -> Void = { [weak self] in
            guard let self, barrier.panesDone, barrier.layoutDone else { return }
            guard self.isCurrentConnection(host, epoch: epoch) else {
                self.remoteLayoutStates[host]?.fetchInFlight = false
                self.remoteLayoutStates[host]?.pendingExternalSync = false
                return
            }
            self.remoteLayoutStates[host]?.fetchInFlight = false
            guard let v = JSON.variant(barrier.panesResp), ["Panes", "PanesWithActivity"].contains(v.name),
                  let list = v.payload as? [Any]
            else {
                self.resetRemoteLayoutState(for: host)
                Remotes.shared.connectFailed(host, "its panes could not be listed")
                return
            }
            Remotes.shared.markConnected(host)
            TodoStore.shared.syncAll(host: host)
            let fetched = list.compactMap { PaneInfo(json: $0, host: host) }
            let remoteLayout = isDirect ? nil : self.parseRemoteLayoutResponse(barrier.layoutResp, versioned: versioned)
            self.finishRemoteConnected(host, epoch: epoch, fetched: fetched, remoteLayout: remoteLayout)
        }

        let panesStart = CACurrentMediaTime()
        Core.shared.requestAsync(object: "ListPanes", host: host, timeout: Core.mainThreadTimeout) { resp in
            let elapsedMs = max(0, (CACurrentMediaTime() - panesStart) * 1000)
            let ok = JSON.variant(resp).map { ["Panes", "PanesWithActivity"].contains($0.name) } ?? false
            DiagnosticsCollector.shared.recordRPC(
                host: host, method: "ListPanes", durationMs: elapsedMs,
                isError: !ok, summary: ok ? "ok" : "failed"
            )
            DiagnosticsCollector.shared.recordNetworkSample(
                host: host, state: ok ? .connected : .reconnecting,
                rttMs: ok ? elapsedMs : nil, isError: !ok
            )
            barrier.panesResp = resp
            barrier.panesDone = true
            maybeFinish()
        }
        if isDirect {
            barrier.layoutDone = true
            return
        }
        let layoutMethod = versioned ? "GetLayoutVersioned" : "GetLayout"
        let layoutStart = CACurrentMediaTime()
        Core.shared.requestAsync(
            object: layoutMethod,
            host: host,
            timeout: 5
        ) { resp in
            let elapsedMs = max(0, (CACurrentMediaTime() - layoutStart) * 1000)
            let ok = resp != nil && (resp as? [String: Any])?["error"] == nil
            DiagnosticsCollector.shared.recordRPC(
                host: host, method: layoutMethod, durationMs: elapsedMs,
                isError: !ok, summary: ok ? "ok" : "failed"
            )
            barrier.layoutResp = resp
            barrier.layoutDone = true
            maybeFinish()
        }
    }

    private func finishRemoteConnected(
        _ host: HostId,
        epoch: Int,
        fetched: [PaneInfo],
        remoteLayout: (layout: Layout, rev: UInt64?)?
    ) {
        guard isCurrentConnection(host, epoch: epoch) else { return }
        // Closes queued while it was away. They apply to the pane still running the process
        // it had, or restored from the daemon's session (same number, a new shell); any other
        // pane under that number is a new one and the close is dropped. One the daemon doesn't
        // confirm stays queued and its pane stays hidden.
        let pending = Remotes.shared.pendingCloses[host] ?? [:]
        let isClosed = { (info: PaneInfo) -> Bool in
            guard let pid = pending[info.id] else { return false }
            return info.restored || (pid != 0 && info.pid == pid)
        }
        let toClose = fetched.filter(isClosed)
        Remotes.shared.prunePendingCloses(for: host, snapshot: pending, keeping: Set(toClose.map(\.id)))
        for info in toClose {
            let expectedPid = pending[info.id] ?? 0
            Core.shared.requestAsync(object: ["ClosePane": ["pane": NSNumber(value: info.id)]],
                                     host: host, timeout: Core.mainThreadTimeout) { resp in
                let succeeded = JSON.variant(resp)?.name == "Ok"
                if succeeded || Core.shared.connectionEpoch(for: host) == epoch {
                    Remotes.shared.applyPendingCloseResult(
                        for: host,
                        pane: info.id,
                        expectedPid: expectedPid,
                        resolvedPid: info.pid,
                        succeeded: succeeded
                    )
                }
            }
        }
        let infos = fetched.filter { !isClosed($0) }
        // Its forwards learn which panes it has: a host back with no pane sends no port list,
        // and a forward listed before would otherwise never close on its own.
        if !Core.shared.isDirectHost(host) {
            let paneNumbers = infos.map { NSNumber(value: $0.id) }
            let hostPanesJSON = JSON.encode(["op": "host_panes", "host": host, "panes": paneNumbers])
            DispatchQueue.global(qos: .utility).async {
                _ = Core.shared.remoteCallRaw(hostPanesJSON)
            }
        }
        let listed = Set(infos.map(\.key))
        for key in panes.keys where key.host == host && !listed.contains(key) {
            panes.removeValue(forKey: key)
        }
        // Tabs of panes the host no longer has close, with a notice.
        var gone = 0
        TerminalView.withoutDaemonFocusReporting {
            for t in liveTabs {
                for id in t.content.paneIds where id.host == host && !listed.contains(id) {
                    removePaneFromUI(id)
                    gone += 1
                }
            }
        }
        for ws in workspaces where !isShown(ws) {
            let before = ws.hiddenTabs.flatMap { $0.panes }.count
            ws.retainHiddenPanes { $0.host != host || listed.contains($0) }
            gone += before - ws.hiddenTabs.flatMap { $0.panes }.count
        }
        for info in infos {
            if panes[info.key] == nil { panes[info.key] = info }
            paneInfoUpdated(info)
        }
        PendingPermissionStore.shared.syncFromPanes(infos, hostFilter: host)
        if let remoteLayout {
            reconcileRemoteLayout(remoteLayout.layout, revision: remoteLayout.rev, host: host, livePanes: listed)
            if !toClose.isEmpty {
                remoteLayoutStates[host]?.lastLayoutJSON = nil
            }
        }
        for view in views(of: host) {
            view.setOffline(nil)
            view.resubscribe()
        }
        BrowserManager.shared.remoteReconnected(host)
        for t in liveTabs {
            for pane in t.content.chatPanes where pane.host == host {
                AgentStreamStore.shared.subscribe(pane)
            }
        }
        for ws in workspaces where !isShown(ws) {
            for tab in ws.cachedTabs ?? [] {
                for pane in tab.content.chatPanes where pane.host == host {
                    AgentStreamStore.shared.subscribe(pane)
                }
            }
        }
        // Panes the layout doesn't know about: new tabs in the host's workspace.
        var known = Set(liveTabs.flatMap { $0.content.paneIds })
        known.formUnion(workspaces.flatMap { $0.hiddenTabs.flatMap { $0.panes } })
        let unknown = infos.filter { !known.contains($0.key) }.map(\.key).sorted { $0.id < $1.id }
        if !unknown.isEmpty { adoptRemotePanes(unknown, host: host) }

        Core.shared.requestAsync(object: "ListAgentPresets", host: host, timeout: Core.mainThreadTimeout) { [weak self] resp in
            guard let self, self.isCurrentConnection(host, epoch: epoch),
                  let v = JSON.variant(resp), v.name == "AgentPresets",
                  let list = v.payload as? [[String: Any]]
            else { return }
            Remotes.shared.presets[host] = list.compactMap { p in
                jsonString(p["name"]).map { AgentPreset(name: $0, command: (p["command"] as? [String]) ?? []) }
            }
        }
        if Self.shouldShowGonePanesToast(
            gone: gone,
            isDirectHost: Core.shared.isDirectHost(host),
            fetchedCount: fetched.count
        ) {
            currentController?.content.focusedView?.showToast(
                "\(gone) \(gone == 1 ? "pane" : "panes") on \(host) ended while it was away", duration: 5)
        }
        // Just added (here or with `thurm remote add`) and empty: a first workspace on it, so it
        // shows in the sidebar. Taken once it has its shell, or once the host shows it has
        // panes or a workspace already: an empty host that connects again gets none, and one
        // whose first shell couldn't be made gets another try.
        DispatchQueue.global(qos: .utility).async { [weak self] in
            let wasAdded = (Core.shared.remoteCall(["op": "added", "name": host]) as? Bool) == true
            guard wasAdded else { return }
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    guard let self, self.isCurrentConnection(host, epoch: epoch) else { return }
                    let empty = !self.panes.keys.contains(where: { $0.host == host })
                        && !self.workspaces.contains(where: { $0.host == host })
                    if !empty {
                        DispatchQueue.global(qos: .utility).async {
                            _ = Core.shared.remoteCall(["op": "take_added", "name": host])
                        }
                    } else {
                        self.openFirstWorkspaceAsync(on: host, epoch: epoch)
                    }
                }
            }
        }
        runPendingHandoffCleanups(host)
        let visiblePanes = Set(views(of: host).filter(\.subscribed).map(\.pane))
        scheduleStaggeredPrewarm(for: host, epoch: epoch, waitingFor: visiblePanes)
        PhonePairing.flushPendingPushRevokes(for: host)
        refreshSidebars()
        updateDockBadge()
        for c in liveControllers { c.updateTitle() }
        if remoteLayoutStates[host]?.pendingExternalSync == true,
           remoteLayoutStates[host]?.saveInFlight != true {
            remoteLayoutStates[host]?.pendingExternalSync = false
            syncExternalRemoteLayout(host: host)
        }
        scheduleLayoutSave()
    }

    /// Creates a new workspace's first shell on `host` asynchronously and marks `added` taken once created.
    private func openFirstWorkspaceAsync(on host: HostId, epoch: Int) {
        let size = currentController.map { gridSize(forPoints: $0.content.bounds.size) }
            ?? (cols: config.columns, rows: config.rows)
        let payload = createPanePayload(cols: size.cols, rows: size.rows, inheritFrom: nil, host: host)
        let timeout = Core.shared.isDirectHost(host) ? SessionManager.directCreatePaneTimeout : Core.mainThreadTimeout
        Core.shared.requestAsync(object: payload, host: host, timeout: timeout) { [weak self] resp in
            guard let self, self.isCurrentConnection(host, epoch: epoch),
                  let v = JSON.variant(resp), v.name == "PaneCreated",
                  let body = v.payload as? [String: Any], let id = jsonUInt64(body["pane"])
            else { return }
            let key = PaneKey(host, id)
            self.pendingCreatedRemotePanes[host, default: []].insert(key)
            self.adoptRemotePanes([key], host: host)
            self.refreshSidebars()
            self.updateDockBadge()
            for c in self.liveControllers { c.updateTitle() }
            self.scheduleLayoutSave()
            Core.shared.requestAsync(object: ["PaneInfo": ["pane": key.number]], host: host,
                                     timeout: Core.mainThreadTimeout) { [weak self] infoResp in
                guard let self, self.isCurrentConnection(host, epoch: epoch),
                      let iv = JSON.variant(infoResp), ["PaneInfo", "PaneActivity"].contains(iv.name),
                      let info = PaneInfo(json: iv.payload, host: host)
                else { return }
                self.paneInfoUpdated(info)
            }
            DispatchQueue.global(qos: .utility).async {
                _ = Core.shared.remoteCall(["op": "take_added", "name": host])
            }
        }
    }

    /// Opens `keys` (all on `host`) as tabs of the host's workspace, shown or not.
    func adoptRemotePanes(_ keys: [PaneKey], host: HostId) {
        let ws = workspaces.first { $0.host == host && isShown($0) }
            ?? workspaces.first { $0.host == host }
            ?? makeWorkspace(host: host)
        let handoffs = Remotes.shared.handoffs.values
        if let shownIn = controllerShowing(ws) {
            if shownIn.usesSingleWindowTabs && group(of: shownIn).count == 1 {
                for key in keys {
                    let tab = TabItem(root: .leaf(key), focused: key, zoomed: nil)
                    tab.handoffID = handoffs.first { $0.host == host && $0.pane == key.id }?.id
                    shownIn.insertTab(tab, at: shownIn.tabs.count, select: false)
                }
            } else {
                var previous = group(of: shownIn).last ?? shownIn
                let selected = shownIn.window?.tabGroup?.selectedWindow ?? shownIn.window
                withWorkspaceSwitchBatch {
                    for key in keys {
                        let c = makeController(root: .leaf(key), focused: key, zoomed: nil, title: nil, frame: nil)
                        c.handoffID = handoffs.first { $0.host == host && $0.pane == key.id }?.id
                        attachAsTab(c, to: previous)
                        previous = c
                    }
                    if let selected { selected.tabGroup?.selectedWindow = selected }
                }
            }
        } else {
            for key in keys {
                let handoff = handoffs.first { $0.host == host && $0.pane == key.id }?.id
                if ws.cachedTabs != nil {
                    let tab = TabItem(root: .leaf(key), focused: key, zoomed: nil)
                    tab.handoffID = handoff
                    ws.appendParkedTab(tab)
                } else {
                    ws.hiddenTabs.append(TabLayout(title: nil, root: .pane(key), focused: key.id, zoomed: nil,
                                                   handoff: handoff))
                }
            }
        }
    }

    // MARK: Links

    /// Opens a link clicked in `pane`. By default (`preferLeaf == false`, `Cmd+click`), HTTP(S)
    /// links open in the default browser (remote localhost links via a port forward) and local
    /// `file://` links reveal in Finder. When `preferLeaf == true` (`Cmd+Option+click` or
    /// "Open in Leaf") and Leaf is active on `pane`'s host, web links open in Leaf's website view
    /// (`leaf.browser`, or `leaf.pr` for GitHub PRs/issues, falling back to `leaf.open`), local
    /// regular files open in Leaf, local directories reveal in Finder, explicit trailing-`/` remote
    /// directory links keep the copy/download dialog, and other remote `file://` links are handed
    /// to `leaf.open`.
    func openLink(_ url: URL, from pane: PaneKey, in window: NSWindow?, preferLeaf: Bool = false) {
        guard !TerminalURLPolicy.hasUnsafeURLScalars(url) else { return }
        var call: [String: Any] = ["op": "link", "url": url.absoluteString]
        if pane.isRemote { call["host"] = pane.host }
        let hasLeafAction: (String) -> Bool = { Extensions.shared.hasAction($0, on: pane.host) }
        switch LinkAction(json: Core.shared.remoteCall(call)) {
        case .open:
            if preferLeaf, let action = LeafViewer.webLinkAction(url: url, hasAction: hasLeafAction) {
                runLeafAction(action, on: pane)
            } else {
                TerminalURLRouter.shared.open(url, sourceHost: pane.isRemote ? pane.host : nil)
            }
        case .forward:
            if preferLeaf, let action = LeafViewer.browserAction(url: url, hasAction: hasLeafAction) {
                runLeafAction(action, on: pane)
            } else {
                openForwarded(host: pane.host, url: url.absoluteString, from: view(for: pane))
            }
        case .reveal(let path):
            let filePath = path ?? url.path
            let fileURL = URL(fileURLWithPath: filePath)
            let isRegularFile = (try? fileURL.resolvingSymlinksInPath()
                .resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true
            if preferLeaf, isRegularFile,
               let action = LeafViewer.fileAction(path: filePath, hasAction: hasLeafAction) {
                runLeafAction(action, on: pane)
            } else {
                NSWorkspace.shared.activateFileViewerSelecting([fileURL])
            }
        case .ask:
            TerminalURLRouter.shared.open(url, sourceHost: pane.isRemote ? pane.host : nil)
        case .copyPath(let path):
            let path = path ?? url.path
            if preferLeaf, !url.hasDirectoryPath,
               let action = LeafViewer.fileAction(path: path, hasAction: hasLeafAction) {
                runLeafAction(action, on: pane)
                return
            }
            let transfers = Core.shared.canTransfer(pane.host)
            let alert = NSAlert()
            alert.messageText = "This is a file on \(pane.host)"
            alert.informativeText = transfers
                ? "\(path)\n\nPreview it or download a copy to this Mac."
                : "\(path)\n\nFiles on a remote host are not opened on this Mac."
            alert.addButton(withTitle: "Copy Path")
            if transfers {
                alert.addButton(withTitle: "Quick Look")
                alert.addButton(withTitle: "Download")
            }
            alert.addButton(withTitle: "Cancel")
            switch alert.runModal() {
            case .alertFirstButtonReturn:
                PasteboardCache.shared.writeString(path)
            case .alertSecondButtonReturn where transfers:
                view(for: pane)?.previewRemote(.path(path), cwd: panes[pane]?.cwd)
            case .alertThirdButtonReturn where transfers:
                downloadRemoteFile(path, from: pane)
            default:
                break
            }
        case .ignore:
            break
        }
    }

    /// Runs a Leaf plugin action directly on `pane`'s daemon host.
    func runLeafAction(_ action: LeafViewer.Action, on pane: PaneKey) {
        let targetView = view(for: pane) ?? currentController?.content.focusedView
        Extensions.shared.run(action.name, args: action.argsJSON, pane: pane.id, noPane: false,
                              host: pane.host) { error in
            if let error { targetView?.showToast("\(action.name): \(error)", duration: 5) }
        }
    }

    /// Copies the file at `path` on `pane`'s host into ~/Downloads (under a free name), and
    /// shows it in Finder.
    func downloadRemoteFile(_ path: String, from pane: PaneKey) {
        let downloads = FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask)[0]
        view(for: pane)?.download(remotePath: path, into: downloads)
    }

    // MARK: Command palette

    func remotePaletteItems() -> [CommandPalette.Item] {
        var items: [CommandPalette.Item] = []
        let c = currentController
        if let c, !c.isQuick, c.host == localHost, let root = panes[c.focusedPane]?.git?.root {
            for host in Self.paletteEligibleDaemonHosts(
                connectedRemotes: Core.shared.connectedRemotes,
                isDirect: { Core.shared.isDirectHost($0) }
            ) {
                items.append(CommandPalette.Item(title: "Hand Off to \(host)…",
                                                 detail: (root as NSString).lastPathComponent) {
                    SessionManager.shared.showHandoffPicker(host: host, repo: root)
                })
            }
        }
        if let id = c?.handoffID {
            let branch = Remotes.shared.handoffs[id]?.branch ?? ""
            items.append(CommandPalette.Item(title: "Fetch Handoff Result", detail: branch) {
                SessionManager.shared.fetchHandoff(id, quiet: false)
            })
        }
        for host in config.remoteNames where !Core.shared.isConnected(host) {
            items.append(CommandPalette.Item(title: "Reconnect to \(host)", detail: Remotes.shared.phaseLabel(host)) {
                Remotes.shared.clearRetryState(host)
                thurm_remote_kick(host, true)
            })
        }
        let focusedHost = c?.focusedPane.host ?? currentHost
        if forwardHost != .none,
           Self.shouldShowForwardPortInPalette(
               focusedHost: focusedHost,
               connectedRemotes: Core.shared.connectedRemotes,
               isDirect: { Core.shared.isDirectHost($0) }
           ) {
            items.append(CommandPalette.Item(title: "Forward Port…", detail: "open a remote host's port on this Mac") {
                SessionManager.shared.showForwardPortPicker()
            })
        }
        for entry in ForwardPicker.manageEntries(Remotes.shared.forwards) {
            items.append(CommandPalette.Item(title: entry.title, detail: entry.detail) {
                switch entry.action {
                case .copyLink(let f): SessionManager.copyForwardLink(f)
                case .close(let id): SessionManager.closeForward(id)
                }
            })
        }
        if !config.remoteNames.isEmpty {
            items.append(CommandPalette.Item(title: "Remotes…", detail: "connection state, install, upgrade") {
                RemoteHosts.shared.show()
            })
        }
        return items
    }

    /// Picks what runs in the handoff tab: one of the host's presets, or its shell.
    func showHandoffPicker(host: HostId, repo: String) {
        var items = presets(for: host).map { p in
            CommandPalette.Item(title: p.name, detail: p.command.joined(separator: " ")) {
                SessionManager.shared.startHandoff(host: host, repo: repo, preset: p.name)
            }
        }
        items.append(CommandPalette.Item(title: "Shell", detail: "type the command yourself") {
            SessionManager.shared.startHandoff(host: host, repo: repo, preset: nil)
        })
        CommandPalette.shared.show(items: items, over: currentController?.window,
                                   placeholder: "Hand off \((repo as NSString).lastPathComponent) to \(host) with…",
                                   footer: "↩ hand off")
    }

    // MARK: Handoffs

    /// Pushes a snapshot of `repo` to `host`, makes its worktree and opens a tab there running
    /// `preset` (no task is typed for the agent).
    func startHandoff(host: HostId, repo: String, preset: String?) {
        currentController?.content.focusedView?.showToast("Handing off to \(host)…", duration: 20)
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(JSON.encode(
                ["op": "handoff_prepare", "host": host, "path": repo, "branch": NSNull()]))
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let v = responseJSON.flatMap(JSON.decode)
                    let sm = SessionManager.shared
                    guard let h = HandoffInfo(json: v) else {
                        sm.remoteError("Could not hand off to \(host)", v)
                        return
                    }
                    Remotes.shared.reloadHandoffs()
                    // The window switches to the host's workspace: the task is typed there.
                    guard let pane = sm.newTab(from: sm.currentController, preset: preset, cwd: h.worktree, host: host,
                                               handoff: h.id, reveal: true)
                    else { return }
                    let setPaneJSON = JSON.encode(["op": "handoff_set_pane", "id": h.id, "pane": pane.number])
                    DispatchQueue.global(qos: .utility).async {
                        _ = Core.shared.remoteCallRaw(setPaneJSON)
                        DispatchQueue.main.async {
                            MainActor.assumeIsolated { Remotes.shared.reloadHandoffs() }
                        }
                    }
                    sm.view(for: pane)?.showToast("\(h.branch) on \(host): results come back as thurm-\(host)/\(h.branch)",
                                                  duration: 5)
                    sm.scheduleLayoutSave()
                }
            }
        }
    }

    /// `git fetch thurm-<host> agent/<slug>`; failures show on the tab and retry next time.
    func fetchHandoff(_ id: String, quiet: Bool) {
        let before = Remotes.shared.handoffs[id]?.fetched
        DispatchQueue.global(qos: .utility).async {
            let responseJSON = Core.shared.remoteCallRaw(JSON.encode(["op": "handoff_fetch", "id": id]))
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let v = responseJSON.flatMap(JSON.decode)
                    let sm = SessionManager.shared
                    let view = sm.liveTabs.first { $0.handoffID == id }?.content.focusedView
                    if let e = (v as? [String: Any])?["error"] as? String {
                        Remotes.shared.handoffErrors[id] = e
                        view?.showToast("Fetching the handoff failed: \(e.split(separator: "\n").first ?? "")", duration: 5)
                    } else if let h = HandoffInfo(json: v) {
                        Remotes.shared.handoffErrors.removeValue(forKey: id)
                        if !quiet || (h.fetched != nil && h.fetched != before) {
                            view?.showToast("Fetched \(h.branch) → thurm-\(h.host)/\(h.branch)")
                        }
                    }
                    Remotes.shared.reloadHandoffs()
                    sm.refreshSidebars()
                }
            }
        }
    }

    /// A handoff tab closed: offer to remove its worktree on the host.
    enum HandoffClose { case cancel, removeWorktree, keepWorktree }

    /// Asked before a handoff's tab closes: closing stops the agent, so the only way to keep
    /// it running is not to close.
    func askHandoffTabClose(_ id: String) -> HandoffClose {
        guard let h = Remotes.shared.handoffs[id] else { return .keepWorktree }
        let alert = NSAlert()
        alert.messageText = "Close the handoff on \(h.host)?"
        alert.informativeText = "Closing the tab stops the agent. You can also remove its worktree, "
            + "\(h.branch) in \(h.worktree): committed work is fetched first, and the branch stays on "
            + "\(h.host) unless your default branch contains it."
        alert.addButton(withTitle: "Close and Remove Worktree")
        alert.addButton(withTitle: "Close, Keep Worktree")
        alert.addButton(withTitle: "Cancel")
        switch alert.runModal() {
        case .alertFirstButtonReturn: return .removeWorktree
        case .alertSecondButtonReturn: return .keepWorktree
        default: return .cancel
        }
    }

    /// The handoff's tab closed and its worktree is to go.
    func removeHandoffWorktree(_ id: String) {
        guard let h = Remotes.shared.handoffs[id] else { return }
        guard Core.shared.isConnected(h.host) else {
            _ = Core.shared.remoteCall(["op": "handoff_defer", "id": id])
            currentController?.content.focusedView?.showToast(
                "\(h.host) is offline: the worktree is removed once it is back", duration: 5)
            Remotes.shared.reloadHandoffs()
            return
        }
        cleanUpHandoff(id, confirmLoss: true)
    }

    /// Final fetch, then removal; with `confirmLoss`, uncommitted or unfetched work asks first
    /// (otherwise it is kept and reported).
    private func cleanUpHandoff(_ id: String, confirmLoss: Bool) {
        DispatchQueue.global(qos: .userInitiated).async {
            let firstJSON = Core.shared.remoteCallRaw(JSON.encode(["op": "handoff_cleanup", "id": id, "force": false]))
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let first = firstJSON.flatMap(JSON.decode)
                    let sm = SessionManager.shared
                    if let e = (first as? [String: Any])?["error"] as? String {
                        guard confirmLoss else {
                            sm.currentController?.content.focusedView?.showToast("Handoff kept: \(e)", duration: 6)
                            return
                        }
                        let alert = NSAlert()
                        alert.alertStyle = .warning
                        alert.messageText = "Remove it anyway?"
                        alert.informativeText = e
                        alert.addButton(withTitle: "Remove")
                        alert.addButton(withTitle: "Keep")
                        guard alert.runModal() == .alertFirstButtonReturn else { return }
                        DispatchQueue.global(qos: .userInitiated).async {
                            let forcedJSON = Core.shared.remoteCallRaw(
                                JSON.encode(["op": "handoff_cleanup", "id": id, "force": true]))
                            DispatchQueue.main.async {
                                MainActor.assumeIsolated { sm.handoffCleanedUp(forcedJSON.flatMap(JSON.decode)) }
                            }
                        }
                        return
                    }
                    sm.handoffCleanedUp(first)
                }
            }
        }
    }

    private func handoffCleanedUp(_ result: Any?) {
        Remotes.shared.reloadHandoffs()
        if let d = result as? [String: Any], let message = jsonString(d["message"]) {
            currentController?.content.focusedView?.showToast(message, duration: 5)
        } else {
            remoteError("Could not remove the handoff", result)
        }
    }

    /// Handoff tabs closed while their host was offline.
    private func runPendingHandoffCleanups(_ host: HostId) {
        Remotes.shared.reloadHandoffs()
        for h in Remotes.shared.handoffs.values where h.host == host && h.pendingCleanup {
            cleanUpHandoff(h.id, confirmLoss: false)
        }
    }

    func remoteError(_ title: String, _ response: Any?) {
        let alert = NSAlert()
        alert.messageText = title
        alert.informativeText = ((response as? [String: Any])?["error"] as? String) ?? "Unexpected answer."
        alert.alertStyle = .warning
        alert.runModal()
    }

    // MARK: Install and upgrade

    /// Installs this build on `host` and upgrades its daemon in place, asking first.
    func installOnRemote(_ host: HostId) {
        guard !Core.shared.isDirectHost(host) else { return }
        let bins: Any = Core.helpersPath ?? NSNull()
        let requestJSON = JSON.encode(["op": "plan", "name": host, "bins": bins])
        DispatchQueue.global(qos: .userInitiated).async {
            let planJSON = Core.shared.remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated { SessionManager.shared.installWithPlan(host, plan: planJSON.flatMap(JSON.decode)) }
            }
        }
    }

    private func installWithPlan(_ host: HostId, plan: Any?) {
        guard let p = plan as? [String: Any], p["error"] == nil else {
            remoteError("Could not reach \(host)", plan)
            return
        }
        let installed = jsonBool(p["installed"]) ?? false
        let methods = p["methods"] as? [String] ?? []
        let labels = p["labels"] as? [String] ?? methods
        let daemon = p["daemon"] as? [String: Any]
        let hostInfo = p["host"] as? [String: Any]
        let platform = [jsonString(hostInfo?["os"]), jsonString(hostInfo?["arch"])].compactMap { $0 }.joined(separator: " ")

        let upgradeDaemon: @MainActor @Sendable () -> Void = {
            guard let d = daemon, jsonBool(d["running"]) == true,
                  jsonString(d["build"]) != Core.buildId else {
                thurm_remote_kick(host, true)
                RemoteHosts.shared.recheck(host)
                return
            }
            let hot = jsonBool(d["hot_upgrade"]) ?? false
            if !hot {
                let alert = NSAlert()
                alert.alertStyle = .warning
                alert.messageText = "Restart the daemon on \(host)?"
                alert.informativeText = "It is too old to be replaced in place: restarting it stops the programs "
                    + "running in its panes (layout and scrollback come back)."
                alert.addButton(withTitle: "Restart")
                alert.addButton(withTitle: "Cancel")
                guard alert.runModal() == .alertFirstButtonReturn else { return }
            }
            DispatchQueue.global(qos: .userInitiated).async {
                let responseJSON = Core.shared.remoteCallRaw(
                    JSON.encode(["op": "upgrade_daemon", "name": host, "allow_restart": !hot]))
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        let r = responseJSON.flatMap(JSON.decode)
                        if (r as? [String: Any])?["error"] != nil {
                            SessionManager.shared.remoteError("Could not upgrade the daemon on \(host)", r)
                        }
                        thurm_remote_kick(host, true)
                        RemoteHosts.shared.reload()
                        RemoteHosts.shared.recheck(host)
                    }
                }
            }
        }
        if installed {
            upgradeDaemon()
            return
        }
        guard !methods.isEmpty else {
            let alert = NSAlert()
            alert.messageText = "Thurm cannot be installed on \(host)"
            alert.informativeText = jsonString(p["problem"]) ?? "No build fits \(platform)."
            alert.runModal()
            return
        }
        let alert = NSAlert()
        alert.messageText = "Install Thurm \(Core.buildId) on \(host)?"
        alert.informativeText = "\(platform). Thurm goes to ~/.local/share/thurm/bin there (and ~/.local/bin/thurm "
            + "when that directory exists)."
        for label in labels.prefix(3) { alert.addButton(withTitle: label) }
        alert.addButton(withTitle: "Cancel")
        let choice = alert.runModal().rawValue - NSApplication.ModalResponse.alertFirstButtonReturn.rawValue
        guard choice >= 0, choice < min(3, methods.count) else { return }
        let method = methods[choice]
        let bins: Any = Core.helpersPath ?? NSNull()
        RemoteHosts.shared.setBusy(host, "Installing…")
        let installJSON = JSON.encode(["op": "install", "name": host, "method": method, "bins": bins])
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(installJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode)
                    RemoteHosts.shared.setBusy(host, nil)
                    if (r as? [String: Any])?["error"] != nil {
                        SessionManager.shared.remoteError("Could not install Thurm on \(host)", r)
                        return
                    }
                    upgradeDaemon()
                }
            }
        }
    }
}

// MARK: - Remote hosts

/// A sheet of Settings › Remotes.
enum RemoteHostSheet: Hashable, Identifiable, Sendable {
    case add
    case details(HostId)
    case pairPhone

    var id: Self { self }
}

/// Settings › Remotes (Thurm › Remotes… opens it): every `[[remote]]` host with its state and
/// build, Add Host…, and for each host the checklist of `thurm remote doctor` (Thurm, daemon,
/// lingering, PATH, agents, sign-in, hooks) with a Fix button per problem. This is its state
/// and its calls; `RemoteHostsSection` shows it. Main thread only.
@MainActor
final class RemoteHosts: ObservableObject {
    static let shared = RemoteHosts()

    @Published private(set) var busy: [HostId: String] = [:]
    /// The last `doctor` answer per host.
    @Published private(set) var reports: [HostId: [String: Any]] = [:]
    @Published private(set) var checking: Set<HostId> = []
    /// Hosts to check again once their running check ends.
    private var recheckAfter: Set<HostId> = []
    /// The check whose fix runs, per host.
    @Published private(set) var fixing: [HostId: String] = [:]
    /// The sheet open over the settings window.
    @Published var sheet: RemoteHostSheet?

    func show() {
        SettingsWindow.shared.show(section: "remotes")
    }

    /// Shows the hosts' new state (a tunnel's status, the config).
    func reload() {
        objectWillChange.send()
    }

    func setBusy(_ host: HostId, _ text: String?) {
        busy[host] = text
    }

    /// Opens `host`'s details, checking it first if it has not been yet.
    func showDetails(_ host: HostId) {
        sheet = .details(host)
        if reports[host] == nil { recheck(host) }
    }

    // MARK: Checklist

    /// Runs `doctor` for `host` again (after a fix, an install, Check Again).
    func recheck(_ host: HostId) {
        guard !Core.shared.isDirectHost(host) else {
            checking.remove(host)
            recheckAfter.remove(host)
            return
        }
        guard !checking.contains(host) else {
            // The config changed under a check: its answer may be for the old target.
            recheckAfter.insert(host)
            return
        }
        checking.insert(host)
        let bins: Any = Core.helpersPath ?? NSNull()
        let requestJSON = JSON.encode(["op": "doctor", "name": host, "bins": bins])
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode)
                    self.checking.remove(host)
                    if self.recheckAfter.remove(host) != nil {
                        self.recheck(host)
                        return
                    }
                    self.reports[host] = (r as? [String: Any]) ?? ["error": "Unexpected answer."]
                }
            }
        }
    }

    func runFix(_ host: HostId, id: String, title: String, confirm: String?, terminal: String?) {
        guard !Core.shared.isDirectHost(host) else { return }
        // Installing and the daemon go through the install flow (it asks how, and about panes).
        if id == "thurm" || id == "daemon" {
            SessionManager.shared.installOnRemote(host)
            return
        }
        if let confirm {
            let alert = NSAlert()
            alert.messageText = title
            alert.informativeText = confirm
            alert.addButton(withTitle: "Continue")
            alert.addButton(withTitle: "Cancel")
            guard alert.runModal() == .alertFirstButtonReturn else { return }
        }
        fixing[host] = id
        let bins: Any = Core.helpersPath ?? NSNull()
        let requestJSON = JSON.encode(["op": "doctor_fix", "name": host, "id": id, "bins": bins])
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode)
                    self.fixing[host] = nil
                    if let e = (r as? [String: Any])?["error"] as? String {
                        let alert = NSAlert()
                        alert.alertStyle = .warning
                        alert.messageText = "\(title) on \(host)"
                        alert.informativeText = e
                        alert.addButton(withTitle: "OK")
                        if terminal != nil { alert.addButton(withTitle: "Run in a Tab…") }
                        if alert.runModal() == .alertSecondButtonReturn, let terminal {
                            self.runInTab(host, script: terminal, title: title)
                        }
                    }
                    thurm_remote_kick(host, true)
                    self.recheck(host)
                }
            }
        }
    }

    /// Runs `script` on `host` in a tab of this Mac (`ssh -t`): for what needs you there, a
    /// sudo password or a sign-in.
    func runInTab(_ host: HostId, script: String, title: String) {
        guard !Core.shared.isDirectHost(host) else { return }
        let requestJSON = JSON.encode(["op": "terminal_argv", "name": host, "script": script])
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode)
                    guard let argv = r as? [String], !argv.isEmpty else {
                        SessionManager.shared.remoteError("Could not run it on \(host)", r)
                        return
                    }
                    let sm = SessionManager.shared
                    let size = sm.gridSize(forPoints: sm.currentRegularController?.content.bounds.size
                        ?? sm.defaultContentSize())
                    guard let pane = sm.createPane(cols: size.cols, rows: size.rows, inheritFrom: nil, host: localHost,
                                                   command: argv, hold: true) else { return }
                    sm.newTab(from: sm.currentRegularController, pane: pane, reveal: true)
                    sm.view(for: pane)?.showToast("\(title) on \(host): when it is done, Check Again in Settings › Remotes",
                                                  duration: 6)
                }
            }
        }
    }

    func retry(_ host: HostId) {
        Remotes.shared.clearRetryState(host)
        thurm_remote_kick(host, true)
    }

    /// Adds a `mode = "direct"` SSH/Mosh host without running `thurmd` probe or ControlMaster.
    func addDirect(
        name: String,
        address: String,
        transport: DirectHostTransport,
        user: String?,
        identityFile: String?,
        moshServer: String?,
        moshPorts: String?,
        wireguard: String?,
        hostKeys: [String],
        done: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        var call: [String: Any] = [
            "op": "add_direct",
            "name": name,
            "address": address,
            "transport": transport.rawValue,
            "host_keys": hostKeys,
        ]
        if let user, !user.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            call["user"] = user.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        if let identityFile, !identityFile.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            call["identity_file"] = identityFile.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        if let moshServer, !moshServer.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            call["mosh_server"] = moshServer.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        if let moshPorts, !moshPorts.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            call["mosh_ports"] = moshPorts.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        if let wireguard, !wireguard.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            call["wireguard"] = wireguard.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        edit(call, done: done)
    }

    // MARK: Hosts in the config

    /// Adds `name` at `address`, read as `thurm remote add` reads it: over ssh (optionally through
    /// `wireguard`) once ssh logs in there, or over the tailnet once its daemon answers. `done`
    /// gets nil, or why it was not added and, apart, what was said.
    func add(name: String, address: String, wireguard: String? = nil,
             done: @escaping @MainActor @Sendable (_ error: String?, _ detail: String?) -> Void) {
        let trimmedWG = wireguard?.trimmingCharacters(in: .whitespacesAndNewlines)
        let wgParam = (trimmedWG?.isEmpty == false) ? trimmedWG : nil
        DispatchQueue.global(qos: .userInitiated).async {
            let raw = thurm_remote_add_with_wireguard(name, address, wgParam)
            let responseJSON = raw.map { String(cString: $0) }
            if let raw { thurm_string_free(raw) }
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode) as? [String: Any]
                    let error = r == nil ? "Thurm's core did not answer." : jsonString(r?["error"])
                    if error == nil {
                        SessionManager.shared.reloadConfig(notifyDaemon: false)
                        SettingsWindow.shared.reload()
                        // Over ssh: what it needs (Thurm itself, lingering...) shows in its details.
                        if r?["host"] != nil { self.recheck(name) }
                    }
                    done(error, jsonString(r?["detail"]))
                }
            }
        }
    }

    func remove(_ host: HostId, done: @escaping @MainActor @Sendable (String?) -> Void) {
        edit(["op": "remove", "name": host]) { error in
            if error == nil {
                AgentMediaLoader.shared.purgeHost(host)
                self.reports[host] = nil
                self.busy[host] = nil
                if self.sheet == .details(host) { self.sheet = nil }
            }
            done(error)
        }
    }

    /// Sets `key` (`host`, `enabled`, `clipboard_read`, `forward_links`, `tailnet`, `icon`,
    /// `wireguard`, or direct fields `transport`, `user`, `identity_file`, `mosh_server`,
    /// `mosh_ports`, `host_keys`) of `host`.
    func set(_ host: HostId, _ key: String, _ value: Any,
             done: @escaping @MainActor @Sendable (String?) -> Void = { _ in }) {
        edit(["op": "set", "name": host, "key": key, "value": value]) { error in
            if error == nil {
                if ["host", "wireguard", "transport", "user", "identity_file", "mosh_server", "mosh_ports", "host_keys"].contains(key) {
                    Remotes.shared.clearRetryState(host)
                }
                if key == "host" || key == "wireguard" {
                    self.reports[host] = nil
                    self.recheck(host)
                }
            }
            done(error)
        }
    }

    /// Creates or updates `[wireguard.<name>]` in `settings.toml` off `@MainActor`, then reloads.
    func saveWireGuard(
        name: String,
        payload: [String: Any],
        preserveExistingSecrets: Bool,
        done: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        // Encode directly instead of via `JSON.encode` so raw key material can never reach `tlog`.
        guard JSONSerialization.isValidJSONObject(payload),
              let data = try? JSONSerialization.data(withJSONObject: payload),
              let profileJSON = String(data: data, encoding: .utf8)
        else {
            tlog("wireguard save: failed to encode profile JSON")
            done("Could not encode WireGuard profile.")
            return
        }
        runWireGuardCall({ thurm_wireguard_save(name, profileJSON, preserveExistingSecrets) }, done: done)
    }

    /// Imports a `wg-quick` `.conf` file into `[wireguard.<name>]` off `@MainActor`, then reloads.
    func importWireGuardConf(
        name: String,
        path: String,
        referenceFile: Bool,
        done: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        runWireGuardCall({ thurm_wireguard_import_conf(name, path, referenceFile) }, done: done)
    }

    /// Removes `[wireguard.<name>]` off `@MainActor`, then reloads.
    func removeWireGuard(
        name: String,
        done: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        runWireGuardCall({ thurm_wireguard_remove(name) }, done: done)
    }

    /// Runs a blocking WireGuard FFI mutation off `@MainActor`, frees any returned error string,
    /// and reloads config + Settings on success before invoking `done`.
    private func runWireGuardCall(
        _ call: @escaping @Sendable () -> UnsafeMutablePointer<CChar>?,
        done: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        DispatchQueue.global(qos: .userInitiated).async {
            let raw = call()
            let error = raw.map { String(cString: $0) }
            if let raw { thurm_string_free(raw) }
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    if error == nil {
                        SessionManager.shared.reloadConfig(notifyDaemon: false)
                        SettingsWindow.shared.reload()
                    }
                    done(error)
                }
            }
        }
    }

    /// Runs a call that edits the hosts (`thurm_config::edit_remotes`) off the main thread, then reloads the config.
    private func edit(_ call: [String: Any], done: @escaping @MainActor @Sendable (String?) -> Void) {
        let requestJSON = JSON.encode(call)
        DispatchQueue.global(qos: .userInitiated).async {
            let responseJSON = Core.shared.remoteCallRaw(requestJSON)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let r = responseJSON.flatMap(JSON.decode)
                    let error = (r as? [String: Any])?["error"] as? String
                    if error == nil {
                        SessionManager.shared.reloadConfig(notifyDaemon: false)
                        SettingsWindow.shared.reload()
                    }
                    done(error)
                }
            }
        }
    }
}
