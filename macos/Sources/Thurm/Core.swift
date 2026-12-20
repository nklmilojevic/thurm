import Combine
import Foundation
import os
import QuartzCore
import CThurm

/// Receives daemon events, always on the main thread.
@MainActor
protocol CoreDelegate: AnyObject {
    func coreDidReceiveEvent(_ name: String, payload: Any?, host: HostId)
}

/// Identifies one connection. Passed as the C callback context so that events from an old,
/// already replaced connection (e.g. its late "Disconnected") can be ignored, and so events
/// and frames reach the right host's model.
/// Owned by the Rust client context and released by `coreTokenDropCallback` via
/// `thurm_client_set_ctx_drop`.
final class ConnectionToken: Sendable {
    let host: HostId
    let epoch: Int
    init(host: HostId, epoch: Int) {
        self.host = host
        self.epoch = epoch
    }
}

enum BoundedProcessResult: Equatable, Sendable {
    case exited(status: Int32, output: Data)
    case timedOut
    case outputLimitExceeded
    case launchFailed(String)
}

/// Runs a subprocess off any pipe-buffer deadlock with a hard wall-clock timeout
/// (`SIGTERM`, then `SIGKILL` after 100 ms) and a bounded stdout/stderr byte limit.
enum BoundedProcess {
    private static func makeTimespec(_ seconds: TimeInterval) -> timespec {
        let clamped = min(max(0.0, seconds), 86_400.0 * 365.0)
        let sec = Int(clamped)
        let nsec = min(999_999_999, max(0, Int((clamped - Double(sec)) * 1_000_000_000)))
        return timespec(tv_sec: sec, tv_nsec: nsec)
    }

    private static func setNonBlocking(_ fd: Int32) {
        let flags = Darwin.fcntl(fd, F_GETFL)
        if flags < 0 || Darwin.fcntl(fd, F_SETFL, flags | O_NONBLOCK) < 0 {
            let err = errno
            processLog.warning("failed to set O_NONBLOCK on pipe fd \(fd): errno \(err)")
        }
    }

    private static func waitForExit(kq: Int32, process: Process, exited: inout Bool, timeout: TimeInterval) {
        guard !exited else { return }
        if !process.isRunning {
            exited = true
            return
        }
        let deadline = ProcessInfo.processInfo.systemUptime + max(0, timeout)
        while !exited {
            if !process.isRunning {
                exited = true
                return
            }
            let remaining = deadline - ProcessInfo.processInfo.systemUptime
            if remaining <= 0 { return }
            var ev = kevent64_s()
            var ts = makeTimespec(remaining)
            let n = Darwin.kevent64(kq, nil, 0, &ev, 1, 0, &ts)
            if n > 0 {
                if ev.filter == Int16(EVFILT_PROC) {
                    exited = true
                    return
                }
            } else if n == 0 {
                if !process.isRunning { exited = true }
                return
            } else if errno != EINTR {
                if !process.isRunning { exited = true }
                return
            }
        }
    }

    private static func terminateProcess(_ process: Process, pid: Int32, kq: Int32, exited: inout Bool) {
        if !exited && process.isRunning {
            process.terminate()
            waitForExit(kq: kq, process: process, exited: &exited, timeout: 0.1)
        }
        if !exited && process.isRunning && pid > 0 {
            kill(pid, SIGKILL)
            waitForExit(kq: kq, process: process, exited: &exited, timeout: 0.2)
        }
        if exited || !process.isRunning {
            process.waitUntilExit()
        }
    }

    /// Serializes `Pipe()` + `FD_CLOEXEC` + `Process.run()` across `BoundedProcess` callers.
    /// macOS has no atomic `pipe2(O_CLOEXEC)`, so holding this lock only across descriptor
    /// creation, `fcntl`, and `posix_spawn` (never across waits) closes the race window between
    /// concurrent `BoundedProcess` invocations.
    private static let spawnLock = NSLock()
    private static let processLog = Logger(subsystem: "dev.thurm.app", category: "process")

    /// Creates a `Pipe` with `FD_CLOEXEC` set on both ends so concurrent `fork`/`exec` calls on
    /// other threads cannot inherit the write end and keep `read()` open past child exit.
    /// (`Process.run()` uses `posix_spawn` `dup2`, which clears `FD_CLOEXEC` on the child's
    /// stdout/stderr descriptors automatically.)
    static func makeCloseOnExecPipe() -> Pipe {
        let pipe = Pipe()
        for fd in [pipe.fileHandleForReading.fileDescriptor, pipe.fileHandleForWriting.fileDescriptor] {
            let flags = Darwin.fcntl(fd, F_GETFD)
            if flags < 0 || Darwin.fcntl(fd, F_SETFD, flags | FD_CLOEXEC) < 0 {
                let err = errno
                processLog.warning("failed to set FD_CLOEXEC on pipe fd \(fd): errno \(err)")
            }
        }
        return pipe
    }

    static func run(
        executable: String,
        arguments: [String],
        environment: [String: String]? = nil,
        combineStderr: Bool = false,
        timeout: TimeInterval,
        maxBytes: Int = 4 * 1024 * 1024
    ) -> BoundedProcessResult {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: executable)
        p.arguments = arguments
        if let environment { p.environment = environment }

        let pipe: Pipe
        do {
            spawnLock.lock()
            defer { spawnLock.unlock() }
            pipe = makeCloseOnExecPipe()
            p.standardInput = FileHandle.nullDevice
            p.standardOutput = pipe
            p.standardError = combineStderr ? pipe : FileHandle.nullDevice
            try p.run()
        } catch {
            try? pipe.fileHandleForReading.close()
            try? pipe.fileHandleForWriting.close()
            return .launchFailed(error.localizedDescription)
        }

        let pid = p.processIdentifier
        let limit = max(0, maxBytes)
        let reader = pipe.fileHandleForReading
        let fd = reader.fileDescriptor
        var readerClosed = false
        func closeReader() {
            guard !readerClosed else { return }
            readerClosed = true
            try? reader.close()
        }
        defer { closeReader() }

        setNonBlocking(fd)

        // Drive stdout reading and process exit notification directly via kqueue on the calling
        // thread so BoundedProcess never depends on libdispatch's global thread pool (which can
        // saturate under AppKit animation bursts or heavy concurrency).
        let kq = Darwin.kqueue()
        if kq < 0 {
            let err = errno
            closeReader()
            if p.isRunning {
                p.terminate()
                usleep(50_000)
                if p.isRunning && pid > 0 {
                    kill(pid, SIGKILL)
                }
            }
            p.waitUntilExit()
            return .launchFailed("kqueue failed: errno \(err)")
        }
        defer { Darwin.close(kq) }
        let kqFlags = Darwin.fcntl(kq, F_GETFD)
        if kqFlags >= 0 {
            _ = Darwin.fcntl(kq, F_SETFD, kqFlags | FD_CLOEXEC)
        }

        var processExited = !p.isRunning
        var changes = [
            kevent64_s(
                ident: UInt64(fd),
                filter: Int16(EVFILT_READ),
                flags: UInt16(EV_ADD | EV_ENABLE | EV_RECEIPT),
                fflags: 0,
                data: 0,
                udata: 0,
                ext: (0, 0)
            ),
        ]
        if !processExited && pid > 0 {
            changes.append(
                kevent64_s(
                    ident: UInt64(pid),
                    filter: Int16(EVFILT_PROC),
                    flags: UInt16(EV_ADD | EV_ENABLE | EV_ONESHOT | EV_RECEIPT),
                    fflags: UInt32(NOTE_EXIT),
                    data: 0,
                    udata: 0,
                    ext: (0, 0)
                )
            )
        }
        var receipts = [kevent64_s](repeating: kevent64_s(), count: changes.count)
        let regCount = Darwin.kevent64(kq, &changes, Int32(changes.count), &receipts, Int32(receipts.count), 0, nil)
        if regCount > 0 {
            for i in 0..<Int(regCount) {
                let r = receipts[i]
                if r.filter == Int16(EVFILT_PROC) && (r.flags & UInt16(EV_ERROR)) != 0 && r.data == Int64(ESRCH) {
                    processExited = true
                }
            }
        }
        if !p.isRunning { processExited = true }

        var data = Data()
        var chunk = [UInt8](repeating: 0, count: 8192)
        var pipeEOF = false
        var hitLimit = false

        func drainPipe() {
            while !pipeEOF && !hitLimit {
                let remaining = limit - data.count
                let toRead = min(chunk.count, remaining + 1)
                let n = chunk.withUnsafeMutableBytes { raw in
                    Darwin.read(fd, raw.baseAddress, toRead)
                }
                if n > 0 {
                    if data.count + n > limit {
                        hitLimit = true
                        break
                    }
                    data.append(chunk, count: n)
                } else if n == 0 {
                    pipeEOF = true
                    break
                } else if errno == EAGAIN || errno == EWOULDBLOCK {
                    break
                } else if errno == EINTR {
                    continue
                } else {
                    pipeEOF = true
                    break
                }
            }
            if pipeEOF {
                closeReader()
            }
        }

        let clampedTimeout = max(0, timeout)
        let runDeadline = ProcessInfo.processInfo.systemUptime + clampedTimeout
        var drainDeadline: TimeInterval? = processExited
            ? ProcessInfo.processInfo.systemUptime + max(0.5, clampedTimeout)
            : nil
        var events = [kevent64_s](repeating: kevent64_s(), count: 2)

        drainPipe()
        while !(pipeEOF && processExited) && !hitLimit {
            let now = ProcessInfo.processInfo.systemUptime
            let activeDeadline = processExited ? (drainDeadline ?? runDeadline) : runDeadline
            let remaining = activeDeadline - now
            if remaining <= 0 {
                break
            }
            var ts = makeTimespec(remaining)
            let n = Darwin.kevent64(kq, nil, 0, &events, Int32(events.count), 0, &ts)
            if n > 0 {
                for i in 0..<Int(n) {
                    let ev = events[i]
                    if ev.filter == Int16(EVFILT_READ) {
                        drainPipe()
                    } else if ev.filter == Int16(EVFILT_PROC) {
                        processExited = true
                        if drainDeadline == nil {
                            drainDeadline = ProcessInfo.processInfo.systemUptime + max(0.5, clampedTimeout)
                        }
                    }
                }
                if processExited && !pipeEOF && !hitLimit {
                    drainPipe()
                }
            } else if n == 0 {
                if !processExited && !p.isRunning {
                    processExited = true
                    drainDeadline = ProcessInfo.processInfo.systemUptime + max(0.5, clampedTimeout)
                    drainPipe()
                } else {
                    break
                }
            } else if errno != EINTR {
                break
            }
        }

        if hitLimit {
            closeReader()
            if !processExited {
                waitForExit(kq: kq, process: p, exited: &processExited, timeout: 0.05)
            }
            if !processExited {
                terminateProcess(p, pid: pid, kq: kq, exited: &processExited)
            } else {
                p.waitUntilExit()
            }
            return .outputLimitExceeded
        }

        if !processExited || !pipeEOF {
            closeReader()
            terminateProcess(p, pid: pid, kq: kq, exited: &processExited)
            return .timedOut
        }

        p.waitUntilExit()
        return .exited(status: p.terminationStatus, output: data)
    }
}

// C callbacks. They run on a Rust background thread; they must not capture context.

/// Where an upload batch writes its files on the daemon's host.
enum UploadDestination: String, Sendable, Equatable {
    case drops
    case paneCwd = "pane_cwd"
}

/// How far a transfer got.
struct TransferProgress: Equatable, Sendable {
    var done: UInt64
    var total: UInt64

    var fraction: Double { total == 0 ? 1 : min(1, Double(done) / Double(total)) }
}

/// How a transfer ended (`thurm_upload`, `thurm_download`).
struct TransferOutcome: Sendable {
    enum ErrorKind: String, Sendable {
        case fileChanged = "file_changed"
        case noSpace = "no_space"
        case disconnected = "disconnected"
        case terminalClosed = "terminal_closed"
    }

    var error: String?
    var errorKind: ErrorKind?
    /// Entries were already published in the working directory before a mid-commit failure.
    var partialPublish = false
    var cancelled = false
    /// The host's daemon cannot take or send files.
    var unsupported = false
    /// A folder was among the files; nothing was sent.
    var folder = false
    /// Nothing is at the download's path (as opposed to any other failure).
    var notFound = false
    var notModified = false
    /// A download's file: its name, path on the host, size and version.
    var name: String?
    var path: String?
    var size: UInt64 = 0
    var version: String?
    /// Where a download into a folder was saved.
    var savedTo: String?

    init(error: String? = nil, errorKind: ErrorKind? = nil, partialPublish: Bool = false) {
        self.error = error
        self.errorKind = errorKind
        self.partialPublish = partialPublish
    }

