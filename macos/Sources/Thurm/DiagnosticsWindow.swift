import AppKit
import Combine
import QuartzCore
import SwiftUI

// MARK: - Window Controller

enum DiagnosticsTab: String, CaseIterable, Identifiable {
    case events = "API & Events"
    case network = "Network"
    case gpu = "GPU"
    case sync = "Sync"

    var id: String { rawValue }

    var symbol: String {
        switch self {
        case .events: return "list.bullet.rectangle"
        case .network: return "network"
        case .gpu: return "cpu"
        case .sync: return "arrow.triangle.2.circlepath"
        }
    }
}

/// Hosts the reusable Diagnostics Inspector window and runs a 1 Hz refresh timer strictly while
/// the window is visible, unminiaturized, and the application is unhidden.
@MainActor
final class DiagnosticsWindowController: NSObject, NSWindowDelegate {
    static let shared = DiagnosticsWindowController()

    private let collector: DiagnosticsCollector
    private let probePings: Bool
    private let autosaveFrame: Bool
    private var window: NSWindow?
    let store: DiagnosticsStore
    private nonisolated(unsafe) var refreshTimer: Timer?
    private nonisolated(unsafe) var observers: [NSObjectProtocol] = []
    private var inFlightPings: Set<HostId> = []
    private var appIsHidden = false

    init(
        collector: DiagnosticsCollector = .shared,
        probePings: Bool = true,
        autosaveFrame: Bool = true
    ) {
        self.collector = collector
        self.probePings = probePings
        self.autosaveFrame = autosaveFrame
        self.store = DiagnosticsStore(collector: collector)
        super.init()
        installAppObservers()
    }

    deinit {
        refreshTimer?.invalidate()
        refreshTimer = nil
        let nc = NotificationCenter.default
        for observer in observers {
            nc.removeObserver(observer)
        }
        observers.removeAll()
    }

    var isVisible: Bool { window?.isVisible == true }
    var hasActiveRefreshTimer: Bool { refreshTimer != nil }

    func show() {
        if window == nil { buildWindow() }
        appIsHidden = NSApp.isHidden
        refreshNow()
        window?.makeKeyAndOrderFront(nil)
        if !appIsHidden && window?.isMiniaturized != true {
            startRefreshTimer()
        }
    }

    func hide() {
        stopRefreshTimer()
        window?.orderOut(nil)
    }

    func close() {
        stopRefreshTimer()
        window?.close()
    }

    func stopTimersForTermination() {
        stopRefreshTimer()
    }

    func windowWillClose(_ notification: Notification) {
        stopRefreshTimer()
    }

    func windowWillMiniaturize(_ notification: Notification) {
        stopRefreshTimer()
    }

    func windowDidDeminiaturize(_ notification: Notification) {
        guard isVisible, !appIsHidden else { return }
        refreshNow()
        startRefreshTimer()
    }

    /// Exposed for deterministic lifecycle testing.
    func handleAppDidHide() {
        appIsHidden = true
        stopRefreshTimer()
    }

    /// Exposed for deterministic lifecycle testing.
    func handleAppDidUnhide() {
        appIsHidden = false
        guard isVisible, window?.isMiniaturized != true else { return }
        refreshNow()
        startRefreshTimer()
    }

