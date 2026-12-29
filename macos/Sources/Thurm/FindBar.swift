import AppKit

/// Scrollback search overlay (Cmd+F). Enter searches backwards (older output), Shift+Enter
/// forwards, Esc closes and clears the search.
@MainActor
final class FindBar: NSView, NSSearchFieldDelegate {
    weak var content: TabContentView?

    private let field = NSSearchField()
    private let status = NSTextField(labelWithString: "")
    private let previousButton: NSButton
    private let nextButton: NSButton
    private let closeButton: NSButton
    private var lastQuery = ""
    /// Test hook for observing VoiceOver announcements posted on search results.
    var announcementHandlerForTesting: ((String) -> Void)?
    /// Test hook for observing search directions dispatched by FindBar.
    var searchDirectionObserverForTesting: ((String) -> Void)?
    /// Test hook for observing clear-search requests dispatched by FindBar.
    var clearSearchSenderForTesting: ((PaneKey) -> Void)?

    var searchFieldForTesting: NSSearchField { field }
    var previousButtonForTesting: NSButton { previousButton }
    var nextButtonForTesting: NSButton { nextButton }
    var closeButtonForTesting: NSButton { closeButton }
    var lastQueryForTesting: String { lastQuery }
    var statusTextForTesting: String { status.stringValue }

