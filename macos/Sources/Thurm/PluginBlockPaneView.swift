import AppKit
import SwiftUI

/// Hosting view subclass so `SplitView.restack()` can rank full-pane plugin block views consistently.
@MainActor
final class PluginBlockHostView: NSView {
    var onKeyEvent: ((_ key: String, _ modifiers: [String]) -> Void)?
    var onFocus: (() -> Void)?
    private var firstResponderObservation: NSKeyValueObservation?

    override var acceptsFirstResponder: Bool { true }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        firstResponderObservation = nil
        guard let window else { return }
        firstResponderObservation = window.observe(\.firstResponder, options: [.new]) { [weak self] _, _ in
            Task { @MainActor [weak self] in
                guard let self,
                      let window = self.window,
                      let responder = window.firstResponder as? NSView,
                      responder.isDescendant(of: self)
                else { return }
                self.onFocus?()
            }
        }
    }

    override func becomeFirstResponder() -> Bool {
        let accepted = super.becomeFirstResponder()
        if accepted {
            onFocus?()
        }
        return accepted
    }

    override func mouseDown(with event: NSEvent) {
        onFocus?()
        super.mouseDown(with: event)
    }

    override func keyDown(with event: NSEvent) {
        guard let onKeyEvent else {
            super.keyDown(with: event)
            return
        }
        var mods: [String] = []
        let flags = event.modifierFlags
        if flags.contains(.command) { mods.append("cmd") }
        if flags.contains(.control) { mods.append("ctrl") }
        if flags.contains(.option) { mods.append("alt") }
        if flags.contains(.shift) { mods.append("shift") }

        let keyName: String
        switch event.keyCode {
        case 36, 76: keyName = "Enter"
        case 53: keyName = "Escape"
        case 48:
            if mods.isEmpty || mods == ["shift"] {
                if let window, window.firstResponder === self {
                    if mods.contains("shift") {
                        window.selectPreviousKeyView(self)
                    } else {
                        window.selectNextKeyView(self)
                    }
                } else {
                    super.keyDown(with: event)
                }
                return
            }
            keyName = "Tab"
        case 51: keyName = "Backspace"
        case 123: keyName = "Left"
        case 124: keyName = "Right"
        case 125: keyName = "Down"
        case 126: keyName = "Up"
        default:
            if let chars = event.charactersIgnoringModifiers, !chars.isEmpty {
                keyName = PluginWidgetSanitizer.sanitizeText(chars, maxBytes: 32)
            } else {
                super.keyDown(with: event)
                return
            }
        }
        guard !keyName.isEmpty else {
            super.keyDown(with: event)
            return
        }
        onKeyEvent(keyName, mods)
    }
}

/// Controller for a full-pane declarative Lua plugin block surface inside `SplitView`.
@MainActor
final class PluginBlockPaneController: NSViewController {
    let blockID: String
    private(set) var spec: PluginBlockSpec
    private var model: PluginBlockViewModel
    private var hostingView: NSHostingView<PluginBlockSwiftUIView>?
    private var hadInitialInfo: Bool
    private var keyErrorClearWorkItem: DispatchWorkItem?
    var onClose: ((String) -> Void)?
    var onDismissUnavailable: ((String) -> Void)?
    var onFocus: (() -> Void)?

    var displayedKeyError: String? { model.keyError }
    var isUnavailable: Bool { model.isUnavailable }

