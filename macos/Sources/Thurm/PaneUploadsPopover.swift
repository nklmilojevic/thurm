import AppKit
import QuartzCore

/// Snapshot of one active or queued upload shown in a pane header's uploads popover.
struct PaneUploadItem: Identifiable, Equatable, Sendable {
    let id: UUID
    let pane: PaneKey
    var title: String
    var isFolder: Bool
    var itemCount: Int
    var doneBytes: UInt64
    var totalBytes: UInt64
    var queued: Bool
    /// Whether the sender has reported the transfer's total byte size (distinguishing
    /// "Preparing…" before the first progress update from a known 0-byte upload).
    var totalKnown: Bool = false

    var fraction: Double {
        if queued { return 0 }
        guard totalBytes > 0 else { return 0 }
        return min(1, max(0, Double(doneBytes) / Double(totalBytes)))
    }

    var percentage: Int {
        Int((fraction * 100).rounded())
    }

    var detailText: String {
        if queued {
            if totalBytes > 0 {
                let total = ByteCountFormatter.string(fromByteCount: Int64(clamping: totalBytes), countStyle: .file)
                return "Waiting… (\(total))"
            }
            return "Waiting…"
        }
        guard totalBytes > 0 else {
            return totalKnown ? "Uploading…" : "Preparing…"
        }
        let done = ByteCountFormatter.string(fromByteCount: Int64(clamping: min(doneBytes, totalBytes)), countStyle: .file)
        let total = ByteCountFormatter.string(fromByteCount: Int64(clamping: totalBytes), countStyle: .file)
        return "\(done) / \(total) · \(percentage)%"
    }
}

/// Aggregate upload state for a pane header indicator badge.
struct PaneUploadSummary: Equatable, Sendable {
    let activeCount: Int
    let queuedCount: Int
    let doneBytes: UInt64
    let totalBytes: UInt64
    let leadingTitle: String

    var count: Int { activeCount + queuedCount }

    var fraction: Double {
        guard activeCount > 0, totalBytes > 0 else { return 0 }
        return min(1, max(0, Double(doneBytes) / Double(totalBytes)))
    }

    var percentage: Int {
        Int((fraction * 100).rounded())
    }

    var badgeText: String {
        if count <= 1 {
            if activeCount == 0 { return "Waiting" }
            return totalBytes > 0 ? "\(percentage)%" : "Uploading"
        }
        if activeCount == 0 {
            return "\(queuedCount) waiting"
        }
        return totalBytes > 0 ? "\(count) · \(percentage)%" : "\(count)"
    }

    var toolTipText: String {
        if count <= 1 {
            if activeCount == 0 {
                return "Waiting to upload \(leadingTitle) — Click to view or cancel"
            }
            if totalBytes > 0 {
                return "Uploading \(leadingTitle) (\(percentage)%) — Click to view or cancel"
            }
            return "Uploading \(leadingTitle) — Click to view or cancel"
        }
        if activeCount == 0 {
            return "\(queuedCount) waiting uploads — Click to view or cancel"
        }
        if queuedCount > 0 {
            let breakdown = "\(activeCount) active, \(queuedCount) waiting"
            if totalBytes > 0 {
                return "\(count) uploads (\(breakdown), \(percentage)%) — Click to view or cancel"
            }
            return "\(count) uploads (\(breakdown)) — Click to view or cancel"
        }
        if totalBytes > 0 {
            return "\(count) uploads (\(percentage)%) — Click to view or cancel"
        }
        return "\(count) uploads — Click to view or cancel"
    }