    private func installAppObservers() {
        let nc = NotificationCenter.default
        let hideObs = nc.addObserver(
            forName: NSApplication.didHideNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.handleAppDidHide() }
        }
        let unhideObs = nc.addObserver(
            forName: NSApplication.didUnhideNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.handleAppDidUnhide() }
        }
        let termObs = nc.addObserver(
            forName: NSApplication.willTerminateNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.stopTimersForTermination() }
        }
        observers = [hideObs, unhideObs, termObs]
    }

    private func buildWindow() {
        let controller = NSHostingController(rootView: DiagnosticsView(store: store))
        controller.sizingOptions = []
        let w = NSWindow(contentViewController: controller)
        w.title = "Diagnostics"
        w.styleMask = [.titled, .closable, .miniaturizable, .resizable]
        w.isReleasedWhenClosed = false
        w.toolbarStyle = .unified
        w.setContentSize(NSSize(width: 880, height: 580))
        w.contentMinSize = NSSize(width: 680, height: 420)
        if autosaveFrame {
            if !w.setFrameUsingName("DiagnosticsWindow") { w.center() }
            w.setFrameAutosaveName("DiagnosticsWindow")
        } else {
            w.center()
        }
        w.delegate = self
        window = w
    }

    private func startRefreshTimer() {
        guard refreshTimer == nil else { return }
        let timer = Timer(timeInterval: 1.0, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.tick()
            }
        }
        timer.tolerance = 0.2
        RunLoop.main.add(timer, forMode: .common)
        refreshTimer = timer
    }

    private func stopRefreshTimer() {
        refreshTimer?.invalidate()
        refreshTimer = nil
    }

    private func tick() {
        guard isVisible, window?.isMiniaturized != true, !appIsHidden else {
            stopRefreshTimer()
            return
        }
        refreshNow()
    }

    func refreshNow() {
        DiagnosticsSampler.captureLiveMetrics(collector: collector)
        if probePings {
            probeConnectedHosts()
        }
        store.refresh()
    }

    /// Never probes `localHost`: local desktop connections do not enable keepalive, and sending
    /// `Request::Ping` to `thurmd` permanently latches `DESKTOP_SILENCE` eviction (60 s).
    static func hostsToProbe(connectedRemotes: [HostId], isConnected: (HostId) -> Bool) -> [HostId] {
        connectedRemotes.filter { $0 != localHost && isConnected($0) }
    }

    private func probeConnectedHosts() {
        let hosts = Self.hostsToProbe(
            connectedRemotes: Core.shared.connectedRemotes,
            isConnected: { Core.shared.isConnected($0) }
        )
        for host in hosts where !inFlightPings.contains(host) {
            inFlightPings.insert(host)
            let epoch = Core.shared.connectionEpoch(for: host)
            let start = CACurrentMediaTime()
            let transport: TransportKind? = Remotes.shared.statuses[host].map {
                switch $0.transport {
                case "tailnet": return .tailnet
                case "ssh": return .ssh
                case "direct": return .direct
                default: return .unknown
                }
            }
            Core.shared.requestAsync(object: "Ping", host: host, timeout: 2) { [weak self] resp in
                guard let self else { return }
                self.inFlightPings.remove(host)
                let elapsedMs = max(0, (CACurrentMediaTime() - start) * 1000)
                let stillSameEpoch = Core.shared.connectionEpoch(for: host) == epoch
                let ok = resp != nil && (resp as? [String: Any])?["error"] == nil
                self.collector.recordRPC(
                    host: host,
                    method: "Ping",
                    durationMs: elapsedMs,
                    isError: !ok,
                    summary: ok ? "ok" : (stillSameEpoch ? "timeout/error" : "disconnected")
                )
                if stillSameEpoch {
                    self.collector.recordNetworkSample(
                        host: host,
                        transport: transport,
                        state: ok ? .connected : .reconnecting,
                        rttMs: ok ? elapsedMs : nil,
                        isError: !ok
                    )
                }
            }
        }
    }
}

// MARK: - Observable Store

@MainActor
final class DiagnosticsStore: ObservableObject {
    @Published var selectedTab: DiagnosticsTab = .events
    @Published private(set) var snapshot: DiagnosticsSnapshot
    @Published var eventSearchText = ""
    @Published var directionFilter: DiagnosticEventRecord.Direction?
    @Published var errorsOnly = false
    @Published private(set) var copiedFeedback = false

    private let collector: DiagnosticsCollector
    private var copyResetTask: Task<Void, Never>?

    init(collector: DiagnosticsCollector = .shared) {
        self.collector = collector
        self.snapshot = collector.snapshot()
    }

    deinit {
        copyResetTask?.cancel()
    }

