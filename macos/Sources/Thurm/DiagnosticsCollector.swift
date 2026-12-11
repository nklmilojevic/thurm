import AppKit
import Darwin
import Foundation
import Metal
import os
import QuartzCore

// MARK: - Bounded Ring Buffer

/// Fixed-capacity FIFO ring buffer with O(1) append and chronological snapshot access.
struct RingBuffer<Element: Sendable>: Sendable {
    let capacity: Int
    private var storage: [Element?]
    private var writeIndex = 0
    private(set) var count = 0
    private(set) var totalAppended: UInt64 = 0
    private(set) var droppedCount: UInt64 = 0

    init(capacity: Int) {
        let cap = max(0, capacity)
        self.capacity = cap
        self.storage = Array(repeating: nil, count: cap)
    }

    var isEmpty: Bool { count == 0 }

    var last: Element? {
        guard count > 0, capacity > 0 else { return nil }
        let idx = (writeIndex - 1 + capacity) % capacity
        return storage[idx]
    }

    mutating func append(_ element: Element) {
        totalAppended &+= 1
        guard capacity > 0 else {
            droppedCount &+= 1
            return
        }
        if count == capacity {
            droppedCount &+= 1
        }
        storage[writeIndex] = element
        writeIndex = (writeIndex + 1) % capacity
        if count < capacity {
            count += 1
        }
    }

    mutating func removeAll() {
        for i in 0..<capacity {
            storage[i] = nil
        }
        writeIndex = 0
        count = 0
        totalAppended = 0
        droppedCount = 0
    }

    var elements: [Element] {
        guard count > 0, capacity > 0 else { return [] }
        var out: [Element] = []
        out.reserveCapacity(count)
        let start = count < capacity ? 0 : writeIndex
        for offset in 0..<count {
            let idx = (start + offset) % capacity
            if let item = storage[idx] {
                out.append(item)
            }
        }
        return out
    }
}

// MARK: - Telemetry Models

struct DiagnosticEventRecord: Identifiable, Equatable, Sendable {
    enum Direction: String, CaseIterable, Sendable {
        case request
        case response
        case event

        var label: String {
            switch self {
            case .request: return "REQ"
            case .response: return "RSP"
            case .event: return "EVT"
            }
        }
    }

    let id: UInt64
    let timestamp: Date
    let direction: Direction
    let host: String
    let kind: String
    let durationMs: Double?
    let byteCount: Int?
    let isError: Bool
    let summary: String
}

enum ConnectionHealthState: String, CaseIterable, Sendable {
    case connected
    case reconnecting
    case disconnected

    var label: String {
        switch self {
        case .connected: return "Connected"
        case .reconnecting: return "Reconnecting"
        case .disconnected: return "Disconnected"
        }
    }
}

enum TransportKind: String, CaseIterable, Sendable {
    case unix
    case ssh
    case tailnet
    case iroh
    case direct
    case unknown

    init(remoteTransport: String?) {
        switch remoteTransport {
        case "tailnet": self = .tailnet
        case "ssh", "wireguard": self = .ssh
        case "iroh": self = .iroh
        case "direct": self = .direct
        default: self = .unknown
        }
    }

    var label: String {
        switch self {
        case .unix: return "Unix Socket"
        case .ssh: return "SSH Tunnel"
        case .tailnet: return "Tailscale"
        case .iroh: return "Iroh"
        case .direct: return "Direct"
        case .unknown: return "Unknown"
        }
    }
}

struct NetworkSample: Equatable, Sendable {
    let timestamp: Date
    let rttMs: Double?
    let isError: Bool
    let state: ConnectionHealthState
}

struct HostNetworkTimeline: Identifiable, Equatable, Sendable {
    var id: String { host }
    let host: String
    var transport: TransportKind
    var state: ConnectionHealthState
    var reconnectCount: Int
    var probeCount: Int
    var errorCount: Int
    var lastUpdated: Date
    var samples: RingBuffer<NetworkSample>

    mutating func record(
        transport: TransportKind?,
        state newState: ConnectionHealthState?,
        rttMs: Double?,
        isError: Bool,
        incrementReconnect: Bool,
        timestamp: Date
    ) {
        if let transport {
            self.transport = transport
        }
        if let newState {
            self.state = newState
        }
        if incrementReconnect {
            self.reconnectCount += 1
        }
        if rttMs != nil || isError {
            self.probeCount += 1
        }
        if isError {
            self.errorCount += 1
        }
        self.lastUpdated = timestamp
        self.samples.append(NetworkSample(
            timestamp: timestamp,
            rttMs: rttMs,
            isError: isError,
            state: self.state
        ))
    }

    static func == (lhs: HostNetworkTimeline, rhs: HostNetworkTimeline) -> Bool {
        lhs.host == rhs.host &&
            lhs.transport == rhs.transport &&
            lhs.state == rhs.state &&
            lhs.reconnectCount == rhs.reconnectCount &&
            lhs.probeCount == rhs.probeCount &&
            lhs.errorCount == rhs.errorCount &&
            lhs.lastUpdated == rhs.lastUpdated &&
            lhs.samples.elements == rhs.samples.elements
    }

    var latestRttMs: Double? {
        samples.elements.reversed().compactMap(\.rttMs).first
    }

    var rttSummary: (min: Double, avg: Double, p95: Double, max: Double)? {
        let rtts = samples.elements.compactMap(\.rttMs).sorted()
        guard !rtts.isEmpty else { return nil }
        let sum = rtts.reduce(0, +)
        let p95Idx = min(rtts.count - 1, Int((Double(rtts.count - 1) * 0.95).rounded()))
        return (rtts[0], sum / Double(rtts.count), rtts[p95Idx], rtts[rtts.count - 1])
    }
}

struct GPUSample: Equatable, Sendable {
    let timestamp: Date
    let frameTimeMs: Double?
    let fps: Double
    let allocatedBytes: UInt64
}

struct GPUDeviceInfo: Equatable, Sendable {
    let deviceName: String
    let hasUnifiedMemory: Bool
    let recommendedMaxWorkingSetBytes: UInt64
    let currentAllocatedBytes: UInt64
    let grayAtlasDescription: String
    let colorAtlasDescription: String?
    let isPulsePipelineCompiled: Bool
    let commitCount: UInt64
}

