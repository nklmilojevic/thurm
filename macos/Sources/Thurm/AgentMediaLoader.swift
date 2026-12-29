import CoreGraphics
import CryptoKit
import Darwin
import Foundation
import ImageIO
import os

enum AgentMediaError: Error, Equatable, Sendable {
    case invalidMediaReference
    case unsupportedMimeType(String?)
    case invalidMagicBytes
    case payloadTooLarge(UInt64)
    case decodeFailed
    case unsafeCachePath
    case diskWriteFailed(Int32)
    case cancelled
    case fetchFailed(String)
}

/// Pure Foundation + ImageIO + CoreGraphics raster media cache and off-`@MainActor` thumbnail decoder.
///
/// Enforces:
/// - Strict raster allowlist (`image/png`, `image/jpeg`, `image/webp`, `image/gif`, `image/heic`) via both declared MIME and magic bytes.
/// - Bounded 64 MiB LRU in-memory `CGImage` thumbnail cache.
/// - Isolated on-disk cache under `Caches/agent-media` (`0o700` dir, `0o600` `O_NOFOLLOW`/atomic files, excluded from backup, 256 MiB LRU eviction) keyed by `(hostId, daemonIdOrEpoch, mediaKey, version)`.
/// - Off-`@MainActor` `CGImageSourceCreateThumbnailAtIndex` decoding.
final class AgentMediaLoader: @unchecked Sendable {
    struct Scope: Hashable, Sendable {
        let hostId: String
        let daemonIdOrEpoch: String
        let paneId: UInt64
        let media: AgentMediaRef

        init(hostId: String, daemonIdOrEpoch: String, paneId: UInt64, media: AgentMediaRef) {
            self.hostId = hostId
            self.daemonIdOrEpoch = daemonIdOrEpoch
            self.paneId = paneId
            self.media = media
        }
    }

    struct LoadedThumbnail: @unchecked Sendable {
        let image: CGImage
        let mimeType: String
        let pixelWidth: Int
        let pixelHeight: Int
    }

    struct LoadedMedia: Sendable {
        let data: Data
        let mimeType: String
        let diskURL: URL?
    }

    typealias FetchHandler = @Sendable (_ paneId: UInt64, _ media: AgentMediaRef) async throws -> (mime: String?, data: Data)

    static let shared = AgentMediaLoader()

    static let defaultMemoryLimitBytes = 64 * 1024 * 1024
    static let defaultDiskLimitBytes = 256 * 1024 * 1024

    // MARK: - In-Memory Thumbnail LRU (64 MiB default)

    private struct ThumbnailKey: Hashable, Sendable {
        let hostId: String
        let cacheDigest: String
        let maxPixelSize: Int
    }

    private struct ThumbnailEntry: @unchecked Sendable {
        let key: ThumbnailKey
        let thumbnail: LoadedThumbnail
        let costBytes: Int
    }

    private final class MemoryCache: @unchecked Sendable {
        let maxBytes: Int
        var totalBytes: Int = 0
        var entries: [ThumbnailKey: ThumbnailEntry] = [:]
        var lruOrder: [ThumbnailKey] = []

        init(maxBytes: Int) {
            self.maxBytes = max(1, maxBytes)
        }

        func get(_ key: ThumbnailKey) -> LoadedThumbnail? {
            guard let entry = entries[key] else { return nil }
            if let idx = lruOrder.firstIndex(of: key) {
                lruOrder.remove(at: idx)
            }
            lruOrder.append(key)
            return entry.thumbnail
        }