    var accessibilityLabelText: String {
        if count <= 1 {
            if activeCount == 0 {
                return "Waiting to upload \(leadingTitle)"
            }
            return totalBytes > 0
                ? "Uploading \(leadingTitle), \(percentage) percent"
                : "Uploading \(leadingTitle)"
        }
        if activeCount == 0 {
            return "\(queuedCount) waiting uploads"
        }
        if queuedCount > 0 {
            let breakdown = "\(activeCount) active, \(queuedCount) waiting"
            return totalBytes > 0
                ? "\(count) uploads, \(breakdown), \(percentage) percent"
                : "\(count) uploads, \(breakdown)"
        }
        return totalBytes > 0
            ? "\(count) uploads, \(percentage) percent"
            : "\(count) uploads"
    }
}

/// Tracks active and queued remote uploads per pane for `PaneHeader` and `PaneUploadsPopover`.
@MainActor
final class PaneUploadStore {
    static let shared = PaneUploadStore(notifiesChrome: true)
    nonisolated static let didChangeNotification = Notification.Name("ThurmPaneUploadStoreDidChange")
    nonisolated static let paneUserInfoKey = "pane"

    private struct Entry {
        var item: PaneUploadItem
        var cancel: () -> Void
    }

    private let notifiesChrome: Bool
    private var byPane: [PaneKey: [Entry]] = [:]

    init(notifiesChrome: Bool = false) {
        self.notifiesChrome = notifiesChrome
    }

    func add(_ item: PaneUploadItem, cancel: @escaping () -> Void) {
        var entries = byPane[item.pane] ?? []
        if let idx = entries.firstIndex(where: { $0.item.id == item.id }) {
            entries[idx] = Entry(item: item, cancel: cancel)
        } else {
            entries.append(Entry(item: item, cancel: cancel))
        }
        byPane[item.pane] = entries
        notify(item.pane)
    }

    func setCancel(id: UUID, pane: PaneKey, cancel: @escaping () -> Void) {
        guard var entries = byPane[pane],
              let idx = entries.firstIndex(where: { $0.item.id == id })
        else { return }
        entries[idx].cancel = cancel
        byPane[pane] = entries
    }

    func update(
        id: UUID,
        pane: PaneKey,
        doneBytes: UInt64,
        totalBytes: UInt64,
        queued: Bool? = nil,
        totalKnown: Bool? = nil
    ) {
        guard var entries = byPane[pane],
              let idx = entries.firstIndex(where: { $0.item.id == id })
        else { return }
        var item = entries[idx].item
        item.doneBytes = doneBytes
        item.totalBytes = totalBytes
        if let queued { item.queued = queued }
        if let totalKnown { item.totalKnown = totalKnown }
        guard entries[idx].item != item else { return }
        entries[idx].item = item
        byPane[pane] = entries
        notify(pane)
    }

    func remove(id: UUID, pane: PaneKey) {
        guard var entries = byPane[pane] else { return }
        let before = entries.count
        entries.removeAll { $0.item.id == id }
        guard entries.count != before else { return }
        if entries.isEmpty {
            byPane.removeValue(forKey: pane)
        } else {
            byPane[pane] = entries
        }
        notify(pane)
    }

    func removeAll(for pane: PaneKey) {
        guard byPane.removeValue(forKey: pane) != nil else { return }
        notify(pane)
    }

    /// Immediately cancels transfer `id` on `pane` and removes it from the UI store without
    /// blocking `@MainActor`.
    @discardableResult
    func cancel(id: UUID, pane: PaneKey) -> Bool {
        guard var entries = byPane[pane],
              let idx = entries.firstIndex(where: { $0.item.id == id })
        else { return false }
        let entry = entries.remove(at: idx)
        if entries.isEmpty {
            byPane.removeValue(forKey: pane)
        } else {
            byPane[pane] = entries
        }
        notify(pane)
        entry.cancel()
        return true
    }

    func uploads(for pane: PaneKey) -> [PaneUploadItem] {
        byPane[pane]?.map(\.item) ?? []
    }