struct HostSyncState: Identifiable, Equatable, Sendable {
    var id: String { host }
    let host: String
    let isLocal: Bool
    let connectionState: ConnectionHealthState
    let transport: TransportKind
    let phaseLabel: String
    let protocolVersion: String?
    let buildId: String?
    let capabilitiesCount: Int
    let paneCount: Int
    let layoutRevision: UInt64?
    let lastSyncAt: Date?
}

struct SyncStatusSnapshot: Equatable, Sendable {
    var updatedAt: Date
    var hosts: [HostSyncState]
    var tailscaleState: String
    var tailscaleHTTPS: String
    var tailscaleDetail: String?
    var pushRelayConfigured: Bool
    var pendingPushRevokesCount: Int
    var pairedDevicesCount: Int?
    var activeForwardsCount: Int
    var handoffsCount: Int

    static let empty = SyncStatusSnapshot(
        updatedAt: Date(),
        hosts: [],
        tailscaleState: "unknown",
        tailscaleHTTPS: "unavailable",
        tailscaleDetail: nil,
        pushRelayConfigured: false,
        pendingPushRevokesCount: 0,
        pairedDevicesCount: nil,
        activeForwardsCount: 0,
        handoffsCount: 0
    )
}

struct DiagnosticsSnapshot: Sendable {
    let events: [DiagnosticEventRecord]
    let totalEventsRecorded: UInt64
    let networkTimelines: [HostNetworkTimeline]
    let gpuDevice: GPUDeviceInfo?
    let gpuSamples: [GPUSample]
    let syncStatus: SyncStatusSnapshot
}

// MARK: - Thread-Safe Bounded Collector

/// Collects runtime telemetry from daemon RPCs, events, network timelines, Metal GPU stats, and
/// sync health using strictly bounded ring buffers under an unfair lock. Safe to call from any thread.
final class DiagnosticsCollector: Sendable {
    static let shared = DiagnosticsCollector()

    static let defaultMaxEvents = 512
    static let defaultMaxNetworkSamplesPerHost = 240
    static let defaultMaxGPUSamples = 240
    static let defaultMaxHosts = 64

    static let maxHostScalars = 128
    static let maxKindScalars = 64
    static let maxSummaryScalars = 256
    static let maxTailscaleDetailScalars = 512

    private struct State: Sendable {
        var nextEventID: UInt64 = 1
        var events: RingBuffer<DiagnosticEventRecord>
        var networkByHost: [String: HostNetworkTimeline] = [:]
        var gpuDevice: GPUDeviceInfo?
        var gpuSamples: RingBuffer<GPUSample>
        var syncStatus: SyncStatusSnapshot = .empty
    }

    let maxEvents: Int
    let maxNetworkSamplesPerHost: Int
    let maxGPUSamples: Int
    let maxHosts: Int

    private let lock: OSAllocatedUnfairLock<State>

    init(
        maxEvents: Int = DiagnosticsCollector.defaultMaxEvents,
        maxNetworkSamplesPerHost: Int = DiagnosticsCollector.defaultMaxNetworkSamplesPerHost,
        maxGPUSamples: Int = DiagnosticsCollector.defaultMaxGPUSamples,
        maxHosts: Int = DiagnosticsCollector.defaultMaxHosts
    ) {
        self.maxEvents = max(1, maxEvents)
        self.maxNetworkSamplesPerHost = max(1, maxNetworkSamplesPerHost)
        self.maxGPUSamples = max(1, maxGPUSamples)
        self.maxHosts = max(1, maxHosts)
        self.lock = OSAllocatedUnfairLock(initialState: State(
            events: RingBuffer<DiagnosticEventRecord>(capacity: max(1, maxEvents)),
            gpuSamples: RingBuffer<GPUSample>(capacity: max(1, maxGPUSamples))
        ))
    }

    private static func bound(_ value: String, maxScalars: Int) -> String {
        guard value.unicodeScalars.count > maxScalars else { return value }
        return String(value.unicodeScalars.prefix(maxScalars))
    }

    func recordEvent(
        direction: DiagnosticEventRecord.Direction,
        host: String,
        kind: String,
        durationMs: Double? = nil,
        byteCount: Int? = nil,
        isError: Bool = false,
        summary: String = "",
        timestamp: Date = Date()
    ) {
        let normalizedHost = Self.bound(host.isEmpty ? localHost : host, maxScalars: Self.maxHostScalars)
        let boundedKind = Self.bound(kind, maxScalars: Self.maxKindScalars)
        let boundedSummary = Self.bound(summary, maxScalars: Self.maxSummaryScalars)
        lock.withLock { state in
            let id = state.nextEventID
            state.nextEventID &+= 1
            state.events.append(DiagnosticEventRecord(
                id: id,
                timestamp: timestamp,
                direction: direction,
                host: normalizedHost,
                kind: boundedKind,
                durationMs: durationMs,
                byteCount: byteCount,
                isError: isError,
                summary: boundedSummary
            ))
        }
    }

    func recordRPC(
        host: String,
        method: String,
        durationMs: Double?,
        rxBytes: Int? = nil,
        isError: Bool,
        summary: String = "",
        timestamp: Date = Date()
    ) {
        recordEvent(
            direction: .response,
            host: host,
            kind: method,
            durationMs: durationMs,
            byteCount: rxBytes,
            isError: isError,
            summary: summary,
            timestamp: timestamp
        )
    }

