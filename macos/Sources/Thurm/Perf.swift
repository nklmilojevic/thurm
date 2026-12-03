import Metal
import os
import QuartzCore

private final class PerfAsyncSink: Sendable {
    struct AsyncWindowData: Sendable {
        var gpuMs: [Double] = []
        var submitToGpuDoneMs: [Double] = []
        var keyToPresentedMs: [Double] = []
    }

    private let data = OSAllocatedUnfairLock<[PaneKey: AsyncWindowData]>(initialState: [:])

    func recordGPUCompletion(pane: PaneKey, gpuDurationMs: Double?, submitToDoneMs: Double) {
        data.withLock { map in
            var entry = map[pane, default: AsyncWindowData()]
            if let gpuDurationMs {
                entry.gpuMs.append(gpuDurationMs)
            }
            entry.submitToGpuDoneMs.append(submitToDoneMs)
            map[pane] = entry
        }
    }

    func recordPresentation(pane: PaneKey, keyToPresentedMs: [Double]) {
        guard !keyToPresentedMs.isEmpty else { return }
        data.withLock { map in
            var entry = map[pane, default: AsyncWindowData()]
            entry.keyToPresentedMs.append(contentsOf: keyToPresentedMs)
            map[pane] = entry
        }
    }

    func drain() -> [PaneKey: AsyncWindowData] {
        data.withLock { map in
            let out = map
            map.removeAll(keepingCapacity: true)
            return out
        }
    }
}

private final class PerfLogWriter: Sendable {
    private let queue = DispatchQueue(label: "dev.thurm.perf-log", qos: .utility)
    private let path: String
    // Accessed exclusively on `queue` (and closed in `deinit`).
    private nonisolated(unsafe) var handle: FileHandle?
    private nonisolated(unsafe) var opened = false

    init(path: String) {
        self.path = path
    }

    deinit {
        let h = handle
        handle = nil
        try? h?.close()
    }

    func enqueue(_ job: @escaping @Sendable () -> [String]) {
        queue.async { [self] in
            let lines = job()
            guard !lines.isEmpty else { return }
            writeLines(lines)
        }
    }

    func flushSync() {
        queue.sync {}
    }

    private func ensureHandle() -> FileHandle? {
        if opened { return handle }
        opened = true
        if !FileManager.default.fileExists(atPath: path) {
            FileManager.default.createFile(atPath: path, contents: nil)
        }
        if let h = FileHandle(forWritingAtPath: path) {
            h.seekToEndOfFile()
            handle = h
        }
        return handle
    }

    private func writeLines(_ lines: [String]) {
        let text = lines.joined(separator: "\n") + "\n"
        guard let data = text.data(using: .utf8), let h = ensureHandle() else { return }
        try? h.write(contentsOf: data)
    }
}

/// Frame timing, logged once a second when `THURM_PERF=1` is set in the app's environment:
/// display ticks, frames rendered, clean frames skipped, new daemon frames shown, and percentiles.
/// Written to `$THURM_PERF_LOG` (default /tmp/thurm-perf.log) on a background utility queue.
@MainActor
final class Perf {
    nonisolated static let enabled = ProcessInfo.processInfo.environment["THURM_PERF"] == "1"
    static let shared = Perf()
    /// `THURM_RENDER=tick`: draw on display-link ticks instead of waking immediately from
    /// `frameArrived()`, for A/B comparisons.
    /// `THURM_PERF_IGNORE_OCCLUSION=1`: keep drawing while covered (measuring with the screen locked).
    nonisolated static let ignoreOcclusion = ProcessInfo.processInfo.environment["THURM_PERF_IGNORE_OCCLUSION"] == "1"
    nonisolated static let tickRendering = ProcessInfo.processInfo.environment["THURM_RENDER"] == "tick"

    private struct Stats: Sendable {
        var ticks = 0
        var renders = 0
        var skippedClean = 0
        var newFrames = 0
        var renderTotal: Double = 0
        var renderMax: Double = 0
        var lastGeneration: UInt64 = 0
        var lastSubmittedGeneration: UInt64 = 0
        var linkInterval: Double = 0
        var scrollEvents = 0
        var scrollLines = 0
        var wheelSends = 0
        var updateTotal: Double = 0
        var drawTotal: Double = 0
        var keys = 0
        /// Overlapping key press timestamps awaiting CPU frame draw (`rendered`) and presentation (`attachHandlers`).
        var pendingKeysForFrame: [CFTimeInterval] = []
        var pendingKeysForPresent: [CFTimeInterval] = []
        var keyFrameSamples: [Double] = []
        var keyToArrivalSamples: [Double] = []
        var arrivalToRenderSamples: [Double] = []
        /// Gaps between consecutive new frames, in display ticks: 1, 2, 3+.
        var gaps = [0, 0, 0]
        var lastNewFrameTick = 0
        var tickCount = 0
        var arrivals = 0
        var multiArrivalRenders = 0
        var lastNewFrameTime: CFTimeInterval = 0
        var intervals: [Double] = []
    }

