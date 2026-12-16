import AppKit

extension ForwardInfo {
    init(
        id: UInt64,
        host: HostId,
        remotePort: Int,
        localPort: Int,
        url: String? = nil,
        connections: Int? = nil
    ) {
        self.id = id
        self.host = host
        self.remotePort = remotePort
        self.localPort = localPort
        self.url = url ?? "http://localhost:\(localPort)/"
        self.connections = connections
    }
}

/// Outcome of closing one port forward through `forward_close`.
enum ForwardCloseOutcome: Equatable, Sendable {
    case closed
    case alreadyClosed
    case failed(String)

    static func parse(responseJSON: String?) -> ForwardCloseOutcome {
        guard let responseJSON, let decoded = JSON.decode(responseJSON) as? [String: Any] else {
            return .failed("no response from forward manager")
        }
        if let error = jsonString(decoded["error"]) {
            if isAlreadyClosedError(error) {
                return .alreadyClosed
            }
            return .failed(error)
        }
        if ForwardInfo(json: decoded) != nil {
            return .closed
        }
        return .failed("unexpected response")
    }

    static func isAlreadyClosedError(_ message: String) -> Bool {
        let lower = message.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return lower.hasPrefix("no forward ")
            || lower.contains("already closed")
            || lower.contains("has closed")
    }
}

/// Aggregated result of closing one or more port forwards, with user-facing toast formatting.
struct PortForwardCloseReport: Equatable, Sendable {
    struct Failure: Equatable, Sendable {
        let forward: ForwardInfo
        let error: String
    }

    let requested: [ForwardInfo]
    let closed: [ForwardInfo]
    let alreadyClosed: [ForwardInfo]
    let failed: [Failure]

    var isError: Bool { !failed.isEmpty }

    var toastDuration: TimeInterval { isError ? 6 : 3 }

    var toastMessage: String {
        guard !requested.isEmpty else {
            return ClosePortForwardPicker.emptyMessage
        }

        if requested.count == 1 {
            let forward = requested[0]
            let mapping = ForwardText.toast(
                host: forward.host,
                remotePort: forward.remotePort,
                localPort: forward.localPort
            )
            if let failure = failed.first {
                return "Could not close \(mapping): \(failure.error)"
            }
            if !alreadyClosed.isEmpty {
                return "Already closed \(mapping)"
            }
            return "Closed \(mapping)"
        }

        let closedLabel = Self.countLabel(closed.count)
        if failed.isEmpty {
            if closed.isEmpty {
                return "All port forwards were already closed"
            }
            if alreadyClosed.isEmpty {
                return "Closed \(closedLabel)"
            }
            return "Closed \(closedLabel) (\(alreadyClosed.count) already closed)"
        }

        if closed.isEmpty {
            if failed.count == 1 {
                let failure = failed[0]
                let mapping = ForwardText.toast(
                    host: failure.forward.host,
                    remotePort: failure.forward.remotePort,
                    localPort: failure.forward.localPort
                )
                return "Could not close \(mapping): \(failure.error)"
            }
            let targets = Self.failedTargetSummary(failed)
            return "Could not close \(failed.count) port forwards (\(targets))"
        }

        if failed.count == 1 {
            let failure = failed[0]
            return "Closed \(closedLabel); could not close \(failure.forward.host):\(failure.forward.remotePort): \(failure.error)"
        }
        let targets = Self.failedTargetSummary(failed)
        return "Closed \(closedLabel); could not close \(failed.count) (\(targets))"
    }

    private static func countLabel(_ count: Int) -> String {
        count == 1 ? "1 port forward" : "\(count) port forwards"
    }

    private static func failedTargetSummary(_ failures: [Failure]) -> String {
        let names = failures.prefix(2).map { "\($0.forward.host):\($0.forward.remotePort)" }
        if failures.count > 2 {
            return names.joined(separator: ", ") + ", +\(failures.count - 2) more"
        }
        return names.joined(separator: ", ")
    }
}