    init(json: [String: Any]) {
        error = json["error"] as? String
        errorKind = (json["error_kind"] as? String).flatMap(ErrorKind.init(rawValue:))
        partialPublish = json["partial_publish"] as? Bool ?? false
        cancelled = json["cancelled"] as? Bool ?? false
        unsupported = json["unsupported"] as? Bool ?? false
        folder = json["folder"] as? Bool ?? false
        notFound = json["not_found"] as? Bool ?? false
        notModified = json["not_modified"] as? Bool ?? false
        savedTo = json["saved_to"] as? String
        if let info = json["info"] as? [String: Any] {
            name = info["name"] as? String
            path = info["path"] as? String
            size = (info["size"] as? NSNumber)?.uint64Value ?? 0
            version = info["version"] as? String
        }
    }
}

private final class TransferBox: Sendable {
    let onProgress: @MainActor @Sendable (TransferProgress) -> Void
    let onFinish: @MainActor @Sendable (TransferOutcome) -> Void

    init(_ onProgress: @escaping @MainActor @Sendable (TransferProgress) -> Void,
         _ onFinish: @escaping @MainActor @Sendable (TransferOutcome) -> Void) {
        self.onProgress = onProgress
        self.onFinish = onFinish
    }
}

/// Runs on the transfer's thread: progress until the final message, which releases the box.
private let coreTransferCallback: thurm_transfer_cb = { ctx, json in
    guard let ctx, let json else { return }
    let value = JSON.decode(String(cString: json)) as? [String: Any] ?? [:]
    if value["finished"] as? Bool == true {
        let box = Unmanaged<TransferBox>.fromOpaque(ctx).takeRetainedValue()
        let outcome = TransferOutcome(json: value)
        DispatchQueue.main.async {
            MainActor.assumeIsolated { box.onFinish(outcome) }
        }
    } else {
        let box = Unmanaged<TransferBox>.fromOpaque(ctx).takeUnretainedValue()
        let progress = TransferProgress(done: (value["done"] as? NSNumber)?.uint64Value ?? 0,
                                        total: (value["total"] as? NSNumber)?.uint64Value ?? 0)
        DispatchQueue.main.async {
            MainActor.assumeIsolated { box.onProgress(progress) }
        }
    }
}

private let coreEventCallback: thurm_event_cb = { ctx, json in
    guard let ctx = ctx, let json = json else { return }
    let token = Unmanaged<ConnectionToken>.fromOpaque(ctx).takeUnretainedValue()
    Core.shared.receiveEvent(String(cString: json), host: token.host, epoch: token.epoch)
}

private let coreFrameCallback: thurm_frame_cb = { ctx, pane in
    guard let ctx = ctx else { return }
    let token = Unmanaged<ConnectionToken>.fromOpaque(ctx).takeUnretainedValue()
    Core.shared.markDirty(PaneKey(token.host, pane), epoch: token.epoch)
}

let coreTokenDropCallback: thurm_ctx_drop_cb = { ctx in
    guard let ctx else { return }
    Unmanaged<ConnectionToken>.fromOpaque(ctx).release()
}

/// Per-pane lock-protected frame dirty/arrival state shared between Rust frame callbacks and `@MainActor`.
final class PaneDirtyState: Sendable {
    struct State: Sendable {
        var dirtySeq: UInt64 = 0
        var consumedSeq: UInt64 = 0
        var scheduled = false
        var arrivals: (count: Int, first: CFTimeInterval, last: CFTimeInterval)?
    }

    private let lock = OSAllocatedUnfairLock(initialState: State())

    /// Marks the pane dirty from any thread. Returns `true` if the caller must dispatch `frameArrived()`.
    func mark(now: CFTimeInterval, recordArrival: Bool) -> Bool {
        lock.withLock { s in
            s.dirtySeq &+= 1
            if recordArrival {
                if var a = s.arrivals {
                    a.count += 1
                    a.last = now
                    s.arrivals = a
                } else {
                    s.arrivals = (1, now, now)
                }
            }
            guard !s.scheduled else { return false }
            s.scheduled = true
            return true
        }
    }

    func clearScheduled() {
        lock.withLock { $0.scheduled = false }
    }

    var isDirty: Bool {
        lock.withLock { $0.dirtySeq != $0.consumedSeq }
    }

    /// Atomically consumes any pending dirty sequence immediately before `snapshot.update()`.
    @discardableResult
    func consume() -> Bool {
        lock.withLock { s in
            s.scheduled = false
            let wasDirty = s.dirtySeq != s.consumedSeq
            s.consumedSeq = s.dirtySeq
            return wasDirty
        }
    }

    func takeArrivals() -> (count: Int, first: CFTimeInterval, last: CFTimeInterval)? {
        lock.withLock { s in
            let out = s.arrivals
            s.arrivals = nil
            return out
        }
    }
}

/// Partitioned per-pane dirty tracker shared between Rust frame callbacks and `@MainActor`.
private final class DirtyTracker: Sendable {
    private let panes = OSAllocatedUnfairLock<[PaneKey: PaneDirtyState]>(initialState: [:])

    func entry(for pane: PaneKey) -> PaneDirtyState {
        panes.withLock { map in
            if let existing = map[pane] { return existing }
            let created = PaneDirtyState()
            map[pane] = created
            return created
        }
    }

    func existingEntry(for pane: PaneKey) -> PaneDirtyState? {
        panes.withLock { $0[pane] }
    }

    func remove(_ pane: PaneKey) {
        _ = panes.withLock { $0.removeValue(forKey: pane) }
    }

    func removeAll(host: HostId) {
        panes.withLock { map in
            map = map.filter { $0.key.host != host }
        }
    }
}

/// Thread-safe registry of visible panes currently awaited by `RemotePrewarmGate`, readable off
/// `@MainActor` so `Core.markDirty` never schedules extra main-queue hops during steady-state output.
final class ActivePrewarmWaiters: Sendable {
    private struct HostWaiters: Sendable {
        var epoch: Int
        var panes: Set<PaneKey>
    }

    private let state = OSAllocatedUnfairLock<[HostId: HostWaiters]>(initialState: [:])

    func setWaiting(for host: HostId, epoch: Int, panes: Set<PaneKey>) {
        state.withLock { map in
            if panes.isEmpty {
                map.removeValue(forKey: host)
            } else {
                map[host] = HostWaiters(epoch: epoch, panes: panes)
            }
        }
    }

    func clear(for host: HostId) {
        _ = state.withLock { $0.removeValue(forKey: host) }
    }

    func clearAll() {
        state.withLock { $0.removeAll() }
    }

    func remove(_ pane: PaneKey, epoch: Int) {
        state.withLock { map in
            guard var entry = map[pane.host], entry.epoch == epoch else { return }
            entry.panes.remove(pane)
            if entry.panes.isEmpty {
                map.removeValue(forKey: pane.host)
            } else {
                map[pane.host] = entry
            }
        }
    }

    /// Returns `true` at most once per `(pane, epoch)` while a prewarm gate is actively waiting
    /// for `pane` at `epoch`, clearing that pane so burst arrivals queue at most one hop.
    func claimWaiting(_ pane: PaneKey, epoch: Int) -> Bool {
        state.withLock { map in
            guard var entry = map[pane.host], entry.epoch == epoch else { return false }
            guard entry.panes.remove(pane) != nil else { return false }
            if entry.panes.isEmpty {
                map.removeValue(forKey: pane.host)
            } else {
                map[pane.host] = entry
            }
            return true
        }
    }

    func isWaiting(for pane: PaneKey, epoch: Int) -> Bool {
        state.withLock { map in
            guard let entry = map[pane.host], entry.epoch == epoch else { return false }
            return entry.panes.contains(pane)
        }
    }
}

/// Thin Swift wrapper around the `thurm_*` C API exported by the Rust core: one connection
/// per daemon (this Mac's, and each connected remote host's through its tunnel).
@MainActor
final class Core {
    struct DisconnectTransport: Sendable {
        var isDirectHost: @Sendable (OpaquePointer) -> Bool
        var disconnect: @Sendable (OpaquePointer) -> Void
        var disconnectAndWait: @Sendable (OpaquePointer, UInt64) -> Void
        var cleanupHost: @MainActor @Sendable (HostId, Bool) -> Void

        static let live = DisconnectTransport(
            isDirectHost: { thurm_is_direct_host($0) },
            disconnect: { thurm_disconnect($0) },
            disconnectAndWait: { thurm_disconnect_and_wait($0, $1) },
            cleanupHost: { host, notifyDisconnected in
                AgentMediaLoader.shared.cancelHost(host)
                AgentPromptQueue.shared.handleDisconnect(host: host)
                AgentStreamStore.shared.clearHost(host)
                SessionManager.shared.cancelPrewarmScheduling(for: host)
                if notifyDisconnected {
                    if host == localHost {
                        NotificationCenter.default.post(name: Core.localDaemonConnectionDidChangeNotification, object: nil)
                    } else {
                        Extensions.shared.remoteHostDisconnected(host)
                    }
                }
            }
        )
    }

    nonisolated static let shared = Core()
    nonisolated static let localDaemonConnectionDidChangeNotification = Notification.Name("ThurmLocalDaemonConnectionDidChange")

    weak var delegate: CoreDelegate?

    private var clients: [HostId: OpaquePointer] = [:]
    private var connecting: [HostId: (epoch: Int, socket: String)] = [:]
    private var configuredDirectHosts: Set<HostId> = []
    /// The last connection error of this Mac's daemon.
    var lastError: String?

    private var epochs: [HostId: Int] = [:]
    private(set) weak var lastCreatedToken: ConnectionToken?

    private nonisolated let dirtyTracker = DirtyTracker()
    nonisolated let prewarmWaiters = ActivePrewarmWaiters()
    private nonisolated let eventSeqLock = NSLock()
    private nonisolated(unsafe) var eventSeqByHost: [HostId: UInt64] = [:]
    private(set) var dispatchingEventSequence: UInt64 = 0
    private let disconnectTransport: DisconnectTransport

    nonisolated init(disconnectTransport: DisconnectTransport = .live) {
        self.disconnectTransport = disconnectTransport
    }

    private let connectionChanges = PassthroughSubject<HostId, Never>()
    var connectionDidChange: AnyPublisher<HostId, Never> {
        connectionChanges.eraseToAnyPublisher()
    }

    @discardableResult
    private func setClient(_ client: OpaquePointer?, for host: HostId) -> OpaquePointer? {
        let previous = clients[host]
        clients[host] = client
        if previous != client { connectionChanges.send(host) }
        return previous
    }

    func installConnectedClientForTesting(_ client: OpaquePointer, host: HostId) {
        setClient(client, for: host)
    }

    /// The live connection to this Mac's daemon, nil while disconnected.
    var client: OpaquePointer? { clients[localHost] }

    func client(for host: HostId) -> OpaquePointer? { clients[host] }

    var isConnected: Bool { clients[localHost] != nil }

    func isConnected(_ host: HostId) -> Bool { clients[host] != nil }

    func isConnecting(_ host: HostId) -> Bool { connecting[host] != nil }

    func setDirectHost(_ host: HostId, isDirect: Bool) {
        guard host != localHost else { return }
        if isDirect {
            configuredDirectHosts.insert(host)
        } else {
            configuredDirectHosts.remove(host)
        }
    }

    func refreshDirectHostsFromConfig() {
        guard let raw = thurm_config_json(systemIsDark) else { return }
        let text = String(cString: raw)
        thurm_string_free(raw)
        guard let root = JSON.decode(text) as? [String: Any],
              let cfg = root["config"] as? [String: Any] else { return }
        let entries = RemoteHostEntry.entries(cfg["remote"])
        configuredDirectHosts = Set(entries.filter(\.isDirect).map(\.name))
    }

    func isDirectHost(_ host: HostId) -> Bool {
        guard host != localHost else { return false }
        if let c = clients[host] {
            return thurm_is_direct_host(c)
        }
        return configuredDirectHosts.contains(host)
    }

    func connectionEpoch(for host: HostId) -> Int { epochs[host] ?? 0 }

    func connectionID(for host: HostId = localHost) -> UInt64 {
        guard let c = clients[host] else { return 0 }
        return thurm_connection_id(c)
    }

    /// Returns the cached `Response::Hello` JSON decoded for `host` without an extra RPC.
    func helloResponse(for host: HostId = localHost) -> Any? {
        guard let c = clients[host], let raw = thurm_hello_json(c) else { return nil }
        defer { thurm_string_free(raw) }
        return JSON.decode(String(cString: raw))
    }

    /// Remote hosts with a live connection.
    var connectedRemotes: [HostId] { clients.keys.filter { $0 != localHost }.sorted() }

    /// Bundled `thurmd` inside `Contents/Helpers/Thurm Daemon.app` (a nested `.app` bundle so
    /// macOS Local Network Privacy and TCC recognize the detached daemon and its shells), or
    /// `$THURM_DAEMON`. Falls back to a flat `Contents/Helpers/thurmd`.
    nonisolated static let bundledDaemonRelativePath = "Thurm Daemon.app/Contents/MacOS/thurmd"

    nonisolated static var daemonPath: String? {
        let fm = FileManager.default
        if let env = ProcessInfo.processInfo.environment["THURM_DAEMON"], fm.isExecutableFile(atPath: env) {
            return env
        }
        let helpers = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers")
        let bundled = helpers.appendingPathComponent(bundledDaemonRelativePath).path
        if fm.isExecutableFile(atPath: bundled) {
            return bundled
        }
        let flat = helpers.appendingPathComponent("thurmd").path
        return fm.isExecutableFile(atPath: flat) ? flat : nil
    }