    private struct WindowSnapshot: Sendable {
        var ticks: Int
        var renders: Int
        var skippedClean: Int
        var newFrames: Int
        var renderTotal: Double
        var renderMax: Double
        var linkInterval: Double
        var scrollEvents: Int
        var scrollLines: Int
        var wheelSends: Int
        var updateTotal: Double
        var drawTotal: Double
        var keys: Int
        var keyFrameSamples: [Double]
        var keyToArrivalSamples: [Double]
        var arrivalToRenderSamples: [Double]
        var gaps: [Int]
        var arrivals: Int
        var multiArrivalRenders: Int
        var intervals: [Double]
    }

    private nonisolated static let maxPendingKeys = 256

    private var stats: [PaneKey: Stats] = [:]
    private var windowStart: CFTimeInterval
    private let asyncSink = PerfAsyncSink()
    private let writer: PerfLogWriter
    private let nowProvider: @Sendable () -> CFTimeInterval
    private nonisolated(unsafe) var flushTimer: DispatchSourceTimer?

    private convenience init() {
        let env = ProcessInfo.processInfo.environment
        self.init(
            logPath: env["THURM_PERF_LOG"] ?? "/tmp/thurm-perf.log",
            enabled: Perf.enabled,
            now: { CACurrentMediaTime() }
        )
    }

    internal init(logPath: String, enabled: Bool, now: @escaping @Sendable () -> CFTimeInterval = { CACurrentMediaTime() }) {
        self.writer = PerfLogWriter(path: logPath)
        self.nowProvider = now
        self.windowStart = now()
        if enabled {
            let timer = DispatchSource.makeTimerSource(queue: .main)
            timer.schedule(deadline: .now() + .seconds(1), repeating: .seconds(1))
            timer.setEventHandler { [weak self] in
                MainActor.assumeIsolated {
                    self?.flushIfDue()
                }
            }
            timer.resume()
            self.flushTimer = timer
        }
    }

    deinit {
        flushTimer?.cancel()
        flushTimer = nil
    }

    nonisolated static func percentiles(_ samples: [Double]) -> (p50: Double, p95: Double, p99: Double, avg: Double, max: Double) {
        guard !samples.isEmpty else { return (0, 0, 0, 0, 0) }
        let sorted = samples.sorted()
        let count = sorted.count
        func quantile(_ p: Double) -> Double {
            let idx = min(count - 1, max(0, Int((Double(count - 1) * p).rounded())))
            return sorted[idx]
        }
        let sum = sorted.reduce(0, +)
        return (
            p50: quantile(0.50),
            p95: quantile(0.95),
            p99: quantile(0.99),
            avg: sum / Double(count),
            max: sorted[count - 1]
        )
    }

    func key(pane: PaneKey) {
        let t = nowProvider()
        var s = stats[pane, default: Stats()]
        s.keys += 1
        if s.pendingKeysForFrame.count >= Self.maxPendingKeys { s.pendingKeysForFrame.removeFirst() }
        if s.pendingKeysForPresent.count >= Self.maxPendingKeys { s.pendingKeysForPresent.removeFirst() }
        s.pendingKeysForFrame.append(t)
        s.pendingKeysForPresent.append(t)
        stats[pane] = s
    }

    func tick(pane: PaneKey, link: CADisplayLink) {
        stats[pane, default: Stats()].ticks += 1
        stats[pane]?.tickCount += 1
        stats[pane]?.linkInterval = link.targetTimestamp - link.timestamp
        flushIfDue()
    }

    func scrollEvent(pane: PaneKey, lines: Int) {
        stats[pane, default: Stats()].scrollEvents += 1
        stats[pane]?.scrollLines += abs(lines)
    }

    func wheelSent(pane: PaneKey) {
        stats[pane, default: Stats()].wheelSends += 1
    }

    func skippedClean(pane: PaneKey) {
        stats[pane, default: Stats()].skippedClean += 1
        flushIfDue()
    }

    /// Time spent pulling the grid (`update`) and building + encoding (`draw`) in one render.
    func split(pane: PaneKey, update: Double, draw: Double) {
        stats[pane]?.updateTotal += update * 1000
        stats[pane]?.drawTotal += draw * 1000
    }