    func refresh() {
        snapshot = collector.snapshot()
    }

    func clearAll() {
        collector.clearAll()
        refresh()
    }

    func copyDebugInfo(reduceMotion: Bool) {
        _ = DebugInfoExporter.copyDebugInfo(collector: collector)
        copyResetTask?.cancel()
        if reduceMotion {
            copiedFeedback = true
        } else {
            withAnimation(.easeOut(duration: 0.15)) { copiedFeedback = true }
        }
        copyResetTask = Task { [weak self] in
            try? await Task.sleep(for: .seconds(1.5))
            guard !Task.isCancelled, let self else { return }
            if reduceMotion {
                self.copiedFeedback = false
            } else {
                withAnimation(.easeOut(duration: 0.2)) { self.copiedFeedback = false }
            }
        }
    }

    var filteredEvents: [DiagnosticEventRecord] {
        let query = eventSearchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return snapshot.events.reversed().filter { record in
            if let directionFilter, record.direction != directionFilter { return false }
            if errorsOnly && !record.isError { return false }
            if query.isEmpty { return true }
            return record.host.lowercased().contains(query) ||
                record.kind.lowercased().contains(query) ||
                record.summary.lowercased().contains(query)
        }
    }
}

// MARK: - Root SwiftUI View

@MainActor
struct DiagnosticsView: View {
    @ObservedObject var store: DiagnosticsStore
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        VStack(spacing: 0) {
            Group {
                switch store.selectedTab {
                case .events:
                    APIEventsTabView(store: store)
                case .network:
                    NetworkTabView(timelines: store.snapshot.networkTimelines)
                case .gpu:
                    GPUTabView(device: store.snapshot.gpuDevice, samples: store.snapshot.gpuSamples)
                case .sync:
                    SyncTabView(syncStatus: store.snapshot.syncStatus)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .toolbar {
            ToolbarItem(placement: .principal) {
                Picker("Section", selection: $store.selectedTab) {
                    ForEach(DiagnosticsTab.allCases) { tab in
                        Label(tab.rawValue, systemImage: tab.symbol).tag(tab)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
            }
            ToolbarItemGroup(placement: .primaryAction) {
                Button {
                    store.clearAll()
                } label: {
                    Label("Clear", systemImage: "trash")
                }
                .help("Clear recorded diagnostic samples")

                Button {
                    store.copyDebugInfo(reduceMotion: reduceMotion)
                } label: {
                    if store.copiedFeedback {
                        Label("Copied", systemImage: "checkmark.circle.fill")
                    } else {
                        Label("Copy Debug Info", systemImage: "doc.on.doc")
                    }
                }
                .help("Copy sanitized diagnostic report to clipboard")
            }
        }
    }
}

// MARK: - Tab 1: API & Events

@MainActor
private struct APIEventsTabView: View {
    @ObservedObject var store: DiagnosticsStore

    private static let timeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "HH:mm:ss.SSS"
        return f
    }()

    var body: some View {
        let rows = store.filteredEvents
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                HStack(spacing: 6) {
                    Image(systemName: "magnifyingglass")
                        .foregroundStyle(.secondary)
                    TextField("Filter host, method, or summary…", text: $store.eventSearchText)
                        .textFieldStyle(.plain)
                    if !store.eventSearchText.isEmpty {
                        Button {
                            store.eventSearchText = ""
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("Clear search")
                        .help("Clear search")
                    }
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 6, style: .continuous))

                Picker("Direction", selection: $store.directionFilter) {
                    Text("All").tag(DiagnosticEventRecord.Direction?.none)
                    ForEach(DiagnosticEventRecord.Direction.allCases, id: \.self) { dir in
                        Text(dir.label).tag(DiagnosticEventRecord.Direction?.some(dir))
                    }
                }
                .pickerStyle(.segmented)
                .frame(width: 210)
                .labelsHidden()
                .accessibilityLabel("Direction")

                Toggle("Errors", isOn: $store.errorsOnly)
                    .toggleStyle(.checkbox)

                Text("\(rows.count) / \(store.snapshot.events.count)")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)

            Divider()

            if rows.isEmpty {
                ContentUnavailableView(
                    "No Matching Events",
                    systemImage: "waveform.path.ecg",
                    description: Text("Daemon RPC requests, responses, and lifecycle events will appear here.")
                )
            } else {
                ScrollView {
                    LazyVStack(spacing: 0) {
                        ForEach(rows) { record in
                            HStack(spacing: 10) {
                                Text(Self.timeFormatter.string(from: record.timestamp))
                                    .font(.caption.monospacedDigit())
                                    .foregroundStyle(.secondary)
                                    .frame(width: 86, alignment: .leading)

                                Text(record.direction.label)
                                    .font(.caption2.weight(.semibold).monospaced())
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 2)
                                    .background(directionColor(record).opacity(0.16),
                                                in: RoundedRectangle(cornerRadius: 4, style: .continuous))
                                    .foregroundStyle(directionColor(record))
                                    .frame(width: 42)

                                Text(record.host)
                                    .font(.caption.monospaced())
                                    .foregroundStyle(.secondary)
                                    .lineLimit(1)
                                    .frame(width: 96, alignment: .leading)

                                Text(record.kind)
                                    .font(.callout.weight(.medium))
                                    .lineLimit(1)
                                    .frame(width: 150, alignment: .leading)

                                Text(record.summary)
                                    .font(.caption)
                                    .foregroundStyle(record.isError ? .red : .secondary)
                                    .lineLimit(1)
                                    .frame(maxWidth: .infinity, alignment: .leading)

                                if let ms = record.durationMs {
                                    Text(String(format: "%.1f ms", ms))
                                        .font(.caption.monospacedDigit())
                                        .foregroundStyle(.secondary)
                                        .frame(width: 68, alignment: .trailing)
                                } else {
                                    Spacer().frame(width: 68)
                                }

                                if let bytes = record.byteCount, bytes > 0 {
                                    Text("\(bytes) B")
                                        .font(.caption.monospacedDigit())
                                        .foregroundStyle(.tertiary)
                                        .frame(width: 58, alignment: .trailing)
                                } else {
                                    Spacer().frame(width: 58)
                                }
                            }
                            .padding(.horizontal, 14)
                            .padding(.vertical, 6)
                            Divider()
                        }
                    }
                }
            }
        }
    }