    func recordNetworkSample(
        host: String,
        transport: TransportKind? = nil,
        state newState: ConnectionHealthState? = nil,
        rttMs: Double? = nil,
        isError: Bool = false,
        incrementReconnect: Bool = false,
        timestamp: Date = Date()
    ) {
        let normalizedHost = Self.bound(host.isEmpty ? localHost : host, maxScalars: Self.maxHostScalars)
        let sampleLimit = maxNetworkSamplesPerHost
        let hostLimit = maxHosts

        lock.withLock { state in
            if state.networkByHost[normalizedHost] == nil {
                if state.networkByHost.count >= hostLimit {
                    // Evict the oldest non-local host (or oldest host if all are non-local and full).
                    let candidate = state.networkByHost.values
                        .filter { $0.host != localHost }
                        .min(by: { $0.lastUpdated < $1.lastUpdated })
                        ?? state.networkByHost.values.min(by: { $0.lastUpdated < $1.lastUpdated })
                    if let victim = candidate {
                        state.networkByHost.removeValue(forKey: victim.host)
                    }
                }
                let defaultTransport: TransportKind = normalizedHost == localHost ? .unix : .unknown
                state.networkByHost[normalizedHost] = HostNetworkTimeline(
                    host: normalizedHost,
                    transport: transport ?? defaultTransport,
                    state: newState ?? .disconnected,
                    reconnectCount: 0,
                    probeCount: 0,
                    errorCount: 0,
                    lastUpdated: timestamp,
                    samples: RingBuffer<NetworkSample>(capacity: sampleLimit)
                )
            }

            // Mutate dictionary storage in-place to avoid COW copies of RingBuffer storage under the lock.
            state.networkByHost[normalizedHost]?.record(
                transport: transport,
                state: newState,
                rttMs: rttMs,
                isError: isError,
                incrementReconnect: incrementReconnect,
                timestamp: timestamp
            )
        }
    }

    func recordGPUSample(
        frameTimeMs: Double?,
        fps: Double,
        allocatedBytes: UInt64 = 0,
        timestamp: Date = Date()
    ) {
        let clampedFrameMs = frameTimeMs.map { max(0, $0) }
        lock.withLock { state in
            state.gpuSamples.append(GPUSample(
                timestamp: timestamp,
                frameTimeMs: clampedFrameMs,
                fps: max(0, fps),
                allocatedBytes: allocatedBytes
            ))
        }
    }

    func updateGPUDeviceInfo(_ info: GPUDeviceInfo?) {
        lock.withLock { state in
            state.gpuDevice = info
        }
    }

    func updateSyncStatus(_ status: SyncStatusSnapshot) {
        var bounded = status
        if let detail = bounded.tailscaleDetail {
            bounded.tailscaleDetail = Self.bound(detail, maxScalars: Self.maxTailscaleDetailScalars)
        }
        if bounded.hosts.count > maxHosts {
            var trimmed: [HostSyncState] = []
            trimmed.reserveCapacity(maxHosts)
            if let local = bounded.hosts.first(where: { $0.host == localHost }) {
                trimmed.append(local)
            }
            for h in bounded.hosts where h.host != localHost && trimmed.count < maxHosts {
                trimmed.append(h)
            }
            bounded.hosts = trimmed
        }
        let finalStatus = bounded
        lock.withLock { state in
            state.syncStatus = finalStatus
        }
    }

    func snapshot() -> DiagnosticsSnapshot {
        let (events, totalEvents, rawTimelines, gpuDevice, gpuSamples, syncStatus) = lock.withLock { state in
            (
                state.events.elements,
                state.events.totalAppended,
                Array(state.networkByHost.values),
                state.gpuDevice,
                state.gpuSamples.elements,
                state.syncStatus
            )
        }
        let timelines = rawTimelines.sorted { lhs, rhs in
            if lhs.host == localHost { return true }
            if rhs.host == localHost { return false }
            return lhs.host.localizedCaseInsensitiveCompare(rhs.host) == .orderedAscending
        }
        return DiagnosticsSnapshot(
            events: events,
            totalEventsRecorded: totalEvents,
            networkTimelines: timelines,
            gpuDevice: gpuDevice,
            gpuSamples: gpuSamples,
            syncStatus: syncStatus
        )
    }

    func clearEvents() {
        lock.withLock { state in
            state.events.removeAll()
        }
    }

    func clearAll() {
        lock.withLock { state in
            state.events.removeAll()
            state.networkByHost.removeAll()
            state.gpuSamples.removeAll()
        }
    }
}

// MARK: - Live Snapshot Sampling (MainActor)

@MainActor
enum DiagnosticsSampler {
    private static var lastGPUCommitCount: UInt64?
    private static var lastGPUSampleTime: CFTimeInterval?

    private static let cachedFallbackDeviceInfo: GPUDeviceInfo? = {
        guard let fallback = MTLCreateSystemDefaultDevice() else { return nil }
        return GPUDeviceInfo(
            deviceName: fallback.name,
            hasUnifiedMemory: fallback.hasUnifiedMemory,
            recommendedMaxWorkingSetBytes: fallback.recommendedMaxWorkingSetSize,
            currentAllocatedBytes: UInt64(max(0, fallback.currentAllocatedSize)),
            grayAtlasDescription: "unavailable",
            colorAtlasDescription: nil,
            isPulsePipelineCompiled: false,
            commitCount: 0
        )
    }()

    /// Collects current GPU/Metal, glyph atlas, and sync status snapshots without blocking.
    static func captureLiveMetrics(collector: DiagnosticsCollector = .shared) {
        captureGPU(collector: collector)
        captureSync(collector: collector)
    }

