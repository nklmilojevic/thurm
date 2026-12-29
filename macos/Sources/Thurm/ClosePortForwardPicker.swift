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
            let mapping = ClosePortForwardPicker.displayMapping(for: forward)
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
                let mapping = ClosePortForwardPicker.displayMapping(for: failure.forward)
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

    private static let bulkCloseAliases: Set<String> = [
        "close all",
        "stop all",
        "close all forwards",
        "close all port forwards",
        "stop all forwards",
        "stop all port forwards",
    ]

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

    /// Returns the local loopback host from a forward's URL, preserving brackets around IPv6
    /// literals and falling back to `"localhost"` when the URL has no usable host.
    static func localDisplayHost(for urlString: String) -> String {
        guard let rawHost = URLComponents(string: urlString)?.host?
            .trimmingCharacters(in: .whitespacesAndNewlines),
              !rawHost.isEmpty else {
            return "localhost"
        }
        if rawHost.contains(":"), !(rawHost.hasPrefix("[") && rawHost.hasSuffix("]")) {
            return "[\(rawHost)]"
        }
        return rawHost
    }

    static func displayMapping(for forward: ForwardInfo) -> String {
        "\(forward.host):\(forward.remotePort) → \(localDisplayHost(for: forward.url)):\(forward.localPort)"
    }

    private static func rows(
        forSorted sorted: [ForwardInfo],
        hostStatus: ((HostId) -> String?)?
    ) -> [Row] {
        var out: [Row] = sorted.map { forward in
            let title = displayMapping(for: forward)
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
            // `filterRows` only matches `.closeAll` against explicit bulk aliases for nonempty
            // queries so numeric counts, host names, or partial queries never accidentally surface
            // and auto-select the bulk close action.
            let searchText = "close all stop all"
            out.append(Row(
                title: title,
                detail: detail,
                searchText: searchText,
                action: .closeAll(sorted)
            ))
        }
        return out
    }

    private struct RowMatchRank: Comparable {
        let isBulk: Bool
        let nonExactNumericTokens: Int
        let fuzzyScore: Int
        let offset: Int

        static func < (lhs: Self, rhs: Self) -> Bool {
            if lhs.isBulk != rhs.isBulk { return !lhs.isBulk }
            if lhs.nonExactNumericTokens != rhs.nonExactNumericTokens {
                return lhs.nonExactNumericTokens < rhs.nonExactNumericTokens
            }
            if lhs.fuzzyScore != rhs.fuzzyScore {
                return lhs.fuzzyScore < rhs.fuzzyScore
            }
            return lhs.offset < rhs.offset
        }
    }

    private static func isNumericToken(_ token: String) -> Bool {
        !token.isEmpty && token.allSatisfy { $0.isASCII && $0.isNumber }
    }

    /// Token-aware fuzzy filter: every whitespace-separated query token must match (exact numeric
    /// remote/local port matches rank ahead of substring hits, which rank ahead of subsequence
    /// hits, and ties preserve deterministic row order). For nonempty queries, `.closeAll` only
    /// matches an explicit bulk alias so typing a port digit or partial host name never selects
    /// Close All by accident.
    static func filterRows(_ rows: [Row], query: String) -> [Row] {
        let tokens = query
            .split(whereSeparator: { $0.isWhitespace })
            .map(String.init)
        guard !tokens.isEmpty else { return rows }
        let normalizedQuery = tokens.joined(separator: " ").lowercased()

        let scored: [(RowMatchRank, Row)] = rows.enumerated().compactMap { entry in
            if case .closeAll = entry.element.action {
                guard bulkCloseAliases.contains(normalizedQuery) else { return nil }
                return (
                    RowMatchRank(isBulk: true, nonExactNumericTokens: 0, fuzzyScore: 0, offset: entry.offset),
                    entry.element
                )
            }
            let forward: ForwardInfo?
            if case .closeOne(let candidate) = entry.element.action {
                forward = candidate
            } else {
                forward = nil
            }
            let remotePortString = forward.map { String($0.remotePort) }
            let localPortString = forward.map { String($0.localPort) }
            let hostString = forward?.host

            var total = 0
            var nonExactNumericTokens = 0
            for token in tokens {
                guard let score = fuzzyScore(entry.element.searchText, token) else { return nil }
                total += score
                if isNumericToken(token),
                   token != remotePortString && token != localPortString && token != hostString {
                    nonExactNumericTokens += 1
                }
            }
            return (
                RowMatchRank(
                    isBulk: false,
                    nonExactNumericTokens: nonExactNumericTokens,
                    fuzzyScore: total,
                    offset: entry.offset
                ),
                entry.element
            )
        }
        return scored
            .sorted { $0.0 < $1.0 }
            .map(\.1)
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

    @MainActor
    static func show(
        rows allRows: [Row],
        in palette: CommandPalette = .shared,
        over hostWindow: NSWindow?,
        onSelect: @escaping @MainActor (RowAction) -> Void
    ) {
        let initialItems = paletteItems(from: allRows, onSelect: onSelect)
        palette.show(
            items: initialItems,
            over: hostWindow,
            placeholder: placeholder,
            footer: footerHint,
            onQuery: { query in
                let matched = filterRows(allRows, query: query)
                let items = paletteItems(from: matched, onSelect: onSelect)
                palette.updateSearch(
                    items: items,
                    hint: items.isEmpty ? emptySearchStatus : footerHint,
                    emptyStatus: emptySearchStatus
                )
            }
        )
    }

    /// Posts a high-priority VoiceOver announcement for transient toast feedback; overridable in
    /// unit tests.
    @MainActor
    static var announcementPoster: @MainActor (String) -> Void = { message in
        guard !message.isEmpty, let app = NSApp else { return }
        NSAccessibility.post(
            element: app,
            notification: .announcementRequested,
            userInfo: [
                .announcement: message,
                .priority: NSAccessibilityPriorityLevel.high.rawValue,
            ]
        )
    }

    /// Whether a terminal pane can visibly display a transient toast (matches
    /// `TerminalWindowController.visibleToastHost`).
    @MainActor
    static func canShowToast(on view: TerminalView) -> Bool {
        guard let window = view.window,
              window.isVisible,
              !window.isMiniaturized,
              !view.isHiddenOrHasHiddenAncestor else {
            return false
        }
        return true
    }

    @MainActor
    static func feedback(
        for report: PortForwardCloseReport,
        source: TerminalView?,
        focusedView: TerminalView?,
        preferredWindow: NSWindow?,
        fallbackWindows: [NSWindow]? = nil,
        canHostSheet: (NSWindow) -> Bool = {
            !($0 is NSPanel) && FilePanelService.WindowSheetEligibility(window: $0).canHostSheet
        }
    ) -> PortForwardCloseFeedback {
        let targetView = [source, focusedView]
            .compactMap { $0 }
            .first(where: canShowToast(on:))
        if let targetView {
            return .toast(targetView, message: report.toastMessage, duration: report.toastDuration)
        }
        let defaults = fallbackWindows ?? [NSApp?.keyWindow, NSApp?.mainWindow].compactMap { $0 }
        let candidates = [preferredWindow].compactMap { $0 } + defaults
        if let sheetWindow = candidates.first(where: canHostSheet) {
            return .sheet(sheetWindow, message: report.toastMessage, isError: report.isError)
        }
        return .modalAlert(message: report.toastMessage, isError: report.isError)
    }

    @MainActor
    static func makeCloseFeedbackAlert(message: String, isError: Bool) -> NSAlert {
        let alert = NSAlert()
        alert.messageText = message
        alert.alertStyle = isError ? .warning : .informational
        alert.addButton(withTitle: "OK")
        return alert
    }

    @MainActor
    static func presentEmpty(
        message: String = emptyMessage,
        source: TerminalView?,
        hostWindow: NSWindow?,
        in palette: CommandPalette = .shared,
        deliver: @MainActor (PortForwardCloseFeedback) -> Void = deliverFeedback
    ) {
        if let source, canShowToast(on: source) {
            deliver(.toast(source, message: message, duration: 3))
        } else {
            let visibleHostWindow = hostWindow.flatMap { ($0.isVisible && !$0.isMiniaturized) ? $0 : nil }
            let emptyItem = CommandPalette.Item(
                title: emptyRow.title,
                detail: emptyRow.detail,
                searchText: emptyRow.searchText
            ) {}
            palette.show(
                items: [emptyItem],
                over: visibleHostWindow,
                placeholder: placeholder,
                footer: "↩ dismiss · esc cancel"
            )
        }
    }

    @MainActor
    static func deliverFeedback(_ feedback: PortForwardCloseFeedback) {
        switch feedback {
        case .toast(let view, let message, let duration):
            view.showToast(message, duration: duration)
            announcementPoster(message)
        case .sheet(let window, let message, let isError):
            let alert = makeCloseFeedbackAlert(message: message, isError: isError)
            alert.beginSheetModal(for: window)
        case .modalAlert(let message, let isError):
            let alert = makeCloseFeedbackAlert(message: message, isError: isError)
            alert.runModal()
        }
    }
}