    init(spec: PluginBlockSpec, initialInfo: PluginBlockInfo? = nil, initiallyUnavailable: Bool = false) {
        self.blockID = spec.id
        self.spec = spec
        self.hadInitialInfo = initialInfo != nil
        let initialRendered = initialInfo.map {
            $0.hasRendered || !$0.nodes.isEmpty || !$0.dock.isEmpty
        } ?? false
        self.model = PluginBlockViewModel(
            block: initialInfo ?? PluginBlockInfo(
                id: spec.id,
                plugin: spec.plugin,
                kind: spec.kind,
                title: spec.title,
                icon: spec.icon,
                pane: spec.pane
            ),
            chrome: SessionManager.shared.config.chrome,
            hasRendered: initialRendered,
            isUnavailable: initiallyUnavailable
        )
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    private var enclosingSplitView: TabContentView? {
        var cursor: NSView? = view.superview
        while let current = cursor {
            if let split = current as? TabContentView {
                return split
            }
            cursor = current.superview
        }
        return nil
    }

    func claimFocus() {
        if let onFocus {
            onFocus()
            return
        }
        guard let splitView = enclosingSplitView else { return }
        let key = SurfaceKey.pluginBlock(PluginBlockKey(host: spec.effectiveHost, id: blockID))
        if splitView.focusedSurface != key {
            splitView.setFocusedSurface(key)
        }
    }

    func requestClose() {
        guard !model.isClosing else { return }
        model.isClosing = true
        model.closeError = nil
        let host = spec.effectiveHost
        let id = blockID
        Extensions.shared.closeBlock(host: host, id: id) { [weak self] result in
            guard let self else { return }
            self.model.isClosing = false
            switch result {
            case .closed:
                self.onClose?(self.blockID)
            case .superseded:
                return
            case .failed(let error):
                let message = PluginWidgetSanitizer.sanitizeText(
                    error.isEmpty ? "Failed to close block." : error,
                    maxBytes: PluginWidgetBounds.maxShortTextBytes
                )
                self.model.closeError = message.isEmpty ? "Failed to close block." : message
            }
        }
    }

    override func loadView() {
        let hostView = PluginBlockHostView(frame: NSRect(x: 0, y: 0, width: 640, height: 480))
        hostView.wantsLayer = true
        let host = spec.effectiveHost
        let id = blockID
        hostView.onKeyEvent = { key, modifiers in
            Extensions.shared.sendBlockKey(host: host, id: id, key: key, modifiers: modifiers)
        }
        hostView.onFocus = { [weak self] in
            self?.claimFocus()
        }

        let content = PluginBlockSwiftUIView(
            model: model,
            onClose: { [weak self] in
                self?.requestClose()
            },
            onDismissCloseError: { [weak self] in
                self?.model.closeError = nil
            },
            onDismissKeyError: { [weak self] in
                self?.clearKeyError()
            },
            onDismissUnavailable: { [weak self] in
                guard let self else { return }
                self.onDismissUnavailable?(self.blockID)
            },
            onFocus: { [weak self] in
                self?.claimFocus()
            },
            onEvent: { kind, controlId, value, rowId, tabId in
                Extensions.shared.sendBlockEvent(
                    host: host,
                    id: id,
                    kind: kind,
                    controlId: controlId,
                    value: value,
                    rowId: rowId,
                    tabId: tabId
                )
            }
        )
        let hosting = NSHostingView(rootView: content)
        hosting.translatesAutoresizingMaskIntoConstraints = false
        hostView.addSubview(hosting)
        NSLayoutConstraint.activate([
            hosting.leadingAnchor.constraint(equalTo: hostView.leadingAnchor),
            hosting.trailingAnchor.constraint(equalTo: hostView.trailingAnchor),
            hosting.topAnchor.constraint(equalTo: hostView.topAnchor),
            hosting.bottomAnchor.constraint(equalTo: hostView.bottomAnchor),
        ])
        self.hostingView = hosting
        self.view = hostView
    }

    func update(block: PluginBlockInfo) {
        let chromeChanged = spec.title != block.title || spec.icon != block.icon
        let previousSeq = model.block.updatedSeq
        spec.title = block.title
        spec.icon = block.icon
        model.block = block
        model.isDisconnected = false
        model.isUnavailable = false
        if block.hasRendered || !block.nodes.isEmpty || !block.dock.isEmpty || (hadInitialInfo && block.updatedSeq > previousSeq) {
            model.hasRendered = true
        }
        clearKeyError()
        hadInitialInfo = true
        if chromeChanged {
            if let splitView = enclosingSplitView {
                splitView.refreshHeaders()
                splitView.controller?.updateTitle()
            }
            SessionManager.shared.refreshSidebars()
        }
    }

    func setDisconnected(_ disconnected: Bool) {
        model.isDisconnected = disconnected
        if disconnected {
            model.isUnavailable = false
        }
    }

    func setUnavailable(_ unavailable: Bool) {
        model.isUnavailable = unavailable
        if unavailable {
            model.isDisconnected = false
        }
    }

    static func coalescedKeyErrorMessage(_ rawError: String) -> String {
        let lower = rawError.lowercased()
        if lower.contains("busy") || lower.contains("in-flight") || lower.contains("queue") {
            return "Block is busy; some keystrokes were not sent."
        }
        if lower.contains("rate") || lower.contains("limit") || lower.contains("too many") {
            return "Sending keys too fast; some keystrokes were dropped."
        }
        if lower.contains("disconnect") || lower.contains("not connected") || lower.contains("connection") {
            return "Block disconnected; keystrokes could not be sent."
        }
        let sanitized = PluginWidgetSanitizer.sanitizeText(
            rawError.isEmpty ? "Key could not be sent." : rawError,
            maxBytes: PluginWidgetBounds.maxShortTextBytes
        )
        return sanitized.isEmpty ? "Key could not be sent." : sanitized
    }

    func showKeyError(_ rawError: String) {
        let message = Self.coalescedKeyErrorMessage(rawError)
        if model.keyError != message {
            model.keyError = message
        }
        keyErrorClearWorkItem?.cancel()
        let work = DispatchWorkItem { [weak self] in
            Task { @MainActor [weak self] in
                self?.model.keyError = nil
                self?.keyErrorClearWorkItem = nil
            }
        }
        keyErrorClearWorkItem = work
        DispatchQueue.main.asyncAfter(deadline: .now() + 3.0, execute: work)
    }

    func clearKeyError() {
        keyErrorClearWorkItem?.cancel()
        keyErrorClearWorkItem = nil
        if model.keyError != nil {
            model.keyError = nil
        }
    }

    func applyTheme() {
        model.chrome = SessionManager.shared.config.chrome
    }
}

@MainActor
@Observable
final class PluginBlockViewModel {
    var block: PluginBlockInfo
    var chrome: ChromePalette
    var isDisconnected = false
    var isUnavailable = false
    var isClosing = false
    var closeError: String?
    var keyError: String?
    var hasRendered: Bool