    static func captureGPU(collector: DiagnosticsCollector = .shared) {
        let now = CACurrentMediaTime()
        if let ctx = MetalContext.shared {
            let dev = ctx.device
            let commitCount = ctx.commitCount
            let allocated = UInt64(max(0, dev.currentAllocatedSize))

            let cachedAtlases = FontShaper.cachedAtlasSummaries()
            let preferredScale = NSScreen.main?.backingScaleFactor ?? 2
            let chosenAtlas = cachedAtlases.first(where: { abs($0.scale - preferredScale) < 0.01 })
                ?? cachedAtlases.last
            let grayDesc = chosenAtlas?.gray ?? "uninitialized"
            let colorDesc = chosenAtlas?.color

            collector.updateGPUDeviceInfo(GPUDeviceInfo(
                deviceName: dev.name,
                hasUnifiedMemory: dev.hasUnifiedMemory,
                recommendedMaxWorkingSetBytes: dev.recommendedMaxWorkingSetSize,
                currentAllocatedBytes: allocated,
                grayAtlasDescription: grayDesc,
                colorAtlasDescription: colorDesc,
                isPulsePipelineCompiled: ctx.isPulsePipelineCompiled,
                commitCount: commitCount
            ))

            if let prevCount = lastGPUCommitCount, let prevTime = lastGPUSampleTime {
                let dt = max(0.05, now - prevTime)
                let deltaCommits = commitCount >= prevCount ? commitCount - prevCount : 0
                let fps = Double(deltaCommits) / dt
                var frameMs: Double?
                if let cb = ctx.lastCommitted, cb.gpuStartTime > 0, cb.gpuEndTime > cb.gpuStartTime {
                    frameMs = (cb.gpuEndTime - cb.gpuStartTime) * 1000
                }
                collector.recordGPUSample(frameTimeMs: frameMs, fps: fps, allocatedBytes: allocated)
            }
            lastGPUCommitCount = commitCount
            lastGPUSampleTime = now
        } else if let fallback = cachedFallbackDeviceInfo {
            collector.updateGPUDeviceInfo(fallback)
        }
    }

    static func captureSync(
        collector: DiagnosticsCollector = .shared,
        pendingPushRevokesCount: Int? = nil
    ) {
        let sm = SessionManager.shared
        let core = Core.shared
        let remotes = Remotes.shared
        let now = Date()

        var hosts: [HostSyncState] = []

        // Local daemon
        let localHello = core.isConnected(localHost) ? core.helloResponse(for: localHost) as? [String: Any] : nil
        let localPayload = (localHello?["Hello"] as? [String: Any]) ?? localHello
        let localPanes = sm.panes.values.filter { $0.key.host == localHost }.count
        let localCaps = (localPayload?["capabilities"] as? [Any])?.count ?? 0
        let localProto = jsonUInt64(localPayload?["protocol"]).map(String.init)
        let localBuild = jsonString(localPayload?["build"]) ?? Notices.shared.localDaemonBuild
        hosts.append(HostSyncState(
            host: localHost,
            isLocal: true,
            connectionState: core.isConnected(localHost) ? .connected : .disconnected,
            transport: .unix,
            phaseLabel: core.isConnected(localHost) ? "connected" : "disconnected",
            protocolVersion: localProto,
            buildId: localBuild,
            capabilitiesCount: localCaps,
            paneCount: localPanes,
            layoutRevision: sm.layoutRevision > 0 ? sm.layoutRevision : nil,
            lastSyncAt: core.isConnected(localHost) ? now : nil
        ))

        // Remote hosts
        let allRemoteNames = Set(sm.config.remoteNames)
            .union(remotes.statuses.keys)
            .union(core.connectedRemotes)
            .sorted()

        for host in allRemoteNames {
            let status = remotes.statuses[host]
            let isConn = core.isConnected(host)
            let connState: ConnectionHealthState
            if isConn {
                connState = .connected
            } else if status?.phase == "connecting" || status?.phase == "reconnecting" {
                connState = .reconnecting
            } else {
                connState = .disconnected
            }
            let transport = TransportKind(remoteTransport: status?.transport)
            let hello = isConn ? core.helloResponse(for: host) as? [String: Any] : nil
            let payload = (hello?["Hello"] as? [String: Any]) ?? hello
            let caps = (payload?["capabilities"] as? [Any])?.count ?? 0
            let proto = jsonUInt64(payload?["protocol"]).map(String.init)
            let build = jsonString(payload?["build"]) ?? status?.remoteBuild
            let paneCount = sm.panes.values.filter { $0.key.host == host }.count
            let layoutRev = sm.remoteLayoutStates[host]?.revision

            hosts.append(HostSyncState(
                host: host,
                isLocal: false,
                connectionState: connState,
                transport: transport,
                phaseLabel: isConn ? "connected" : (status?.label ?? "disconnected"),
                protocolVersion: proto,
                buildId: build,
                capabilitiesCount: caps,
                paneCount: paneCount,
                layoutRevision: layoutRev,
                lastSyncAt: isConn ? now : nil
            ))
        }

        let ts = TailscaleService.shared.status
        let tsState = ts?.label ?? (TailscaleService.shared.unavailable != nil ? "Unavailable" : "Unknown")
        let tsHTTPS = ts?.https ?? "unavailable"
        let relayConfigured = !(sm.config.push.relay ?? "").isEmpty
        // Uses cached in-memory count so @MainActor never blocks on disk I/O at 1 Hz.
        let pendingRevokes = pendingPushRevokesCount ?? PhonePairing.PendingPushRevokesStore.shared.cachedPendingCount

        collector.updateSyncStatus(SyncStatusSnapshot(
            updatedAt: now,
            hosts: hosts,
            tailscaleState: tsState,
            tailscaleHTTPS: tsHTTPS,
            tailscaleDetail: ts?.detail,
            pushRelayConfigured: relayConfigured,
            pendingPushRevokesCount: pendingRevokes,
            pairedDevicesCount: nil,
            activeForwardsCount: remotes.forwards.count,
            handoffsCount: remotes.handoffs.count
        ))
    }
}

// MARK: - Sanitized Debug Info Formatter

struct DebugEnvironmentSnapshot: Sendable {
    var appVersion: String
    var buildId: String
    var osVersion: String
    var cpuArch: String
    var screenSummary: String
    var activeWindowCount: Int
    var activePaneCount: Int
    var privateHostnames: [String]
}

enum DebugInfoFormatter {
    private static let stopWords: Set<String> = [
        "local", "localhost", "host", "hosts", "macos", "darwin", "thurm",
        "unix", "ssh", "tailnet", "direct", "unknown", "connected",
        "disconnected", "reconnecting", "error", "metal", "apple", "ok",
        "id", "os", "ms", "rx", "tx", "ip", "mb", "gb", "vs", "ui", "io",
        "cpu", "gpu", "fps", "none", "yes", "no", "on", "off",
    ]

