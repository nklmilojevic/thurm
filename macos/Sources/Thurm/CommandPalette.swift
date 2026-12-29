import AppKit

/// Borderless panels cannot become key by default.
@MainActor
private final class PalettePanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { false }
    var onKeyEquivalent: ((NSEvent) -> Bool)?
    var onAccessibilityCancel: (() -> Void)?

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        if onKeyEquivalent?(event) == true { return true }
        return super.performKeyEquivalent(with: event)
    }

    override func accessibilityPerformCancel() -> Bool {
        onAccessibilityCancel?()
        return true
    }
}

@MainActor
private final class PaletteContentView: NSView {
    var onAccessibilityCancel: (() -> Void)?

    override func accessibilityPerformCancel() -> Bool {
        onAccessibilityCancel?()
        return true
    }
}

/// Cmd+Shift+P command palette: a search field over a fuzzy filtered list of actions.
@MainActor
final class CommandPalette: NSObject, NSTableViewDataSource, NSTableViewDelegate, NSSearchFieldDelegate,
    NSWindowDelegate {
    static let shared = CommandPalette()

    struct Item {
        let title: String
        let detail: String
        let searchText: String
        /// Shown right-aligned ("⇧⌘D").
        let shortcut: String
        /// Text that changes with time while the picker is open.
        let liveShortcut: ((Date) -> String)?
        /// ⌘R on the item (the workspace switcher: rename).
        let rename: (() -> Void)?
        /// Runs when the item becomes the selected row (the theme picker: show it live).
        let preview: (() -> Void)?
        let navigate: (() -> Void)?
        let action: () -> Void

        init(title: String, detail: String, searchText: String? = nil, shortcut: String = "", rename: (() -> Void)? = nil,
             preview: (() -> Void)? = nil, liveShortcut: ((Date) -> String)? = nil,
             navigate: (() -> Void)? = nil, action: @escaping () -> Void) {
            self.title = title
            self.detail = detail
            self.searchText = searchText ?? title
            self.shortcut = shortcut
            self.liveShortcut = liveShortcut
            self.rename = rename
            self.preview = preview
            self.navigate = navigate
            self.action = action
        }
    }

    /// The main menu's commands: submenus become a title prefix ("Theme: Nord"), the detail
    /// is the shortcut and the top-level menu. Validated first, so disabled ones are left out
    /// and toggles carry their current title ("Show Sidebar").
    static func menuCommands(_ menu: NSMenu?) -> [Item] {
        guard let menu else { return [] }
        var out: [Item] = []
        func walk(_ m: NSMenu, path: [String], top: String) {
            m.delegate?.menuNeedsUpdate?(m)
            m.update()
            for item in m.items where !item.isSeparatorItem && !item.isHidden {
                if let sub = item.submenu {
                    // Services and the window list are the system's, not ours.
                    if sub === NSApp.servicesMenu || item.title == "Services" { continue }
                    walk(sub, path: top.isEmpty ? [] : path + [item.title], top: top.isEmpty ? item.title : top)
                    continue
                }
                guard let action = item.action, item.isEnabled,
                      action != #selector(AppDelegate.showCommandPalette(_:)),
                      action != #selector(NSWindow.makeKeyAndOrderFront(_:))
                else { continue }
                let title = (path + [item.title]).joined(separator: ": ")
                let meta = item.representedObject as? [String: String]
                let extraSearch = meta?["search"] ?? ""
                let remoteHost = meta?["host"].flatMap { $0 == localHost ? nil : $0 }
                let detail = remoteHost.map { "\(top) · \($0)" } ?? top
                var searchText = extraSearch.isEmpty ? title : "\(title) \(extraSearch)"
                if action == #selector(AppDelegate.showDiagnostics(_:)) {
                    searchText += " Open Diagnostics Inspector"
                } else if action == #selector(AppDelegate.copyDebugInfo(_:)) {
                    searchText += " Copy Debug Info Sanitized Diagnostics"
                } else if action == #selector(AppDelegate.closePortForward(_:)) {
                    searchText += " Stop Kill Remove Tunnel Active Port Forwards"
                } else if action == #selector(TerminalWindowController.copySessionLink(_:)) {
                    searchText += " Copy Session Link URL Deep Link thurm://session"
                }
                out.append(Item(title: title, detail: detail, searchText: searchText, shortcut: shortcut(item)) { [weak item] in
                    guard let item else { return }
                    NSApp.sendAction(action, to: item.target, from: item)
                })
            }
        }
        // The app menu (About, Hide, Quit) last: rarely what one is looking for.
        for top in menu.items.dropFirst() + menu.items.prefix(1) {
            if let sub = top.submenu { walk(sub, path: [], top: top.title.isEmpty ? "Thurm" : top.title) }
        }
        return out
    }

    /// "⇧⌘D", as the menu shows it.
    static func shortcut(_ item: NSMenuItem) -> String {
        let key = item.keyEquivalent
        guard !key.isEmpty else { return "" }
        let mods = item.keyEquivalentModifierMask
        var s = ""
        if mods.contains(.control) { s += "⌃" }
        if mods.contains(.option) { s += "⌥" }
        if mods.contains(.shift) || (key.count == 1 && key != key.lowercased()) { s += "⇧" }
        if mods.contains(.command) { s += "⌘" }
        let named: [String: String] = [
            "\r": "↩", "\t": "⇥", " ": "Space", "\u{1b}": "⎋", "\u{8}": "⌫", "\u{7f}": "⌫",
            String(UnicodeScalar(NSUpArrowFunctionKey)!): "↑", String(UnicodeScalar(NSDownArrowFunctionKey)!): "↓",
            String(UnicodeScalar(NSLeftArrowFunctionKey)!): "←", String(UnicodeScalar(NSRightArrowFunctionKey)!): "→",
        ]
        return s + (named[key] ?? key.uppercased())
    }

    // Timer teardown handle invalidated synchronously in `deinit`.
    private nonisolated(unsafe) var liveTimer: Timer?
    private var panel: PalettePanel?
    private var field: NSTextField?
    private var background: NSView?
    private var separator: NSView?
    private var footer: NSTextField?
    private var style = PopupStyle()
    private var table: NSTableView?
    private var allItems: [Item] = []
    private var onQuery: ((String) -> Void)?
    /// Called when the user submits typed text in an `allow_other` picker.
    private var onSubmitText: ((String) -> Void)?
    /// Called when the palette closes without running an item (Escape, clicking away).
    private var onCancel: (() -> Void)?
    /// The item whose preview ran last, so selecting it again doesn't rerun it.
    private var previewed: String?
    private var filtered: [Item] = []
    private var currentPlaceholder = "Type a command…"
    private var currentFooterHint: String?
    private var emptyStatusMessage: String?
    private weak var targetWindow: NSWindow?
    /// Test hook for observing VoiceOver announcements posted by the palette.
    var announcementHandlerForTesting: ((String) -> Void)?
    var backgroundViewForTesting: NSView? { background }

    deinit { liveTimer?.invalidate() }

    var isVisible: Bool { panel?.isVisible ?? false }

    // MARK: Showing

    func show(items: [Item], over window: NSWindow?, placeholder: String = "Type a command…",
              footer hint: String? = nil, initialRow: Int = 0, onQuery: ((String) -> Void)? = nil,
              onSubmitText: ((String) -> Void)? = nil, onCancel: (() -> Void)? = nil) {
        cancelIfOpen()
        liveTimer?.invalidate()
        liveTimer = nil
        allItems = items
        filtered = items
        emptyStatusMessage = nil
        targetWindow = window
        self.onCancel = onCancel
        self.onQuery = onQuery
        self.onSubmitText = onSubmitText
        previewed = items.indices.contains(initialRow) ? items[initialRow].title : nil
        let panel = self.panel ?? buildPanel()
        applyStyle(placeholder: placeholder, footer: hint)
        panel.setAccessibilityLabel(placeholder)
        field?.setAccessibilityLabel(placeholder)
        field?.stringValue = ""
        table?.reloadData()
        selectRow(initialRow)

        panel.setFrameOrigin(CommandPalette.origin(size: panel.frame.size, over: window?.frame,
                                                   screen: NSScreen.main?.visibleFrame))
        panel.makeKeyAndOrderFront(nil)
        if let field = field { panel.makeFirstResponder(field) }
        if items.contains(where: { $0.liveShortcut != nil }) {
            let timer = Timer(timeInterval: 1, repeats: true) { [weak self] _ in
                MainActor.assumeIsolated { self?.refreshLiveShortcuts() }
            }
            liveTimer = timer
            RunLoop.main.add(timer, forMode: .common)
        }
    }

    /// Where the palette goes: near the top of the window it is for, else of the screen (a
    /// question from a plugin may come with no window open).
    static func origin(size: NSSize, over window: NSRect?, screen: NSRect?) -> NSPoint {
        if let w = window {
            return NSPoint(x: w.midX - size.width / 2, y: w.maxY - size.height - 80)
        }
        if let screen {
            return NSPoint(x: screen.midX - size.width / 2, y: screen.maxY - size.height - 120)
        }
        return NSPoint(x: 200, y: 400)
    }

    func close() {
        liveTimer?.invalidate()
        liveTimer = nil
        onQuery = nil
        onSubmitText = nil
        emptyStatusMessage = nil
        panel?.orderOut(nil)
    }

    /// Replace asynchronous search results without changing the field or keyboard focus.
    func updateSearch(items: [Item], hint: String, emptyStatus: String? = nil) {
        guard isVisible, onQuery != nil else { return }
        allItems = items
        filtered = items
        currentFooterHint = hint
        let trimmedStatus = emptyStatus?.trimmingCharacters(in: .whitespacesAndNewlines)
        emptyStatusMessage = (trimmedStatus?.isEmpty == false) ? trimmedStatus : nil
        footer?.stringValue = hint
        table?.reloadData()
        selectRow(0, announce: false)
        if items.isEmpty {
            announce(emptyStatusMessage ?? "No matches")
        } else {
            announceFilterResult()
        }
    }

    func applyThemeIfOpen() {
        guard isVisible else { return }
        let selected = table?.selectedRow ?? -1
        applyStyle(placeholder: currentPlaceholder, footer: currentFooterHint)
        table?.reloadData()
        if selected >= 0, selected < filtered.count {
            table?.selectRowIndexes(IndexSet(integer: selected), byExtendingSelection: false)
        }
    }

    func setSearchQuery(_ query: String) {
        field?.stringValue = query
        onQuery?(query)
        if let field { panel?.makeFirstResponder(field) }
    }

    /// A click in another window closes the palette, and the click goes no further: it must not
    /// also move focus or select text there. True when the click was taken.
    func dismissOnClick(_ event: NSEvent) -> Bool {
        guard isVisible, [.leftMouseDown, .rightMouseDown, .otherMouseDown].contains(event.type) else { return false }
        close()
        cancelIfOpen()
        return true
    }

    /// Closed without choosing: let the caller undo its previews.
    private func cancelIfOpen() {
        let cancel = onCancel
        onCancel = nil
        cancel?()
    }

    private func buildPanel() -> PalettePanel {
        let rect = NSRect(x: 0, y: 0, width: 560, height: 340)
        let panel = PalettePanel(contentRect: rect, styleMask: [.borderless, .fullSizeContentView],
                                 backing: .buffered, defer: false)
        panel.isFloatingPanel = true
        panel.level = .floating
        panel.hasShadow = true
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.delegate = self
        panel.hidesOnDeactivate = true
        panel.isReleasedWhenClosed = false

        // Themed like the terminal (see `applyStyle`).
        let effect = PaletteContentView(frame: rect)
        effect.wantsLayer = true
        effect.layer?.cornerRadius = ChromeRadius.window
        effect.layer?.borderWidth = ChromeStroke.effectiveWidth
        effect.layer?.masksToBounds = true
        effect.autoresizingMask = [.width, .height]
        let cancelAction: () -> Void = { [weak self] in
            guard let self else { return }
            self.close()
            self.cancelIfOpen()
            self.targetWindow?.makeKeyAndOrderFront(nil)
        }
        panel.onAccessibilityCancel = cancelAction
        effect.onAccessibilityCancel = cancelAction
        panel.contentView = effect
        background = effect

        let field = NSTextField(frame: NSRect(x: 16, y: rect.height - 42, width: rect.width - 32, height: 26))
        field.isBordered = false
        field.drawsBackground = false
        field.focusRingType = .none
        field.delegate = self
        field.autoresizingMask = [.width, .minYMargin]
        effect.addSubview(field)

        let line = NSView(frame: NSRect(x: 0, y: rect.height - 52, width: rect.width, height: 1))
        line.wantsLayer = true
        line.autoresizingMask = [.width, .minYMargin]
        effect.addSubview(line)
        separator = line

        let hint = NSTextField(labelWithString: "")
        hint.frame = NSRect(x: 16, y: 6, width: rect.width - 32, height: 16)
        hint.autoresizingMask = [.width, .maxYMargin]
        effect.addSubview(hint)
        footer = hint

        let scroll = NSScrollView(frame: NSRect(x: 0, y: 8, width: rect.width, height: rect.height - 64))
        scroll.hasVerticalScroller = true
        scroll.drawsBackground = false
        scroll.autoresizingMask = [.width, .height]

        let table = NSTableView(frame: scroll.bounds)
        let column = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("command"))
        column.width = rect.width - 20
        column.resizingMask = .autoresizingMask
        table.addTableColumn(column)
        table.headerView = nil
        table.rowHeight = 26
        table.backgroundColor = .clear
        table.selectionHighlightStyle = .regular
        table.dataSource = self
        table.delegate = self
        table.target = self
        table.doubleAction = #selector(runSelected)
        table.action = #selector(tableClicked)
        table.columnAutoresizingStyle = .uniformColumnAutoresizingStyle
        scroll.documentView = table
        effect.addSubview(scroll)

        panel.onKeyEquivalent = { [weak self] event in
            guard let self, event.modifierFlags.intersection(.deviceIndependentFlagsMask) == .command,
                  let table = self.table,
                  table.selectedRow >= 0, table.selectedRow < self.filtered.count
            else { return false }
            let item = self.filtered[table.selectedRow]
            if event.charactersIgnoringModifiers == "r", let rename = item.rename {
                self.close()
                self.targetWindow?.makeKeyAndOrderFront(nil)
                rename()
                return true
            }
            if event.charactersIgnoringModifiers == ",", let navigate = item.navigate {
                self.onCancel = nil
                self.close()
                navigate()
                return true
            }
            return false
        }
        self.panel = panel
        self.field = field
        self.table = table
        return panel
    }

    /// Terminal theme and font, re-read on every show (themes and fonts change).
    private func applyStyle(placeholder: String, footer hint: String?) {
        currentPlaceholder = placeholder
        currentFooterHint = hint
        style = PopupStyle(config: SessionManager.shared.config)
        let prefs = DisplayAccessibilityPreferences.current
        panel?.appearance = NSAppearance(named: SessionManager.shared.config.theme.isDark ? .darkAqua : .aqua)
        let bgColor = prefs.reduceTransparency ? style.background.withAlphaComponent(1) : style.background
        background?.layer?.backgroundColor = bgColor.cgColor
        background?.layer?.borderColor = style.border.cgColor
        background?.layer?.borderWidth = ChromeStroke.effectiveWidth
        separator?.layer?.backgroundColor = style.border.cgColor
        let big = NSFont(descriptor: style.font.fontDescriptor, size: style.font.pointSize + 2) ?? style.font
        field?.font = big
        field?.textColor = style.text
        (field?.cell as? NSTextFieldCell)?.placeholderAttributedString = NSAttributedString(
            string: placeholder, attributes: [.font: big, .foregroundColor: style.secondary])
        footer?.stringValue = hint ?? ""
        footer?.font = style.detailFont
        footer?.textColor = style.secondary
        footer?.isHidden = hint == nil
        if let scroll = table?.enclosingScrollView, let bounds = background?.bounds {
            let bottom: CGFloat = hint == nil ? 8 : 26
            scroll.frame = NSRect(x: 0, y: bottom, width: bounds.width, height: bounds.height - 56 - bottom)
        }
        table?.rowHeight = ceil(style.font.ascender - style.font.descender + style.font.leading) + 12
    }

    // MARK: Filtering

    /// Subsequence match; substring hits rank first.
    private static func score(_ title: String, _ query: String) -> Int? {
        if query.isEmpty { return 0 }
        let t = title.lowercased()
        let q = query.lowercased()
        if let r = t.range(of: q) {
            return t.distance(from: t.startIndex, to: r.lowerBound)
        }
        var ti = t.startIndex
        var gaps = 0
        for qc in q {
            guard let found = t[ti...].firstIndex(of: qc) else { return nil }
            gaps += t.distance(from: ti, to: found)
            ti = t.index(after: found)
        }
        return 1000 + gaps
    }

    /// Filters and ranks `items` against `query`. When `onSubmitText` is set and `query` is
    /// non-empty (and not already an exact item title), appends a row that submits `query`.
    static func filterItems(_ items: [Item], query: String, onSubmitText: ((String) -> Void)? = nil) -> [Item] {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        let scored: [(Int, Int, Item)] = items.enumerated().compactMap { entry in
            guard let s = CommandPalette.score(entry.element.searchText, trimmed) else { return nil }
            return (s, entry.offset, entry.element)
        }
        var out = scored.sorted { a, b in a.0 != b.0 ? a.0 < b.0 : a.1 < b.1 }.map { $0.2 }
        if let onSubmitText, !trimmed.isEmpty, !out.contains(where: { $0.title == trimmed }) {
            out.append(Item(title: trimmed, detail: "Use typed text", action: { onSubmitText(trimmed) }))
        }
        return out
    }

    private func applyFilter() {
        filtered = CommandPalette.filterItems(allItems, query: field?.stringValue ?? "", onSubmitText: onSubmitText)
        table?.reloadData()
        selectRow(0, announce: false)
        announceFilterResult()
    }

    private func selectRow(_ row: Int, announce shouldAnnounce: Bool = false) {
        guard let table = table else { return }
        guard !filtered.isEmpty else {
            if shouldAnnounce {
                if onQuery != nil {
                    announce(emptyStatusMessage ?? "No matches")
                } else {
                    announce("No matching commands")
                }
            }
            return
        }
        let previous = table.selectedRow
        let r = max(0, min(filtered.count - 1, row))
        table.selectRowIndexes(IndexSet(integer: r), byExtendingSelection: false)
        table.scrollRowToVisible(r)
        if shouldAnnounce && r != previous {
            announceSelection(at: r)
        }
    }

    private func announceFilterResult() {
        guard !filtered.isEmpty else {
            announce("No matching commands")
            return
        }
        let countLabel = filtered.count == 1 ? "1 match" : "\(filtered.count) matches"
        announce("\(countLabel), \(filtered[0].title)")
    }

    private func announceSelection(at row: Int) {
        guard filtered.indices.contains(row) else { return }
        let item = filtered[row]
        let position = "\(row + 1) of \(filtered.count)"
        let message = item.detail.isEmpty
            ? "\(item.title), \(position)"
            : "\(item.title), \(item.detail), \(position)"
        announce(message)
    }

    private func announce(_ message: String) {
        guard !message.isEmpty else { return }
        announcementHandlerForTesting?(message)
        guard let panel else { return }
        NSAccessibility.post(
            element: panel,
            notification: .announcementRequested,
            userInfo: [
                .announcement: message,
                .priority: NSAccessibilityPriorityLevel.high.rawValue,
            ]
        )
    }

    @objc private func tableClicked() {
        // Single click only selects; double click / Enter runs.
    }

    @objc private func runSelected() {
        guard let table = table else { return }
        let row = table.selectedRow
        guard row >= 0, row < filtered.count else { return }
        let item = filtered[row]
        onCancel = nil
        close()
        if let w = targetWindow {
            w.makeKeyAndOrderFront(nil)
        }
        item.action()
    }

    // MARK: NSTableViewDataSource / Delegate

    func numberOfRows(in tableView: NSTableView) -> Int {
        filtered.count
    }

    func tableView(_ tableView: NSTableView, rowViewForRow row: Int) -> NSTableRowView? {
        let v = ThemedRowView()
        v.style = style
        return v
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        guard let table else { return }
        let row = table.selectedRow
        if row >= 0, row < filtered.count, filtered[row].title != previewed {
            previewed = filtered[row].title
            filtered[row].preview?()
        }
        table.enumerateAvailableRowViews { _, row in
            if let cell = table.view(atColumn: 0, row: row, makeIfNecessary: false) as? PaletteCell {
                cell.apply(style, selected: row == table.selectedRow)
            }
        }
    }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        guard row >= 0, row < filtered.count else { return nil }
        let item = filtered[row]
        let id = NSUserInterfaceItemIdentifier("PaletteCell")
        let cell = tableView.makeView(withIdentifier: id, owner: self) as? PaletteCell ?? PaletteCell()
        cell.identifier = id
        cell.title.stringValue = item.title
        cell.detail.stringValue = item.detail
        cell.shortcut.stringValue = item.liveShortcut?(Date()) ?? item.shortcut
        cell.apply(style, selected: row == tableView.selectedRow)
        return cell
    }

    /// Update visible text without changing the filter, selection, or scroll position.
    func refreshLiveShortcuts(now: Date = Date()) {
        guard isVisible, let table else { return }
        table.enumerateAvailableRowViews { _, row in
            guard self.filtered.indices.contains(row), let live = self.filtered[row].liveShortcut,
                  let cell = table.view(atColumn: 0, row: row, makeIfNecessary: false) as? PaletteCell else { return }
            cell.shortcut.stringValue = live(now)
            cell.apply(self.style, selected: row == table.selectedRow)
        }
    }

    // MARK: Field delegate

    func controlTextDidChange(_ obj: Notification) {
        if let onQuery { onQuery(field?.stringValue ?? ""); return }
        applyFilter()
    }

    func control(_ control: NSControl, textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
        guard let table = table else { return false }
        switch commandSelector {
        case #selector(NSResponder.moveDown(_:)):
            selectRow(table.selectedRow + 1, announce: true)
            return true
        case #selector(NSResponder.moveUp(_:)):
            selectRow(table.selectedRow - 1, announce: true)
            return true
        case #selector(NSResponder.insertNewline(_:)):
            runSelected()
            return true
        case #selector(NSResponder.insertTab(_:)) where onQuery != nil:
            if filtered.indices.contains(table.selectedRow) { filtered[table.selectedRow].navigate?() }
            return true
        case #selector(NSResponder.cancelOperation(_:)):
            close()
            cancelIfOpen()
            targetWindow?.makeKeyAndOrderFront(nil)
            return true
        default:
            return false
        }
    }

    // MARK: NSWindowDelegate

    func windowDidResignKey(_ notification: Notification) {
        close()
        cancelIfOpen()
    }
}