    func summary(for pane: PaneKey) -> PaneUploadSummary? {
        guard let entries = byPane[pane], !entries.isEmpty else { return nil }
        var done: UInt64 = 0
        var total: UInt64 = 0
        var activeCount = 0
        var queuedCount = 0
        for entry in entries {
            if entry.item.queued {
                queuedCount += 1
            } else {
                activeCount += 1
            }
            let (dSum, dOver) = done.addingReportingOverflow(entry.item.doneBytes)
            done = dOver ? .max : dSum
            let (tSum, tOver) = total.addingReportingOverflow(entry.item.totalBytes)
            total = tOver ? .max : tSum
        }
        let activeLead = entries.first(where: { !$0.item.queued })?.item.title ?? entries[0].item.title
        return PaneUploadSummary(
            activeCount: activeCount,
            queuedCount: queuedCount,
            doneBytes: done,
            totalBytes: total,
            leadingTitle: activeLead
        )
    }

    private func notify(_ pane: PaneKey) {
        // Each PaneHeader and open PaneUploadsViewController observes this notification and
        // filters to its own PaneKey so progress ticks never refresh unrelated panes or windows.
        let _ = notifiesChrome
        NotificationCenter.default.post(
            name: Self.didChangeNotification,
            object: self,
            userInfo: [Self.paneUserInfoKey: pane]
        )
    }
}

/// Anchored popover showing active and queued uploads for one pane, with per-transfer cancel.
@MainActor
final class PaneUploadsPopover: NSObject, NSPopoverDelegate {
    private var popover: NSPopover?

    var isShown: Bool { popover?.isShown ?? false }
    var popoverForTesting: NSPopover? { popover }
    var controllerForTesting: PaneUploadsViewController? {
        popover?.contentViewController as? PaneUploadsViewController
    }

    func toggle(for pane: PaneKey, store: PaneUploadStore, relativeTo view: NSView) {
        if let popover, popover.isShown {
            popover.performClose(nil)
            return
        }
        guard !store.uploads(for: pane).isEmpty else { return }
        let p = NSPopover()
        p.behavior = .transient
        p.animates = false
        p.delegate = self
        p.appearance = NSAppearance(named: SessionManager.shared.config.chrome.isDark ? .darkAqua : .aqua)
        let controller = PaneUploadsViewController(pane: pane, store: store) { [weak self] in
            self?.close()
        }
        p.contentViewController = controller
        popover = p
        if view.window != nil {
            p.show(relativeTo: view.bounds, of: view, preferredEdge: .maxY)
        }
    }

    func close() {
        guard let p = popover else { return }
        popover = nil
        if p.isShown {
            p.performClose(nil)
        }
    }

    func applyThemeIfOpen() {
        guard let popover, popover.isShown else { return }
        popover.appearance = NSAppearance(named: SessionManager.shared.config.chrome.isDark ? .darkAqua : .aqua)
        (popover.contentViewController as? PaneUploadsViewController)?.applyTheme()
    }

    func popoverDidClose(_ notification: Notification) {
        if (notification.object as? NSPopover) === popover {
            popover = nil
        }
    }
}

@MainActor
final class PaneUploadsViewController: NSViewController {
    private static let popoverWidth: CGFloat = 312
    private static let maxListHeight: CGFloat = 260
    private static let rowHeight: CGFloat = 54
    private static let headerHeight: CGFloat = 34

    private let pane: PaneKey
    private let store: PaneUploadStore
    private let onEmpty: () -> Void

    private let headerTitle = NSTextField(labelWithString: "Uploads")
    private let headerCount = NSTextField(labelWithString: "")
    private let divider = NSView()
    private let scrollView = NSScrollView()
    private let rowsStack = NSStackView()
    private var rowViews: [UUID: PaneUploadRowView] = [:]
    private var orderedIDs: [UUID] = []
    private nonisolated(unsafe) var observer: NSObjectProtocol?