    func attachHandlers(pane: PaneKey, generation: UInt64, renderStart: CFTimeInterval,
                        commands: MTLCommandBuffer, drawable: any CAMetalDrawable) {
        var s = stats[pane, default: Stats()]
        var claimedKeys: [CFTimeInterval] = []
        if generation != s.lastSubmittedGeneration {
            if !s.pendingKeysForPresent.isEmpty {
                claimedKeys = s.pendingKeysForPresent
                s.pendingKeysForPresent.removeAll(keepingCapacity: true)
            }
            s.lastSubmittedGeneration = generation
            stats[pane] = s
        }
        let sink = self.asyncSink
        let submitTime = nowProvider()
        let nowFn = self.nowProvider
        commands.addCompletedHandler { cb in
            let doneTime = nowFn()
            let gpuMs: Double? = (cb.gpuStartTime > 0 && cb.gpuEndTime > cb.gpuStartTime)
                ? (cb.gpuEndTime - cb.gpuStartTime) * 1000
                : nil
            sink.recordGPUCompletion(pane: pane,
                                     gpuDurationMs: gpuMs,
                                     submitToDoneMs: max(0, (doneTime - submitTime) * 1000))
        }
        if !claimedKeys.isEmpty {
            let keys = claimedKeys
            drawable.addPresentedHandler { presented in
                let fallbackTime = nowFn()
                let presentedAt = presented.presentedTime > 0 ? presented.presentedTime : fallbackTime
                let samples = keys.map { max(0, (presentedAt - $0) * 1000) }
                sink.recordPresentation(pane: pane, keyToPresentedMs: samples)
            }
        }
    }

    func rendered(pane: PaneKey, start: CFTimeInterval, generation: UInt64) {
        let finished = nowProvider()
        let ms = max(0, (finished - start) * 1000)
        var s = stats[pane, default: Stats()]
        s.renders += 1
        s.renderTotal += ms
        s.renderMax = max(s.renderMax, ms)
        if let a = Core.shared.takeArrivals(pane) {
            s.arrivals += a.count
            if a.count > 1 { s.multiArrivalRenders += 1 }
            s.arrivalToRenderSamples.append(max(0, (finished - a.last) * 1000))
            if !s.pendingKeysForFrame.isEmpty {
                for keyTime in s.pendingKeysForFrame {
                    s.keyToArrivalSamples.append(max(0, (a.first - keyTime) * 1000))
                }
            }
        }
        if generation != s.lastGeneration {
            if s.lastNewFrameTime > 0, finished - s.lastNewFrameTime < 0.1 {
                s.intervals.append((finished - s.lastNewFrameTime) * 1000)
            }
            s.lastNewFrameTime = finished
            s.newFrames += 1
            s.lastGeneration = generation
            let gap = s.tickCount - s.lastNewFrameTick
            if gap >= 1 && gap <= 6 { s.gaps[min(gap, 3) - 1] += 1 }
            s.lastNewFrameTick = s.tickCount
            if !s.pendingKeysForFrame.isEmpty {
                for keyTime in s.pendingKeysForFrame {
                    s.keyFrameSamples.append(max(0, (finished - keyTime) * 1000))
                }
                s.pendingKeysForFrame.removeAll(keepingCapacity: true)
            }
        }
        stats[pane] = s
        // The display link is paused while idle and output is drawn outside it.
        flushIfDue()
    }

    internal func flushNowForTesting() {
        flushWindow(force: true)
        writer.flushSync()
    }

    private func flushIfDue() {
        flushWindow(force: false)
    }