/// Title, then a dim detail; the shortcut right-aligned.
@MainActor
private final class PaletteCell: NSView {
    let title = NSTextField(labelWithString: "")
    let detail = NSTextField(labelWithString: "")
    let shortcut = NSTextField(labelWithString: "")

    init() {
        super.init(frame: .zero)
        for v in [title, detail, shortcut] {
            v.translatesAutoresizingMaskIntoConstraints = false
            v.lineBreakMode = .byTruncatingTail
            addSubview(v)
        }
        title.setContentCompressionResistancePriority(.defaultHigh, for: .horizontal)
        detail.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        shortcut.setContentCompressionResistancePriority(.required, for: .horizontal)
        shortcut.alignment = .right
        NSLayoutConstraint.activate([
            title.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 14),
            title.centerYAnchor.constraint(equalTo: centerYAnchor),
            detail.leadingAnchor.constraint(equalTo: title.trailingAnchor, constant: 10),
            detail.firstBaselineAnchor.constraint(equalTo: title.firstBaselineAnchor),
            detail.trailingAnchor.constraint(lessThanOrEqualTo: shortcut.leadingAnchor, constant: -10),
            shortcut.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -14),
            shortcut.firstBaselineAnchor.constraint(equalTo: title.firstBaselineAnchor),
        ])
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    func apply(_ style: PopupStyle, selected: Bool) {
        let shortcutFont = DisplayAccessibilityPreferences.current.systemFont(ofSize: style.detailFont.pointSize)
        title.font = style.font
        detail.font = style.detailFont
        shortcut.font = shortcutFont
        title.textColor = selected ? style.selectionText : style.text
        let dim = selected ? style.selectionText.withAlphaComponent(0.7) : style.secondary
        detail.textColor = dim

        // Native shortcut glyphs, with room between modifiers but not inside named keys.
        let paragraph = NSMutableParagraphStyle()
        paragraph.alignment = .right
        paragraph.lineBreakMode = .byTruncatingTail
        let hint = NSMutableAttributedString(string: shortcut.stringValue, attributes: [
            .font: shortcutFont,
            .foregroundColor: dim,
            .paragraphStyle: paragraph,
        ])
        let modifiers = hint.string.prefix { "⌃⌥⇧⌘".contains($0) }
        if !modifiers.isEmpty && modifiers.count < hint.string.count {
            hint.addAttribute(.kern, value: 2, range: NSRange(location: 0, length: modifiers.utf16.count))
        }
        shortcut.attributedStringValue = hint
    }
}