    init(pane: PaneKey, store: PaneUploadStore, onEmpty: @escaping () -> Void) {
        self.pane = pane
        self.store = store
        self.onEmpty = onEmpty
        super.init(nibName: nil, bundle: nil)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    deinit {
        if let observer {
            NotificationCenter.default.removeObserver(observer)
        }
    }

    var itemsForTesting: [PaneUploadItem] {
        store.uploads(for: pane)
    }

    var headerCountTextForTesting: String {
        headerCount.stringValue
    }

    var rowTitlesForTesting: [String] {
        orderedIDs.compactMap { rowViews[$0]?.titleTextForTesting }
    }

    var rowDetailsForTesting: [String] {
        orderedIDs.compactMap { rowViews[$0]?.detailTextForTesting }
    }

    var rowCancelButtonsForTesting: [NSButton] {
        orderedIDs.compactMap { rowViews[$0]?.cancelButtonForTesting }
    }

    func cancelItemForTesting(id: UUID) {
        store.cancel(id: id, pane: pane)
    }

    override func loadView() {
        let root = NSView(frame: NSRect(x: 0, y: 0, width: Self.popoverWidth, height: Self.headerHeight + Self.rowHeight))
        root.wantsLayer = true

        headerTitle.font = .systemFont(ofSize: 12, weight: .semibold)
        headerTitle.translatesAutoresizingMaskIntoConstraints = false
        headerCount.font = .monospacedDigitSystemFont(ofSize: 11, weight: .regular)
        headerCount.translatesAutoresizingMaskIntoConstraints = false
        divider.wantsLayer = true
        divider.translatesAutoresizingMaskIntoConstraints = false

        rowsStack.orientation = .vertical
        rowsStack.alignment = .leading
        rowsStack.spacing = 0
        rowsStack.translatesAutoresizingMaskIntoConstraints = false

        let doc = FlippedUploadsDocumentView()
        doc.translatesAutoresizingMaskIntoConstraints = false
        doc.addSubview(rowsStack)

        scrollView.documentView = doc
        scrollView.hasVerticalScroller = true
        scrollView.autohidesScrollers = true
        scrollView.drawsBackground = false
        scrollView.borderType = .noBorder
        scrollView.translatesAutoresizingMaskIntoConstraints = false

        root.addSubview(headerTitle)
        root.addSubview(headerCount)
        root.addSubview(divider)
        root.addSubview(scrollView)

        NSLayoutConstraint.activate([
            headerTitle.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: 12),
            headerTitle.topAnchor.constraint(equalTo: root.topAnchor, constant: 9),
            headerCount.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -12),
            headerCount.centerYAnchor.constraint(equalTo: headerTitle.centerYAnchor),
            divider.leadingAnchor.constraint(equalTo: root.leadingAnchor),
            divider.trailingAnchor.constraint(equalTo: root.trailingAnchor),
            divider.topAnchor.constraint(equalTo: root.topAnchor, constant: Self.headerHeight),
            divider.heightAnchor.constraint(equalToConstant: 1),
            scrollView.leadingAnchor.constraint(equalTo: root.leadingAnchor),
            scrollView.trailingAnchor.constraint(equalTo: root.trailingAnchor),
            scrollView.topAnchor.constraint(equalTo: divider.bottomAnchor),
            scrollView.bottomAnchor.constraint(equalTo: root.bottomAnchor),
            doc.widthAnchor.constraint(equalTo: scrollView.contentView.widthAnchor),
            rowsStack.leadingAnchor.constraint(equalTo: doc.leadingAnchor),
            rowsStack.trailingAnchor.constraint(equalTo: doc.trailingAnchor),
            rowsStack.topAnchor.constraint(equalTo: doc.topAnchor),
            rowsStack.bottomAnchor.constraint(equalTo: doc.bottomAnchor),
        ])