/// Pure view-model, deterministic ordering, and fuzzy filtering for `Close Port Forward…`.
enum ClosePortForwardPicker {
    static let placeholder = "Close a port forward…"
    static let footerHint = "↑↓ select · ↩ close · esc cancel"
    static let emptyMessage = "No active port forwards"
    static let emptyDetail = "Use Forward Port… or Cmd-click a localhost link in a remote pane"
    static let emptySearchStatus = "No matching port forwards"

    enum RowAction: Equatable, Sendable {
        case closeOne(ForwardInfo)
        case closeAll([ForwardInfo])
        case empty
    }

    struct Row: Equatable, Sendable {
        let title: String
        let detail: String
        let searchText: String
        let action: RowAction
    }

    enum Presentation: Equatable, Sendable {
        case empty(message: String)
        case rows([Row])
    }

    static var emptyRow: Row {
        Row(
            title: emptyMessage,
            detail: emptyDetail,
            searchText: emptyMessage,
            action: .empty
        )
    }

    /// Deduplicates by forward id and sorts deterministically across hosts, remote port, local port, and id.
    static func collectForwards(_ forwards: [ForwardInfo]) -> [ForwardInfo] {
        var uniqueByID: [UInt64: ForwardInfo] = [:]
        for forward in forwards {
            uniqueByID[forward.id] = forward
        }
        return uniqueByID.values.sorted { lhs, rhs in
            let leftHost = lhs.host.lowercased()
            let rightHost = rhs.host.lowercased()
            if leftHost != rightHost { return leftHost < rightHost }
            if lhs.host != rhs.host { return lhs.host < rhs.host }
            if lhs.remotePort != rhs.remotePort { return lhs.remotePort < rhs.remotePort }
            if lhs.localPort != rhs.localPort { return lhs.localPort < rhs.localPort }
            return lhs.id < rhs.id
        }
    }

    static func presentation(
        for forwards: [ForwardInfo],
        hostStatus: ((HostId) -> String?)? = nil
    ) -> Presentation {
        let sorted = collectForwards(forwards)
        guard !sorted.isEmpty else {
            return .empty(message: emptyMessage)
        }
        return .rows(rows(forSorted: sorted, hostStatus: hostStatus))
    }

    static func rows(
        for forwards: [ForwardInfo],
        hostStatus: ((HostId) -> String?)? = nil
    ) -> [Row] {
        let sorted = collectForwards(forwards)
        guard !sorted.isEmpty else { return [] }
        return rows(forSorted: sorted, hostStatus: hostStatus)
    }

    private static func rows(
        forSorted sorted: [ForwardInfo],
        hostStatus: ((HostId) -> String?)?
    ) -> [Row] {
        var out: [Row] = sorted.map { forward in
            let title = ForwardText.toast(
                host: forward.host,
                remotePort: forward.remotePort,
                localPort: forward.localPort
            )
            var detailParts: [String] = []
            if let connections = ForwardText.connections(forward.connections) {
                detailParts.append(connections)
            }
            if let phase = hostStatus?(forward.host)?.trimmingCharacters(in: .whitespacesAndNewlines),
               !phase.isEmpty,
               phase != "connected" {
                detailParts.append(phase)
            }
            if !forward.url.isEmpty {
                detailParts.append(forward.url)
            }
            let detail = detailParts.joined(separator: " · ")
            let searchText = "\(forward.host) \(forward.remotePort) \(forward.localPort) \(title) \(detail)"
            return Row(
                title: title,
                detail: detail,
                searchText: searchText,
                action: .closeOne(forward)
            )
        }

        if sorted.count >= 2 {
            let hosts = Array(Set(sorted.map(\.host))).sorted { lhs, rhs in
                let l = lhs.lowercased()
                let r = rhs.lowercased()
                return l != r ? l < r : lhs < rhs
            }
            let detail: String
            if hosts.count == 1 {
                detail = "on \(hosts[0])"
            } else {
                detail = "across \(hosts.count) hosts · \(hosts.joined(separator: ", "))"
            }
            let title = "Close All Port Forwards (\(sorted.count))"
            // Keep individual host names out of searchText so filtering for one host never
            // surfaces a bulk action that would close forwards on other hosts.
            let searchText = "\(title) close all stop all"
            out.append(Row(
                title: title,
                detail: detail,
                searchText: searchText,
                action: .closeAll(sorted)
            ))
        }
        return out
    }