    /// Where `thurm`, `Thurm Daemon.app` (or `thurmd`), and `thurm-tailnet` live, to copy onto
    /// another Mac.
    nonisolated static var helpersPath: String? {
        let fm = FileManager.default
        if let env = ProcessInfo.processInfo.environment["THURM_DAEMON"], fm.isExecutableFile(atPath: env) {
            let dir = (env as NSString).deletingLastPathComponent
            if dir.hasSuffix("/Thurm Daemon.app/Contents/MacOS") {
                return (((dir as NSString)
                    .deletingLastPathComponent as NSString)
                    .deletingLastPathComponent as NSString)
                    .deletingLastPathComponent
            }
            return dir
        }
        let helpers = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers").path
        return daemonPath != nil && fm.fileExists(atPath: helpers) ? helpers : nil
    }

    /// This build's identifier; a daemon reporting another one is replaced in place.
    nonisolated static let buildId = String(cString: thurm_build_id())

    // MARK: Connection

    private func makeRetainedTokenBits(_ host: HostId) -> (ctxBits: UInt, epoch: Int) {
        let epoch = (epochs[host] ?? 0) + 1
        epochs[host] = epoch
        let token = ConnectionToken(host: host, epoch: epoch)
        lastCreatedToken = token
        return (UInt(bitPattern: Unmanaged.passRetained(token).toOpaque()), epoch)
    }

    private func newToken(_ host: HostId) -> UnsafeMutableRawPointer {
        UnsafeMutableRawPointer(bitPattern: makeRetainedTokenBits(host).ctxBits)!
    }

    /// Maximum number of recently hidden panes kept subscribed & warm per daemon connection.
    static let warmPaneLimit: UInt32 = 24

    /// Connects to this Mac's daemon (spawning it when needed). Must be called on the main
    /// thread.
    @discardableResult
    func connect() -> Bool {
        if client != nil { return true }
        let ctx = newToken(localHost)
        var err: UnsafeMutablePointer<CChar>? = nil
        var result: OpaquePointer? = nil
        if let path = Core.daemonPath {
            result = path.withCString { cPath in
                thurm_connect_with_flags(
                    cPath,
                    "Thurm.app",
                    UInt64(THURM_CONNECT_FLAG_PANE_UID | THURM_CONNECT_FLAG_AGENT_STATUS_SINCE),
                    coreEventCallback,
                    coreFrameCallback,
                    ctx,
                    &err
                )
            }
        } else {
            tlog("thurmd not found next to the executable; connecting to a running daemon only")
            result = thurm_connect_with_flags(
                nil,
                "Thurm.app",
                UInt64(THURM_CONNECT_FLAG_PANE_UID | THURM_CONNECT_FLAG_AGENT_STATUS_SINCE),
                coreEventCallback,
                coreFrameCallback,
                ctx,
                &err
            )
        }
        if let e = err {
            lastError = String(cString: e)
            thurm_string_free(e)
        }
        guard let c = result else {
            Unmanaged<ConnectionToken>.fromOpaque(ctx).release()
            tlog("connect failed: \(lastError ?? "unknown error")")
            return false
        }
        thurm_client_set_ctx_drop(c, coreTokenDropCallback)
        thurm_set_warm_limit(c, Core.warmPaneLimit)
        thurm_set_retention_key(c, "local")
        setClient(c, for: localHost)
        lastError = nil
        NotificationCenter.default.post(name: Self.localDaemonConnectionDidChangeNotification, object: nil)
        return true
    }