        func insert(_ key: ThumbnailKey, thumbnail: LoadedThumbnail) {
            let cost = max(4, thumbnail.pixelWidth * thumbnail.pixelHeight * 4)
            guard cost <= maxBytes else { return }
            if let existing = entries.removeValue(forKey: key) {
                totalBytes -= existing.costBytes
                if let idx = lruOrder.firstIndex(of: key) {
                    lruOrder.remove(at: idx)
                }
            }
            entries[key] = ThumbnailEntry(key: key, thumbnail: thumbnail, costBytes: cost)
            lruOrder.append(key)
            totalBytes += cost
            while totalBytes > maxBytes, !lruOrder.isEmpty {
                let oldest = lruOrder.removeFirst()
                if let removed = entries.removeValue(forKey: oldest) {
                    totalBytes -= removed.costBytes
                }
            }
        }

        func removeAll(forHost hostId: String?) {
            guard let hostId else {
                entries.removeAll()
                lruOrder.removeAll()
                totalBytes = 0
                return
            }
            let keysToRemove = entries.keys.filter { $0.hostId == hostId }
            for key in keysToRemove {
                if let removed = entries.removeValue(forKey: key) {
                    totalBytes -= removed.costBytes
                }
            }
            lruOrder.removeAll { $0.hostId == hostId }
        }
    }

    // MARK: - In-Flight Task Registry

    private struct InFlightKey: Hashable, Sendable {
        let hostId: String
        let paneId: UInt64
        let cacheDigest: String
    }

    private final class FetchWaiter: @unchecked Sendable {
        let id = UUID()
        var cont: CheckedContinuation<LoadedMedia, Error>?
        var cancelled = false
        var attached = false
    }

    private struct InFlightEntry: Sendable {
        let id: UUID
        let task: Task<Void, Never>
        var waiters: [UUID: FetchWaiter] = [:]
    }

    private struct DiskEntry: Sendable {
        let url: URL
        let hostDirName: String
        let byteSize: Int64
        var lastAccess: Date
    }

    private struct State: Sendable {
        var memoryCache: MemoryCache
        var inFlightFetches: [InFlightKey: InFlightEntry] = [:]
        var diskInitialized = false
        var diskEntries: [String: DiskEntry] = [:]
        var diskTotalBytes: Int64 = 0
    }

    let cacheRoot: URL
    let diskLimitBytes: Int64
    var memoryCacheBytes: Int { stateLock.withLock { $0.memoryCache.totalBytes } }
    var inFlightWaiterCount: Int {
        stateLock.withLock { state in
            state.inFlightFetches.values.reduce(0) { $0 + $1.waiters.count }
        }
    }
    var diskCacheBytes: Int64 {
        diskQueue.sync {
            ensureDiskIndexLoadedLocked()
            return stateLock.withLock { $0.diskTotalBytes }
        }
    }

    private let stateLock: OSAllocatedUnfairLock<State>
    private let diskQueue = DispatchQueue(label: "com.thurm.agent-media.disk", qos: .utility)

    init(
        cacheRoot: URL? = nil,
        memoryLimitBytes: Int = AgentMediaLoader.defaultMemoryLimitBytes,
        diskLimitBytes: Int = AgentMediaLoader.defaultDiskLimitBytes
    ) {
        let baseRoot: URL
        if let cacheRoot {
            baseRoot = cacheRoot
        } else {
            let caches = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
                ?? FileManager.default.temporaryDirectory
            baseRoot = caches.appendingPathComponent("agent-media", isDirectory: true)
        }
        self.cacheRoot = baseRoot
        self.diskLimitBytes = Int64(max(1, diskLimitBytes))
        self.stateLock = OSAllocatedUnfairLock(
            initialState: State(memoryCache: MemoryCache(maxBytes: memoryLimitBytes))
        )
    }

    // MARK: - Public API