    /// Token-aware fuzzy filter: every whitespace-separated query token must match (substring
    /// hits rank ahead of subsequence hits, ties preserve deterministic row order).
    static func filterRows(_ rows: [Row], query: String) -> [Row] {
        let tokens = query
            .split(whereSeparator: { $0.isWhitespace })
            .map(String.init)
        guard !tokens.isEmpty else { return rows }

        let scored: [(Int, Int, Row)] = rows.enumerated().compactMap { entry in
            var total = 0
            for token in tokens {
                guard let score = fuzzyScore(entry.element.searchText, token) else { return nil }
                total += score
            }
            return (total, entry.offset, entry.element)
        }
        return scored
            .sorted { a, b in a.0 != b.0 ? a.0 < b.0 : a.1 < b.1 }
            .map(\.2)
    }

    private static func fuzzyScore(_ text: String, _ token: String) -> Int? {
        if token.isEmpty { return 0 }
        let t = text.lowercased()
        let q = token.lowercased()
        if let range = t.range(of: q) {
            return t.distance(from: t.startIndex, to: range.lowerBound)
        }
        var ti = t.startIndex
        var gaps = 0
        for ch in q {
            guard let found = t[ti...].firstIndex(of: ch) else { return nil }
            gaps += t.distance(from: ti, to: found)
            ti = t.index(after: found)
        }
        return 1000 + gaps
    }

    @MainActor
    static func paletteItems(
        from rows: [Row],
        onSelect: @escaping @MainActor (RowAction) -> Void
    ) -> [CommandPalette.Item] {
        rows.map { row in
            CommandPalette.Item(title: row.title, detail: row.detail, searchText: row.searchText) {
                onSelect(row.action)
            }
        }
    }
}

/// Coordinates single and batch port-forward closes off the main thread, coalescing concurrent
/// closes for the same forward id and bounding parallel FFI worker load.
@MainActor
final class PortForwardCloseCoordinator {
    typealias CloseHandler = @Sendable (UInt64) async -> ForwardCloseOutcome

    static let shared = PortForwardCloseCoordinator(
        closeHandler: liveCloseHandler(),
        maxConcurrency: 4
    )

    private let closeHandler: CloseHandler
    private let maxConcurrency: Int
    private var inFlight: [UInt64: Task<ForwardCloseOutcome, Never>] = [:]

    init(closeHandler: @escaping CloseHandler, maxConcurrency: Int = 4) {
        self.closeHandler = closeHandler
        self.maxConcurrency = max(1, maxConcurrency)
    }

    var inFlightCount: Int { inFlight.count }

    static func liveCloseHandler() -> CloseHandler {
        { id in
            await withCheckedContinuation { continuation in
                SessionManager.closeForward(id) { responseJSON in
                    continuation.resume(returning: ForwardCloseOutcome.parse(responseJSON: responseJSON))
                }
            }
        }
    }

    func close(_ forwards: [ForwardInfo]) async -> PortForwardCloseReport {
        var seen = Set<UInt64>()
        let unique = forwards.filter { seen.insert($0.id).inserted }
        guard !unique.isEmpty else {
            return PortForwardCloseReport(requested: [], closed: [], alreadyClosed: [], failed: [])
        }

        var outcomesByID: [UInt64: ForwardCloseOutcome] = [:]
        var nextIndex = 0

        await withTaskGroup(of: (UInt64, ForwardCloseOutcome).self) { group in
            @MainActor
            func enqueueNext() {
                guard nextIndex < unique.count else { return }
                let forward = unique[nextIndex]
                nextIndex += 1
                let task = self.taskForClosing(forward.id)
                let id = forward.id
                group.addTask {
                    let outcome = await task.value
                    return (id, outcome)
                }
            }

            let initial = min(maxConcurrency, unique.count)
            for _ in 0..<initial {
                enqueueNext()
            }

            for await (id, outcome) in group {
                outcomesByID[id] = outcome
                enqueueNext()
            }
        }

        var closed: [ForwardInfo] = []
        var alreadyClosed: [ForwardInfo] = []
        var failed: [PortForwardCloseReport.Failure] = []
        for forward in unique {
            switch outcomesByID[forward.id] ?? .failed("missing close outcome") {
            case .closed:
                closed.append(forward)
            case .alreadyClosed:
                alreadyClosed.append(forward)
            case .failed(let message):
                failed.append(.init(forward: forward, error: message))
            }
        }

        return PortForwardCloseReport(
            requested: unique,
            closed: closed,
            alreadyClosed: alreadyClosed,
            failed: failed
        )
    }