    private func flushWindow(force: Bool) {
        let now = nowProvider()
        let secs = now - windowStart
        guard force || secs >= 1 else { return }
        let safeSecs = max(0.001, secs)
        let asyncData = asyncSink.drain()

        var snapshots: [(PaneKey, WindowSnapshot)] = []
        var allPanes = Set(stats.keys)
        allPanes.formUnion(asyncData.keys)
        for pane in allPanes.sorted(by: { $0.id < $1.id }) {
            let s = stats[pane] ?? Stats()
            let a = asyncData[pane]
            let hasAsync = a.map { !$0.gpuMs.isEmpty || !$0.submitToGpuDoneMs.isEmpty || !$0.keyToPresentedMs.isEmpty } ?? false
            guard s.renders > 0 || s.skippedClean > 0 || hasAsync else { continue }
            snapshots.append((pane, WindowSnapshot(
                ticks: s.ticks,
                renders: s.renders,
                skippedClean: s.skippedClean,
                newFrames: s.newFrames,
                renderTotal: s.renderTotal,
                renderMax: s.renderMax,
                linkInterval: s.linkInterval,
                scrollEvents: s.scrollEvents,
                scrollLines: s.scrollLines,
                wheelSends: s.wheelSends,
                updateTotal: s.updateTotal,
                drawTotal: s.drawTotal,
                keys: s.keys,
                keyFrameSamples: s.keyFrameSamples,
                keyToArrivalSamples: s.keyToArrivalSamples,
                arrivalToRenderSamples: s.arrivalToRenderSamples,
                gaps: s.gaps,
                arrivals: s.arrivals,
                multiArrivalRenders: s.multiArrivalRenders,
                intervals: s.intervals
            )))
        }

        for key in stats.keys {
            stats[key]?.ticks = 0
            stats[key]?.renders = 0
            stats[key]?.skippedClean = 0
            stats[key]?.newFrames = 0
            stats[key]?.renderTotal = 0
            stats[key]?.renderMax = 0
            stats[key]?.scrollEvents = 0
            stats[key]?.scrollLines = 0
            stats[key]?.wheelSends = 0
            stats[key]?.updateTotal = 0
            stats[key]?.drawTotal = 0
            stats[key]?.keys = 0
            stats[key]?.keyFrameSamples.removeAll(keepingCapacity: true)
            stats[key]?.keyToArrivalSamples.removeAll(keepingCapacity: true)
            stats[key]?.arrivalToRenderSamples.removeAll(keepingCapacity: true)
            stats[key]?.gaps = [0, 0, 0]
            stats[key]?.arrivals = 0
            stats[key]?.multiArrivalRenders = 0
            stats[key]?.intervals.removeAll(keepingCapacity: true)
        }
        windowStart = now

        guard !snapshots.isEmpty else { return }
        let windowSnapshots = snapshots
        writer.enqueue {
            var lines: [String] = []
            lines.reserveCapacity(windowSnapshots.count * 2)
            for (pane, s) in windowSnapshots {
                let async = asyncData[pane] ?? PerfAsyncSink.AsyncWindowData()
                let iv = s.intervals
                let mean = iv.isEmpty ? 0 : iv.reduce(0, +) / Double(iv.count)
                let sd = iv.isEmpty ? 0 : (iv.map { ($0 - mean) * ($0 - mean) }.reduce(0, +) / Double(iv.count)).squareRoot()
                lines.append(String(format: "pacing pane %llu: new-frame interval mean %.2f ms sd %.2f ms (n=%d)",
                                    pane.id, mean, sd, iv.count))

                let n = Double(max(1, s.renders))
                let kf = Perf.percentiles(s.keyFrameSamples)
                let kp = Perf.percentiles(async.keyToPresentedMs)
                let gpuSamples = !async.gpuMs.isEmpty ? async.gpuMs : async.submitToGpuDoneMs
                let gpu = Perf.percentiles(gpuSamples)
                let ka = Perf.percentiles(s.keyToArrivalSamples)
                let ar = Perf.percentiles(s.arrivalToRenderSamples)

                lines.append(String(
                    format: "perf pane %llu: ticks %.0f/s (link %.2f ms) renders %.0f/s skipped %.0f/s new frames %.0f/s render avg %.2f ms (grid %.2f, draw %.2f) max %.2f ms | scroll events %.0f/s lines %.0f/s wheel sends %.0f/s | keys %.0f/s key->frame p50 %.1f p95 %.1f p99 %.1f avg %.1f max %.1f ms | key->presented p50 %.1f p95 %.1f p99 %.1f avg %.1f max %.1f ms (n=%d) | gpu p50 %.2f p95 %.2f avg %.2f max %.2f ms (n=%d) | frame gaps 1:%d 2:%d 3+:%d | daemon frames %.0f/s (renders with >1: %d) key->arrival p50 %.1f avg %.1f max %.1f, arrival->render p50 %.1f avg %.1f max %.1f ms",
                    pane.id,
                    Double(s.ticks) / safeSecs,
                    s.linkInterval * 1000,
                    Double(s.renders) / safeSecs,
                    Double(s.skippedClean) / safeSecs,
                    Double(s.newFrames) / safeSecs,
                    s.renders > 0 ? s.renderTotal / n : 0,
                    s.renders > 0 ? s.updateTotal / n : 0,
                    s.renders > 0 ? s.drawTotal / n : 0,
                    s.renderMax,
                    Double(s.scrollEvents) / safeSecs,
                    Double(s.scrollLines) / safeSecs,
                    Double(s.wheelSends) / safeSecs,
                    Double(s.keys) / safeSecs,
                    kf.p50, kf.p95, kf.p99, kf.avg, kf.max,
                    kp.p50, kp.p95, kp.p99, kp.avg, kp.max, async.keyToPresentedMs.count,
                    gpu.p50, gpu.p95, gpu.avg, gpu.max, gpuSamples.count,
                    s.gaps[0], s.gaps[1], s.gaps[2],
                    Double(s.arrivals) / safeSecs,
                    s.multiArrivalRenders,
                    ka.p50, ka.avg, ka.max,
                    ar.p50, ar.avg, ar.max
                ))
            }
            return lines
        }
    }
}