    private func directionColor(_ record: DiagnosticEventRecord) -> Color {
        if record.isError { return .red }
        switch record.direction {
        case .request: return .blue
        case .response: return .green
        case .event: return .orange
        }
    }
}

// MARK: - Tab 2: Network

@MainActor
private struct NetworkTabView: View {
    let timelines: [HostNetworkTimeline]

    var body: some View {
        if timelines.isEmpty {
            ContentUnavailableView(
                "No Network Samples Yet",
                systemImage: "network",
                description: Text("Probe and RPC latency samples appear for local and remote daemons while connected.")
            )
        } else {
            ScrollView {
                LazyVStack(spacing: 12) {
                    ForEach(timelines) { timeline in
                        NetworkHostCard(timeline: timeline)
                    }
                }
                .padding(16)
            }
        }
    }
}

@MainActor
private struct NetworkHostCard: View {
    let timeline: HostNetworkTimeline

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 10) {
                Circle()
                    .fill(stateColor)
                    .frame(width: 9, height: 9)
                Text(timeline.host)
                    .font(.headline)
                Text(timeline.transport.label)
                    .font(.caption.weight(.medium))
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2)
                    .background(.quaternary, in: Capsule())
                Text(timeline.state.label)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
                if let latest = timeline.latestRttMs {
                    Text(String(format: "%.1f ms", latest))
                        .font(.title3.weight(.semibold).monospacedDigit())
                }
            }

            let samples = timeline.samples.elements
            let rttValues = samples.compactMap(\.rttMs)
            let activitySamples = samples.filter { $0.rttMs != nil || $0.isError }

            HStack(spacing: 14) {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Probe & RPC Latency (ms)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    SparklineCanvas(values: rttValues, color: .blue, unit: "ms")
                        .frame(height: 58)
                }

                VStack(alignment: .leading, spacing: 4) {
                    Text("RPC Activity (OK / Error)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    ProbeActivityCanvas(samples: activitySamples)
                        .frame(height: 58)
                }
            }

            HStack(spacing: 18) {
                if let summary = timeline.rttSummary {
                    StatLabel(title: "Min / Avg", value: String(format: "%.1f / %.1f ms", summary.min, summary.avg))
                    StatLabel(title: "p95 / Max", value: String(format: "%.1f / %.1f ms", summary.p95, summary.max))
                } else {
                    StatLabel(title: "RTT", value: "No samples")
                }
                StatLabel(title: "Probes", value: "\(timeline.probeCount)")
                StatLabel(title: "Errors", value: "\(timeline.errorCount)")
                StatLabel(title: "Reconnects", value: "\(timeline.reconnectCount)")
                Spacer()
            }
        }
        .padding(14)
        .background(.background.secondary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .stroke(.separator.opacity(0.5), lineWidth: 1)
        )
    }

    private var stateColor: Color {
        switch timeline.state {
        case .connected: return .green
        case .reconnecting: return .orange
        case .disconnected: return .red
        }
    }
}

