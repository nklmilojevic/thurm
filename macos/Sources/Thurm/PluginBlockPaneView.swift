import AppKit
import SwiftUI

/// Hosting view subclass so `SplitView.restack()` can rank full-pane plugin block views consistently.
@MainActor
final class PluginBlockHostView: NSView {
    var onKeyEvent: ((_ key: String, _ modifiers: [String]) -> Void)?

    override var acceptsFirstResponder: Bool { true }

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
        case 36: keyName = "Enter"
        case 53: keyName = "Escape"
        case 48: keyName = "Tab"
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
    var onClose: ((String) -> Void)?

    init(spec: PluginBlockSpec, initialInfo: PluginBlockInfo? = nil) {
        self.blockID = spec.id
        self.spec = spec
        self.model = PluginBlockViewModel(
            block: initialInfo ?? PluginBlockInfo(
                id: spec.id,
                plugin: spec.plugin,
                kind: spec.kind,
                title: spec.title,
                icon: spec.icon,
                pane: spec.pane
            ),
            chrome: SessionManager.shared.config.chrome
        )
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func loadView() {
        let hostView = PluginBlockHostView(frame: NSRect(x: 0, y: 0, width: 640, height: 480))
        hostView.wantsLayer = true
        let host = spec.effectiveHost
        let id = blockID
        hostView.onKeyEvent = { key, modifiers in
            Extensions.shared.sendBlockKey(host: host, id: id, key: key, modifiers: modifiers)
        }

        let content = PluginBlockSwiftUIView(
            model: model,
            onClose: { [weak self] in
                guard let self else { return }
                self.onClose?(self.blockID)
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
        spec.title = block.title
        spec.icon = block.icon
        model.block = block
        model.isDisconnected = false
    }

    func setDisconnected(_ disconnected: Bool) {
        model.isDisconnected = disconnected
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

    init(block: PluginBlockInfo, chrome: ChromePalette) {
        self.block = block
        self.chrome = chrome
    }
}

@MainActor
private struct PluginBlockSwiftUIView: View {
    let model: PluginBlockViewModel
    let onClose: () -> Void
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
                onEvent(.button, buttonId, nil, nil, nil)
            },
            onInputSubmit: { controlId, value in
                onEvent(.input, controlId, value, nil, nil)
            },
            onTabSelect: { controlId, tabId in
                onEvent(.tab, controlId, nil, nil, tabId)
            },
            onTableSelect: { rowId in
                onEvent(.tableSelect, nil, nil, rowId, nil)
            },
            onListSelect: { itemId in
                onEvent(.listSelect, nil, nil, itemId, nil)
            },
            onOpenURL: { url in
                guard let safe = PluginWidgetSanitizer.sanitizeURL(url.absoluteString) else { return }
                NSWorkspace.shared.open(safe)
            }
        )
    }

    var body: some View {
        let block = model.block
        let chrome = model.chrome
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: PluginWidgetIcons.resolveSFSymbol(block.icon))
                    .font(.system(size: 12.5, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.accent))
                Text(PluginWidgetSanitizer.sanitizeText(block.title, maxBytes: PluginWidgetBounds.maxTitleBytes))
                    .font(.system(size: 12.5, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                    .lineLimit(1)
                Text(PluginWidgetSanitizer.sanitizeText(block.plugin, maxBytes: 128))
                    .font(.system(size: 10.5))
                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    .lineLimit(1)
                if model.isDisconnected {
                    Text("Disconnected")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.warning))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(Capsule().fill(Color(nsColor: chrome.warning.withAlphaComponent(chrome.isDark ? 0.16 : 0.12))))
                }
                Spacer()
                Button(action: onClose) {
                    Image(systemName: "xmark")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .frame(width: 22, height: 22)
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(Color(nsColor: chrome.surface))

            Divider().background(Color(nsColor: chrome.stroke))

            ScrollView {
                VStack(alignment: .leading, spacing: 10) {
                    if block.nodes.isEmpty {
                        Text("Waiting for block content…")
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
                                maxNodes: PluginWidgetBounds.blockMaxNodes,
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
                HStack(spacing: 8) {
                    ForEach(PluginWidgetIdentity.stableNodes(block.dock)) { entry in
                        WidgetNodeView(
                            node: entry.element,
                            depth: 1,
                            chrome: chrome,
                            maxNodes: PluginWidgetBounds.blockMaxDockNodes,
                            interaction: interaction
                        )
                    }
                    Spacer(minLength: 0)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(Color(nsColor: chrome.surface))
            }
        }
    }
}