    /// Connects to `host`'s daemon through its tunnel's local socket without blocking the main
    /// thread. `completion` runs on the main actor with `nil` on success or an error string on
    /// failure; stale or cancelled attempts dispose off-actor and do not fire `completion`.
    func connectRemoteAsync(
        _ host: HostId,
        socket: String,
        completion: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        if clients[host] != nil {
            completion(nil)
            return
        }
        if let existing = connecting[host] {
            if existing.socket == socket { return }
            disconnect(host)
        }
        let (ctxBits, epoch) = makeRetainedTokenBits(host)
        connecting[host] = (epoch, socket)
        DispatchQueue.global(qos: .userInitiated).async {
            let ctx = UnsafeMutableRawPointer(bitPattern: ctxBits)!
            var err: UnsafeMutablePointer<CChar>? = nil
            let ptr = socket.withCString { sock in
                thurm_connect_socket_with_flags(
                    sock,
                    nil,
                    "Thurm.app",
                    UInt64(THURM_CONNECT_FLAG_PANE_UID | THURM_CONNECT_FLAG_AGENT_STATUS_SINCE),
                    coreEventCallback,
                    coreFrameCallback,
                    ctx,
                    &err
                )
            }
            var message: String?
            if let e = err {
                message = String(cString: e)
                thurm_string_free(e)
            }
            if let ptr {
                thurm_client_set_ctx_drop(ptr, coreTokenDropCallback)
            } else {
                Unmanaged<ConnectionToken>.fromOpaque(ctx).release()
            }
            let ptrBits = ptr.map { UInt(bitPattern: UnsafeRawPointer($0)) }
            let finalMessage = message
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let core = Core.shared
                    guard core.connecting[host]?.epoch == epoch,
                          core.epochs[host] == epoch,
                          core.clients[host] == nil,
                          !SessionManager.shared.isTerminating
                    else {
                        if let ptrBits {
                            DispatchQueue.global(qos: .utility).async {
                                thurm_disconnect(OpaquePointer(bitPattern: ptrBits))
                            }
                        }
                        return
                    }
                    core.connecting.removeValue(forKey: host)
                    guard let ptrBits, let c = OpaquePointer(bitPattern: ptrBits) else {
                        completion(finalMessage ?? "cannot connect")
                        return
                    }
                    thurm_set_warm_limit(c, Core.warmPaneLimit)
                    ("remote:" + host).withCString { thurm_set_retention_key(c, $0) }
                    core.setClient(c, for: host)
                    completion(nil)
                }
            }
        }
    }

    /// Connects in-process over SSH/Mosh to a `mode = "direct"` `[[remote]]` host without blocking
    /// `@MainActor`. `passphrase` is held in memory only for this attempt and never logged.
    func connectDirectAsync(
        _ host: HostId,
        passphrase: String? = nil,
        completion: @escaping @MainActor @Sendable (DirectHostConnectError?) -> Void
    ) {
        if clients[host] != nil {
            completion(nil)
            return
        }
        if let existing = connecting[host] {
            if existing.socket == "direct" && passphrase == nil { return }
            disconnect(host)
        }
        configuredDirectHosts.insert(host)
        let (ctxBits, epoch) = makeRetainedTokenBits(host)
        connecting[host] = (epoch, "direct")
        DispatchQueue.global(qos: .userInitiated).async {
            let ctx = UnsafeMutableRawPointer(bitPattern: ctxBits)!
            var err: UnsafeMutablePointer<CChar>? = nil
            let ptr: OpaquePointer? = host.withCString { cHost in
                Self.withOptionalCString(passphrase) { cPass in
                    thurm_direct_connect_host_with_flags(
                        cHost,
                        "Thurm.app",
                        cPass,
                        UInt64(THURM_CONNECT_FLAG_PANE_UID | THURM_CONNECT_FLAG_AGENT_STATUS_SINCE),
                        coreEventCallback,
                        coreFrameCallback,
                        ctx,
                        &err
                    )
                }
            }
            var errText: String?
            if let e = err {
                errText = String(cString: e)
                thurm_string_free(e)
            }
            if let ptr {
                thurm_client_set_ctx_drop(ptr, coreTokenDropCallback)
            } else {
                Unmanaged<ConnectionToken>.fromOpaque(ctx).release()
            }
            let ptrBits = ptr.map { UInt(bitPattern: UnsafeRawPointer($0)) }
            let parsedErr = DirectHostConnectError.parse(errText)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    let core = Core.shared
                    guard core.connecting[host]?.epoch == epoch,
                          core.epochs[host] == epoch,
                          core.clients[host] == nil,
                          !SessionManager.shared.isTerminating
                    else {
                        if let ptrBits {
                            DispatchQueue.global(qos: .utility).async {
                                thurm_disconnect(OpaquePointer(bitPattern: ptrBits))
                            }
                        }
                        return
                    }
                    core.connecting.removeValue(forKey: host)
                    guard let ptrBits, let c = OpaquePointer(bitPattern: ptrBits) else {
                        completion(parsedErr)
                        return
                    }
                    thurm_set_warm_limit(c, Core.warmPaneLimit)
                    ("remote:" + host).withCString { thurm_set_retention_key(c, $0) }
                    core.setClient(c, for: host)
                    completion(nil)
                }
            }
        }
    }

    /// Probes the SSH host key of `address` off `@MainActor` without authenticating.
    func probeDirectHost(
        address: String,
        user: String?,
        wireguardProfile: String?,
        hostKeys: [String] = []
    ) async -> DirectHostProbeResult {
        let hostKeysJSON: String?
        if hostKeys.isEmpty {
            hostKeysJSON = nil
        } else if let data = try? JSONSerialization.data(withJSONObject: hostKeys),
                  let text = String(data: data, encoding: .utf8) {
            hostKeysJSON = text
        } else {
            hostKeysJSON = nil
        }
        let hadPinned = !hostKeys.isEmpty
        return await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                var err: UnsafeMutablePointer<CChar>? = nil
                let raw = address.withCString { cAddr in
                    Self.withOptionalCString(user) { cUser in
                        Self.withOptionalCString(wireguardProfile) { cWg in
                            Self.withOptionalCString(hostKeysJSON) { cKeys in
                                thurm_direct_probe_host_json(cAddr, cUser, cWg, cKeys, &err)
                            }
                        }
                    }
                }
                let outText = raw.map { ptr -> String in
                    defer { thurm_string_free(ptr) }
                    return String(cString: ptr)
                }
                let errText = err.map { ptr -> String in
                    defer { thurm_string_free(ptr) }
                    return String(cString: ptr)
                }
                let result = DirectHostProbeResult.parse(
                    json: outText,
                    errorJSON: errText,
                    hadPinnedKeys: hadPinned
                )
                continuation.resume(returning: result)
            }
        }
    }

    /// Wakes every connected in-process `Direct` host so Mosh UDP sessions resocket immediately.
    func wakeDirectHosts() {
        for (host, c) in clients where host != localHost && thurm_is_direct_host(c) {
            thurm_direct_wake(c)
        }
    }

    nonisolated private static func withOptionalCString<R>(
        _ value: String?,
        _ body: (UnsafePointer<CChar>?) -> R
    ) -> R {
        if let value {
            return value.withCString { body($0) }
        }
        return body(nil)
    }

    /// Closes the connection on purpose (or cancels an in-flight connect). Panes keep running
    /// inside the daemon, and direct hosts cancel asynchronously without blocking `@MainActor`.
    func disconnect(_ host: HostId = localHost) {
        dirtyTracker.removeAll(host: host)
        AgentMediaLoader.shared.cancelHost(host)
        AgentPromptQueue.shared.handleDisconnect(host: host)
        AgentStreamStore.shared.clearHost(host)
        let wasConnecting = connecting.removeValue(forKey: host) != nil
        let c = setClient(nil, for: host)
        if wasConnecting || c != nil {
            // Late events and in-flight connects from the old epoch are ignored.
            epochs[host] = (epochs[host] ?? 0) + 1
        }
        SessionManager.shared.cancelPrewarmScheduling(for: host)
        guard let c else { return }
        thurm_disconnect(c)
        if host == localHost {
            NotificationCenter.default.post(name: Self.localDaemonConnectionDidChangeNotification, object: nil)
        } else {
            Extensions.shared.remoteHostDisconnected(host)
        }
    }

    func disconnectAll() {
        for host in Set(clients.keys).union(connecting.keys) { disconnect(host) }
    }

    /// Disconnects every client during app termination. Non-direct clients close immediately via
    /// `thurm_disconnect`; in-process `Direct` hosts run `thurm_disconnect_and_wait` concurrently
    /// off `@MainActor` bounded to `timeoutMs` (clamped to 5000 ms) so remote `mosh-server`
    /// processes receive clean `thurm-mosh-close` teardown before exit.
    func disconnectAllAndWait(timeoutMs: UInt64 = 3500) {
        let clampedMs = min(timeoutMs, 5000)
        var directClientBits: [UInt] = []
        let transport = disconnectTransport
        for host in Set(clients.keys).union(connecting.keys) {
            dirtyTracker.removeAll(host: host)
            let wasConnecting = connecting.removeValue(forKey: host) != nil
            let c = setClient(nil, for: host)
            if wasConnecting || c != nil {
                epochs[host] = (epochs[host] ?? 0) + 1
            }
            guard let c else {
                transport.cleanupHost(host, false)
                continue
            }
            if transport.isDirectHost(c) {
                directClientBits.append(UInt(bitPattern: UnsafeRawPointer(c)))
            } else {
                transport.disconnect(c)
            }
            transport.cleanupHost(host, true)
        }
        guard !directClientBits.isEmpty else { return }
        let group = DispatchGroup()
        let queue = DispatchQueue.global(qos: .userInitiated)
        for bits in directClientBits {
            group.enter()
            queue.async {
                defer { group.leave() }
                if let ptr = OpaquePointer(bitPattern: bits) {
                    transport.disconnectAndWait(ptr, clampedMs)
                }
            }
        }
        _ = group.wait(timeout: .now() + .milliseconds(Int(clampedMs) + 250))
    }

    func clearRetained(host: HostId? = nil) {
        if let host {
            ("remote:" + host).withCString { thurm_clear_retained($0) }
        } else {
            thurm_clear_retained(nil)
        }
    }

    // MARK: Events

    nonisolated private func nextEventSequence(for host: HostId) -> UInt64 {
        eventSeqLock.lock()
        defer { eventSeqLock.unlock() }
        let next = (eventSeqByHost[host] ?? 0) &+ 1
        eventSeqByHost[host] = next
        return next
    }

    nonisolated func currentEventSequence(for host: HostId) -> UInt64 {
        eventSeqLock.lock()
        defer { eventSeqLock.unlock() }
        return eventSeqByHost[host] ?? 0
    }

    nonisolated fileprivate func receiveEvent(_ text: String, host: HostId, epoch eventEpoch: Int) {
        let seq = nextEventSequence(for: host)
        DispatchQueue.main.async {
            MainActor.assumeIsolated {
                let core = Core.shared
                guard eventEpoch == core.epochs[host] else { return }
                guard let v = JSON.variant(JSON.decode(text)) else {
                    tlog("unparseable event: \(text.prefix(200))")
                    return
                }
                let prev = core.dispatchingEventSequence
                core.dispatchingEventSequence = seq
                defer { core.dispatchingEventSequence = prev }
                core.delegate?.coreDidReceiveEvent(v.name, payload: v.payload, host: host)
                switch v.name {
                case "PaneClosed":
                    if let d = v.payload as? [String: Any], let id = jsonUInt64(d["pane"]) {
                        AgentPromptQueue.shared.clearPane(PaneKey(host, id))
                    }
                case "Disconnected":
                    AgentPromptQueue.shared.handleDisconnect(host: host)
                default:
                    break
                }
            }
        }
    }

    nonisolated fileprivate func markDirty(_ pane: PaneKey, epoch: Int? = nil) {
        markDirty(
            pane,
            epoch: epoch,
            enqueueMain: { work in DispatchQueue.main.async(execute: work) },
            onFrameArrived: { pane in
                if let view = SessionManager.shared.view(for: pane) {
                    view.frameArrived()
                } else {
                    Core.shared.clearScheduledDirty(pane)
                }
            },
            onPrewarmFrameArrived: { pane, epoch in
                SessionManager.shared.notePaneFrameArrived(pane, epoch: epoch)
            }
        )
    }

    nonisolated func markDirty(
        _ pane: PaneKey,
        epoch: Int? = nil,
        enqueueMain: (@Sendable (@escaping @Sendable () -> Void) -> Void),
        onFrameArrived: @escaping @MainActor @Sendable (PaneKey) -> Void,
        onPrewarmFrameArrived: @escaping @MainActor @Sendable (PaneKey, Int) -> Void
    ) {
        let record = Perf.enabled
        let now = record ? CACurrentMediaTime() : 0
        let entry = dirtyTracker.entry(for: pane)
        // Draw from the event rather than waiting for the view's next display tick. One hop
        // per batch: while the pane stays dirty, the pending hop (or the tick) picks it up.
        if entry.mark(now: now, recordArrival: record) {
            if let epoch {
                _ = prewarmWaiters.claimWaiting(pane, epoch: epoch)
            }
            enqueueMain {
                MainActor.assumeIsolated {
                    if let epoch {
                        onPrewarmFrameArrived(pane, epoch)
                    }
                    onFrameArrived(pane)
                }
            }
        } else if let epoch, prewarmWaiters.claimWaiting(pane, epoch: epoch) {
            enqueueMain {
                MainActor.assumeIsolated {
                    onPrewarmFrameArrived(pane, epoch)
                }
            }
        }
    }

    /// Perf: daemon frames received for `pane` since the last call, with the first and last
    /// arrival times.
    nonisolated func takeArrivals(_ pane: PaneKey) -> (count: Int, first: CFTimeInterval, last: CFTimeInterval)? {
        dirtyTracker.existingEntry(for: pane)?.takeArrivals()
    }

    nonisolated func isDirty(_ pane: PaneKey) -> Bool {
        dirtyTracker.existingEntry(for: pane)?.isDirty ?? false
    }

    @discardableResult
    nonisolated func consumeDirty(_ pane: PaneKey) -> Bool {
        dirtyTracker.existingEntry(for: pane)?.consume() ?? false
    }

    nonisolated func clearScheduledDirty(_ pane: PaneKey) {
        dirtyTracker.existingEntry(for: pane)?.clearScheduled()
    }

    nonisolated func removeDirtyState(_ pane: PaneKey) {
        dirtyTracker.remove(pane)
    }

    /// True (once) when a new frame arrived for `pane` since the last call.
    nonisolated func takeDirty(_ pane: PaneKey) -> Bool {
        consumeDirty(pane)
    }

    // MARK: Requests

    /// On the main thread a request never waits longer than this: a daemon that stopped
    /// answering (a hung tunnel after sleep) must not freeze the app.
    static let mainThreadTimeout: TimeInterval = 10

    /// Blocking request to `host`'s daemon. Returns the decoded JSON response ({"error": …}
    /// after `timeout`), or nil when disconnected. `timeout` defaults to `mainThreadTimeout`
    /// on the main thread and to none elsewhere.
    @discardableResult
    func request(_ json: String, host: HostId = localHost, timeout: TimeInterval? = nil) -> Any? {
        assert(Thread.isMainThread, "Core requests resolve connections on the main thread")
        guard let c = clients[host] else { return nil }
        let limit = timeout ?? Core.mainThreadTimeout
        guard let raw = thurm_request_timeout(c, json, UInt64(max(0, limit) * 1000)) else { return nil }
        let text = String(cString: raw)
        thurm_string_free(raw)
        let value = JSON.decode(text)
        if let d = value as? [String: Any], let e = d["error"] as? String {
            tlog("request to \(host) failed: \(e) (\(json.prefix(120)))")
        }
        return value
    }

    @discardableResult
    func request(object: Any, host: HostId = localHost, timeout: TimeInterval? = nil) -> Any? {
        request(JSON.encode(object), host: host, timeout: timeout)
    }

    /// Sends a request without blocking; `completion` runs on the main thread with the decoded
    /// response (nil when not connected). Resolves the connection here, on the main thread:
    /// the library keeps it open for the request even if it is disconnected meanwhile.
    func requestAsync(object: Any, host: HostId = localHost, timeout: TimeInterval,
                      completion: @escaping @MainActor @Sendable (Any?) -> Void) {
        assert(Thread.isMainThread, "Core requests resolve connections on the main thread")
        guard let c = clients[host] else {
            completion(nil)
            return
        }
        let box = Unmanaged.passRetained(ResponseBox(completion)).toOpaque()
        JSON.encode(object).withCString { json in
            thurm_request_async(c, json, UInt64(max(0, timeout) * 1000), { ctx, raw in
                guard let ctx else { return }
                let box = Unmanaged<ResponseBox>.fromOpaque(ctx).takeRetainedValue()
                let text: String? = raw.map { ptr in
                    defer { thurm_string_free(ptr) }
                    return String(cString: ptr)
                }
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        box.completion(text.flatMap(JSON.decode))
                    }
                }
            }, box)
        }
    }

    /// Saves one setting to `settings.toml` via `thurm_settings_set` and reloads the config.
    /// Returns an error message on failure, or `nil` on success.
    @MainActor
    @discardableResult
    func setSetting(_ key: String, value: Any) -> String? {
        if let raw = thurm_settings_set(key, JSON.encode(value)) {
            let err = String(cString: raw)
            thurm_string_free(raw)
            return err
        }
        SessionManager.shared.reloadConfig(notifyDaemon: true)
        return nil
    }

    /// Fire-and-forget request.
    func send(_ json: String, host: HostId = localHost) {
        guard let c = clients[host] else { return }
        thurm_send(c, json)
    }

    func send(object: Any, host: HostId = localHost) {
        send(JSON.encode(object), host: host)
    }

    // MARK: Hot paths

    func subscribe(_ pane: PaneKey) {
        guard let c = clients[pane.host] else { return }
        thurm_subscribe(c, pane.id)
    }

    func unsubscribe(_ pane: PaneKey) {
        guard let c = clients[pane.host] else { return }
        thurm_unsubscribe(c, pane.id)
    }

    func evictPane(_ pane: PaneKey) {
        dirtyTracker.remove(pane)
        guard let c = clients[pane.host] else { return }
        thurm_evict_pane(c, pane.id)
    }

    func prewarm(_ pane: PaneKey) {
        guard let c = clients[pane.host] else { return }
        thurm_prewarm_pane(c, pane.id)
    }

    /// Raw UTF-8 text straight to the PTY.
    func input(_ pane: PaneKey, text: String) {
        guard let c = clients[pane.host], !text.isEmpty else { return }
        let bytes = Array(text.utf8)
        bytes.withUnsafeBufferPointer { buf in
            thurm_input(c, pane.id, buf.baseAddress, buf.count)
        }
    }

    /// Raw bytes straight to the PTY.
    func sendInput(_ pane: PaneKey, data: Data) {
        guard let c = clients[pane.host], !data.isEmpty else { return }
        data.withUnsafeBytes { buf in
            guard let base = buf.bindMemory(to: UInt8.self).baseAddress else { return }
            thurm_input(c, pane.id, base, buf.count)
        }
    }

    /// Shows every pane in theme `name` without saving it (nil: the configured theme again).
    /// Returns the theme now shown, as JSON; nil for an unknown theme.
    func previewTheme(_ name: String?) -> String? {
        // Remote panes are drawn with this Mac's theme too.
        for (host, c) in clients where host != localHost {
            if let raw = thurm_preview_theme(c, name) { thurm_string_free(raw) }
        }
        guard let c = client, let raw = thurm_preview_theme(c, name) else { return nil }
        defer { thurm_string_free(raw) }
        return String(cString: raw)
    }

    /// Pure read-only lookup of a named or custom theme's resolved JSON without mutating preview state.
    func themeJSON(_ name: String) -> String? {
        guard let raw = thurm_theme_json(name) else { return nil }
        defer { thurm_string_free(raw) }
        return String(cString: raw)
    }

    /// Shows every pane in an in-memory `Theme` without writing to disk (`nil` restores the
    /// configured theme). Returns the theme JSON now shown.
    func previewCustomTheme(_ theme: Theme?) -> String? {
        let json = theme?.toJSONString()
        for (host, c) in clients where host != localHost {
            if let raw = thurm_preview_theme_json(c, json) { thurm_string_free(raw) }
        }
        guard let c = client, let raw = thurm_preview_theme_json(c, json) else { return nil }
        defer { thurm_string_free(raw) }
        return String(cString: raw)
    }

    /// Atomically saves `theme` as `<config_dir>/themes/<name>.toml`. Returns `nil` on success,
    /// or an error message if validation or file write fails.
    func saveCustomTheme(_ theme: Theme) -> String? {
        guard let raw = thurm_save_custom_theme(theme.toJSONString()) else { return nil }
        defer { thurm_string_free(raw) }
        return String(cString: raw)
    }

    /// Persists a single setting through the daemon (`SetSetting`), returning `true` if saved.
    @discardableResult
    func setSetting(key: String, tomlValue: String) -> Bool {
        let resp = request(object: ["SetSetting": ["key": key, "value": tomlValue]])
        return JSON.variant(resp)?.name == "Text"
    }

    /// This Mac's config changed: remote connections re-read it (the local daemon's
    /// ConfigReloaded does that for its own).
    func reloadRemoteEngines() {
        for (host, c) in clients where host != localHost {
            thurm_reload_engine(c)
        }
    }

    /// Uses theme `spec` instead of the config file's for this session (nil: the file's again),
    /// and redraws every connection's panes in it. Returns why `spec` is not a theme, if it isn't.
    func setSessionTheme(_ spec: String?) -> String? {
        if let raw = thurm_set_session_theme(spec) {
            defer { thurm_string_free(raw) }
            return String(cString: raw)
        }
        for c in clients.values { thurm_reload_engine(c) }
        return nil
    }

    func paste(_ pane: PaneKey, text: String) {
        guard let c = clients[pane.host] else { return }
        thurm_paste(c, pane.id, text)
    }

    func resize(_ pane: PaneKey, cols: Int, rows: Int, cellWidth: Int, cellHeight: Int) {
        guard let c = clients[pane.host] else { return }
        thurm_resize(c, pane.id,
                     UInt16(clamping: cols), UInt16(clamping: rows),
                     UInt16(clamping: cellWidth), UInt16(clamping: cellHeight))
    }

    func focus(_ pane: PaneKey, focused: Bool) {
        guard let c = clients[pane.host] else { return }
        thurm_focus(c, pane.id, focused)
    }

    func key(_ pane: PaneKey, kind: UInt32, code: UInt32, mods: UInt8, action: UInt8,
             text: String?, shifted: UInt32, baseLayout: UInt32) {
        guard let c = clients[pane.host] else { return }
        var ev = thurm_key_event()
        ev.kind = kind
        ev.code = code
        ev.mods = mods
        ev.action = action
        ev.shifted = shifted
        ev.base_layout = baseLayout
        if let text = text, !text.isEmpty {
            text.withCString { ptr in
                ev.text = ptr
                thurm_key(c, pane.id, &ev)
            }
        } else {
            ev.text = nil
            thurm_key(c, pane.id, &ev)
        }
    }

    func hasSelection(_ pane: PaneKey) -> Bool {
        guard let c = clients[pane.host] else { return false }
        return thurm_has_selection(c, pane.id)
    }

    func mouse(_ pane: PaneKey, kind: UInt8, button: UInt8, mods: UInt8, clicks: Int,
               col: Int, row: Int, rightHalf: Bool, x: Int, y: Int) {
        guard let c = clients[pane.host] else { return }
        var ev = thurm_mouse_event()
        ev.kind = kind
        ev.button = button
        ev.mods = mods
        ev.clicks = UInt8(clamping: max(1, min(3, clicks)))
        ev.col = UInt16(clamping: max(0, col))
        ev.row = UInt16(clamping: max(0, row))
        ev.right_half = rightHalf
        ev.x = UInt32(clamping: max(0, x))
        ev.y = UInt32(clamping: max(0, y))
        thurm_mouse(c, pane.id, &ev)
    }

    func wheel(_ pane: PaneKey, lines: Int, col: Int, row: Int, mods: UInt8) {
        guard let c = clients[pane.host], lines != 0 else { return }
        thurm_wheel(c, pane.id, Int32(clamping: lines),
                    UInt16(clamping: max(0, col)), UInt16(clamping: max(0, row)), mods)
    }

    func setSmoothScroll(_ pane: PaneKey, active: Bool) {
        guard let c = clients[pane.host] else { return }
        thurm_grid_set_smooth_scroll(c, pane.id, active)
    }

    // MARK: Keyboard Copy Mode

    func enterCopyMode(_ pane: PaneKey) -> CopyModeState? {
        guard let c = clients[pane.host],
              let raw = thurm_pane_copy_mode_enter(c, pane.id) else { return nil }
        defer { thurm_string_free(raw) }
        return CopyModeState(jsonString: String(cString: raw))
    }

    @discardableResult
    func exitCopyMode(_ pane: PaneKey) -> Bool {
        guard let c = clients[pane.host] else { return false }
        return thurm_pane_copy_mode_exit(c, pane.id)
    }

    func copyModeState(_ pane: PaneKey) -> CopyModeState? {
        guard let c = clients[pane.host],
              let raw = thurm_pane_copy_mode_state(c, pane.id) else { return nil }
        defer { thurm_string_free(raw) }
        return CopyModeState(jsonString: String(cString: raw))
    }

    func handleCopyModeKey(_ pane: PaneKey, keyJSON: String) -> CopyModeKeyResult? {
        guard let c = clients[pane.host] else { return nil }
        let raw: UnsafeMutablePointer<CChar>? = keyJSON.withCString { ptr in
            thurm_pane_copy_mode_key(c, pane.id, ptr)
        }
        guard let raw else { return nil }
        defer { thurm_string_free(raw) }
        return CopyModeKeyResult(jsonString: String(cString: raw))
    }

    // MARK: Semantic Command Blocks

    enum CommandBlocksFetchResult: Equatable {
        case blocks([CommandBlockInfo])
        case deferred
    }

    func commandBlocksResult(
        _ pane: PaneKey,
        expectedBlocksGeneration: UInt64,
        allowCachedSnapshot: Bool = true
    ) -> CommandBlocksFetchResult {
        guard let c = clients[pane.host] else { return .blocks([]) }
        var raw: UnsafeMutablePointer<CChar>?
        let status = thurm_pane_blocks_json_sync(
            c,
            pane.id,
            expectedBlocksGeneration,
            allowCachedSnapshot,
            &raw
        )
        if status < 0 {
            if let raw { thurm_string_free(raw) }
            return .deferred
        }
        guard status > 0, let raw else {
            if let raw { thurm_string_free(raw) }
            return .blocks([])
        }
        defer { thurm_string_free(raw) }
        guard let data = String(cString: raw).data(using: .utf8) else { return .blocks([]) }
        return .blocks((try? JSONDecoder().decode([CommandBlockInfo].self, from: data)) ?? [])
    }

    func commandBlocks(_ pane: PaneKey) -> [CommandBlockInfo] {
        guard let c = clients[pane.host],
              let raw = thurm_pane_blocks_json(c, pane.id)
        else { return [] }
        defer { thurm_string_free(raw) }
        guard let data = String(cString: raw).data(using: .utf8) else { return [] }
        return (try? JSONDecoder().decode([CommandBlockInfo].self, from: data)) ?? []
    }

    // MARK: In-Band Rich Flow Output Cards

    /// Snapshot-paired flow-card change token matching the latest published grid frame.
    /// Compare for equality only; it can reset when the local terminal is replaced and returns 0
    /// on the alternate screen or before the first published frame.
    func flowGeneration(_ pane: PaneKey) -> UInt64 {
        guard let c = clients[pane.host] else { return 0 }
        return thurm_pane_flow_generation(c, pane.id)
    }

    /// Flow cards captured with the latest published grid frame (never exposing DEC 2026
    /// synchronized-update state ahead of the displayed grid).
    func flowCards(_ pane: PaneKey) -> [FlowCardInfo] {
        guard let c = clients[pane.host],
              let raw = thurm_pane_flow_cards_json(c, pane.id)
        else { return [] }
        defer { thurm_string_free(raw) }
        guard let data = String(cString: raw).data(using: .utf8) else { return [] }
        return (try? JSONDecoder().decode([FlowCardInfo].self, from: data)) ?? []
    }

    @discardableResult
    func toggleCommandBlockFold(_ pane: PaneKey, blockId: UInt64) -> Bool? {
        guard let c = clients[pane.host] else { return nil }
        let res = thurm_pane_block_toggle_fold(c, pane.id, blockId)
        if res == 1 { return true }
        if res == 0 { return false }
        return nil
    }

    @discardableResult
    func setCommandBlockFolded(_ pane: PaneKey, blockId: UInt64, folded: Bool) -> Bool {
        guard let c = clients[pane.host] else { return false }
        return thurm_pane_block_set_folded(c, pane.id, blockId, folded)
    }

    func commandBlockOutputText(_ pane: PaneKey, blockId: UInt64, maxBytes: Int = 512 * 1024) -> String? {
        guard let c = clients[pane.host],
              let raw = thurm_pane_block_output_text(c, pane.id, blockId, max(0, maxBytes))
        else { return nil }
        defer { thurm_string_free(raw) }
        return String(cString: raw)
    }

    func commandBlockFailureContext(_ pane: PaneKey, blockId: UInt64) -> CommandBlockFailureContext? {
        guard let c = clients[pane.host],
              let raw = thurm_pane_block_failure_context_json(c, pane.id, blockId)
        else { return nil }
        defer { thurm_string_free(raw) }
        guard let data = String(cString: raw).data(using: .utf8) else { return nil }
        return try? JSONDecoder().decode(CommandBlockFailureContext.self, from: data)
    }

    /// Asynchronously writes `data` to a new private file on `host` (in its daemon's runtime
    /// directory), invoking `completion` on the main actor with the remote path or an error.
    func writeTempFileAsync(
        host: HostId,
        name: String,
        data: Data,
        timeout: TimeInterval = 30,
        completion: @escaping @MainActor @Sendable ((path: String?, error: String?)) -> Void
    ) {
        assert(Thread.isMainThread, "Core requests resolve connections on the main thread")
        guard let c = clients[host] else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated { completion((nil, "\(host) is not connected")) }
            }
            return
        }
        let box = Unmanaged.passRetained(TempFileResponseBox(completion)).toOpaque()
        let timeoutMs = UInt64(max(0, timeout) * 1000)
        let invoke: (UnsafePointer<UInt8>, Int) -> Void = { ptr, len in
            name.withCString { n in
                thurm_write_temp_file_async(c, n, ptr, len, timeoutMs, { ctx, raw in
                    guard let ctx else { return }
                    let box = Unmanaged<TempFileResponseBox>.fromOpaque(ctx).takeRetainedValue()
                    let text: String? = raw.map { ptr in
                        defer { thurm_string_free(ptr) }
                        return String(cString: ptr)
                    }
                    let parsed = text.flatMap(JSON.decode) as? [String: Any]
                    let result: (path: String?, error: String?)
                    if let path = jsonString(parsed?["Text"]) {
                        result = (path, nil)
                    } else {
                        result = (nil, jsonString(parsed?["error"]) ?? "cannot write the file")
                    }
                    DispatchQueue.main.async {
                        MainActor.assumeIsolated { box.completion(result) }
                    }
                }, box)
            }
        }
        if data.isEmpty {
            var empty: UInt8 = 0
            invoke(&empty, 0)
        } else {
            data.withUnsafeBytes { buf in
                guard let base = buf.bindMemory(to: UInt8.self).baseAddress else {
                    var empty: UInt8 = 0
                    invoke(&empty, 0)
                    return
                }
                invoke(base, buf.count)
            }
        }
    }

    // MARK: File transfers

    /// Whether `host`'s daemon listed `cap` when it connected.
    func hasCapability(_ host: HostId, _ cap: String) -> Bool {
        guard let c = clients[host] else { return false }
        return cap.withCString { thurm_has_capability(c, $0) }
    }

    /// Whether `host`'s daemon takes and sends files on streams.
    func canTransfer(_ host: HostId) -> Bool { hasCapability(host, "transfer") }

    /// Whether `host`'s daemon accepts direct-to-CWD and recursive folder uploads.
    func canTransferCwd(_ host: HostId) -> Bool { hasCapability(host, "transfer-cwd") }

    // MARK: Undo Close

    func supportsUndoClose(host: HostId = localHost) -> Bool {
        guard let c = clients[host] else { return false }
        return thurm_supports_undo_close(c)
    }

    func closePaneUndoableAsync(
        _ pane: PaneKey,
        undoableForSecs: UInt32 = 120,
        completion: @escaping @MainActor @Sendable (Bool) -> Void
    ) {
        let clamped = min(undoableForSecs, 600)
        let payload: Any = clamped > 0 && supportsUndoClose(host: pane.host)
            ? ["ClosePaneUndoable": ["pane": pane.number, "undoable_for_secs": clamped]]
            : ["ClosePane": ["pane": pane.number]]
        requestAsync(object: payload, host: pane.host, timeout: Core.mainThreadTimeout) { resp in
            completion(JSON.variant(resp)?.name == "Ok")
        }
    }

    func closePanesUndoableAsync(
        _ panes: [PaneKey],
        host: HostId,
        undoableForSecs: UInt32 = 120,
        completion: @escaping @MainActor @Sendable (Bool) -> Void
    ) {
        guard !panes.isEmpty, panes.allSatisfy({ $0.host == host }) else {
            completion(false)
            return
        }
        if panes.count == 1 {
            closePaneUndoableAsync(panes[0], undoableForSecs: undoableForSecs, completion: completion)
            return
        }
        let clamped = min(undoableForSecs, 600)
        guard clamped > 0, supportsUndoClose(host: host) else {
            completion(false)
            return
        }
        requestAsync(
            object: ["ClosePanesUndoable": ["panes": panes.map(\.number), "undoable_for_secs": clamped]],
            host: host,
            timeout: Core.mainThreadTimeout
        ) { resp in
            completion(JSON.variant(resp)?.name == "Ok")
        }
    }

    static func parseUndoCloseReply(_ resp: Any?, host: HostId) -> [PaneInfo]? {
        guard let v = JSON.variant(resp),
              v.name == "UndoRestored" || v.name == "UndoRestoredWithIdentity",
              let d = v.payload as? [String: Any],
              let list = d["panes"] as? [Any]
        else {
            return nil
        }
        let restored = list.compactMap { PaneInfo(json: $0, host: host) }
        return restored.isEmpty ? nil : restored
    }

    func supportsPaneUID(host: HostId = localHost) -> Bool {
        hasCapability(host, "pane-uid")
    }

    func fetchPaneInfoAsync(
        _ pane: PaneKey,
        completion: @escaping @MainActor @Sendable (PaneInfo?) -> Void
    ) {
        guard isConnected(pane.host) else {
            completion(nil)
            return
        }
        requestAsync(
            object: ["PaneInfo": ["pane": pane.number]],
            host: pane.host,
            timeout: Core.mainThreadTimeout
        ) { resp in
            guard let v = JSON.variant(resp),
                  PaneInfo.singleVariantNames.contains(v.name),
                  let info = PaneInfo(json: v.payload, host: pane.host)
            else {
                completion(nil)
                return
            }
            completion(info)
        }
    }

    func undoCloseAsync(
        host: HostId = localHost,
        completion: @escaping @MainActor @Sendable ([PaneInfo]?) -> Void
    ) {
        guard isConnected(host), supportsUndoClose(host: host) else {
            completion(nil)
            return
        }
        requestAsync(object: "UndoClose", host: host, timeout: Core.mainThreadTimeout) { resp in
            completion(Self.parseUndoCloseReply(resp, host: host))
        }
    }

    // MARK: Permission Prompts & Agent Interrupt

    func supportsPendingPrompt(host: HostId = localHost) -> Bool {
        guard let c = clients[host] else { return false }
        return thurm_supports_pending_prompt(c)
    }

    func supportsPermissionActions(host: HostId = localHost) -> Bool {
        guard let c = clients[host] else { return false }
        return thurm_supports_permission_actions(c)
    }

    func supportsAgentInterrupt(host: HostId = localHost) -> Bool {
        guard let c = clients[host] else { return false }
        return thurm_supports_agent_interrupt(c)
    }

    func supportsAgentPolicy(host: HostId = localHost) -> Bool {
        hasCapability(host, "agent-policy")
    }

    func fetchPendingPromptAsync(
        _ pane: PaneKey,
        completion: @escaping @MainActor @Sendable (Result<PermissionPrompt?, PermissionRequestError>) -> Void
    ) {
        guard isConnected(pane.host) else {
            completion(.failure(.unreachable))
            return
        }
        guard supportsPendingPrompt(host: pane.host) else {
            completion(.failure(.unsupported))
            return
        }
        requestAsync(
            object: ["GetPendingPrompt": ["pane": pane.number]],
            host: pane.host,
            timeout: Core.mainThreadTimeout
        ) { resp in
            completion(Self.classifyPendingPromptReply(resp, host: pane.host))
        }
    }

    func answerPermissionWithAsync(
        _ pane: PaneKey,
        prompt: UInt64,
        action: PermissionAction,
        completion: @escaping @MainActor @Sendable (Result<Void, PermissionRequestError>) -> Void
    ) {
        let validatedAction: PermissionAction
        if case .denyWithReason(let rawReason) = action {
            switch PermissionAction.sanitizeDenialReason(rawReason) {
            case .success(let clean):
                validatedAction = .denyWithReason(clean)
            case .failure(let err):
                completion(.failure(.invalidDenialReason(err.localizedDescription)))
                return
            }
        } else {
            validatedAction = action
        }

        guard isConnected(pane.host) else {
            completion(.failure(.unreachable))
            return
        }

        let payload: [String: Any]
        if supportsPermissionActions(host: pane.host) {
            payload = [
                "AnswerPermissionWith": [
                    "pane": pane.number,
                    "prompt": NSNumber(value: prompt),
                    "action": validatedAction.wireJSON,
                ],
            ]
        } else {
            switch validatedAction {
            case .allowOnce, .deny:
                payload = [
                    "AnswerPermission": [
                        "pane": pane.number,
                        "prompt": NSNumber(value: prompt),
                        "allow": validatedAction == .allowOnce,
                    ],
                ]
            case .allowForSession, .denyWithReason:
                // Never silently downgrade extended permission actions on legacy daemons.
                completion(.failure(.unsupported))
                return
            }
        }

        requestAsync(object: payload, host: pane.host, timeout: Core.mainThreadTimeout) { resp in
            completion(Self.classifyPermissionAnswerReply(resp))
        }
    }

    func interruptAgentAsync(
        _ pane: PaneKey,
        completion: @escaping @MainActor @Sendable (InterruptOutcome) -> Void
    ) {
        guard isConnected(pane.host) else {
            completion(.unreachable)
            return
        }
        guard supportsAgentInterrupt(host: pane.host) else {
            completion(.unsupported)
            return
        }
        requestAsync(
            object: ["InterruptAgent": ["pane": pane.number]],
            host: pane.host,
            timeout: Core.mainThreadTimeout
        ) { resp in
            completion(Self.classifyInterruptReply(resp))
        }
    }

    nonisolated static func classifyPendingPromptReply(
        _ resp: Any?,
        host: HostId
    ) -> Result<PermissionPrompt?, PermissionRequestError> {
        guard let resp else {
            return .failure(.unreachable)
        }
        if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
            return .failure(PermissionRequestError.fromDaemonError(err))
        }
        guard let v = JSON.variant(resp), v.name == "PendingPrompt" else {
            return .failure(.daemonError("Unexpected pending prompt response."))
        }
        if v.payload == nil || v.payload is NSNull {
            return .success(nil)
        }
        guard let d = v.payload as? [String: Any],
              let paneId = jsonUInt64(d["pane"]),
              let promptId = jsonUInt64(d["prompt"]) else {
            return .failure(.daemonError("Invalid pending prompt payload."))
        }
        let prompt = PermissionPrompt(
            pane: PaneKey(host, paneId),
            id: promptId,
            title: jsonString(d["title"]) ?? "Permission Required",
            body: jsonString(d["body"]) ?? "",
            verbatimRequest: jsonString(d["request"]),
            receivedAt: Date()
        )
        return .success(prompt)
    }

    nonisolated static func classifyPermissionAnswerReply(_ resp: Any?) -> Result<Void, PermissionRequestError> {
        guard let resp else {
            return .failure(.unreachable)
        }
        if JSON.variant(resp)?.name == "Ok" {
            return .success(())
        }
        if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
            return .failure(PermissionRequestError.fromDaemonError(err))
        }
        return .failure(.daemonError("Unexpected permission response."))
    }

    nonisolated static func classifyInterruptReply(_ resp: Any?) -> InterruptOutcome {
        guard let resp else {
            return .unreachable
        }
        if JSON.variant(resp)?.name == "Ok" {
            return .interrupted
        }
        guard let d = resp as? [String: Any], let err = jsonString(d["error"]) else {
            return .failed("Unexpected interrupt response.")
        }
        let lower = err.lowercased()
        if lower.contains("attached terminal") {
            return .attachedTerminal
        }
        if lower.contains("no working agent") {
            return .noWorkingAgent
        }
        if lower.contains("no such pane") || lower.contains("longer running") {
            return .paneExited
        }
        if lower.contains("does not know") || lower.contains("unknown request") || lower.contains("does not support") {
            return .unsupported
        }
        return .failed(err)
    }

    // MARK: Agent Permission Policy & Audit

    /// Reads `[agents.policy]` and floor metadata via `thurm_agent_policy_json()`.
    nonisolated static func readAgentPolicyJSONRaw() -> String? {
        guard let raw = thurm_agent_policy_json() else { return nil }
        defer { thurm_string_free(raw) }
        return String(cString: raw)
    }

    /// Validates and saves `[agents.policy]` JSON via `thurm_agent_policy_save()`.
    /// Returns `nil` on success or an error description on failure.
    nonisolated static func saveAgentPolicyJSONRaw(_ json: String) -> String? {
        let raw = json.withCString { thurm_agent_policy_save($0) }
        guard let raw else { return nil }
        defer { thurm_string_free(raw) }
        return String(cString: raw)
    }

    /// Loads `[agents.policy]` off `@MainActor` so config/overlay file reads never block UI.
    func loadAgentPolicyAsync(completion: @escaping @MainActor @Sendable (AgentPolicySnapshot?) -> Void) {
        DispatchQueue.global(qos: .userInitiated).async {
            let snapshot = Self.readAgentPolicyJSONRaw().flatMap(AgentPolicySnapshot.init(jsonString:))
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    completion(snapshot)
                }
            }
        }
    }

    /// Validates and saves `[agents.policy]` off `@MainActor`, then triggers `ReloadConfig` on success.
    func saveAgentPolicyAsync(
        _ payload: AgentPolicySavePayload,
        completion: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        guard let json = payload.encodeJSON() else {
            completion("Could not encode permission policy JSON.")
            return
        }
        DispatchQueue.global(qos: .userInitiated).async {
            let err = Self.saveAgentPolicyJSONRaw(json)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    if let err {
                        completion(err)
                    } else {
                        SessionManager.shared.reloadConfig(notifyDaemon: true, showToast: false)
                        completion(nil)
                    }
                }
            }
        }
    }

    func getPolicyAuditAsync(
        pane: UInt64? = nil,
        decision: PolicyDecisionKind? = nil,
        limit: Int = 100,
        host: HostId = localHost,
        completion: @escaping @MainActor @Sendable (Result<[PolicyAuditEntry], PolicyAuditError>) -> Void
    ) {
        guard isConnected(host) else {
            completion(.failure(PolicyAuditError("Daemon is not connected.")))
            return
        }
        guard supportsAgentPolicy(host: host) else {
            completion(.failure(PolicyAuditError("This daemon does not support agent policy auditing.")))
            return
        }
        var query: [String: Any] = [
            "limit": max(1, min(1000, limit)),
        ]
        if let pane { query["pane"] = pane }
        if let decision { query["decision"] = decision.rawValue }
        requestAsync(
            object: ["GetPolicyAudit": query],
            host: host,
            timeout: Core.mainThreadTimeout
        ) { resp in
            completion(Self.classifyPolicyAuditReply(resp))
        }
    }

    func clearPolicyAuditAsync(
        host: HostId = localHost,
        completion: @escaping @MainActor @Sendable (Result<Void, PolicyAuditError>) -> Void
    ) {
        guard isConnected(host) else {
            completion(.failure(PolicyAuditError("Daemon is not connected.")))
            return
        }
        guard supportsAgentPolicy(host: host) else {
            completion(.failure(PolicyAuditError("This daemon does not support agent policy auditing.")))
            return
        }
        requestAsync(
            object: "ClearPolicyAudit",
            host: host,
            timeout: Core.mainThreadTimeout
        ) { resp in
            completion(Self.classifyClearPolicyAuditReply(resp))
        }
    }

    nonisolated static func classifyPolicyAuditReply(_ resp: Any?) -> Result<[PolicyAuditEntry], PolicyAuditError> {
        guard let resp else {
            return .failure(PolicyAuditError("Daemon is not reachable."))
        }
        if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
            return .failure(PolicyAuditError(err))
        }
        guard let v = JSON.variant(resp), v.name == "PolicyAudit",
              let list = v.payload as? [Any] else {
            return .failure(PolicyAuditError("Unexpected policy audit response."))
        }
        return .success(list.compactMap(PolicyAuditEntry.init(json:)))
    }

    nonisolated static func classifyClearPolicyAuditReply(_ resp: Any?) -> Result<Void, PolicyAuditError> {
        guard let resp else {
            return .failure(PolicyAuditError("Daemon is not reachable."))
        }
        if JSON.variant(resp)?.name == "Ok" {
            return .success(())
        }
        if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
            return .failure(PolicyAuditError(err))
        }
        return .failure(PolicyAuditError("Unexpected response clearing policy audit log."))
    }

    /// Sends `files` (local paths, each with the name to send it as, or nil for its own) to
    /// `pane`'s host as one batch; the daemon types their paths into the pane once all have
    /// landed. `onProgress` and `onFinish` run on the main thread. Returns the id for
    /// `cancelTransfer`, or nil when nothing started (`onFinish` has the reason).
    @discardableResult
    func upload(_ pane: PaneKey, files: [(path: String, name: String?)],
                destination: UploadDestination = .drops,
                allowFolders: Bool = false,
                onProgress: @escaping @MainActor @Sendable (TransferProgress) -> Void,
                onFinish: @escaping @MainActor @Sendable (TransferOutcome) -> Void) -> UInt64? {
        guard let c = clients[pane.host] else {
            onFinish(TransferOutcome(error: "\(pane.host) is not connected"))
            return nil
        }
        let list: [[String: Any]] = files.map { f in
            var entry: [String: Any] = ["path": f.path]
            if let name = f.name { entry["name"] = name }
            return entry
        }
        let payload: Any = (destination == .drops && !allowFolders)
            ? list
            : [
                "destination": destination.rawValue,
                "allow_folders": allowFolders,
                "files": list,
            ] as [String: Any]
        let box = Unmanaged.passRetained(TransferBox(onProgress, onFinish)).toOpaque()
        let id = JSON.encode(payload).withCString { thurm_upload(c, pane.id, $0, coreTransferCallback, box) }
        return id == 0 ? nil : id
    }

    /// Fetches the file at `path` as `pane` sees it into `dest`: nothing is written while
    /// `ifVersion` is still its version (`notModified`), and a file over `maxBytes` (0: any size)
    /// is refused. Callbacks run on the main thread. Returns the id for `cancelTransfer`.
    @discardableResult
    func download(_ pane: PaneKey, path: String, to dest: URL, ifVersion: String? = nil,
                  maxBytes: UInt64 = 0,
                  onProgress: @escaping @MainActor @Sendable (TransferProgress) -> Void,
                  onFinish: @escaping @MainActor @Sendable (TransferOutcome) -> Void) -> UInt64? {
        guard let c = clients[pane.host] else {
            onFinish(TransferOutcome(error: "\(pane.host) is not connected"))
            return nil
        }
        let box = Unmanaged.passRetained(TransferBox(onProgress, onFinish)).toOpaque()
        let id = path.withCString { p in
            dest.path.withCString { d in
                if let ifVersion {
                    return ifVersion.withCString { v in
                        thurm_download(c, pane.id, p, d, v, maxBytes, coreTransferCallback, box)
                    }
                }
                return thurm_download(c, pane.id, p, d, nil, maxBytes, coreTransferCallback, box)
            }
        }
        return id == 0 ? nil : id
    }

    /// Fetches the file at `path` as `pane` sees it into the folder `dir` as `name` (or
    /// `name 2`… when taken), moved in by a rename that never replaces a file: nothing already
    /// in `dir` is touched. `savedTo` in the outcome is where it went. Callbacks on the main
    /// thread; returns the id for `cancelTransfer`.
    @discardableResult
    func download(_ pane: PaneKey, path: String, intoFolder dir: URL, name: String,
                  onProgress: @escaping @MainActor @Sendable (TransferProgress) -> Void,
                  onFinish: @escaping @MainActor @Sendable (TransferOutcome) -> Void) -> UInt64? {
        guard let c = clients[pane.host] else {
            onFinish(TransferOutcome(error: "\(pane.host) is not connected"))
            return nil
        }
        let box = Unmanaged.passRetained(TransferBox(onProgress, onFinish)).toOpaque()
        let id = path.withCString { p in
            dir.path.withCString { d in
                name.withCString { n in
                    thurm_download_to_folder(c, pane.id, p, d, n, coreTransferCallback, box)
                }
            }
        }
        return id == 0 ? nil : id
    }

    /// Stops an upload (nothing is typed or kept on the host) or a download.
    nonisolated func cancelTransfer(_ id: UInt64) {
        thurm_upload_cancel(id)
        thurm_download_cancel(id)
    }

    /// Starts a download (`download`), returning what cancels it; tests stand in for it.
    typealias DownloadStarter = @MainActor (_ pane: PaneKey, _ path: String, _ dest: URL, _ ifVersion: String?,
                                            _ maxBytes: UInt64,
                                            _ onProgress: @escaping @MainActor @Sendable (TransferProgress) -> Void,
                                            _ onFinish: @escaping @MainActor @Sendable (TransferOutcome) -> Void) -> (() -> Void)?

    /// What cancels transfer `id`, if it started.
    private static func cancelling(_ id: UInt64?) -> (() -> Void)? {
        id.map { id in { Core.shared.cancelTransfer(id) } }
    }

    static let startDownload: DownloadStarter = { pane, path, dest, ifVersion, maxBytes, onProgress, onFinish in
        cancelling(Core.shared.download(pane, path: path, to: dest, ifVersion: ifVersion, maxBytes: maxBytes,
                                        onProgress: onProgress, onFinish: onFinish))
    }

    /// Starts a download into a folder (`download(_:path:intoFolder:name:…)`), returning what
    /// cancels it; tests stand in for it.
    typealias FolderDownloadStarter = @MainActor (_ pane: PaneKey, _ path: String, _ dir: URL, _ name: String,
                                                  _ onProgress: @escaping @MainActor @Sendable (TransferProgress) -> Void,
                                                  _ onFinish: @escaping @MainActor @Sendable (TransferOutcome) -> Void) -> (() -> Void)?

    static let startFolderDownload: FolderDownloadStarter = { pane, path, dir, name, onProgress, onFinish in
        cancelling(Core.shared.download(pane, path: path, intoFolder: dir, name: name,
                                        onProgress: onProgress, onFinish: onFinish))
    }

    /// Starts an upload of one batch (`upload`), returning what cancels it; tests stand in for it.
    typealias UploadStarter = @MainActor (_ pane: PaneKey, _ files: [(path: String, name: String?)],
                                          _ destination: UploadDestination, _ allowFolders: Bool,
                                          _ onProgress: @escaping @MainActor @Sendable (TransferProgress) -> Void,
                                          _ onFinish: @escaping @MainActor @Sendable (TransferOutcome) -> Void) -> (() -> Void)?

    static let startUpload: UploadStarter = { pane, files, destination, allowFolders, onProgress, onFinish in
        cancelling(Core.shared.upload(pane, files: files, destination: destination, allowFolders: allowFolders,
                                      onProgress: onProgress, onFinish: onFinish))
    }

    /// Answers `host`'s clipboard query `id` with `data`, or refuses it (nil).
    func clipboardAnswer(host: HostId, id: UInt64, data: Data?) {
        guard let c = clients[host] else { return }
        guard let data else {
            thurm_clipboard_answer(c, id, nil, 0)
            return
        }
        // An empty answer still needs a pointer: NULL is a refusal.
        var empty: UInt8 = 0
        if data.isEmpty {
            thurm_clipboard_answer(c, id, &empty, 0)
            return
        }
        data.withUnsafeBytes { buf in
            thurm_clipboard_answer(c, id, buf.bindMemory(to: UInt8.self).baseAddress, buf.count)
        }
    }

    /// Asynchronously reads one byte chunk of a spooled clipboard blob (`Event::ClipboardSpoolReady`
    /// with `inline == nil`) from `host`.
    func clipboardReadChunk(
        host: HostId,
        pane: UInt64,
        id: UInt64,
        offset: UInt64,
        maxBytes: UInt32
    ) async throws -> ClipboardChunkResult {
        assert(Thread.isMainThread, "Core requests resolve connections on the main thread")
        guard let c = clients[host] else {
            throw ClipboardSpoolError(message: "\(host) is not connected")
        }
        return try await withCheckedThrowingContinuation { continuation in
            let box = Unmanaged.passRetained(ClipboardChunkBox(continuation)).toOpaque()
            thurm_clipboard_read_chunk_async(c, pane, id, offset, maxBytes, { ctx, data, len, eof, err in
                guard let ctx else { return }
                let box = Unmanaged<ClipboardChunkBox>.fromOpaque(ctx).takeRetainedValue()
                if let err {
                    box.continuation.resume(throwing: ClipboardSpoolError(message: String(cString: err)))
                    return
                }
                let chunk = (data != nil && len > 0) ? Data(bytes: data!, count: len) : Data()
                box.continuation.resume(returning: ClipboardChunkResult(data: chunk, eof: eof))
            }, box)
        }
    }

    // MARK: Agent Media

    /// Asynchronously reads one raw-byte chunk of an `AgentMediaRef` registered for `pane` via
    /// `thurm_read_agent_media_async`. Guarantees `completion` runs on `@MainActor` on every exit
    /// path (disconnect, invalid arguments, null pointer, RPC error, or success).
    func readAgentMedia(
        host: HostId,
        pane: UInt64,
        id: String,
        offset: UInt64 = 0,
        maxBytes: UInt32 = 256 * 1024,
        completion: @escaping @MainActor @Sendable (AgentMediaChunkOutcome) -> Void
    ) {
        assert(Thread.isMainThread, "Core requests resolve connections on the main thread")
        guard !id.isEmpty else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    completion(AgentMediaChunkOutcome(mime: nil, data: Data(), totalLen: 0, eof: true, error: "invalid media id"))
                }
            }
            return
        }
        guard let c = clients[host] else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    completion(AgentMediaChunkOutcome(mime: nil, data: Data(), totalLen: 0, eof: true, error: "\(host) is not connected"))
                }
            }
            return
        }
        let box = Unmanaged.passRetained(AgentMediaChunkBox(completion)).toOpaque()
        id.withCString { cId in
            thurm_read_agent_media_async(c, pane, cId, offset, maxBytes, { mimePtr, dataPtr, dataLen, totalLen, eof, errPtr, ctx in
                guard let ctx else { return }
                let box = Unmanaged<AgentMediaChunkBox>.fromOpaque(ctx).takeRetainedValue()
                let outcome: AgentMediaChunkOutcome
                if let errPtr {
                    outcome = AgentMediaChunkOutcome(
                        mime: nil,
                        data: Data(),
                        totalLen: totalLen,
                        eof: eof,
                        error: String(cString: errPtr)
                    )
                } else {
                    let mime = mimePtr.map { String(cString: $0) }
                    let bytes = (dataPtr != nil && dataLen > 0) ? Data(bytes: dataPtr!, count: dataLen) : Data()
                    outcome = AgentMediaChunkOutcome(
                        mime: mime,
                        data: bytes,
                        totalLen: totalLen,
                        eof: eof,
                        error: nil
                    )
                }
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        box.completion(outcome)
                    }
                }
            }, box)
        }
    }

    /// Streams all chunks of an `AgentMediaRef` registered for `pane` using `readAgentMedia`.
    func readAgentMediaAll(
        host: HostId,
        pane: UInt64,
        id: String,
        chunkSize: UInt32 = 256 * 1024
    ) async throws -> (mime: String?, data: Data) {
        let startEpoch = connectionEpoch(for: host)
        var offset: UInt64 = 0
        var assembled = Data()
        var resolvedMime: String?
        let maxTotal = Int(AgentMediaPolicy.maxBytes)

        while true {
            try Task.checkCancellation()
            guard connectionEpoch(for: host) == startEpoch, isConnected(host) else {
                throw AgentMediaError.fetchFailed("\(host) disconnected")
            }
            let outcome: AgentMediaChunkOutcome = await withCheckedContinuation { continuation in
                readAgentMedia(host: host, pane: pane, id: id, offset: offset, maxBytes: chunkSize) { outcome in
                    continuation.resume(returning: outcome)
                }
            }
            if let error = outcome.error {
                throw AgentMediaError.fetchFailed(error)
            }
            if outcome.totalLen > AgentMediaPolicy.maxBytes {
                throw AgentMediaError.payloadTooLarge(outcome.totalLen)
            }
            if resolvedMime == nil, let mime = outcome.mime {
                resolvedMime = mime
            }
            if !outcome.data.isEmpty {
                if assembled.count + outcome.data.count > maxTotal {
                    throw AgentMediaError.payloadTooLarge(UInt64(assembled.count + outcome.data.count))
                }
                if assembled.isEmpty, outcome.totalLen > 0, outcome.totalLen <= AgentMediaPolicy.maxBytes {
                    assembled.reserveCapacity(Int(outcome.totalLen))
                }
                assembled.append(outcome.data)
                offset &+= UInt64(outcome.data.count)
            }
            if outcome.eof || (outcome.totalLen > 0 && offset >= outcome.totalLen) || outcome.data.isEmpty {
                break
            }
        }
        return (resolvedMime, assembled)
    }

    // MARK: Git Diff & Agent Prompt

    enum GitDiffError: LocalizedError, Sendable {
        case notConnected(HostId)
        case unsupported(String)
        case invalidCommitRef
        case invalidPrompt
        case invalidResponse
        case daemon(String)

        var errorDescription: String? {
            switch self {
            case .notConnected(let host):
                return "\(host) is not connected."
            case .unsupported(let message):
                return message
            case .invalidCommitRef:
                return "Invalid commit reference."
            case .invalidPrompt:
                return "Prompt must contain text."
            case .invalidResponse:
                return "Unexpected response from daemon."
            case .daemon(let message):
                return message
            }
        }
    }

    func supportsGitDiff(host: HostId = localHost) -> Bool {
        guard let c = clients[host] else { return false }
        return thurm_supports_git_diff(c)
    }

    func supportsGitDiffScopes(host: HostId = localHost) -> Bool {
        guard let c = clients[host] else { return false }
        return thurm_supports_git_diff_scopes(c)
    }

    nonisolated static func decodeGitDiffResponse(_ text: String?, host: HostId) -> Result<GitDiff, Error> {
        guard let text else {
            return .failure(GitDiffError.notConnected(host))
        }
        let decoded = JSON.decode(text)
        if let d = decoded as? [String: Any], let err = jsonString(d["error"]) {
            return .failure(GitDiffError.daemon(err))
        }
        if let diff = GitDiff(json: decoded) {
            return .success(diff)
        }
        return .failure(GitDiffError.invalidResponse)
    }

    nonisolated static func decodeGitCommitsResponse(_ text: String?, host: HostId) -> Result<[GitCommitInfo], Error> {
        guard let text else {
            return .failure(GitDiffError.notConnected(host))
        }
        let decoded = JSON.decode(text)
        if let d = decoded as? [String: Any], let err = jsonString(d["error"]) {
            return .failure(GitDiffError.daemon(err))
        }
        if let commits = GitCommitInfo.decodeList(from: decoded) {
            return .success(commits)
        }
        return .failure(GitDiffError.invalidResponse)
    }

    func fetchGitDiffAsync(
        _ pane: PaneKey,
        scope: GitDiffScope = .working,
        timeoutMs: UInt64 = 12_000,
        completion: @escaping @MainActor @Sendable (Result<GitDiff, Error>) -> Void
    ) {
        assert(Thread.isMainThread, "Core requests resolve connections on the main thread")
        if case .commit(let rev) = scope, !GitDiffScope.isValidCommitRef(rev) {
            DispatchQueue.main.async {
                MainActor.assumeIsolated { completion(.failure(GitDiffError.invalidCommitRef)) }
            }
            return
        }
        guard let c = clients[pane.host] else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated { completion(.failure(GitDiffError.notConnected(pane.host))) }
            }
            return
        }
        if scope != .working, !thurm_supports_git_diff_scopes(c) {
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    completion(.failure(GitDiffError.unsupported("This daemon does not support scoped git diffs.")))
                }
            }
            return
        }
        let box = Unmanaged.passRetained(GitDiffResponseBox(host: pane.host, completion)).toOpaque()
        let effectiveTimeout = timeoutMs == 0 ? 12_000 : timeoutMs
        scope.wireJSONString.withCString { scopePtr in
            thurm_git_diff_scoped_async(c, pane.id, scopePtr, effectiveTimeout, { ctx, raw in
                guard let ctx else { return }
                let box = Unmanaged<GitDiffResponseBox>.fromOpaque(ctx).takeRetainedValue()
                let text: String? = raw.map { ptr in
                    defer { thurm_string_free(ptr) }
                    return String(cString: ptr)
                }
                DispatchQueue.global(qos: .userInitiated).async {
                    let result = Core.decodeGitDiffResponse(text, host: box.host)
                    DispatchQueue.main.async {
                        MainActor.assumeIsolated {
                            box.completion(result)
                        }
                    }
                }
            }, box)
        }
    }

    func fetchGitCommitsAsync(
        _ pane: PaneKey,
        limit: Int = 25,
        timeoutMs: UInt64 = 12_000,
        completion: @escaping @MainActor @Sendable (Result<[GitCommitInfo], Error>) -> Void
    ) {
        assert(Thread.isMainThread, "Core requests resolve connections on the main thread")
        guard let c = clients[pane.host] else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated { completion(.failure(GitDiffError.notConnected(pane.host))) }
            }
            return
        }
        guard thurm_supports_git_diff_scopes(c) else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    completion(.failure(GitDiffError.unsupported("This daemon does not support git commit history.")))
                }
            }
            return
        }
        let clampedLimit = UInt32(min(50, max(1, limit)))
        let effectiveTimeout = timeoutMs == 0 ? 12_000 : timeoutMs
        let box = Unmanaged.passRetained(GitCommitsResponseBox(host: pane.host, completion)).toOpaque()
        thurm_git_commits_async(c, pane.id, clampedLimit, effectiveTimeout, { ctx, raw in
            guard let ctx else { return }
            let box = Unmanaged<GitCommitsResponseBox>.fromOpaque(ctx).takeRetainedValue()
            let text: String? = raw.map { ptr in
                defer { thurm_string_free(ptr) }
                return String(cString: ptr)
            }
            DispatchQueue.global(qos: .userInitiated).async {
                let result = Core.decodeGitCommitsResponse(text, host: box.host)
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        box.completion(result)
                    }
                }
            }
        }, box)
    }

    func submitAgentPromptAsync(
        _ pane: PaneKey,
        text: String,
        timeoutMs: UInt64 = AgentStreamStore.defaultPromptTimeoutMs,
        completion: @escaping @MainActor @Sendable (Result<Void, Error>) -> Void
    ) {
        assert(Thread.isMainThread, "Core requests resolve connections on the main thread")
        let normalized = DiffReviewFormatter.sanitizePromptText(text)
        guard !normalized.isEmpty else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated { completion(.failure(GitDiffError.invalidPrompt)) }
            }
            return
        }
        guard isConnected(pane.host) else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated { completion(.failure(GitDiffError.notConnected(pane.host))) }
            }
            return
        }
        let effectiveTimeoutMs = max(1, timeoutMs)
        let payload = AgentStreamStore.makeAgentPromptPayload(
            pane: pane.id,
            text: normalized,
            timeoutMs: effectiveTimeoutMs
        )
        let rpcTimeout = max(15.0, TimeInterval(effectiveTimeoutMs) / 1000.0 + 5.0)
        requestAsync(object: payload, host: pane.host, timeout: rpcTimeout) { resp in
            guard let resp else {
                completion(.failure(GitDiffError.notConnected(pane.host)))
                return
            }
            if let d = resp as? [String: Any], let err = jsonString(d["error"]) {
                completion(.failure(GitDiffError.daemon(err)))
                return
            }
            if JSON.variant(resp)?.name == "AgentPrompt" {
                completion(.success(()))
            } else {
                completion(.failure(GitDiffError.invalidResponse))
            }
        }
    }

    // MARK: Program Resume v2

    func supportsProgramResumeV2(host: HostId = localHost) -> Bool {
        guard host == localHost, let c = clients[host] else { return false }
        return thurm_supports_program_resume_v2(c)
    }

    func resumeRecordsV2Async(
        pane: PaneKey? = nil,
        host: HostId = localHost,
        timeout: TimeInterval = Core.mainThreadTimeout,
        completion: @escaping @MainActor @Sendable ([PaneProgramResumeRecords]?) -> Void
    ) {
        assert(Thread.isMainThread, "Core requests resolve connections on the main thread")
        let effectiveHost = pane?.host ?? host
        guard effectiveHost == localHost,
              let c = clients[effectiveHost],
              thurm_supports_program_resume_v2(c)
        else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated { completion(nil) }
            }
            return
        }
        let allPanes = pane == nil
        let paneId = pane?.id ?? 0
        let timeoutMs = UInt64(max(0, timeout) * 1000)
        let box = Unmanaged.passRetained(ResponseBox { resp in
            completion(PaneProgramResumeRecords.decodeList(from: resp, host: effectiveHost))
        }).toOpaque()
        thurm_resume_records_v2_async(c, allPanes, paneId, timeoutMs, { ctx, raw in
            guard let ctx else { return }
            let box = Unmanaged<ResponseBox>.fromOpaque(ctx).takeRetainedValue()
            let text: String? = raw.map { ptr in
                defer { thurm_string_free(ptr) }
                return String(cString: ptr)
            }
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    box.completion(text.flatMap(JSON.decode))
                }
            }
        }, box)
    }

    // MARK: Remote operations

    /// `thurm_remote_call` with a pre-encoded JSON request string: blocking; ssh-backed
    /// operations belong off the main thread.
    nonisolated func remoteCallRaw(_ json: String) -> String? {
        guard let raw = thurm_remote_call(json) else { return nil }
        defer { thurm_string_free(raw) }
        return String(cString: raw)
    }

    /// `thurm_remote_call`: blocking; ssh-backed operations belong off the main thread.
    nonisolated func remoteCall(_ object: [String: Any]) -> Any? {
        remoteCallRaw(JSON.encode(object)).flatMap(JSON.decode)
    }
}