    /// Generates a concise, privacy-sanitized Markdown debug report from the live app & collector.
    @MainActor
    static func buildCurrentReport(
        collector: DiagnosticsCollector = .shared,
        environmentProvider: (() -> DebugEnvironmentSnapshot)? = nil
    ) -> String {
        let env: DebugEnvironmentSnapshot
        if let environmentProvider {
            env = environmentProvider()
        } else {
            DiagnosticsSampler.captureLiveMetrics(collector: collector)
            env = liveEnvironmentSnapshot()
        }
        return format(
            snapshot: collector.snapshot(),
            appVersion: env.appVersion,
            buildId: env.buildId,
            osVersion: env.osVersion,
            cpuArch: env.cpuArch,
            screenSummary: env.screenSummary,
            activeWindowCount: env.activeWindowCount,
            activePaneCount: env.activePaneCount,
            privateHostnames: env.privateHostnames
        )
    }

    @MainActor
    private static func liveEnvironmentSnapshot() -> DebugEnvironmentSnapshot {
        let sm = SessionManager.shared
        var privateHosts: [String] = []
        privateHosts.append(contentsOf: sm.config.remoteNames)
        for status in Remotes.shared.statuses.values {
            privateHosts.append(status.name)
            privateHosts.append(status.host)
        }
        if let ts = TailscaleService.shared.status {
            if !ts.hostname.isEmpty { privateHosts.append(ts.hostname) }
            if let dns = ts.dnsName, !dns.isEmpty { privateHosts.append(dns) }
            if let tailnet = ts.tailnet, !tailnet.isEmpty { privateHosts.append(tailnet) }
            if let account = ts.account, !account.isEmpty { privateHosts.append(account) }
            if let controlHost = URL(string: ts.controlURL)?.host, !controlHost.isEmpty {
                privateHosts.append(controlHost)
            }
            if let urlStr = ts.url, let urlHost = URL(string: urlStr)?.host, !urlHost.isEmpty {
                privateHosts.append(urlHost)
            }
            for u in ts.hostURLs + ts.nodeURLs {
                if let h = URL(string: u)?.host, !h.isEmpty { privateHosts.append(h) }
            }
        }
        if let relay = sm.config.push.relay, let url = URL(string: relay), let relayHost = url.host {
            privateHosts.append(relayHost)
        }
        privateHosts.append(ProcessInfo.processInfo.hostName)
        if let localized = Host.current().localizedName { privateHosts.append(localized) }

        let appVersion = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "unknown"
        let osVersion = ProcessInfo.processInfo.operatingSystemVersionString
        let cpuArch: String = {
            #if arch(arm64)
            return "arm64"
            #elseif arch(x86_64)
            return "x86_64"
            #else
            return "unknown"
            #endif
        }()
        let screens = NSScreen.screens
        let screenSummary = screens.isEmpty
            ? "0 screens"
            : "\(screens.count) (\(screens.map { String(format: "%.1fx", $0.backingScaleFactor) }.joined(separator: ", ")))"

        return DebugEnvironmentSnapshot(
            appVersion: appVersion,
            buildId: Core.buildId,
            osVersion: osVersion,
            cpuArch: cpuArch,
            screenSummary: screenSummary,
            activeWindowCount: sm.liveControllers.count,
            activePaneCount: sm.panes.count,
            privateHostnames: privateHosts
        )
    }

    /// Formats a `DiagnosticsSnapshot` into a sanitized Markdown diagnostic report.
    static func format(
        snapshot: DiagnosticsSnapshot,
        appVersion: String,
        buildId: String,
        osVersion: String,
        cpuArch: String,
        screenSummary: String,
        activeWindowCount: Int,
        activePaneCount: Int,
        privateHostnames: [String] = []
    ) -> String {
        // Anonymize non-local host labels before formatting.
        var hostAlias: [String: String] = [localHost: "local"]
        var remoteIndex = 1
        func alias(for rawHost: String) -> String {
            if rawHost == localHost || rawHost.isEmpty { return "local" }
            if let existing = hostAlias[rawHost] { return existing }
            let assigned = "remote-\(remoteIndex)"
            remoteIndex += 1
            hostAlias[rawHost] = assigned
            return assigned
        }
        for h in snapshot.syncStatus.hosts { _ = alias(for: h.host) }
        for t in snapshot.networkTimelines { _ = alias(for: t.host) }
        for e in snapshot.events { _ = alias(for: e.host) }

        let allPrivateHosts = privateHostnames + hostAlias.keys.filter { !$0.isEmpty && $0 != localHost }

        var lines: [String] = []
        lines.append("## Thurm Diagnostics")
        lines.append("- **Thurm:** \(appVersion) (build `\(buildId)`)")
        lines.append("- **macOS:** \(osVersion) (\(cpuArch))")
        lines.append("- **Screens:** \(screenSummary)")
        lines.append("- **Session:** \(activeWindowCount) windows, \(activePaneCount) panes, \(snapshot.syncStatus.hosts.count) hosts")

        if let gpu = snapshot.gpuDevice {
            let memMB = gpu.recommendedMaxWorkingSetBytes / (1024 * 1024)
            let allocMB = gpu.currentAllocatedBytes / (1024 * 1024)
            lines.append("- **Metal GPU:** \(gpu.deviceName) (unified: \(gpu.hasUnifiedMemory ? "yes" : "no"), allocated: \(allocMB) MiB / \(memMB) MiB max, commits: \(gpu.commitCount))")
            lines.append("- **Glyph Atlas:** gray \(gpu.grayAtlasDescription)\(gpu.colorAtlasDescription.map { ", color \($0)" } ?? "")")
        }
        if !snapshot.gpuSamples.isEmpty {
            let avgFps = snapshot.gpuSamples.map(\.fps).reduce(0, +) / Double(snapshot.gpuSamples.count)
            let frameTimes = snapshot.gpuSamples.compactMap(\.frameTimeMs)
            if frameTimes.isEmpty {
                lines.append(String(format: "- **GPU Aggregate (%d samples):** avg %.1f fps, frame time n/a",
                                    snapshot.gpuSamples.count, avgFps))
            } else {
                let avgFrameMs = frameTimes.reduce(0, +) / Double(frameTimes.count)
                let maxFrameMs = frameTimes.max() ?? 0
                lines.append(String(format: "- **GPU Aggregate (%d samples):** avg %.1f fps, avg %.2f ms, max %.2f ms",
                                    snapshot.gpuSamples.count, avgFps, avgFrameMs, maxFrameMs))
            }
        }

        lines.append("")
        lines.append("### Hosts & Sync")
        for h in snapshot.syncStatus.hosts {
            let label = alias(for: h.host)
            let proto = h.protocolVersion ?? "?"
            let rev = h.layoutRevision.map { " rev=\($0)" } ?? ""
            lines.append("- `\(label)`: \(h.phaseLabel) (\(h.transport.label)), proto=\(proto), caps=\(h.capabilitiesCount), panes=\(h.paneCount)\(rev)")
        }
        lines.append("- **Tailscale:** \(snapshot.syncStatus.tailscaleState) (https=\(snapshot.syncStatus.tailscaleHTTPS))")
        lines.append("- **Push Relay:** \(snapshot.syncStatus.pushRelayConfigured ? "configured" : "none"), pending revokes=\(snapshot.syncStatus.pendingPushRevokesCount), forwards=\(snapshot.syncStatus.activeForwardsCount), handoffs=\(snapshot.syncStatus.handoffsCount)")

        if !snapshot.networkTimelines.isEmpty {
            lines.append("")
            lines.append("### Network Aggregates")
            for tl in snapshot.networkTimelines {
                let label = alias(for: tl.host)
                let rttText: String
                if let stats = tl.rttSummary {
                    rttText = String(format: "rtt avg=%.1fms p95=%.1fms max=%.1fms", stats.avg, stats.p95, stats.max)
                } else {
                    rttText = "rtt=n/a"
                }
                lines.append("- `\(label)` (\(tl.transport.label), \(tl.state.rawValue)): \(rttText), probes=\(tl.probeCount), errors=\(tl.errorCount), reconnects=\(tl.reconnectCount)")
            }
        }

        let errors = snapshot.events.filter(\.isError).suffix(10)
        lines.append("")
        lines.append("### Recent RPC/Event Errors (\(errors.count))")
        if errors.isEmpty {
            lines.append("- None")
        } else {
            for ev in errors {
                let hostLabel = alias(for: ev.host)
                let dur = ev.durationMs.map { String(format: " (%.1f ms)", $0) } ?? ""
                let sanitizedSummary = redactForcedHostnames(ev.summary, hosts: allPrivateHosts)
                let msg = sanitizedSummary.isEmpty ? "" : ": \(sanitizedSummary)"
                lines.append("- [\(ev.direction.label)] `\(hostLabel)` \(ev.kind)\(dur)\(msg)")
            }
        }

        let raw = lines.joined(separator: "\n")
        return sanitize(raw, privateHostnames: allPrivateHosts)
    }