// MARK: - Tab 3: GPU

@MainActor
private struct GPUTabView: View {
    let device: GPUDeviceInfo?
    let samples: [GPUSample]

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                if let device {
                    VStack(alignment: .leading, spacing: 10) {
                        HStack {
                            Image(systemName: "cpu")
                                .foregroundStyle(.secondary)
                            Text(device.deviceName)
                                .font(.headline)
                            Spacer()
                            Text(device.hasUnifiedMemory ? "Unified Memory" : "Discrete GPU")
                                .font(.caption)
                                .padding(.horizontal, 8)
                                .padding(.vertical, 3)
                                .background(.quaternary, in: Capsule())
                        }

                        HStack(spacing: 20) {
                            StatLabel(title: "Allocated", value: formatBytes(device.currentAllocatedBytes))
                            StatLabel(title: "Max Working Set", value: formatBytes(device.recommendedMaxWorkingSetBytes))
                            StatLabel(title: "Committed Frames", value: "\(device.commitCount)")
                            StatLabel(title: "Pulse Shader", value: device.isPulsePipelineCompiled ? "Compiled" : "Lazy")
                        }

                        HStack(spacing: 20) {
                            StatLabel(title: "Gray Glyph Atlas", value: device.grayAtlasDescription)
                            StatLabel(title: "Color Glyph Atlas", value: device.colorAtlasDescription ?? "Unallocated")
                        }
                    }
                    .padding(14)
                    .background(.background.secondary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .stroke(.separator.opacity(0.5), lineWidth: 1)
                    )
                } else {
                    ContentUnavailableView(
                        "No Metal Device Info",
                        systemImage: "exclamationmark.triangle",
                        description: Text("Metal device metadata will appear once initialized.")
                    )
                }

                VStack(alignment: .leading, spacing: 10) {
                    let frameTimes = samples.compactMap(\.frameTimeMs)
                    let fpsValues = samples.map(\.fps)

                    HStack {
                        Text("Frame Timing & Throughput")
                            .font(.headline)
                        Spacer()
                        if let last = samples.last {
                            let msLabel = last.frameTimeMs.map { String(format: "%.2f ms", $0) } ?? "—"
                            Text(String(format: "%.1f fps · %@", last.fps, msLabel))
                                .font(.callout.monospacedDigit())
                                .foregroundStyle(.secondary)
                        }
                    }

                    HStack(spacing: 14) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("GPU Frame Time (ms)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            SparklineCanvas(values: frameTimes, color: .purple, unit: "ms")
                                .frame(height: 82)
                        }

                        VStack(alignment: .leading, spacing: 4) {
                            Text("Estimated FPS")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            SparklineCanvas(values: fpsValues, color: .green, unit: "fps")
                                .frame(height: 82)
                        }
                    }