/// Carries a `requestAsync` completion through the C callback.
private final class ResponseBox: Sendable {
    let completion: @MainActor @Sendable (Any?) -> Void
    init(_ completion: @escaping @MainActor @Sendable (Any?) -> Void) { self.completion = completion }
}

private final class GitDiffResponseBox: Sendable {
    let host: HostId
    let completion: @MainActor @Sendable (Result<GitDiff, Error>) -> Void

    init(host: HostId, _ completion: @escaping @MainActor @Sendable (Result<GitDiff, Error>) -> Void) {
        self.host = host
        self.completion = completion
    }
}

private final class GitCommitsResponseBox: Sendable {
    let host: HostId
    let completion: @MainActor @Sendable (Result<[GitCommitInfo], Error>) -> Void

    init(host: HostId, _ completion: @escaping @MainActor @Sendable (Result<[GitCommitInfo], Error>) -> Void) {
        self.host = host
        self.completion = completion
    }
}

/// Carries a `writeTempFileAsync` completion through the C callback.
private final class TempFileResponseBox: Sendable {
    let completion: @MainActor @Sendable ((path: String?, error: String?)) -> Void
    init(_ completion: @escaping @MainActor @Sendable ((path: String?, error: String?)) -> Void) {
        self.completion = completion
    }
}