    func loadThumbnail(
        scope: Scope,
        maxPixelSize: Int = 840,
        fetcher: @escaping FetchHandler
    ) async throws -> LoadedThumbnail {
        let clampedPixels = max(32, min(maxPixelSize, 2048))
        let digest = Self.cacheDigest(for: scope)
        let thumbKey = ThumbnailKey(hostId: scope.hostId, cacheDigest: digest, maxPixelSize: clampedPixels)

        if let hit = stateLock.withLock({ $0.memoryCache.get(thumbKey) }) {
            return hit
        }

        let media = try await loadOriginalData(scope: scope, fetcher: fetcher)
        try Task.checkCancellation()

        let decoded: LoadedThumbnail = try await Task.detached(priority: .userInitiated) {
            try Task.checkCancellation()
            guard let cgImage = Self.decodeThumbnailCGImage(from: media.data, maxPixelSize: clampedPixels) else {
                throw AgentMediaError.decodeFailed
            }
            return LoadedThumbnail(
                image: cgImage,
                mimeType: media.mimeType,
                pixelWidth: cgImage.width,
                pixelHeight: cgImage.height
            )
        }.value

        stateLock.withLock { state in
            state.memoryCache.insert(thumbKey, thumbnail: decoded)
        }
        return decoded
    }