                    if !samples.isEmpty {
                        let avgFps = fpsValues.reduce(0, +) / Double(fpsValues.count)
                        HStack(spacing: 20) {
                            StatLabel(title: "Samples", value: "\(samples.count)")
                            if !frameTimes.isEmpty {
                                let avgMs = frameTimes.reduce(0, +) / Double(frameTimes.count)
                                let maxMs = frameTimes.max() ?? 0
                                StatLabel(title: "Avg GPU", value: String(format: "%.2f ms", avgMs))
                                StatLabel(title: "Max GPU", value: String(format: "%.2f ms", maxMs))
                            } else {
                                StatLabel(title: "GPU Time", value: "—")
                            }
                            StatLabel(title: "Avg FPS", value: String(format: "%.1f", avgFps))
                        }
                    }
                }
                .padding(14)
                .background(.background.secondary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(.separator.opacity(0.5), lineWidth: 1)
                )
            }
            .padding(16)
        }
    }
}

// MARK: - Tab 4: Sync

@MainActor
private struct SyncTabView: View {
    let syncStatus: SyncStatusSnapshot

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                VStack(alignment: .leading, spacing: 10) {
                    Text("Tailscale, Relay & Mobile Sync")
                        .font(.headline)

                    HStack(spacing: 20) {
                        StatLabel(title: "Tailscale", value: syncStatus.tailscaleState)
                        StatLabel(title: "HTTPS", value: syncStatus.tailscaleHTTPS)
                        StatLabel(title: "Push Relay", value: syncStatus.pushRelayConfigured ? "Configured" : "Not configured")
                        StatLabel(title: "Pending Revokes", value: "\(syncStatus.pendingPushRevokesCount)")
                        StatLabel(title: "Forwards", value: "\(syncStatus.activeForwardsCount)")
                        StatLabel(title: "Handoffs", value: "\(syncStatus.handoffsCount)")
                    }

                    if let detail = syncStatus.tailscaleDetail, !detail.isEmpty {
                        Text(detail)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                .padding(14)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.background.secondary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(.separator.opacity(0.5), lineWidth: 1)
                )

                VStack(alignment: .leading, spacing: 8) {
                    Text("Daemon Hosts (\(syncStatus.hosts.count))")
                        .font(.headline)

                    if syncStatus.hosts.isEmpty {
                        Text("No host sync state recorded yet.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    } else {
                        ForEach(syncStatus.hosts) { host in
                            HStack(spacing: 12) {
                                Circle()
                                    .fill(host.connectionState == .connected ? .green : (host.connectionState == .reconnecting ? .orange : .red))
                                    .frame(width: 8, height: 8)
                                VStack(alignment: .leading, spacing: 2) {
                                    HStack(spacing: 6) {
                                        Text(host.host)
                                            .font(.callout.weight(.semibold))
                                        Text(host.transport.label)
                                            .font(.caption2)
                                            .padding(.horizontal, 6)
                                            .padding(.vertical, 1)
                                            .background(.quaternary, in: Capsule())
                                    }
                                    Text(host.phaseLabel)
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                                StatLabel(title: "Panes", value: "\(host.paneCount)")
                                StatLabel(title: "Proto", value: host.protocolVersion ?? "—")
                                StatLabel(title: "Caps", value: "\(host.capabilitiesCount)")
                                StatLabel(title: "Layout Rev", value: host.layoutRevision.map(String.init) ?? "—")
                            }
                            .padding(10)
                            .background(.background.secondary, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        }
                    }
                }
            }
            .padding(16)
        }
    }
}

// MARK: - Shared Components

@MainActor
private struct StatLabel: View {
    let title: String
    let value: String

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(.caption2)
                .foregroundStyle(.secondary)
            Text(value)
                .font(.callout.monospacedDigit())
                .lineLimit(1)
        }
    }
}