struct ClipboardChunkResult: Sendable {
    let data: Data
    let eof: Bool
}

struct ClipboardSpoolError: LocalizedError, Sendable {
    let message: String
    var errorDescription: String? { message }
}

private final class ClipboardChunkBox: Sendable {
    let continuation: CheckedContinuation<ClipboardChunkResult, Error>
    init(_ continuation: CheckedContinuation<ClipboardChunkResult, Error>) {
        self.continuation = continuation
    }
}

struct AgentMediaChunkOutcome: Sendable {
    let mime: String?
    let data: Data
    let totalLen: UInt64
    let eof: Bool
    let error: String?
}

private final class AgentMediaChunkBox: Sendable {
    let completion: @MainActor @Sendable (AgentMediaChunkOutcome) -> Void
    init(_ completion: @escaping @MainActor @Sendable (AgentMediaChunkOutcome) -> Void) {
        self.completion = completion
    }
}

enum DirectHostErrorKind: String, Sendable {
    case unknownHostKey = "unknown_host_key"
    case hostKeyChanged = "host_key_changed"
    case hostKeyRevoked = "host_key_revoked"
    case unsupportedHostKey = "unsupported_host_key"
    case keyRejected = "key_rejected"
    case passwordRejected = "password_rejected"
    case importedKeyRejected = "imported_key_rejected"
    case passphraseRequired = "passphrase_required"
    case badPassphrase = "bad_passphrase"
    case unsupportedKey = "unsupported_key"
    case invalidKey = "invalid_key"
    case unsafeAgentSocket = "unsafe_agent_socket"
    case agentUnavailable = "agent_unavailable"
    case unsafeIdentityFile = "unsafe_identity_file"
    case identityFileReadFailed = "identity_file_read_failed"
    case unsupportedProxyConfig = "unsupported_proxy_config"
    case invalidConfig = "invalid_config"
    case tailscaleCheckRequired = "tailscale_check_required"
    case authCancelled = "auth_cancelled"
    case authFailed = "auth_failed"
    case failed = "failed"