/// How the user hears the result of closing one or more port forwards: a pane toast when a
/// visible terminal target exists, otherwise a sheet on an eligible app window or an app alert.
enum PortForwardCloseFeedback: Equatable {
    case toast(TerminalView, message: String, duration: TimeInterval)
    case sheet(NSWindow, message: String, isError: Bool)
    case modalAlert(message: String, isError: Bool)
}

/// Coordinates single and batch port-forward closes off the main thread, coalescing concurrent
/// closes for the same forward id (whether running or queued) and bounding total parallel FFI
/// worker load across all overlapping requests.
@MainActor
final class PortForwardCloseCoordinator {
    typealias CloseHandler = @Sendable (UInt64) async -> ForwardCloseOutcome

    static let shared = PortForwardCloseCoordinator(
        closeHandler: liveCloseHandler(),
        maxConcurrency: 4
    )

    private let closeHandler: CloseHandler
    private let maxConcurrency: Int
    /// All queued and running close jobs keyed by forward id so overlapping calls share them.
    private var inFlight: [UInt64: Task<ForwardCloseOutcome, Never>] = [:]
    private var activeWorkers = 0
    private var pendingStarts: [CheckedContinuation<Void, Never>] = []

    /// Test hook invoked on MainActor whenever a `close` call registers or joins an id.
    /// Parameters: `(forwardID, joinedExisting)`.
    var onRegisterForTesting: ((UInt64, Bool) -> Void)?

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