@MainActor
private struct ProbeActivityCanvas: View {
    let samples: [NetworkSample]

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: 6, style: .continuous)
                .fill(.quaternary.opacity(0.35))

            if samples.isEmpty {
                Text("Waiting for probes")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
            } else {
                Canvas { context, size in
                    let pad: CGFloat = 6
                    let w = max(1, size.width - pad * 2)
                    let h = max(1, size.height - pad * 2)
                    let count = samples.count
                    let slotW = w / CGFloat(max(1, count))
                    let barW = max(1.5, min(6.0, slotW * 0.72))
                    let maxRtt = max(samples.compactMap(\.rttMs).max() ?? 1.0, 1.0)

                    for (index, sample) in samples.enumerated() {
                        let x = pad + CGFloat(index) * slotW + (slotW - barW) / 2
                        let barH: CGFloat
                        let color: Color
                        if sample.isError {
                            barH = h * 0.85
                            color = .red
                        } else if let rtt = sample.rttMs {
                            barH = max(4, h * CGFloat(min(1.0, max(0.15, rtt / maxRtt))))
                            color = .teal
                        } else {
                            barH = h * 0.35
                            color = .teal
                        }
                        let rect = CGRect(x: x, y: pad + h - barH, width: barW, height: barH)
                        context.fill(Path(roundedRect: rect, cornerRadius: 1), with: .color(color.opacity(0.85)))
                    }
                }
            }
        }
        .accessibilityLabel("RPC activity chart")
    }
}

@MainActor
private struct SparklineCanvas: View {
    let values: [Double]
    let color: Color
    let unit: String

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: 6, style: .continuous)
                .fill(.quaternary.opacity(0.35))

            if values.isEmpty {
                Text("Waiting for samples")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
            } else {
                Canvas { context, size in
                    let pad: CGFloat = 6
                    let w = max(1, size.width - pad * 2)
                    let h = max(1, size.height - pad * 2)
                    let maxVal = max(values.max() ?? 1, 1e-6)
                    let minVal = min(values.min() ?? 0, 0)
                    let span = max(maxVal - minVal, 1e-6)

                    var stroke = Path()
                    var fill = Path()
                    let count = values.count

                    for (index, val) in values.enumerated() {
                        let x = count == 1
                            ? pad + w / 2
                            : pad + (CGFloat(index) / CGFloat(count - 1)) * w
                        let normalized = CGFloat((val - minVal) / span)
                        let y = pad + h * (1 - normalized)
                        let pt = CGPoint(x: x, y: y)
                        if index == 0 {
                            stroke.move(to: pt)
                            fill.move(to: CGPoint(x: x, y: pad + h))
                            fill.addLine(to: pt)
                        } else {
                            stroke.addLine(to: pt)
                            fill.addLine(to: pt)
                        }
                    }

                    if count == 1 {
                        let pt = CGPoint(x: pad + w / 2, y: pad + h * (1 - CGFloat((values[0] - minVal) / span)))
                        context.fill(Path(ellipseIn: CGRect(x: pt.x - 2.5, y: pt.y - 2.5, width: 5, height: 5)), with: .color(color))
                    } else {
                        let lastX = pad + w
                        fill.addLine(to: CGPoint(x: lastX, y: pad + h))
                        fill.closeSubpath()
                        context.fill(fill, with: .linearGradient(
                            Gradient(colors: [color.opacity(0.28), color.opacity(0.02)]),
                            startPoint: CGPoint(x: 0, y: pad),
                            endPoint: CGPoint(x: 0, y: pad + h)
                        ))
                        context.stroke(stroke, with: .color(color), lineWidth: 1.75)
                    }
                }
            }
        }
        .accessibilityLabel("\(unit) sparkline")
    }
}

private func formatBytes(_ bytes: UInt64) -> String {
    ByteCountFormatter.string(fromByteCount: Int64(clamping: bytes), countStyle: .binary)
}