    /// Redacts configured/known private hostnames regardless of `stopWords` (e.g., a remote named
    /// `"direct"` or `"ssh"`), for free-text runtime fields before template interpolation.
    static func redactForcedHostnames(_ input: String, hosts: [String]) -> String {
        var text = input
        let normalized = normalizePrivateHostnames(hosts, applyStopWords: false)
        for host in normalized {
            let escaped = NSRegularExpression.escapedPattern(for: host)
            text = replacingRegex(
                "(?<![A-Za-z0-9_-])\(escaped)(?![A-Za-z0-9_-])",
                in: text,
                with: "<redacted-host>",
                options: [.caseInsensitive]
            )
        }
        return text
    }

    /// Deterministically redacts private hostnames, `.ts.net`/`.local` domains, non-loopback
    /// IPv4/IPv6 addresses, user home paths, bearer tokens, HMAC signatures, SSH/PGP private keys,
    /// secret key/value pairs, cookies, emails, and URL credentials.
    static func sanitize(_ input: String, privateHostnames: [String] = []) -> String {
        var text = input

        // 1. Multi-line PEM/PGP private key blocks, then truncated PEM/PGP blocks (headers + base64 lines).
        text = replacingRegex(
            #"-----BEGIN [A-Z0-9 -]*PRIVATE KEY[A-Z0-9 -]*-----[\s\S]*?-----END [A-Z0-9 -]*PRIVATE KEY[A-Z0-9 -]*-----"#,
            in: text,
            with: "<redacted-private-key>"
        )
        text = replacingRegex(
            #"-----BEGIN [A-Z0-9 -]*PRIVATE KEY[A-Z0-9 -]*-----(?:[ \t]*[^\r\n]*)?(?:\r?\n(?:(?:Proc-Type|DEK-Info|Version|Comment|Hash|Charset):[^\r\n]*|[A-Za-z0-9+/=]{12,}|=[A-Za-z0-9+/]{4}|[ \t]*(?=\r?\n(?:[A-Za-z0-9+/=]{12,}|=[A-Za-z0-9+/]{4}|(?:Proc-Type|DEK-Info|Version|Comment|Hash|Charset):))))*"#,
            in: text,
            with: "<redacted-private-key>"
        )

        // 2. Home directory paths (/Users/<name>, /home/<name>, and current home dir).
        let currentHome = FileManager.default.homeDirectoryForCurrentUser.path
        if currentHome.count > 1, currentHome != "/" {
            let escapedHome = NSRegularExpression.escapedPattern(for: currentHome)
            text = replacingRegex(
                "\(escapedHome)(?=/|\\s|$|[:;,\"')\\]}`>])",
                in: text,
                with: "~"
            )
        }
        text = replacingRegex(#"/Users/[^/\s:,"')\]}`>]+(?=/|\s|$|[:;,"')\]}`>])"#, in: text, with: "~")
        text = replacingRegex(#"/home/[^/\s:,"')\]}`>]+(?=/|\s|$|[:;,"')\]}`>])"#, in: text, with: "~")

        // 3. Sensitive URL query & fragment parameters (?token=..., &secret=..., #token=..., ?d=..., etc.).
        text = replacingRegex(
            #"([?&#](?:token|secret|password|passwd|pwd|passphrase|key|api_key|apikey|access_token|refresh_token|auth|sig|signature|code|d|credential|session|auth_key)=)([^&#\s"'`]+)"#,
            in: text,
            with: "$1<redacted>",
            options: [.caseInsensitive]
        )

        // 4. Tailscale auth/API keys.
        text = replacingRegex(
            #"\btskey-[a-z]+-[A-Za-z0-9_-]+"#,
            in: text,
            with: "<redacted-token>",
            options: [.caseInsensitive]
        )

        // 5. Authorization, Proxy-Authorization, Cookie/Set-Cookie, X-API-Key, X-Thurm-Signature headers & JSON fields.
        text = replacingRegex(
            #""((?:Proxy-)?Authorization|Set-Cookie|Cookie|X-Thurm-Signature|X-API-Key)"\s*:\s*"[^"]*""#,
            in: text,
            with: "\"$1\": \"<redacted>\"",
            options: [.caseInsensitive]
        )
        text = replacingRegex(
            #"\b(Proxy-Authorization|Authorization)\s*[:=]\s*(?:(?:Bearer|Basic|Token|HMAC)\s+)?(?:"[^"\r\n]+"|'[^'\r\n]+'|[^\s,;\"'\]}]+)"#,
            in: text,
            with: "$1: <redacted>",
            options: [.caseInsensitive]
        )
        text = replacingRegex(
            #"\bBearer\s+[A-Za-z0-9._~+/=-]{6,}"#,
            in: text,
            with: "Bearer <redacted>",
            options: [.caseInsensitive]
        )
        text = replacingRegex(
            #"\b(Set-Cookie|Cookie)\s*[:=]\s*[^\r\n]+"#,
            in: text,
            with: "$1: <redacted>",
            options: [.caseInsensitive]
        )
        text = replacingRegex(
            #"\b(X-Thurm-Signature|X-API-Key)\s*([:=])\s*[^\s,;\"'\]}]+"#,
            in: text,
            with: "$1$2<redacted>",
            options: [.caseInsensitive]
        )

        // 6. Generic secret key=value and JSON "key": "value" patterns.
        let secretKeys = "password|passwd|pwd|passphrase|access_token|refresh_token|hmac_secret|device_secret|client_secret|private_key|signing_key|secret_key|auth_token|auth_key|api_key|apikey|token|secret|key"
        text = replacingRegex(
            "\"(\(secretKeys))\"\\s*:\\s*\"[^\"]*\"",
            in: text,
            with: "\"$1\": \"<redacted>\"",
            options: [.caseInsensitive]
        )
        text = replacingRegex(
            "\\b(\(secretKeys))\\s*([:=])\\s*\"[^\"]*\"",
            in: text,
            with: "$1$2\"<redacted>\"",
            options: [.caseInsensitive]
        )
        text = replacingRegex(
            "\\b(\(secretKeys))\\s*([:=])\\s*'[^']*'",
            in: text,
            with: "$1$2'<redacted>'",
            options: [.caseInsensitive]
        )
        text = replacingRegex(
            "\\b(\(secretKeys))\\s*([:=])\\s*([^\\s,;\"')\\]}&]+)",
            in: text,
            with: "$1$2<redacted>",
            options: [.caseInsensitive]
        )

        // 7. URL userinfo credentials (scheme://user:pass@host) and bare SSH/email user(:pass)@host.
        text = replacingRegex(
            #"([A-Za-z][A-Za-z0-9+.-]*://)([^\s/@]+)@"#,
            in: text,
            with: "$1<redacted>@"
        )
        text = redactBareUserAtHost(in: text)

        // 8. Tailscale (.ts.net), mDNS (.local), and private internal domains (including '_' in labels).
        text = replacingRegex(
            #"(?<![A-Za-z0-9_-])(?:[A-Za-z0-9_](?:[A-Za-z0-9_-]{0,61}[A-Za-z0-9_])?\.)+(?:ts\.net|local|internal|lan|home\.arpa|localdomain)\b"#,
            in: text,
            with: "<redacted-host>",
            options: [.caseInsensitive]
        )

        // 9. Explicit private hostnames (normalized, longest first, boundary-safe).
        let expandedHosts = normalizePrivateHostnames(privateHostnames)
        for host in expandedHosts {
            let escaped = NSRegularExpression.escapedPattern(for: host)
            text = replacingRegex(
                "(?<![A-Za-z0-9_-])\(escaped)(?![A-Za-z0-9_-])",
                in: text,
                with: "<redacted-host>",
                options: [.caseInsensitive]
            )
        }

        // 10. Non-loopback IPv6 addresses (before IPv4 so IPv4-mapped IPv6 like ::ffff:192.168.1.5 redacts cleanly).
        text = redactIPv6(in: text)

        // 11. Non-loopback IPv4 addresses (preserving 127.0.0.1).
        text = redactIPv4(in: text)

        return text
    }

    private static func normalizePrivateHostnames(_ rawList: [String], applyStopWords: Bool = true) -> [String] {
        var expanded: Set<String> = []
        for raw in rawList {
            var item = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !item.isEmpty else { continue }
            if let at = item.lastIndex(of: "@") {
                item = String(item[item.index(after: at)...])
            }
            if item.hasPrefix("["), let close = item.firstIndex(of: "]") {
                item = String(item[item.index(after: item.startIndex)..<close])
            } else if let colon = item.lastIndex(of: ":"),
                      item[item.index(after: colon)...].allSatisfy(\.isNumber),
                      item[..<colon].contains(":") == false {
                item = String(item[..<colon])
            }
            while item.hasSuffix(".") {
                item.removeLast()
            }
            if !item.isEmpty {
                expanded.insert(item)
                if item.lowercased().hasSuffix(".local") {
                    let stem = String(item.dropLast(".local".count))
                    if !stem.isEmpty {
                        expanded.insert(stem)
                    }
                }
            }
        }
        return expanded
            .filter { host in
                let lower = host.lowercased()
                guard host.count >= 2,
                      lower != "local",
                      lower != "localhost",
                      host != "127.0.0.1",
                      host != "::1"
                else { return false }
                if applyStopWords && stopWords.contains(lower) {
                    return false
                }
                return true
            }
            .sorted { $0.count > $1.count }
    }

    private static func replacingRegex(
        _ pattern: String,
        in text: String,
        with template: String,
        options: NSRegularExpression.Options = []
    ) -> String {
        guard let regex = try? NSRegularExpression(pattern: pattern, options: options) else {
            return text
        }
        let range = NSRange(text.startIndex..<text.endIndex, in: text)
        return regex.stringByReplacingMatches(in: text, options: [], range: range, withTemplate: template)
    }

    private static func redactBareUserAtHost(in text: String) -> String {
        let pattern = #"(?<![A-Za-z0-9._%+-])([A-Za-z0-9._%+-]+(?::[^\s@/]+)?)@([A-Za-z0-9.\-\[\]:]+)"#
        guard let regex = try? NSRegularExpression(pattern: pattern) else { return text }
        let ns = text as NSString
        let matches = regex.matches(in: text, range: NSRange(location: 0, length: ns.length))
        guard !matches.isEmpty else { return text }

        let result = NSMutableString(string: text)
        for match in matches.reversed() {
            let userRange = match.range(at: 1)
            let hostRange = match.range(at: 2)
            let user = ns.substring(with: userRange)
            let host = ns.substring(with: hostRange)
            if user == "<redacted>" {
                continue
            }
            let (hostOnly, portSuffix): (String, String) = {
                if !host.hasPrefix("["), let colon = host.lastIndex(of: ":"),
                   host[host.index(after: colon)...].allSatisfy(\.isNumber),
                   host[..<colon].contains(":") == false {
                    return (String(host[..<colon]), String(host[colon...]))
                }
                return (host, "")
            }()
            let lowerHost = hostOnly.lowercased()
            let replacementHost: String
            if lowerHost == "localhost" || lowerHost == "127.0.0.1" || lowerHost == "::1" || lowerHost == "[::1]" {
                replacementHost = hostOnly + portSuffix
            } else {
                replacementHost = "<redacted-host>" + portSuffix
            }
            result.replaceCharacters(in: match.range, with: "<redacted>@\(replacementHost)")
        }
        return result as String
    }

    private static func redactIPv4(in text: String) -> String {
        let pattern = #"(?<![0-9.])(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})(?![0-9]|\.[0-9])"#
        guard let regex = try? NSRegularExpression(pattern: pattern) else { return text }
        let ns = text as NSString
        let matches = regex.matches(in: text, range: NSRange(location: 0, length: ns.length))
        guard !matches.isEmpty else { return text }

        let result = NSMutableString(string: text)
        for match in matches.reversed() {
            let ip = ns.substring(with: match.range)
            guard (1...4).allSatisfy({ idx in
                guard let octet = Int(ns.substring(with: match.range(at: idx))) else { return false }
                return (0...255).contains(octet)
            }) else { continue }
            if ip == "127.0.0.1" { continue }
            result.replaceCharacters(in: match.range, with: "<redacted-ip>")
        }
        return result as String
    }

    private static func redactIPv6(in text: String) -> String {
        let pattern = #"(?<![A-Za-z0-9])\[?[0-9A-Fa-f:.]+:[0-9A-Fa-f:.]*(?:%[A-Za-z0-9._-]+)?\]?"#
        guard let regex = try? NSRegularExpression(pattern: pattern) else { return text }
        let ns = text as NSString
        let matches = regex.matches(in: text, range: NSRange(location: 0, length: ns.length))
        guard !matches.isEmpty else { return text }

        let result = NSMutableString(string: text)
        for match in matches.reversed() {
            var effectiveRange = match.range
            var raw = ns.substring(with: effectiveRange)

            let bracketed: Bool
            if raw.hasPrefix("[") && raw.hasSuffix("]") && effectiveRange.length >= 2 {
                bracketed = true
                raw.removeFirst()
                raw.removeLast()
                effectiveRange.location += 1
                effectiveRange.length -= 2
            } else {
                bracketed = false
                if raw.hasPrefix("[") && effectiveRange.length > 1 {
                    raw.removeFirst()
                    effectiveRange.location += 1
                    effectiveRange.length -= 1
                }
                if raw.hasSuffix("]") && effectiveRange.length > 1 {
                    raw.removeLast()
                    effectiveRange.length -= 1
                }
            }

            while effectiveRange.length > 1
                && (raw.hasSuffix(".") || (raw.hasSuffix(":") && (!raw.hasSuffix("::") || raw.hasSuffix(":::"))))
            {
                raw.removeLast()
                effectiveRange.length -= 1
            }
            if !bracketed && effectiveRange.length > 1 && raw.hasPrefix(":") && !raw.hasPrefix("::") {
                raw.removeFirst()
                effectiveRange.location += 1
                effectiveRange.length -= 1
            }

            var inner = raw
            if let pct = inner.firstIndex(of: "%") {
                inner = String(inner[..<pct])
            }
            // Must have at least 2 colons and parse strictly via inet_pton(AF_INET6).
            guard inner.filter({ $0 == ":" }).count >= 2 else { continue }
            var addr = in6_addr()
            let valid = inner.withCString { cstr in
                Darwin.inet_pton(AF_INET6, cstr, &addr) == 1
            }
            guard valid else { continue }
            if inner == "::1" { continue }

            if bracketed {
                // Replace the full [addr] range including brackets cleanly.
                let fullBracketedRange = NSRange(location: effectiveRange.location - 1, length: effectiveRange.length + 2)
                result.replaceCharacters(in: fullBracketedRange, with: "[<redacted-ip>]")
            } else {
                result.replaceCharacters(in: effectiveRange, with: "<redacted-ip>")
            }
        }
        return result as String
    }
}

// MARK: - Testable Clipboard Exporter

@MainActor
enum DebugInfoExporter {
    @discardableResult
    static func copyDebugInfo(
        collector: DiagnosticsCollector = .shared,
        environmentProvider: (() -> DebugEnvironmentSnapshot)? = nil,
        pasteboardWriter: (String) -> Void = { PasteboardCache.shared.writeString($0) }
    ) -> String {
        let report = DebugInfoFormatter.buildCurrentReport(
            collector: collector,
            environmentProvider: environmentProvider
        )
        pasteboardWriter(report)
        return report
    }
}