    var requiresAttention: Bool {
        switch self {
        case .failed, .authCancelled:
            return false
        default:
            return true
        }
    }

    var isPassphraseError: Bool {
        self == .passphraseRequired || self == .badPassphrase
    }

    var isHostKeyError: Bool {
        switch self {
        case .unknownHostKey, .hostKeyChanged, .hostKeyRevoked, .unsupportedHostKey:
            return true
        default:
            return false
        }
    }
}

struct DirectHostConnectError: LocalizedError, Equatable, Sendable {
    let kind: DirectHostErrorKind
    let message: String
    let fingerprint: String?
    let url: String?

    var errorDescription: String? { message }

    static func parse(_ raw: String?) -> DirectHostConnectError {
        guard let raw, let d = JSON.decode(raw) as? [String: Any] else {
            return DirectHostConnectError(
                kind: .failed,
                message: raw ?? "Cannot connect to direct host.",
                fingerprint: nil,
                url: nil
            )
        }
        let kindStr = jsonString(d["kind"]) ?? "failed"
        let kind = DirectHostErrorKind(rawValue: kindStr) ?? .failed
        let msg = jsonString(d["message"]) ?? raw
        let fp = jsonString(d["fingerprint"])
        let url = jsonString(d["url"])
        return DirectHostConnectError(kind: kind, message: msg, fingerprint: fp, url: url)
    }
}