    init(block: PluginBlockInfo, chrome: ChromePalette, hasRendered: Bool = false, isUnavailable: Bool = false) {
        self.block = block
        self.chrome = chrome
        self.hasRendered = hasRendered
        self.isUnavailable = isUnavailable
    }
}

@MainActor
private struct PluginBlockSwiftUIView: View {
    let model: PluginBlockViewModel
    let onClose: () -> Void
    let onDismissCloseError: () -> Void
    let onDismissKeyError: () -> Void
    let onDismissUnavailable: () -> Void
    let onFocus: () -> Void
    let onEvent: (
        _ kind: PluginBlockEventKind,
        _ controlId: String?,
        _ value: String?,
        _ rowId: String?,
        _ tabId: String?
    ) -> Void

    private var interaction: PluginWidgetInteraction {
        PluginWidgetInteraction(
            onButton: { buttonId in
                onFocus()
                onEvent(.button, buttonId, nil, nil, nil)
            },
            onInputSubmit: { controlId, value in
                onFocus()
                onEvent(.input, controlId, value, nil, nil)
            },
            onTabSelect: { controlId, tabId in
                onFocus()
                onEvent(.tab, controlId, nil, nil, tabId)
            },
            onTableSelect: { controlId, rowId in
                onFocus()
                onEvent(.tableSelect, controlId, nil, rowId, nil)
            },
            onListSelect: { itemId in
                onFocus()
                onEvent(.listSelect, nil, nil, itemId, nil)
            },
            onOpenURL: { url in
                onFocus()
                guard let safe = PluginWidgetSanitizer.sanitizeURL(url.absoluteString) else { return }
                NSWorkspace.shared.open(safe)
            }
        )
    }

