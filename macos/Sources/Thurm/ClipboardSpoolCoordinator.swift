import Foundation

/// Coordinates focus-gated delivery of daemon `ClipboardSpoolReady` events to the macOS pasteboard.
/// Inline payloads (`<= 48 KiB`) apply immediately when allowed; large blobs (`> 48 KiB`, up to
/// `16 MiB`) are pulled asynchronously off `@MainActor` only while the originating pane remains
/// focused and the host connection epoch stays unchanged.
@MainActor
final class ClipboardSpoolCoordinator {
    nonisolated static let maxBytes = 16 * 1024 * 1024
    nonisolated static let chunkBytes: UInt32 = 256 * 1024

    typealias FocusCheck = @MainActor @Sendable (PaneKey) -> Bool
    typealias PolicyCheck = @MainActor @Sendable (HostId) -> Bool
    typealias EpochCheck = @MainActor @Sendable (HostId) -> Int
    typealias ChunkReader = @MainActor @Sendable (PaneKey, UInt64, UInt64, UInt32) async throws -> ClipboardChunkResult
    typealias PasteboardWriter = @MainActor @Sendable (String) -> Bool

    private let isFocused: FocusCheck
    private let writeAllowed: PolicyCheck
    private let currentEpoch: EpochCheck
    private let readChunk: ChunkReader
    private let writePasteboard: PasteboardWriter

    private var activeTask: Task<Void, Never>?
    private var inFlightTasks: [UUID: Task<Void, Never>] = [:]
    private(set) var activePane: PaneKey?
    private var generation: UInt64 = 0

    init(
        isFocused: @escaping FocusCheck,
        writeAllowed: @escaping PolicyCheck,
        currentEpoch: @escaping EpochCheck,
        readChunk: @escaping ChunkReader,
        writePasteboard: @escaping PasteboardWriter = { PasteboardCache.shared.writeString($0) }
    ) {
        self.isFocused = isFocused
        self.writeAllowed = writeAllowed
        self.currentEpoch = currentEpoch
        self.readChunk = readChunk
        self.writePasteboard = writePasteboard
    }

    func cancel() {
        generation &+= 1
        activeTask?.cancel()
        activeTask = nil
        activePane = nil
    }

    func cancel(pane: PaneKey) {
        if activePane == pane {
            cancel()
        }
    }

    func cancel(host: HostId) {
        if activePane?.host == host {
            cancel()
        }
    }

    func waitForIdleForTesting() async {
        while let task = inFlightTasks.values.first {
            await task.value
        }
    }

    func handleSpoolReady(_ key: PaneKey, id: UInt64, bytes: UInt64, inline: String?) {
        if let inline {
            guard writeAllowed(key.host) else { return }
            cancel()
            _ = writePasteboard(inline)
            return
        }

        guard bytes > 0, bytes <= UInt64(Self.maxBytes) else { return }
        guard isFocused(key) else { return }
        guard writeAllowed(key.host) else { return }
        guard isFocused(key) else { return }
        let epoch = currentEpoch(key.host)

        cancel()
        generation &+= 1
        let gen = generation
        activePane = key

        let isStillValid: @MainActor @Sendable (PaneKey, Int, UInt64) -> Bool = { [weak self] pane, expectedEpoch, expectedGen in
            guard let self else { return false }
            return self.generation == expectedGen
                && self.currentEpoch(pane.host) == expectedEpoch
                && self.isFocused(pane)
        }
        let reader = readChunk

        let taskID = UUID()
        let task = Task { @MainActor [weak self] in
            defer {
                self?.inFlightTasks.removeValue(forKey: taskID)
            }
            let text = await Self.fetchBlob(
                key: key,
                id: id,
                expectedBytes: bytes,
                epoch: epoch,
                gen: gen,
                isStillValid: isStillValid,
                readChunk: reader
            )
            guard let self else { return }
            guard !Task.isCancelled,
                  self.generation == gen,
                  self.currentEpoch(key.host) == epoch,
                  self.isFocused(key),
                  self.writeAllowed(key.host) else {
                if self.generation == gen {
                    self.activeTask = nil
                    self.activePane = nil
                }
                return
            }
            self.activeTask = nil
            self.activePane = nil
            if let text {
                _ = self.writePasteboard(text)
            }
        }
        inFlightTasks[taskID] = task
        activeTask = task
    }

    private nonisolated static func fetchBlob(
        key: PaneKey,
        id: UInt64,
        expectedBytes: UInt64,
        epoch: Int,
        gen: UInt64,
        isStillValid: @MainActor @Sendable (PaneKey, Int, UInt64) -> Bool,
        readChunk: ChunkReader
    ) async -> String? {
        let capacity = min(Int(clamping: expectedBytes), maxBytes)
        var assembled = Data()
        assembled.reserveCapacity(capacity)
        var offset: UInt64 = 0

        while true {
            if Task.isCancelled { return nil }
            let valid = await isStillValid(key, epoch, gen)
            if !valid { return nil }
            let chunk: ClipboardChunkResult
            do {
                chunk = try await readChunk(key, id, offset, chunkBytes)
            } catch {
                return nil
            }
            if Task.isCancelled { return nil }
            if chunk.data.isEmpty && !chunk.eof {
                return nil
            }
            if assembled.count + chunk.data.count > maxBytes {
                return nil
            }
            assembled.append(chunk.data)
            offset += UInt64(chunk.data.count)
            if chunk.eof {
                break
            }
        }
        if Task.isCancelled { return nil }
        return String(data: assembled, encoding: .utf8)
    }
}
