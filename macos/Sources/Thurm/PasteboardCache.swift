import AppKit

/// Per-pasteboard cache keyed by `NSPasteboard.name` + `changeCount`.
///
/// Bounded to `maxPasteboards` entries so repeated clipboard queries, context menu checks,
/// drag updates, and image pastes avoid redundant `pboardd` IPC and TIFF->PNG conversions.
///
/// Empty pasteboards (`pb.types?.isEmpty != false`) are never cached because `clearContents()`
/// increments `changeCount` while subsequent `setString`/`setData`/`writeObjects` calls on the
/// same pasteboard do not.
@MainActor
final class PasteboardCache {
    static let shared = PasteboardCache()
    static let maxPasteboards = 4

    struct TypesSummary: Equatable {
        let hasString: Bool
        let hasImage: Bool
    }

    private struct Entry {
        let changeCount: Int
        let hasStringType: Bool
        let hasImageType: Bool
        var fileURLs: [URL]?
        var stringLoaded = false
        var string: String?
        var pngLoaded = false
        var png: Data?
    }

    private var entries: [String: Entry] = [:]
    private var order: [String] = []

    func invalidate(_ pb: NSPasteboard) {
        let key = pb.name.rawValue
        entries.removeValue(forKey: key)
        order.removeAll { $0 == key }
    }

    func invalidateAll() {
        entries.removeAll()
        order.removeAll()
    }

    @discardableResult
    func writeString(_ text: String, to pb: NSPasteboard = .general) -> Bool {
        invalidate(pb)
        pb.clearContents()
        let ok = pb.setString(text, forType: .string)
        invalidate(pb)
        return ok
    }

    func typesSummary(_ pb: NSPasteboard) -> TypesSummary {
        guard let entry = ensureEntry(for: pb) else {
            return TypesSummary(hasString: false, hasImage: false)
        }
        return TypesSummary(hasString: entry.hasStringType, hasImage: entry.hasImageType)
    }

    func hasImage(_ pb: NSPasteboard) -> Bool {
        ensureEntry(for: pb)?.hasImageType ?? false
    }

    func fileURLs(_ pb: NSPasteboard) -> [URL] {
        guard var entry = ensureEntry(for: pb) else { return [] }
        if let cached = entry.fileURLs { return cached }
        let fileOpts: [NSPasteboard.ReadingOptionKey: Any] = [.urlReadingFileURLsOnly: true]
        let urls = (pb.readObjects(forClasses: [NSURL.self], options: fileOpts) as? [URL]) ?? []
        entry.fileURLs = urls
        entries[pb.name.rawValue] = entry
        return urls
    }

    func string(_ pb: NSPasteboard) -> String? {
        guard var entry = ensureEntry(for: pb), entry.hasStringType else { return nil }
        if entry.stringLoaded { return entry.string }
        let value = pb.string(forType: .string)
        if let value {
            if value.utf8.count <= Remotes.clipMax {
                entry.string = value
                entry.stringLoaded = true
                entries[pb.name.rawValue] = entry
            }
            return value
        }
        entry.string = nil
        entry.stringLoaded = true
        entries[pb.name.rawValue] = entry
        return nil
    }

    func pngData(_ pb: NSPasteboard) -> Data? {
        guard var entry = ensureEntry(for: pb), entry.hasImageType else { return nil }
        if entry.pngLoaded { return entry.png }
        let data = autoreleasepool {
            pb.data(forType: .png) ?? pb.data(forType: .tiff).flatMap { Remotes.pngFromTIFF($0) }
        }
        if let data {
            if data.count <= Remotes.clipMax {
                entry.png = data
                entry.pngLoaded = true
                entries[pb.name.rawValue] = entry
            }
            return data
        }
        entry.png = nil
        entry.pngLoaded = true
        entries[pb.name.rawValue] = entry
        return nil
    }

    private func ensureEntry(for pb: NSPasteboard) -> Entry? {
        let key = pb.name.rawValue
        let count = pb.changeCount
        guard pb.types?.isEmpty == false else {
            entries.removeValue(forKey: key)
            order.removeAll { $0 == key }
            return nil
        }
        if let existing = entries[key], existing.changeCount == count {
            touchOrder(key)
            return existing
        }
        let fresh = Entry(
            changeCount: count,
            hasStringType: pb.availableType(from: [.string]) != nil,
            hasImageType: pb.availableType(from: [.png, .tiff]) != nil
        )
        if entries[key] == nil, entries.count >= Self.maxPasteboards, let oldest = order.first {
            order.removeFirst()
            entries.removeValue(forKey: oldest)
        }
        entries[key] = fresh
        touchOrder(key)
        return fresh
    }

    private func touchOrder(_ key: String) {
        order.removeAll { $0 == key }
        order.append(key)
    }
}