struct DirectHostProbeInfo: Equatable, Sendable {
    enum Status: Equatable, Sendable {
        case pinned
        case known
        case unknown
        case mismatch
    }

    let status: Status
    let host: String
    let port: Int
    let user: String
    let algorithm: String
    let fingerprint: String
    let existingFingerprints: [String]
}

enum DirectHostProbeResult: Equatable, Sendable {
    case probed(DirectHostProbeInfo)
    case revoked(String)
    case unsupportedAlgorithm(String)
    case failed(DirectHostConnectError)

    static func parse(json: String?, errorJSON: String?, hadPinnedKeys: Bool) -> DirectHostProbeResult {
        if let json, let d = JSON.decode(json) as? [String: Any] {
            let algorithm = jsonString(d["algorithm"]) ?? ""
            let fingerprint = jsonString(d["fingerprint"]) ?? ""
            let host = jsonString(d["host"]) ?? ""
            let port = jsonInt(d["port"]) ?? 22
            let user = jsonString(d["user"]) ?? ""
            let trusted = jsonBool(d["trusted"]) ?? false
            let knownFingerprints = (d["known_hosts_fingerprints"] as? [Any])?.compactMap { jsonString($0) } ?? []
            let status: DirectHostProbeInfo.Status
            if let explicit = jsonString(d["status"]) {
                switch explicit {
                case "pinned": status = .pinned
                case "known": status = .known
                case "mismatch": status = .mismatch
                default: status = .unknown
                }
            } else if trusted {
                status = hadPinnedKeys ? .pinned : .known
            } else if !knownFingerprints.isEmpty {
                status = .mismatch
            } else {
                status = .unknown
            }
            return .probed(DirectHostProbeInfo(
                status: status,
                host: host,
                port: port,
                user: user,
                algorithm: algorithm,
                fingerprint: fingerprint,
                existingFingerprints: knownFingerprints
            ))
        }
        let err = DirectHostConnectError.parse(errorJSON)
        switch err.kind {
        case .hostKeyRevoked:
            return .revoked(err.message)
        case .unsupportedHostKey:
            return .unsupportedAlgorithm(err.message)
        default:
            return .failed(err)
        }
    }
}