        view = root
        observer = NotificationCenter.default.addObserver(
            forName: PaneUploadStore.didChangeNotification,
            object: store,
            queue: .main
        ) { [weak self] note in
            let changedPane = note.userInfo?[PaneUploadStore.paneUserInfoKey] as? PaneKey
            MainActor.assumeIsolated {
                guard let self else { return }
                if changedPane == nil || changedPane == self.pane {
                    self.reload()
                }
            }
        }
        applyTheme()
        reload()
    }

    func applyTheme() {
        let chrome = SessionManager.shared.config.chrome
        headerTitle.textColor = chrome.contentPrimary
        headerCount.textColor = chrome.contentTertiary
        divider.layer?.backgroundColor = chrome.stroke.cgColor
        for row in rowViews.values {
            row.applyTheme()
        }
    }

    private func reload() {
        let items = store.uploads(for: pane)
        if items.isEmpty {
            onEmpty()
            return
        }
        let activeCount = items.filter { !$0.queued }.count
        let queuedCount = items.count - activeCount
        if queuedCount == 0 {
            headerCount.stringValue = activeCount == 1 ? "1 active" : "\(activeCount) active"
        } else if activeCount == 0 {
            headerCount.stringValue = queuedCount == 1 ? "1 waiting" : "\(queuedCount) waiting"
        } else {
            headerCount.stringValue = "\(activeCount) active, \(queuedCount) waiting"
        }
        let newIDs = items.map(\.id)
        if newIDs != orderedIDs {
            for sub in rowsStack.arrangedSubviews {
                rowsStack.removeArrangedSubview(sub)
                sub.removeFromSuperview()
            }
            var nextMap: [UUID: PaneUploadRowView] = [:]
            for item in items {
                let row = rowViews[item.id] ?? PaneUploadRowView(item: item) { [weak self] in
                    guard let self else { return }
                    self.store.cancel(id: item.id, pane: self.pane)
                }
                row.update(item)
                row.translatesAutoresizingMaskIntoConstraints = false
                rowsStack.addArrangedSubview(row)
                row.widthAnchor.constraint(equalTo: rowsStack.widthAnchor).isActive = true
                nextMap[item.id] = row
            }
            rowViews = nextMap
            orderedIDs = newIDs
        } else {
            for item in items {
                rowViews[item.id]?.update(item)
            }
        }
        let listHeight = min(Self.maxListHeight, CGFloat(items.count) * Self.rowHeight)
        preferredContentSize = NSSize(width: Self.popoverWidth, height: Self.headerHeight + 1 + listHeight)
    }
}

private final class FlippedUploadsDocumentView: NSView {
    override var isFlipped: Bool { true }
}

@MainActor
private final class PaneUploadRowView: NSView {
    private let iconView = NSImageView()
    private let titleLabel = NSTextField(labelWithString: "")
    private let detailLabel = NSTextField(labelWithString: "")
    private let trackView = NSView()
    private let fillLayer = CALayer()
    private let cancelButton = NSButton()
    private let onCancel: () -> Void
    private var currentItem: PaneUploadItem

