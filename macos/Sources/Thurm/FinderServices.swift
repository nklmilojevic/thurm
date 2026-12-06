import AppKit
import Foundation

@MainActor
final class FinderServicesProvider: NSObject {
    static let shared = FinderServicesProvider()

    var bridge: AutomationBridge = .shared
    var isSessionReady: () -> Bool = { SessionManager.shared.sessionReady }
    var enqueueColdLaunchOpen: ((_ directories: [String], _ newWindow: Bool) -> Void)?

    private static let filenamesPasteboardType = NSPasteboard.PasteboardType("NSFilenamesPboardType")

    override private init() {
        super.init()
    }

    init(
        bridge: AutomationBridge,
        isSessionReady: @escaping () -> Bool = { true },
        enqueueColdLaunchOpen: ((_ directories: [String], _ newWindow: Bool) -> Void)? = nil
    ) {
        self.bridge = bridge
        self.isSessionReady = isSessionReady
        self.enqueueColdLaunchOpen = enqueueColdLaunchOpen
        super.init()
    }

    @objc func openFolderInThurm(
        _ pboard: NSPasteboard,
        userData: String?,
        error: AutoreleasingUnsafeMutablePointer<NSString?>?
    ) {
        handleService(pboard: pboard, newWindow: false, error: error)
    }

    @objc func openWindowAtFolderInThurm(
        _ pboard: NSPasteboard,
        userData: String?,
        error: AutoreleasingUnsafeMutablePointer<NSString?>?
    ) {
        handleService(pboard: pboard, newWindow: true, error: error)
    }

    @discardableResult
    func handleService(
        pboard: NSPasteboard,
        newWindow: Bool,
        error pboardError: AutoreleasingUnsafeMutablePointer<NSString?>? = nil
    ) -> Result<[String], AutomationError> {
        let urls = Self.extractFileURLs(from: pboard)
        guard !urls.isEmpty else {
            let err = AutomationError.batchEmpty
            pboardError?.pointee = err.localizedDescription as NSString
            return .failure(err)
        }

        let directories: [String]
        do {
            directories = try resolveDirectories(from: urls)
        } catch let err as AutomationError {
            pboardError?.pointee = err.localizedDescription as NSString
            return .failure(err)
        } catch {
            let wrapped = AutomationError.operationFailed(error.localizedDescription)
            pboardError?.pointee = wrapped.localizedDescription as NSString
            return .failure(wrapped)
        }

        if !isSessionReady(), let enqueueColdLaunchOpen {
            enqueueColdLaunchOpen(directories, newWindow)
            return .success(directories)
        }

        do {
            for (idx, dir) in directories.enumerated() {
                _ = try bridge.openTerminal(
                    directory: dir,
                    host: localHost,
                    newWindow: newWindow && idx == 0,
                    activate: idx == directories.count - 1
                )
            }
            return .success(directories)
        } catch let err as AutomationError {
            pboardError?.pointee = err.localizedDescription as NSString
            return .failure(err)
        } catch {
            let wrapped = AutomationError.operationFailed(error.localizedDescription)
            pboardError?.pointee = wrapped.localizedDescription as NSString
            return .failure(wrapped)
        }
    }

    func resolveDirectories(from urls: [URL]) throws -> [String] {
        try bridge.resolveFinderDirectories(urls)
    }

    static func extractFileURLs(from pboard: NSPasteboard) -> [URL] {
        var candidates: [URL] = []
        let maxCandidates = AutomationValidation.maxPasteboardCandidates

        if let objects = pboard.readObjects(
            forClasses: [NSURL.self],
            options: [.urlReadingFileURLsOnly: true]
        ) as? [URL] {
            candidates.append(contentsOf: objects.prefix(maxCandidates))
        }

        if candidates.count < maxCandidates,
           let paths = pboard.propertyList(forType: filenamesPasteboardType) as? [String] {
            for path in paths.prefix(maxCandidates - candidates.count) {
                if path.unicodeScalars.first == UnicodeScalar(0x2F),
                   !AutomationValidation.containsDisallowedScalars(path) {
                    candidates.append(URL(fileURLWithPath: path))
                }
            }
        }

        if candidates.isEmpty,
           let urlString = pboard.string(forType: .fileURL),
           let parsed = URL(string: urlString),
           AutomationValidation.isLocalFileURL(parsed) {
            candidates.append(parsed)
        }

        var seen = Set<String>()
        var result: [URL] = []
        for url in candidates.prefix(maxCandidates) {
            guard AutomationValidation.isLocalFileURL(url) else { continue }
            let path = url.path
            guard !path.isEmpty,
                  path.unicodeScalars.first == UnicodeScalar(0x2F),
                  !AutomationValidation.containsDisallowedScalars(path)
            else {
                continue
            }
            if seen.insert(path).inserted {
                result.append(url)
            }
        }
        return result
    }
}