    func loadOriginalData(
        scope: Scope,
        fetcher: @escaping FetchHandler
    ) async throws -> LoadedMedia {
        guard !scope.hostId.isEmpty,
              AgentMediaPolicy.isValidMediaID(scope.media.mediaID) else {
            throw AgentMediaError.invalidMediaReference
        }
        if let declared = scope.media.mimeType, !AgentMediaPolicy.isAllowedMimeType(declared) {
            throw AgentMediaError.unsupportedMimeType(declared)
        }

        let digest = Self.cacheDigest(for: scope)
        let hostDir = Self.hostDirectoryName(for: scope.hostId)
        let fileExt = Self.fileExtension(forMime: scope.media.mimeType)

        // 1. Check isolated disk cache off the caller/main actor.
        if let cached = try await readDiskCache(
            hostDirName: hostDir,
            digest: digest,
            expectedExt: fileExt,
            declaredMime: scope.media.mimeType
        ) {
            return cached
        }

        try Task.checkCancellation()

        // 2. Deduplicate concurrent remote fetches within the same (host, pane, digest).
        // Each caller tracks its own waiter continuation so cancelling one view cancels the
        // underlying fetch ONLY when the last waiter leaves.
        let inFlightKey = InFlightKey(hostId: scope.hostId, paneId: scope.paneId, cacheDigest: digest)
        let waiter = FetchWaiter()

        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { cont in
                let resumeCancelledNow: Bool = stateLock.withLock { state in
                    if waiter.cancelled {
                        return true
                    }
                    waiter.cont = cont
                    waiter.attached = true
                    if var existing = state.inFlightFetches[inFlightKey] {
                        existing.waiters[waiter.id] = waiter
                        state.inFlightFetches[inFlightKey] = existing
                        return false
                    }
                    let entryID = UUID()
                    let newTask = Task<Void, Never>(priority: .userInitiated) { [weak self] in
                        let outcome: Result<LoadedMedia, Error>
                        do {
                            guard let self else { throw AgentMediaError.cancelled }
                            let fetched = try await fetcher(scope.paneId, scope.media)
                            try Task.checkCancellation()
                            let resolvedMime = try Self.validateRasterPayload(
                                fetched.data,
                                declaredMime: fetched.mime ?? scope.media.mimeType
                            )
                            let diskURL = try? await self.writeDiskCache(
                                data: fetched.data,
                                hostDirName: hostDir,
                                digest: digest,
                                mimeType: resolvedMime
                            )
                            outcome = .success(LoadedMedia(data: fetched.data, mimeType: resolvedMime, diskURL: diskURL))
                        } catch {
                            outcome = .failure(error)
                        }
                        self?.finishInFlightFetch(key: inFlightKey, entryID: entryID, result: outcome)
                    }
                    state.inFlightFetches[inFlightKey] = InFlightEntry(
                        id: entryID,
                        task: newTask,
                        waiters: [waiter.id: waiter]
                    )
                    return false
                }
                if resumeCancelledNow {
                    cont.resume(throwing: CancellationError())
                }
            }
        } onCancel: {
            let (immediateCont, taskToCancel) = stateLock.withLock { state -> (CheckedContinuation<LoadedMedia, Error>?, Task<Void, Never>?) in
                waiter.cancelled = true
                let c = waiter.cont
                waiter.cont = nil
                guard waiter.attached, var entry = state.inFlightFetches[inFlightKey] else {
                    return (c, nil)
                }
                entry.waiters.removeValue(forKey: waiter.id)
                if entry.waiters.isEmpty {
                    state.inFlightFetches.removeValue(forKey: inFlightKey)
                    return (c, entry.task)
                }
                state.inFlightFetches[inFlightKey] = entry
                return (c, nil)
            }
            taskToCancel?.cancel()
            immediateCont?.resume(throwing: CancellationError())
        }
    }

    private func finishInFlightFetch(
        key: InFlightKey,
        entryID: UUID,
        result: Result<LoadedMedia, Error>
    ) {
        let continuations = stateLock.withLock { state -> [CheckedContinuation<LoadedMedia, Error>] in
            guard let entry = state.inFlightFetches[key], entry.id == entryID else {
                return []
            }
            state.inFlightFetches.removeValue(forKey: key)
            var out: [CheckedContinuation<LoadedMedia, Error>] = []
            out.reserveCapacity(entry.waiters.count)
            for waiter in entry.waiters.values {
                if let cont = waiter.cont {
                    waiter.cont = nil
                    out.append(cont)
                }
            }
            return out
        }
        for cont in continuations {
            cont.resume(with: result)
        }
    }

    func cancelPane(hostId: String, paneId: UInt64) {
        let (tasksToCancel, conts) = stateLock.withLock { state -> ([Task<Void, Never>], [CheckedContinuation<LoadedMedia, Error>]) in
            let keys = state.inFlightFetches.keys.filter { $0.hostId == hostId && $0.paneId == paneId }
            var tasks: [Task<Void, Never>] = []
            var conts: [CheckedContinuation<LoadedMedia, Error>] = []
            for key in keys {
                if let entry = state.inFlightFetches.removeValue(forKey: key) {
                    tasks.append(entry.task)
                    for waiter in entry.waiters.values {
                        if let cont = waiter.cont {
                            waiter.cont = nil
                            conts.append(cont)
                        }
                    }
                }
            }
            return (tasks, conts)
        }
        for task in tasksToCancel { task.cancel() }
        for cont in conts { cont.resume(throwing: AgentMediaError.cancelled) }
    }

    func cancelHost(_ hostId: String) {
        let (tasksToCancel, conts) = stateLock.withLock { state -> ([Task<Void, Never>], [CheckedContinuation<LoadedMedia, Error>]) in
            let keys = state.inFlightFetches.keys.filter { $0.hostId == hostId }
            var tasks: [Task<Void, Never>] = []
            var conts: [CheckedContinuation<LoadedMedia, Error>] = []
            for key in keys {
                if let entry = state.inFlightFetches.removeValue(forKey: key) {
                    tasks.append(entry.task)
                    for waiter in entry.waiters.values {
                        if let cont = waiter.cont {
                            waiter.cont = nil
                            conts.append(cont)
                        }
                    }
                }
            }
            return (tasks, conts)
        }
        for task in tasksToCancel { task.cancel() }
        for cont in conts { cont.resume(throwing: AgentMediaError.cancelled) }
    }

    func purgeHost(_ hostId: String) {
        cancelHost(hostId)
        stateLock.withLock { state in
            state.memoryCache.removeAll(forHost: hostId)
        }
        let hostDirName = Self.hostDirectoryName(for: hostId)
        diskQueue.sync {
            ensureDiskIndexLoadedLocked()
            let hostDirURL = cacheRoot.appendingPathComponent(hostDirName, isDirectory: true)
            _ = try? FileManager.default.removeItem(at: hostDirURL)
            stateLock.withLock { state in
                let keysToRemove = state.diskEntries.keys.filter { state.diskEntries[$0]?.hostDirName == hostDirName }
                for k in keysToRemove {
                    if let removed = state.diskEntries.removeValue(forKey: k) {
                        state.diskTotalBytes = max(0, state.diskTotalBytes - removed.byteSize)
                    }
                }
            }
        }
    }

    func purgeAll() {
        let (allTasks, conts) = stateLock.withLock { state -> ([Task<Void, Never>], [CheckedContinuation<LoadedMedia, Error>]) in
            let entries = Array(state.inFlightFetches.values)
            state.inFlightFetches.removeAll()
            state.memoryCache.removeAll(forHost: nil)
            var tasks: [Task<Void, Never>] = []
            var conts: [CheckedContinuation<LoadedMedia, Error>] = []
            for entry in entries {
                tasks.append(entry.task)
                for waiter in entry.waiters.values {
                    if let cont = waiter.cont {
                        waiter.cont = nil
                        conts.append(cont)
                    }
                }
            }
            return (tasks, conts)
        }
        for t in allTasks { t.cancel() }
        for c in conts { c.resume(throwing: AgentMediaError.cancelled) }
        diskQueue.sync {
            _ = try? FileManager.default.removeItem(at: cacheRoot)
            stateLock.withLock { state in
                state.diskEntries.removeAll()
                state.diskTotalBytes = 0
                state.diskInitialized = false
            }
        }
    }

    // MARK: - Raster Sniffing, Validation & Off-MainActor Thumbnailing

    static func sniffRasterMimeType(_ data: Data) -> String? {
        let count = data.count
        guard count >= 4 else { return nil }
        return data.withUnsafeBytes { rawBuf -> String? in
            guard let ptr = rawBuf.baseAddress?.assumingMemoryBound(to: UInt8.self) else { return nil }

            // PNG: 89 50 4E 47 0D 0A 1A 0A
            if count >= 8,
               ptr[0] == 0x89, ptr[1] == 0x50, ptr[2] == 0x4E, ptr[3] == 0x47,
               ptr[4] == 0x0D, ptr[5] == 0x0A, ptr[6] == 0x1A, ptr[7] == 0x0A
            {
                return "image/png"
            }

            // JPEG: FF D8 FF
            if count >= 3, ptr[0] == 0xFF, ptr[1] == 0xD8, ptr[2] == 0xFF {
                return "image/jpeg"
            }

            // GIF: GIF87a / GIF89a
            if count >= 6,
               ptr[0] == 0x47, ptr[1] == 0x49, ptr[2] == 0x46, ptr[3] == 0x38,
               (ptr[4] == 0x37 || ptr[4] == 0x39), ptr[5] == 0x61
            {
                return "image/gif"
            }

            // WebP: RIFF....WEBP
            if count >= 12,
               ptr[0] == 0x52, ptr[1] == 0x49, ptr[2] == 0x46, ptr[3] == 0x46,
               ptr[8] == 0x57, ptr[9] == 0x45, ptr[10] == 0x42, ptr[11] == 0x50
            {
                return "image/webp"
            }

            // HEIC/HEIF: ISO BMFF `ftyp` box + HEIC/HEIF brand
            if count >= 12,
               ptr[4] == 0x66, ptr[5] == 0x74, ptr[6] == 0x79, ptr[7] == 0x70
            {
                let boxEnd = min(count, 64)
                let brandBytes: [[UInt8]] = [
                    [0x68, 0x65, 0x69, 0x63], // heic
                    [0x68, 0x65, 0x69, 0x78], // heix
                    [0x68, 0x65, 0x76, 0x63], // hevc
                    [0x68, 0x65, 0x76, 0x78], // hevx
                    [0x6D, 0x69, 0x66, 0x31], // mif1
                    [0x6D, 0x73, 0x66, 0x31], // msf1
                ]
                var offset = 8
                while offset + 4 <= boxEnd {
                    if offset == 12 {
                        // Skip minor_version at bytes 12..16.
                        offset += 4
                        continue
                    }
                    for brand in brandBytes {
                        if ptr[offset] == brand[0],
                           ptr[offset + 1] == brand[1],
                           ptr[offset + 2] == brand[2],
                           ptr[offset + 3] == brand[3]
                        {
                            return "image/heic"
                        }
                    }
                    offset += 4
                }
            }

            return nil
        }
    }

    static func validateRasterPayload(_ data: Data, declaredMime: String?) throws -> String {
        guard UInt64(data.count) <= AgentMediaPolicy.maxBytes else {
            throw AgentMediaError.payloadTooLarge(UInt64(data.count))
        }
        guard !data.isEmpty else {
            throw AgentMediaError.invalidMagicBytes
        }
        guard let sniffed = sniffRasterMimeType(data) else {
            throw AgentMediaError.invalidMagicBytes
        }
        if let declaredMime {
            guard let normalized = AgentMediaPolicy.normalizedMimeType(declaredMime) else {
                throw AgentMediaError.unsupportedMimeType(declaredMime)
            }
            if normalized != sniffed {
                throw AgentMediaError.unsupportedMimeType(declaredMime)
            }
        }
        return sniffed
    }

    static func decodeThumbnailCGImage(from data: Data, maxPixelSize: Int) -> CGImage? {
        let clamped = max(32, min(maxPixelSize, 2048))
        let sourceOptions: [CFString: Any] = [
            kCGImageSourceShouldCache: false,
        ]
        guard let source = CGImageSourceCreateWithData(data as CFData, sourceOptions as CFDictionary),
              CGImageSourceGetCount(source) > 0 else {
            return nil
        }
        let thumbOptions: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceThumbnailMaxPixelSize: clamped,
        ]
        return CGImageSourceCreateThumbnailAtIndex(source, 0, thumbOptions as CFDictionary)
    }

    // MARK: - Isolated Disk Cache (`Caches/agent-media`, 0o700/0o600, O_NOFOLLOW, 256 MiB LRU)

    private static func cacheDigest(for scope: Scope) -> String {
        let material = "\(scope.hostId)\0\(scope.daemonIdOrEpoch)\0\(scope.media.mediaID)\0\(scope.media.versionKey)"
        let hash = SHA256.hash(data: Data(material.utf8))
        return hash.map { String(format: "%02x", $0) }.joined()
    }

    private static func hostDirectoryName(for hostId: String) -> String {
        let hash = SHA256.hash(data: Data(hostId.utf8))
        return "host-" + hash.prefix(16).map { String(format: "%02x", $0) }.joined()
    }

    private static func fileExtension(forMime mime: String?) -> String {
        switch mime {
        case "image/png": "png"
        case "image/jpeg": "jpg"
        case "image/webp": "webp"
        case "image/gif": "gif"
        case "image/heic": "heic"
        default: "img"
        }
    }

    private func readDiskCache(
        hostDirName: String,
        digest: String,
        expectedExt: String,
        declaredMime: String?
    ) async throws -> LoadedMedia? {
        try await withCheckedThrowingContinuation { cont in
            diskQueue.async { [self] in
                do {
                    ensureDiskIndexLoadedLocked()
                    let candidates = expectedExt == "img"
                        ? ["png", "jpg", "webp", "gif", "heic", "img"]
                        : [expectedExt, "png", "jpg", "webp", "gif", "heic", "img"]
                    let hostDir = cacheRoot.appendingPathComponent(hostDirName, isDirectory: true)
                    var matchedURL: URL?
                    for ext in candidates {
                        let candidate = hostDir.appendingPathComponent("\(digest).\(ext)", isDirectory: false)
                        if FileManager.default.fileExists(atPath: candidate.path) {
                            matchedURL = candidate
                            break
                        }
                    }
                    guard let fileURL = matchedURL else {
                        cont.resume(returning: nil)
                        return
                    }
                    guard let data = try readFileNoFollow(at: fileURL) else {
                        cont.resume(returning: nil)
                        return
                    }
                    let validatedMime = try Self.validateRasterPayload(data, declaredMime: declaredMime)
                    // Touch mtime for LRU tracking.
                    try? FileManager.default.setAttributes(
                        [.modificationDate: Date()],
                        ofItemAtPath: fileURL.path
                    )
                    stateLock.withLock { state in
                        let entryKey = "\(hostDirName)/\(fileURL.lastPathComponent)"
                        if var entry = state.diskEntries[entryKey] {
                            entry.lastAccess = Date()
                            state.diskEntries[entryKey] = entry
                        }
                    }
                    cont.resume(returning: LoadedMedia(data: data, mimeType: validatedMime, diskURL: fileURL))
                } catch {
                    cont.resume(returning: nil)
                }
            }
        }
    }

    private func writeDiskCache(
        data: Data,
        hostDirName: String,
        digest: String,
        mimeType: String
    ) async throws -> URL {
        try await withCheckedThrowingContinuation { cont in
            diskQueue.async { [self] in
                do {
                    ensureDiskIndexLoadedLocked()
                    try ensureSecureDirectory(cacheRoot)
                    let hostDir = cacheRoot.appendingPathComponent(hostDirName, isDirectory: true)
                    try ensureSecureDirectory(hostDir)

                    let ext = Self.fileExtension(forMime: mimeType)
                    let destURL = hostDir.appendingPathComponent("\(digest).\(ext)", isDirectory: false)
                    try writeAtomicNoFollow(data: data, to: destURL, in: hostDir)

                    let entryKey = "\(hostDirName)/\(destURL.lastPathComponent)"
                    let now = Date()
                    let newSize = Int64(data.count)

                    let urlsToEvict: [URL] = stateLock.withLock { state in
                        var evict: [URL] = []
                        if let prev = state.diskEntries[entryKey] {
                            state.diskTotalBytes = max(0, state.diskTotalBytes - prev.byteSize)
                        }
                        state.diskEntries[entryKey] = DiskEntry(
                            url: destURL,
                            hostDirName: hostDirName,
                            byteSize: newSize,
                            lastAccess: now
                        )
                        state.diskTotalBytes += newSize

                        if state.diskTotalBytes > diskLimitBytes {
                            let sorted = state.diskEntries.sorted { $0.value.lastAccess < $1.value.lastAccess }
                            for (key, entry) in sorted {
                                if state.diskTotalBytes <= diskLimitBytes { break }
                                state.diskEntries.removeValue(forKey: key)
                                state.diskTotalBytes = max(0, state.diskTotalBytes - entry.byteSize)
                                evict.append(entry.url)
                            }
                        }
                        return evict
                    }
                    for url in urlsToEvict {
                        _ = Darwin.unlink(url.path)
                    }
                    cont.resume(returning: destURL)
                } catch {
                    cont.resume(throwing: error)
                }
            }
        }
    }

    private func ensureDiskIndexLoadedLocked() {
        let alreadyLoaded = stateLock.withLock { $0.diskInitialized }
        if alreadyLoaded { return }

        let fm = FileManager.default
        var loaded: [String: DiskEntry] = [:]
        var total: Int64 = 0

        if let hostDirs = try? fm.contentsOfDirectory(
            at: cacheRoot,
            includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey],
            options: [.skipsHiddenFiles]
        ) {
            for hostDir in hostDirs {
                let dirValues = try? hostDir.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
                guard dirValues?.isDirectory == true, dirValues?.isSymbolicLink != true else { continue }
                let hostDirName = hostDir.lastPathComponent
                if let files = try? fm.contentsOfDirectory(
                    at: hostDir,
                    includingPropertiesForKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey, .contentModificationDateKey],
                    options: [.skipsHiddenFiles]
                ) {
                    for file in files {
                        let vals = try? file.resourceValues(forKeys: [
                            .isRegularFileKey,
                            .isSymbolicLinkKey,
                            .fileSizeKey,
                            .contentModificationDateKey,
                        ])
                        guard vals?.isRegularFile == true, vals?.isSymbolicLink != true else { continue }
                        let size = Int64(vals?.fileSize ?? 0)
                        let mtime = vals?.contentModificationDate ?? Date.distantPast
                        let key = "\(hostDirName)/\(file.lastPathComponent)"
                        loaded[key] = DiskEntry(url: file, hostDirName: hostDirName, byteSize: size, lastAccess: mtime)
                        total += size
                    }
                }
            }
        }

        let loadedEntries = loaded
        let totalBytesLoaded = total
        stateLock.withLock { state in
            state.diskEntries = loadedEntries
            state.diskTotalBytes = totalBytesLoaded
            state.diskInitialized = true
        }
    }

    private func ensureSecureDirectory(_ url: URL) throws {
        var st = Darwin.stat()
        if Darwin.lstat(url.path, &st) == 0 {
            if (st.st_mode & S_IFMT) != S_IFDIR {
                throw AgentMediaError.unsafeCachePath
            }
        } else {
            try FileManager.default.createDirectory(
                at: url,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
        }
        _ = Darwin.chmod(url.path, 0o700)
        var mutableURL = url
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? mutableURL.setResourceValues(values)
    }

    private func readFileNoFollow(at url: URL) throws -> Data? {
        let fd = Darwin.open(url.path, O_RDONLY | O_NOFOLLOW)
        guard fd >= 0 else { return nil }
        defer { Darwin.close(fd) }

        var st = Darwin.stat()
        guard Darwin.fstat(fd, &st) == 0,
              (st.st_mode & S_IFMT) == S_IFREG,
              st.st_size >= 0,
              UInt64(st.st_size) <= AgentMediaPolicy.maxBytes else {
            return nil
        }

        let length = Int(st.st_size)
        guard length > 0 else { return Data() }
        var buffer = Data(count: length)
        let bytesRead: Int = buffer.withUnsafeMutableBytes { rawBuf in
            guard let base = rawBuf.baseAddress else { return -1 }
            var total = 0
            while total < length {
                let n = Darwin.read(fd, base.advanced(by: total), length - total)
                if n <= 0 {
                    if n < 0 && errno == EINTR { continue }
                    return -1
                }
                total += n
            }
            return total
        }
        guard bytesRead == length else { return nil }
        return buffer
    }

    private func writeAtomicNoFollow(data: Data, to destURL: URL, in dirURL: URL) throws {
        let tempName = ".tmp-\(UUID().uuidString)"
        let tempURL = dirURL.appendingPathComponent(tempName, isDirectory: false)
        let fd = Darwin.open(tempURL.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0o600)
        guard fd >= 0 else {
            throw AgentMediaError.diskWriteFailed(errno)
        }

        var cleanupTemp = true
        defer {
            Darwin.close(fd)
            if cleanupTemp {
                _ = Darwin.unlink(tempURL.path)
            }
        }

        try data.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.baseAddress else { return }
            var written = 0
            while written < data.count {
                let n = Darwin.write(fd, base.advanced(by: written), data.count - written)
                if n < 0 {
                    if errno == EINTR { continue }
                    throw AgentMediaError.diskWriteFailed(errno)
                }
                written += n
            }
        }
        _ = Darwin.fchmod(fd, 0o600)
        _ = Darwin.fsync(fd)

        var mutableDest = tempURL
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? mutableDest.setResourceValues(values)

        if Darwin.rename(tempURL.path, destURL.path) != 0 {
            throw AgentMediaError.diskWriteFailed(errno)
        }
        cleanupTemp = false
    }
}