    init() {
        previousButton = FindBar.button(symbol: "chevron.up", fallback: "▲",
                                        accessibilityLabel: "Find Previous",
                                        target: nil, action: #selector(findPrevious(_:)))
        nextButton = FindBar.button(symbol: "chevron.down", fallback: "▼",
                                    accessibilityLabel: "Find Next",
                                    target: nil, action: #selector(findNext(_:)))
        closeButton = FindBar.button(symbol: "xmark", fallback: "✕",
                                     accessibilityLabel: "Close Find Bar",
                                     target: nil, action: #selector(closeBar(_:)))
        super.init(frame: NSRect(x: 0, y: 0, width: 340, height: 34))
        wantsLayer = true
        layer?.cornerRadius = ChromeRadius.control
        layer?.borderWidth = ChromeStroke.effectiveWidth
        shadow = NSShadow()
        layer?.shadowOpacity = 0.25
        layer?.shadowRadius = 6
        layer?.shadowOffset = CGSize(width: 0, height: -2)

        field.placeholderString = "Find"
        field.setAccessibilityLabel("Find in terminal")
        field.delegate = self
        field.sendsWholeSearchString = true
        field.target = self
        field.action = #selector(fieldAction(_:))
        field.translatesAutoresizingMaskIntoConstraints = false

        status.font = DisplayAccessibilityPreferences.current.systemFont(ofSize: 11)
        status.translatesAutoresizingMaskIntoConstraints = false
        status.setContentHuggingPriority(.required, for: .horizontal)

        previousButton.target = self
        previousButton.toolTip = "Find Previous (Enter)"
        nextButton.target = self
        nextButton.toolTip = "Find Next (Shift+Enter)"
        closeButton.target = self
        closeButton.toolTip = "Close (Esc)"

        let stack = NSStackView(views: [field, status, previousButton, nextButton, closeButton])
        stack.orientation = .horizontal
        stack.spacing = 4
        stack.edgeInsets = NSEdgeInsets(top: 4, left: 6, bottom: 4, right: 6)
        stack.translatesAutoresizingMaskIntoConstraints = false
        addSubview(stack)
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: leadingAnchor),
            stack.trailingAnchor.constraint(equalTo: trailingAnchor),
            stack.topAnchor.constraint(equalTo: topAnchor),
            stack.bottomAnchor.constraint(equalTo: bottomAnchor),
            field.widthAnchor.constraint(greaterThanOrEqualToConstant: 180),
        ])
        applyTheme()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    /// Re-read on every config reload: the bar lives as long as the window.
    func applyTheme() {
        let chrome = SessionManager.shared.config.chrome
        let prefs = DisplayAccessibilityPreferences.current
        let alpha: CGFloat = prefs.reduceTransparency ? 1 : 0.96
        layer?.backgroundColor = chrome.surfaceRaised.withAlphaComponent(alpha).cgColor
        layer?.borderColor = chrome.stroke.cgColor
        layer?.borderWidth = chrome.strokeWidth
        status.font = prefs.systemFont(ofSize: 11)
        status.textColor = chrome.contentSecondary
    }

    private static func button(symbol: String, fallback: String, accessibilityLabel: String,
                               target: AnyObject?, action: Selector) -> NSButton {
        let button: NSButton
        if let image = NSImage(systemSymbolName: symbol, accessibilityDescription: accessibilityLabel) {
            button = NSButton(image: image, target: target, action: action)
        } else {
            button = NSButton(title: fallback, target: target, action: action)
        }
        button.setAccessibilityLabel(accessibilityLabel)
        button.bezelStyle = .inline
        button.isBordered = false
        button.translatesAutoresizingMaskIntoConstraints = false
        button.widthAnchor.constraint(equalToConstant: 22).isActive = true
        return button
    }

    override func accessibilityPerformCancel() -> Bool {
        closeBar(nil)
        return true
    }

    func activate() {
        window?.makeFirstResponder(field)
        field.selectText(nil)
    }

    // MARK: Actions

    @objc private func fieldAction(_ sender: Any?) {
        // Handled in doCommandBy (Enter / Shift+Enter); typing does not search incrementally
        // to avoid flooding the daemon.
    }

    @objc func findPrevious(_ sender: Any?) {
        search(direction: "Backward")
    }

    @objc func findNext(_ sender: Any?) {
        search(direction: "Forward")
    }

    @objc func closeBar(_ sender: Any?) {
        closeBar(for: content?.findBarOwnerPane)
    }

    func clearSearch(for ownerPane: PaneKey) {
        if let sender = clearSearchSenderForTesting {
            sender(ownerPane)
        } else {
            Core.shared.send(object: [
                "Search": ["pane": ownerPane.number, "query": NSNull(), "direction": "Backward"],
            ], host: ownerPane.host)
        }
        content?.views[ownerPane]?.needsRender = true
        lastQuery = ""
        status.stringValue = ""
    }

    func closeBar(for ownerPane: PaneKey?) {
        if let pane = ownerPane ?? content?.findBarOwnerPane ?? content?.focusedPane {
            clearSearch(for: pane)
        } else {
            lastQuery = ""
            status.stringValue = ""
        }
        content?.hideFindBar()
    }

    private func search(direction: String) {
        let query = field.stringValue
        guard !query.isEmpty, let pane = content?.findBarOwnerPane ?? content?.focusedPane else { return }
        lastQuery = query
        if let observer = searchDirectionObserverForTesting {
            observer(direction)
            return
        }
        let resp = Core.shared.request(object: [
            "Search": ["pane": pane.number, "query": query, "direction": direction],
        ], host: pane.host)
        if let v = JSON.variant(resp), v.name == "Search",
           let payload = v.payload as? [String: Any], let found = jsonBool(payload["found"]) {
            handleSearchOutcome(found: found)
        }
        content?.views[pane]?.needsRender = true
    }

    func handleSearchOutcome(found: Bool) {
        status.stringValue = found ? "" : "No matches"
        let announcement = found ? "Match found" : "No matches"
        announcementHandlerForTesting?(announcement)
        NSAccessibility.post(
            element: window ?? self,
            notification: .announcementRequested,
            userInfo: [
                .announcement: announcement,
                .priority: NSAccessibilityPriorityLevel.high.rawValue,
            ]
        )
    }

    // MARK: NSSearchFieldDelegate / NSControlTextEditingDelegate

    func control(_ control: NSControl, textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
        if commandSelector == #selector(NSResponder.insertNewline(_:)) {
            let shift = NSApp.currentEvent?.modifierFlags.contains(.shift) ?? false
            search(direction: shift ? "Forward" : "Backward")
            return true
        }
        if commandSelector == #selector(NSResponder.cancelOperation(_:)) {
            closeBar(nil)
            return true
        }
        return false
    }
}