        let tasks: [(UInt64, Task<ForwardCloseOutcome, Never>)] = unique.map { forward in
            (forward.id, taskForClosing(forward.id))
        }

        var outcomesByID: [UInt64: ForwardCloseOutcome] = [:]
        await withTaskGroup(of: (UInt64, ForwardCloseOutcome).self) { group in
            for (id, task) in tasks {
                group.addTask {
                    let outcome = await task.value
                    return (id, outcome)
                }
            }

            for await (id, outcome) in group {
                outcomesByID[id] = outcome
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
            onRegisterForTesting?(id, true)
            return existing
        }
        let handler = closeHandler
        let hasImmediateSlot = activeWorkers < maxConcurrency
        if hasImmediateSlot {
            activeWorkers += 1
        }
        let task = Task<ForwardCloseOutcome, Never> {
            if !hasImmediateSlot {
                await self.waitForWorkerSlot()
            }
            let outcome = await handler(id)
            self.finishWorker(for: id)
            return outcome
        }
        inFlight[id] = task
        onRegisterForTesting?(id, false)
        return task
    }

    private func waitForWorkerSlot() async {
        if activeWorkers < maxConcurrency {
            activeWorkers += 1
            return
        }
        await withCheckedContinuation { continuation in
            pendingStarts.append(continuation)
        }
    }

    private func finishWorker(for id: UInt64) {
        inFlight.removeValue(forKey: id)
        if !pendingStarts.isEmpty {
            let next = pendingStarts.removeFirst()
            next.resume()
        } else {
            activeWorkers -= 1
        }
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
            ClosePortForwardPicker.presentEmpty(
                message: message,
                source: source,
                hostWindow: hostWindow
            )
        case .rows(let allRows):
            let handleSelection: @MainActor (ClosePortForwardPicker.RowAction) -> Void = { [weak self, weak source, weak hostWindow] action in
                guard let self else { return }
                switch action {
                case .closeOne(let forward):
                    self.closePortForwards([forward], from: source, preferredWindow: hostWindow)
                case .closeAll(let forwards):
                    self.closePortForwards(forwards, from: source, preferredWindow: hostWindow)
                case .empty:
                    break
                }
            }

            ClosePortForwardPicker.show(
                rows: allRows,
                in: CommandPalette.shared,
                over: hostWindow,
                onSelect: handleSelection
            )
        }
    }

    @discardableResult
    func closePortForwards(
        _ forwards: [ForwardInfo],
        from source: TerminalView?,
        preferredWindow: NSWindow? = nil,
        coordinator: PortForwardCloseCoordinator = .shared,
        deliver: @escaping @MainActor (PortForwardCloseFeedback) -> Void = ClosePortForwardPicker.deliverFeedback
    ) -> Task<PortForwardCloseReport, Never> {
        let capturedWindow = preferredWindow ?? currentController?.window
        return Task { @MainActor [weak self, weak source, weak capturedWindow] in
            let report = await coordinator.close(forwards)
            if report.isError {
                tlog("port forward close: \(report.toastMessage)")
            }
            let feedback = ClosePortForwardPicker.feedback(
                for: report,
                source: source,
                focusedView: self?.currentController?.content.focusedView,
                preferredWindow: self?.currentController?.window ?? capturedWindow
            )
            deliver(feedback)
            return report
        }
    }
}