    var body: some View {
        let block = model.block
        let chrome = model.chrome
        let cleanTitle = PluginWidgetSanitizer.sanitizeText(block.title, maxBytes: PluginWidgetBounds.maxTitleBytes)
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: PluginWidgetIcons.resolveSFSymbol(block.icon))
                    .font(.system(size: 12.5, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.accent))
                Text(cleanTitle)
                    .font(.system(size: 12.5, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                    .lineLimit(1)
                Text(PluginWidgetSanitizer.sanitizeText(block.plugin, maxBytes: 128))
                    .font(.system(size: 10.5))
                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    .lineLimit(1)
                if model.isUnavailable {
                    Text("Unavailable")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.warning))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(Capsule().fill(Color(nsColor: chrome.warning.withAlphaComponent(chrome.isDark ? 0.16 : 0.12))))
                    Button("Remove") {
                        onDismissUnavailable()
                    }
                    .buttonStyle(.plain)
                    .font(.system(size: 10.5, weight: .medium))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    .help("Remove stale placement from this layout")
                } else if model.isDisconnected {
                    Text("Disconnected")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.warning))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(Capsule().fill(Color(nsColor: chrome.warning.withAlphaComponent(chrome.isDark ? 0.16 : 0.12))))
                } else if block.initializing && !model.hasRendered {
                    Text("Initializing…")
                        .font(.system(size: 10, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
                Spacer()
                Button(action: onClose) {
                    Image(systemName: "xmark")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .frame(width: 22, height: 22)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .disabled(model.isClosing)
                .opacity(model.isClosing ? 0.45 : 1.0)
                .help("Close block")
                .accessibilityLabel(cleanTitle.isEmpty ? "Close block" : "Close \(cleanTitle)")
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(Color(nsColor: chrome.surface))

            Divider().background(Color(nsColor: chrome.stroke))

            if let closeError = model.closeError {
                HStack(spacing: 6) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.system(size: 10.5))
                        .foregroundStyle(Color(nsColor: chrome.danger))
                    Text(closeError)
                        .font(.system(size: 11))
                        .foregroundStyle(Color(nsColor: chrome.danger))
                        .lineLimit(2)
                    Spacer(minLength: 4)
                    Button(action: onDismissCloseError) {
                        Image(systemName: "xmark")
                            .font(.system(size: 9.5, weight: .semibold))
                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                            .frame(width: 18, height: 18)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help("Dismiss error")
                    .accessibilityLabel("Dismiss close error")
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 6)
                .background(Color(nsColor: chrome.danger.withAlphaComponent(chrome.isDark ? 0.14 : 0.08)))
                Divider().background(Color(nsColor: chrome.stroke))
            } else if let keyError = model.keyError {
                HStack(spacing: 6) {
                    Image(systemName: "exclamationmark.circle.fill")
                        .font(.system(size: 10.5))
                        .foregroundStyle(Color(nsColor: chrome.warning))
                    Text(keyError)
                        .font(.system(size: 11))
                        .foregroundStyle(Color(nsColor: chrome.warning))
                        .lineLimit(2)
                    Spacer(minLength: 4)
                    Button(action: onDismissKeyError) {
                        Image(systemName: "xmark")
                            .font(.system(size: 9.5, weight: .semibold))
                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                            .frame(width: 18, height: 18)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help("Dismiss status")
                    .accessibilityLabel("Dismiss key error")
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 6)
                .background(Color(nsColor: chrome.warning.withAlphaComponent(chrome.isDark ? 0.14 : 0.08)))
                Divider().background(Color(nsColor: chrome.stroke))
            }

            ScrollView {
                VStack(alignment: .leading, spacing: 10) {
                    if block.nodes.isEmpty {
                        Text(model.hasRendered ? "No content in this block." : "Waiting for block content…")
                            .font(.system(size: 12))
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(12)
                    } else {
                        ForEach(PluginWidgetIdentity.stableNodes(block.nodes)) { entry in
                            WidgetNodeView(
                                node: entry.element,
                                depth: 1,
                                chrome: chrome,
                                interaction: interaction
                            )
                        }
                    }
                }
                .padding(14)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .background(Color(nsColor: chrome.canvas))

            if !block.dock.isEmpty {
                Divider().background(Color(nsColor: chrome.stroke))
                ScrollView(.horizontal, showsIndicators: true) {
                    HStack(spacing: 8) {
                        ForEach(PluginWidgetIdentity.stableNodes(block.dock)) { entry in
                            WidgetNodeView(
                                node: entry.element,
                                depth: 1,
                                chrome: chrome,
                                interaction: interaction
                            )
                        }
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                    .frame(minWidth: 0, alignment: .leading)
                }
                .background(Color(nsColor: chrome.surface))
            }
        }
    }
}