    private func taskForClosing(_ id: UInt64) -> Task<ForwardCloseOutcome, Never> {
        if let existing = inFlight[id] {
            return existing
        }
        let handler = closeHandler
        let task = Task<ForwardCloseOutcome, Never> { [weak self] in
            let outcome = await handler(id)
            self?.inFlight.removeValue(forKey: id)
            return outcome
        }
        inFlight[id] = task
        return task
    }
}

extension SessionManager {
    /// Opens the Close Port Forward… picker listing active forwards across all remote hosts.
    func showClosePortForwardPicker() {
        let source = currentController?.content.focusedView
        let hostWindow = currentController?.window
        let presentation = ClosePortForwardPicker.presentation(
            for: Remotes.shared.forwards,
            hostStatus: { host in
                if Core.shared.isConnected(host) { return "connected" }
                return Remotes.shared.statuses[host]?.label
            }
        )

        switch presentation {
        case .empty(let message):
            if let source, source.window != nil {
                source.showToast(message, duration: 3)
            } else {
                let emptyItem = CommandPalette.Item(
                    title: ClosePortForwardPicker.emptyRow.title,
                    detail: ClosePortForwardPicker.emptyRow.detail,
                    searchText: ClosePortForwardPicker.emptyRow.searchText
                ) {}
                CommandPalette.shared.show(
                    items: [emptyItem],
                    over: hostWindow,
                    placeholder: ClosePortForwardPicker.placeholder,
                    footer: "↩ dismiss · esc cancel"
                )
            }
        case .rows(let allRows):
            let handleSelection: @MainActor (ClosePortForwardPicker.RowAction) -> Void = { [weak self, weak source] action in
                guard let self else { return }
                switch action {
                case .closeOne(let forward):
                    self.closePortForwards([forward], from: source)
                case .closeAll(let forwards):
                    self.closePortForwards(forwards, from: source)
                case .empty:
                    break
                }
            }

            let initialItems = ClosePortForwardPicker.paletteItems(from: allRows, onSelect: handleSelection)
            CommandPalette.shared.show(
                items: initialItems,
                over: hostWindow,
                placeholder: ClosePortForwardPicker.placeholder,
                footer: ClosePortForwardPicker.footerHint,
                onQuery: { query in
                    let matched = ClosePortForwardPicker.filterRows(allRows, query: query)
                    let items = ClosePortForwardPicker.paletteItems(from: matched, onSelect: handleSelection)
                    CommandPalette.shared.updateSearch(
                        items: items,
                        hint: ClosePortForwardPicker.footerHint,
                        emptyStatus: ClosePortForwardPicker.emptySearchStatus
                    )
                }
            )
        }
    }

    func closePortForwards(
        _ forwards: [ForwardInfo],
        from source: TerminalView?,
        coordinator: PortForwardCloseCoordinator = .shared
    ) {
        Task { @MainActor [weak self, weak source] in
            let report = await coordinator.close(forwards)
            let message = report.toastMessage
            if report.isError {
                tlog("port forward close: \(message)")
            }
            let targetView = source.flatMap { $0.window == nil ? nil : $0 }
                ?? self?.currentController?.content.focusedView
            targetView?.showToast(message, duration: report.toastDuration)
        }
    }
}