    init(item: PaneUploadItem, onCancel: @escaping () -> Void) {
        self.currentItem = item
        self.onCancel = onCancel
        super.init(frame: .zero)

        iconView.imageScaling = .scaleProportionallyDown
        iconView.symbolConfiguration = .init(pointSize: 13, weight: .medium)
        iconView.translatesAutoresizingMaskIntoConstraints = false

        titleLabel.font = .systemFont(ofSize: 12, weight: .medium)
        titleLabel.lineBreakMode = .byTruncatingMiddle
        titleLabel.maximumNumberOfLines = 1
        titleLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        titleLabel.translatesAutoresizingMaskIntoConstraints = false

        trackView.wantsLayer = true
        trackView.layer?.cornerRadius = 2
        trackView.layer?.masksToBounds = true
        trackView.translatesAutoresizingMaskIntoConstraints = false
        fillLayer.cornerRadius = 2
        trackView.layer?.addSublayer(fillLayer)

        detailLabel.font = .monospacedDigitSystemFont(ofSize: 10.5, weight: .regular)
        detailLabel.lineBreakMode = .byTruncatingTail
        detailLabel.maximumNumberOfLines = 1
        detailLabel.translatesAutoresizingMaskIntoConstraints = false

        cancelButton.bezelStyle = .inline
        cancelButton.controlSize = .small
        cancelButton.title = "Cancel"
        cancelButton.font = .systemFont(ofSize: 11, weight: .medium)
        cancelButton.target = self
        cancelButton.action = #selector(cancelTapped)
        cancelButton.setContentHuggingPriority(.required, for: .horizontal)
        cancelButton.setContentCompressionResistancePriority(.required, for: .horizontal)
        cancelButton.translatesAutoresizingMaskIntoConstraints = false

        addSubview(iconView)
        addSubview(titleLabel)
        addSubview(trackView)
        addSubview(detailLabel)
        addSubview(cancelButton)

        NSLayoutConstraint.activate([
            heightAnchor.constraint(equalToConstant: 54),
            iconView.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 12),
            iconView.centerYAnchor.constraint(equalTo: centerYAnchor),
            iconView.widthAnchor.constraint(equalToConstant: 16),
            iconView.heightAnchor.constraint(equalToConstant: 16),

            cancelButton.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -12),
            cancelButton.centerYAnchor.constraint(equalTo: centerYAnchor),

            titleLabel.leadingAnchor.constraint(equalTo: iconView.trailingAnchor, constant: 8),
            titleLabel.trailingAnchor.constraint(lessThanOrEqualTo: cancelButton.leadingAnchor, constant: -8),
            titleLabel.topAnchor.constraint(equalTo: topAnchor, constant: 7),

            trackView.leadingAnchor.constraint(equalTo: titleLabel.leadingAnchor),
            trackView.trailingAnchor.constraint(equalTo: cancelButton.leadingAnchor, constant: -10),
            trackView.topAnchor.constraint(equalTo: titleLabel.bottomAnchor, constant: 5),
            trackView.heightAnchor.constraint(equalToConstant: 4),

            detailLabel.leadingAnchor.constraint(equalTo: titleLabel.leadingAnchor),
            detailLabel.trailingAnchor.constraint(lessThanOrEqualTo: cancelButton.leadingAnchor, constant: -8),
            detailLabel.topAnchor.constraint(equalTo: trackView.bottomAnchor, constant: 4),
        ])

        applyTheme()
        update(item)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func layout() {
        super.layout()
        updateProgressBar()
    }

    func update(_ item: PaneUploadItem) {
        currentItem = item
        let symbol = item.isFolder ? "folder.fill" : "doc.fill"
        iconView.image = NSImage(systemSymbolName: symbol, accessibilityDescription: item.isFolder ? "Folder" : "File")
        titleLabel.stringValue = item.title
        detailLabel.stringValue = item.detailText
        cancelButton.setAccessibilityLabel("Cancel upload \(item.title)")
        updateProgressBar()
    }

    func applyTheme() {
        let chrome = SessionManager.shared.config.chrome
        iconView.contentTintColor = chrome.accent
        titleLabel.textColor = chrome.contentPrimary
        detailLabel.textColor = chrome.contentSecondary
        trackView.layer?.backgroundColor = chrome.strokeStrong.withAlphaComponent(0.45).cgColor
        fillLayer.backgroundColor = chrome.accent.cgColor
    }

    private func updateProgressBar() {
        let fraction = CGFloat(currentItem.fraction)
        let width = trackView.bounds.width * fraction
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        fillLayer.frame = CGRect(x: 0, y: 0, width: width, height: trackView.bounds.height)
        CATransaction.commit()
    }

    var titleTextForTesting: String { titleLabel.stringValue }
    var detailTextForTesting: String { detailLabel.stringValue }
    var cancelButtonForTesting: NSButton { cancelButton }

    @objc private func cancelTapped() {
        onCancel()
    }
}
