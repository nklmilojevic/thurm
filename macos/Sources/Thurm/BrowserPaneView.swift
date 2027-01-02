import AppKit
import CoreGraphics
import Foundation
import ImageIO
import PDFKit
import UniformTypeIdentifiers
import WebKit

enum BrowserScriptError: LocalizedError, Sendable {
    case closed
    case invalidInput(String)
    case evaluationFailed(String)
    case elementNotFound(String)
    case snapshotFailed(String)
    case cancelled

    var errorDescription: String? {
        switch self {
        case .closed: return "browser surface is closed"
        case .invalidInput(let msg): return msg
        case .evaluationFailed(let msg): return msg
        case .elementNotFound(let selector): return "element not found: \(selector)"
        case .snapshotFailed(let msg): return msg
        case .cancelled: return "cancelled"
        }
    }
}

@MainActor
private protocol BrowserScriptMessageTarget: AnyObject {
    func handleScriptMessage(name: String, body: Any)
}

/// Weak proxy so `WKUserContentController` never retains `BrowserPaneController` or `WKWebView`.
private final class WeakScriptMessageHandler: NSObject, WKScriptMessageHandler {
    private weak var target: (any BrowserScriptMessageTarget)?

    init(target: any BrowserScriptMessageTarget) {
        self.target = target
        super.init()
    }

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
        target?.handleScriptMessage(name: message.name, body: message.body)
    }
}

private final class BrowserAddressField: NSTextField {
    var onFocusWillBegin: (() -> Void)?
    var onFocusDidEnd: (() -> Void)?

    override func becomeFirstResponder() -> Bool {
        onFocusWillBegin?()
        return super.becomeFirstResponder()
    }

    override func textDidEndEditing(_ notification: Notification) {
        super.textDidEndEditing(notification)
        onFocusDidEnd?()
    }
}

/// Native macOS `WKWebView` preview controller with address bar, isolated non-persistent data store,
/// remote loopback port-forward tunneling, passive console/network capture, and isolated element picker.
@MainActor
final class BrowserPaneController: NSViewController, WKNavigationDelegate, WKUIDelegate, NSTextFieldDelegate, BrowserScriptMessageTarget {
    static let inspectorWorld = WKContentWorld.world(name: BrowserScriptLibrary.inspectorWorldName)
    nonisolated static let maxScreenshotPNGBytes = 5 * 1024 * 1024
    static let toolbarHeight: CGFloat = 32

    let surfaceID: String
    private(set) var logicalURLString: String
    private(set) var currentTitle: String
    private(set) var host: HostId
    var pairedPane: PaneKey? {
        didSet { updatePairButton() }
    }

    private(set) var activeForward: ForwardInfo?
    private(set) var activeLogicalHost: String?
    private(set) var isAddressBarHidden: Bool
    private(set) var isPickingElement = false
    private(set) var isLoading = false
    private(set) var canGoBack = false
    private(set) var canGoForward = false
    private(set) var tunnelErrorMessage: String?
    private(set) var isClosed = false
    var autoloadOnViewLoad = false
    private(set) var hasInitiatedLoad = false

    private(set) var consoleBuffer = BrowserRingBuffer<BrowserConsoleEntry>(capacity: 500)
    private(set) var networkBuffer = BrowserRingBuffer<BrowserNetworkEntry>(capacity: 500)

    private var resolveGeneration: UInt64 = 0
    private var ruleCompileGeneration: UInt64 = 0
    private var installedRuleList: WKContentRuleList?
    private var installedRulePort: Int?
    private var installedRuleHostIsRemote = false
    private var activeWaitCancelTokens: [UUID: () -> Void] = [:]
    var activeWaitCancelCountForTesting: Int { activeWaitCancelTokens.count }
    // KVO token invalidated in `teardown()` and `deinit`.
    private nonisolated(unsafe) var titleObservation: NSKeyValueObservation?

    // Callbacks consumed by BrowserManager & M4 TabContentView
    var onTitleChanged: ((String) -> Void)?
    var onURLChanged: ((String) -> Void)?
    var onAddressBarVisibilityChanged: ((Bool) -> Void)?
    var onFocusRequested: (() -> Void)?
    var onPickedElement: ((BrowserPickPayload, NSView, NSRect) -> Void)?
    var onStateChanged: (() -> Void)?

    // UI elements
    private(set) var webView: WKWebView!
    private let toolbarView = NSView()
    private let toolbarSeparator = NSView()
    private var toolbarHeightConstraint: NSLayoutConstraint?
    private var toolbarSeparatorHeightConstraint: NSLayoutConstraint?
    private let backButton = NSButton()
    private let forwardButton = NSButton()
    private let reloadButton = NSButton()
    private let urlFieldContainer = NSView()
    private let securityIcon = NSImageView()
    private let addressField = BrowserAddressField()
    private let tunnelBadgeButton = NSButton()
    private let consoleButton = NSButton()
    private let consoleBadge = NSTextField(labelWithString: "")
    private let pickButton = NSButton()
    private let pairButton = NSButton()
    private let tunnelBanner = NSView()
    private let tunnelBannerLabel = NSTextField(labelWithString: "")
    private let tunnelRetryButton = NSButton()
    private let tunnelDismissButton = NSButton()
    private weak var telemetryPopover: NSPopover?
    private var telemetryPopoverController: BrowserTelemetryPopoverController?

    init(spec: BrowserSurfaceSpec) {
        self.surfaceID = spec.id
        self.logicalURLString = BrowserURLPolicy.validateWebURLString(spec.url) ?? "http://localhost"
        self.currentTitle = spec.title ?? ""
        self.host = spec.effectiveHost
        self.pairedPane = spec.pairedPaneKey
        self.isAddressBarHidden = spec.hideAddressBar
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func loadView() {
        let root = NSView(frame: NSRect(x: 0, y: 0, width: 800, height: 600))
        root.wantsLayer = true
        self.view = root

        setupWebView()
        setupToolbar()
        setupTunnelBanner()
        layoutSubviewsHierarchy()
        syncAddressBarVisibility()
        applyTheme()
        updateToolbarState()
        if autoloadOnViewLoad {
            loadInitialURLIfNeeded()
        }
    }

    func loadInitialURLIfNeeded() {
        guard !isClosed, !hasInitiatedLoad else { return }
        if isViewLoaded, webView.url != nil {
            hasInitiatedLoad = true
            return
        }
        load(logicalURL: logicalURLString, host: host)
    }

    private func setupWebView() {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        config.preferences.javaScriptCanOpenWindowsAutomatically = false
        config.defaultWebpagePreferences.allowsContentJavaScript = true

        let ucc = WKUserContentController()
        let proxy = WeakScriptMessageHandler(target: self)
        ucc.add(proxy, contentWorld: .page, name: "thurmConsole")
        ucc.add(proxy, contentWorld: .page, name: "thurmNetwork")
        ucc.add(proxy, contentWorld: Self.inspectorWorld, name: "thurmPicker")
        ucc.addUserScript(WKUserScript(
            source: BrowserScriptLibrary.consoleAndNetworkCaptureJS,
            injectionTime: .atDocumentStart,
            forMainFrameOnly: true,
            in: .page
        ))
        config.userContentController = ucc

        let wv = WKWebView(frame: .zero, configuration: config)
        wv.allowsLinkPreview = false
        wv.allowsBackForwardNavigationGestures = true
        wv.navigationDelegate = self
        wv.uiDelegate = self
        wv.translatesAutoresizingMaskIntoConstraints = false
        self.webView = wv
        let syncLatestTitle: @MainActor @Sendable () -> Void = { [weak self] in
            guard let self, let currentWebView = self.webView else { return }
            self.syncTitle(currentWebView.title ?? "")
        }
        titleObservation = wv.observe(\.title, options: [.new]) { _, _ in
            if Thread.isMainThread {
                MainActor.assumeIsolated { syncLatestTitle() }
            } else {
                DispatchQueue.main.async {
                    MainActor.assumeIsolated { syncLatestTitle() }
                }
            }
        }
    }

    private func setupToolbar() {
        toolbarView.wantsLayer = true
        toolbarView.translatesAutoresizingMaskIntoConstraints = false
        toolbarSeparator.wantsLayer = true
        toolbarSeparator.translatesAutoresizingMaskIntoConstraints = false

        func configureIconButton(_ btn: NSButton, symbol: String, tooltip: String, action: Selector) {
            btn.bezelStyle = .regularSquare
            btn.isBordered = false
            btn.wantsLayer = true
            btn.layer?.cornerRadius = 5
            btn.image = NSImage(systemSymbolName: symbol, accessibilityDescription: tooltip)
            btn.symbolConfiguration = .init(pointSize: 12, weight: .medium)
            btn.toolTip = tooltip
            btn.target = self
            btn.action = action
            btn.translatesAutoresizingMaskIntoConstraints = false
            btn.widthAnchor.constraint(equalToConstant: 24).isActive = true
            btn.heightAnchor.constraint(equalToConstant: 24).isActive = true
        }

        configureIconButton(backButton, symbol: "chevron.left", tooltip: "Back", action: #selector(goBackAction))
        configureIconButton(forwardButton, symbol: "chevron.right", tooltip: "Forward", action: #selector(goForwardAction))
        configureIconButton(reloadButton, symbol: "arrow.clockwise", tooltip: "Reload", action: #selector(reloadOrStopAction))

        urlFieldContainer.wantsLayer = true
        urlFieldContainer.layer?.cornerRadius = 6
        urlFieldContainer.layer?.borderWidth = ChromeStroke.width
        urlFieldContainer.translatesAutoresizingMaskIntoConstraints = false

        securityIcon.imageScaling = .scaleProportionallyDown
        securityIcon.translatesAutoresizingMaskIntoConstraints = false
        securityIcon.widthAnchor.constraint(equalToConstant: 13).isActive = true
        securityIcon.heightAnchor.constraint(equalToConstant: 13).isActive = true

        addressField.isBordered = false
        addressField.drawsBackground = false
        addressField.focusRingType = .none
        addressField.font = .monospacedSystemFont(ofSize: 11.5, weight: .regular)
        addressField.usesSingleLineMode = true
        addressField.lineBreakMode = .byTruncatingTail
        addressField.delegate = self
        addressField.onFocusWillBegin = { [weak self] in
            guard let self else { return }
            self.addressField.lineBreakMode = .byTruncatingHead
            self.addressField.stringValue = self.logicalURLString
        }
        addressField.onFocusDidEnd = { [weak self] in
            self?.syncAddressFieldDisplay()
        }
        syncAddressFieldDisplay()
        addressField.translatesAutoresizingMaskIntoConstraints = false
        addressField.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        tunnelBadgeButton.bezelStyle = .regularSquare
        tunnelBadgeButton.isBordered = false
        tunnelBadgeButton.wantsLayer = true
        tunnelBadgeButton.layer?.cornerRadius = 4
        tunnelBadgeButton.font = .monospacedSystemFont(ofSize: 10, weight: .semibold)
        tunnelBadgeButton.target = self
        tunnelBadgeButton.action = #selector(tunnelBadgeClicked)
        tunnelBadgeButton.isHidden = true
        tunnelBadgeButton.translatesAutoresizingMaskIntoConstraints = false
        tunnelBadgeButton.setContentHuggingPriority(.required, for: .horizontal)
        tunnelBadgeButton.setContentCompressionResistancePriority(.required, for: .horizontal)

        urlFieldContainer.addSubview(securityIcon)
        urlFieldContainer.addSubview(addressField)
        urlFieldContainer.addSubview(tunnelBadgeButton)

        configureIconButton(consoleButton, symbol: "terminal", tooltip: "Console & Network", action: #selector(toggleConsolePopover))

        consoleBadge.font = .monospacedDigitSystemFont(ofSize: 9.5, weight: .bold)
        consoleBadge.alignment = .center
        consoleBadge.wantsLayer = true
        consoleBadge.layer?.cornerRadius = 6
        consoleBadge.isHidden = true
        consoleBadge.translatesAutoresizingMaskIntoConstraints = false

        configureIconButton(pickButton, symbol: "viewfinder", tooltip: "Pick Element -> Send to Agent", action: #selector(togglePickElementAction))

        pairButton.bezelStyle = .regularSquare
        pairButton.isBordered = false
        pairButton.wantsLayer = true
        pairButton.layer?.cornerRadius = 5
        pairButton.font = .systemFont(ofSize: 11, weight: .medium)
        pairButton.imagePosition = .imageLeading
        pairButton.image = NSImage(systemSymbolName: "cpu", accessibilityDescription: "Paired Agent Pane")
        pairButton.symbolConfiguration = .init(pointSize: 11, weight: .medium)
        pairButton.target = self
        pairButton.action = #selector(selectPairedPaneAction)
        pairButton.translatesAutoresizingMaskIntoConstraints = false
        pairButton.setContentHuggingPriority(.required, for: .horizontal)
        pairButton.setContentCompressionResistancePriority(.defaultHigh, for: .horizontal)

        for sub in [backButton, forwardButton, reloadButton, urlFieldContainer, consoleButton, pickButton, pairButton] as [NSView] {
            toolbarView.addSubview(sub)
        }
        consoleButton.addSubview(consoleBadge)
    }

    private func setupTunnelBanner() {
        tunnelBanner.wantsLayer = true
        tunnelBanner.isHidden = true
        tunnelBanner.translatesAutoresizingMaskIntoConstraints = false

        tunnelBannerLabel.font = .systemFont(ofSize: 11.5, weight: .medium)
        tunnelBannerLabel.lineBreakMode = .byTruncatingTail
        tunnelBannerLabel.translatesAutoresizingMaskIntoConstraints = false
        tunnelBannerLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        tunnelRetryButton.title = "Retry"
        tunnelRetryButton.bezelStyle = .rounded
        tunnelRetryButton.controlSize = .small
        tunnelRetryButton.target = self
        tunnelRetryButton.action = #selector(retryTunnelAction)
        tunnelRetryButton.translatesAutoresizingMaskIntoConstraints = false

        tunnelDismissButton.image = NSImage(systemSymbolName: "xmark", accessibilityDescription: "Dismiss")
        tunnelDismissButton.isBordered = false
        tunnelDismissButton.target = self
        tunnelDismissButton.action = #selector(dismissTunnelBannerAction)
        tunnelDismissButton.translatesAutoresizingMaskIntoConstraints = false

        tunnelBanner.addSubview(tunnelBannerLabel)
        tunnelBanner.addSubview(tunnelRetryButton)
        tunnelBanner.addSubview(tunnelDismissButton)
    }

    private func layoutSubviewsHierarchy() {
        view.addSubview(toolbarView)
        view.addSubview(toolbarSeparator)
        view.addSubview(webView)
        view.addSubview(tunnelBanner)

        let toolbarHeight = toolbarView.heightAnchor.constraint(
            equalToConstant: isAddressBarHidden ? 0 : Self.toolbarHeight
        )
        let separatorHeight = toolbarSeparator.heightAnchor.constraint(
            equalToConstant: isAddressBarHidden ? 0 : 1
        )
        toolbarHeightConstraint = toolbarHeight
        toolbarSeparatorHeightConstraint = separatorHeight

        NSLayoutConstraint.activate([
            toolbarView.topAnchor.constraint(equalTo: view.topAnchor),
            toolbarView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            toolbarView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            toolbarHeight,

            toolbarSeparator.topAnchor.constraint(equalTo: toolbarView.bottomAnchor),
            toolbarSeparator.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            toolbarSeparator.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            separatorHeight,

            webView.topAnchor.constraint(equalTo: toolbarSeparator.bottomAnchor),
            webView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            webView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            webView.bottomAnchor.constraint(equalTo: view.bottomAnchor),

            tunnelBanner.topAnchor.constraint(equalTo: toolbarSeparator.bottomAnchor),
            tunnelBanner.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            tunnelBanner.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            tunnelBanner.heightAnchor.constraint(equalToConstant: 30),

            tunnelBannerLabel.leadingAnchor.constraint(equalTo: tunnelBanner.leadingAnchor, constant: 10),
            tunnelBannerLabel.centerYAnchor.constraint(equalTo: tunnelBanner.centerYAnchor),
            tunnelRetryButton.leadingAnchor.constraint(greaterThanOrEqualTo: tunnelBannerLabel.trailingAnchor, constant: 8),
            tunnelRetryButton.centerYAnchor.constraint(equalTo: tunnelBanner.centerYAnchor),
            tunnelDismissButton.leadingAnchor.constraint(equalTo: tunnelRetryButton.trailingAnchor, constant: 6),
            tunnelDismissButton.trailingAnchor.constraint(equalTo: tunnelBanner.trailingAnchor, constant: -8),
            tunnelDismissButton.centerYAnchor.constraint(equalTo: tunnelBanner.centerYAnchor),

            backButton.leadingAnchor.constraint(equalTo: toolbarView.leadingAnchor, constant: 6),
            backButton.centerYAnchor.constraint(equalTo: toolbarView.centerYAnchor),
            forwardButton.leadingAnchor.constraint(equalTo: backButton.trailingAnchor, constant: 2),
            forwardButton.centerYAnchor.constraint(equalTo: toolbarView.centerYAnchor),
            reloadButton.leadingAnchor.constraint(equalTo: forwardButton.trailingAnchor, constant: 2),
            reloadButton.centerYAnchor.constraint(equalTo: toolbarView.centerYAnchor),

            urlFieldContainer.leadingAnchor.constraint(equalTo: reloadButton.trailingAnchor, constant: 6),
            urlFieldContainer.centerYAnchor.constraint(equalTo: toolbarView.centerYAnchor),
            urlFieldContainer.heightAnchor.constraint(equalToConstant: 24),

            securityIcon.leadingAnchor.constraint(equalTo: urlFieldContainer.leadingAnchor, constant: 7),
            securityIcon.centerYAnchor.constraint(equalTo: urlFieldContainer.centerYAnchor),

            addressField.leadingAnchor.constraint(equalTo: securityIcon.trailingAnchor, constant: 5),
            addressField.centerYAnchor.constraint(equalTo: urlFieldContainer.centerYAnchor),

            tunnelBadgeButton.leadingAnchor.constraint(equalTo: addressField.trailingAnchor, constant: 4),
            tunnelBadgeButton.trailingAnchor.constraint(equalTo: urlFieldContainer.trailingAnchor, constant: -4),
            tunnelBadgeButton.centerYAnchor.constraint(equalTo: urlFieldContainer.centerYAnchor),
            tunnelBadgeButton.heightAnchor.constraint(equalToConstant: 18),

            consoleButton.leadingAnchor.constraint(equalTo: urlFieldContainer.trailingAnchor, constant: 6),
            consoleButton.centerYAnchor.constraint(equalTo: toolbarView.centerYAnchor),

            consoleBadge.topAnchor.constraint(equalTo: consoleButton.topAnchor, constant: 1),
            consoleBadge.trailingAnchor.constraint(equalTo: consoleButton.trailingAnchor, constant: -1),
            consoleBadge.widthAnchor.constraint(greaterThanOrEqualToConstant: 12),
            consoleBadge.heightAnchor.constraint(equalToConstant: 12),

            pickButton.leadingAnchor.constraint(equalTo: consoleButton.trailingAnchor, constant: 4),
            pickButton.centerYAnchor.constraint(equalTo: toolbarView.centerYAnchor),

            pairButton.leadingAnchor.constraint(equalTo: pickButton.trailingAnchor, constant: 4),
            pairButton.trailingAnchor.constraint(equalTo: toolbarView.trailingAnchor, constant: -6),
            pairButton.centerYAnchor.constraint(equalTo: toolbarView.centerYAnchor),
            pairButton.heightAnchor.constraint(equalToConstant: 24),
        ])
    }

    func applyTheme() {
        guard isViewLoaded else { return }
        let chrome = SessionManager.shared.config.chrome
        view.layer?.backgroundColor = chrome.canvas.cgColor
        toolbarView.layer?.backgroundColor = chrome.surface.cgColor
        toolbarSeparator.layer?.backgroundColor = chrome.divider.cgColor
        urlFieldContainer.layer?.backgroundColor = chrome.surfaceRaised.cgColor
        urlFieldContainer.layer?.borderColor = chrome.stroke.cgColor
        addressField.textColor = chrome.contentPrimary

        for btn in [backButton, forwardButton, reloadButton, consoleButton] {
            btn.contentTintColor = chrome.contentSecondary
        }
        pickButton.contentTintColor = isPickingElement ? .white : chrome.contentSecondary
        pickButton.layer?.backgroundColor = isPickingElement ? chrome.accent.cgColor : NSColor.clear.cgColor

        pairButton.contentTintColor = pairedPane != nil ? chrome.contentPrimary : chrome.contentSecondary
        pairButton.layer?.backgroundColor = chrome.control.cgColor

        consoleBadge.backgroundColor = chrome.danger
        consoleBadge.textColor = .white

        tunnelBanner.layer?.backgroundColor = chrome.warning.withAlphaComponent(0.18).cgColor
        tunnelBannerLabel.textColor = chrome.contentPrimary
        updateSecurityAndTunnelBadge()
    }

    private func updateToolbarState() {
        guard isViewLoaded else { return }
        backButton.isEnabled = canGoBack
        forwardButton.isEnabled = canGoForward
        reloadButton.image = NSImage(
            systemSymbolName: isLoading ? "xmark" : "arrow.clockwise",
            accessibilityDescription: isLoading ? "Stop" : "Reload"
        )
        reloadButton.toolTip = isLoading ? "Stop" : "Reload"

        let errorCount = consoleBuffer.snapshot().filter { $0.level == "error" }.count
            + networkBuffer.snapshot().filter { $0.error != nil || $0.status >= 400 }.count
        if errorCount > 0 {
            consoleBadge.stringValue = errorCount > 99 ? "99+" : "\(errorCount)"
            consoleBadge.isHidden = false
        } else {
            consoleBadge.isHidden = true
        }

        if let err = tunnelErrorMessage {
            tunnelBannerLabel.stringValue = "Remote tunnel unavailable: \(err)"
            tunnelBanner.isHidden = false
        } else {
            tunnelBanner.isHidden = true
        }

        updateSecurityAndTunnelBadge()
        updatePairButton()
    }

    private func updateSecurityAndTunnelBadge() {
        guard isViewLoaded else { return }
        let chrome = SessionManager.shared.config.chrome
        let parsed = BrowserURLPolicy.parseAuthority(from: logicalURLString)
        let isHTTPS = parsed?.scheme == "https"
        securityIcon.image = NSImage(
            systemSymbolName: isHTTPS ? "lock.fill" : "globe",
            accessibilityDescription: isHTTPS ? "HTTPS" : "HTTP"
        )
        securityIcon.contentTintColor = isHTTPS ? chrome.success : chrome.contentTertiary

        if host != localHost, let parsed, BrowserURLPolicy.isLoopbackHost(parsed.host) {
            tunnelBadgeButton.isHidden = false
            if let fwd = activeForward {
                tunnelBadgeButton.title = " \(host):\(fwd.remotePort) → :\(fwd.localPort) "
                tunnelBadgeButton.contentTintColor = chrome.accent
                tunnelBadgeButton.layer?.backgroundColor = chrome.accentContainer.cgColor
                tunnelBadgeButton.toolTip = "Tunneled via \(host) (click to reconnect)"
            } else if tunnelErrorMessage != nil {
                tunnelBadgeButton.title = " \(host):\(parsed.port) offline "
                tunnelBadgeButton.contentTintColor = chrome.danger
                tunnelBadgeButton.layer?.backgroundColor = chrome.danger.withAlphaComponent(0.18).cgColor
                tunnelBadgeButton.toolTip = tunnelErrorMessage
            } else {
                tunnelBadgeButton.title = " \(host):\(parsed.port)… "
                tunnelBadgeButton.contentTintColor = chrome.contentSecondary
                tunnelBadgeButton.layer?.backgroundColor = chrome.control.cgColor
                tunnelBadgeButton.toolTip = "Connecting tunnel to \(host)…"
            }
        } else {
            tunnelBadgeButton.isHidden = true
        }
    }

    var addressFieldDisplayStringForTesting: String { addressField.stringValue }
    var addressFieldLineBreakModeForTesting: NSLineBreakMode { addressField.lineBreakMode }
    var isAddressFieldEditorFirstResponderForTesting: Bool {
        guard isViewLoaded, let editor = addressField.currentEditor() else { return false }
        return view.window?.firstResponder === editor
    }
    var addressFieldSelectedRangeForTesting: NSRange? {
        guard isViewLoaded, let editor = addressField.currentEditor() else { return nil }
        return editor.selectedRange
    }
    var isToolbarHiddenForTesting: Bool { toolbarView.isHidden }
    var toolbarHeightForTesting: CGFloat { toolbarView.frame.height }
    var webViewFrameForTesting: NSRect { webView.frame }
    var isConsolePopoverShownForTesting: Bool { telemetryPopover?.isShown == true }

    func setAddressBarHidden(_ hidden: Bool, notify: Bool = true) {
        guard !isClosed, isAddressBarHidden != hidden else { return }
        isAddressBarHidden = hidden
        syncAddressBarVisibility()
        if notify {
            onAddressBarVisibilityChanged?(hidden)
        }
    }

    private func syncAddressBarVisibility() {
        guard isViewLoaded else { return }
        toolbarView.isHidden = isAddressBarHidden
        toolbarSeparator.isHidden = isAddressBarHidden
        toolbarHeightConstraint?.constant = isAddressBarHidden ? 0 : Self.toolbarHeight
        toolbarSeparatorHeightConstraint?.constant = isAddressBarHidden ? 0 : 1
        if isAddressBarHidden {
            telemetryPopover?.close()
            if isEditingAddressBar {
                view.window?.makeFirstResponder(webView)
                syncAddressFieldDisplay()
            }
        }
        view.needsLayout = true
    }

    nonisolated static func displayURLSummary(for rawURL: String) -> String {
        let trimmed = rawURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let lower = trimmed.lowercased()
        let stripped: String
        if lower.hasPrefix("https://") {
            stripped = String(trimmed.dropFirst("https://".count))
        } else if lower.hasPrefix("http://") {
            stripped = String(trimmed.dropFirst("http://".count))
        } else {
            stripped = trimmed
        }
        if stripped.hasSuffix("/") {
            let withoutSlash = String(stripped.dropLast())
            if !withoutSlash.contains("/") && !withoutSlash.contains("?") && !withoutSlash.contains("#") {
                return withoutSlash
            }
        }
        return stripped
    }

    private var isEditingAddressBar: Bool {
        guard isViewLoaded else { return false }
        if let editor = addressField.currentEditor(), view.window?.firstResponder === editor {
            return true
        }
        return view.window?.firstResponder === addressField
    }

    private func syncAddressFieldDisplay() {
        guard isViewLoaded else { return }
        addressField.toolTip = logicalURLString
        guard !isEditingAddressBar else { return }
        addressField.lineBreakMode = .byTruncatingTail
        addressField.stringValue = Self.displayURLSummary(for: logicalURLString)
    }

    private func updatePairButton() {
        guard isViewLoaded else { return }
        if let pairedPane {
            let info = SessionManager.shared.panes[pairedPane]
            let label = info?.agent?.name ?? (pairedPane.isRemote ? "\(pairedPane.host)#\(pairedPane.id)" : "#\(pairedPane.id)")
            pairButton.title = " \(label) "
            pairButton.toolTip = "Paired pane: \(pairedPane.description)"
        } else {
            pairButton.title = " Pair "
            pairButton.toolTip = "Select paired agent/terminal pane"
        }
    }

    // MARK: - Loading & Remote Port-Forward Tunneling

    func load(logicalURL rawURL: String, host targetHost: HostId? = nil) {
        guard !isClosed else { return }
        hasInitiatedLoad = true
        guard let validURL = BrowserURLPolicy.validateWebURL(rawURL),
              let parsed = BrowserURLPolicy.parseAuthority(from: validURL.absoluteString) else {
            tlog("browser \(surfaceID): rejected invalid URL")
            return
        }

        let effectiveHost = targetHost ?? self.host
        self.host = effectiveHost
        self.logicalURLString = validURL.absoluteString
        self.tunnelErrorMessage = nil
        if isViewLoaded {
            syncAddressFieldDisplay()
            updateToolbarState()
        }
        onURLChanged?(validURL.absoluteString)

        let isRemoteLoopback = effectiveHost != localHost && BrowserURLPolicy.isLoopbackHost(parsed.host)
        if !isRemoteLoopback {
            resolveGeneration &+= 1
            releaseActiveForward()
            let needsRemoteRule = effectiveHost != localHost
            ensureWebViewReady()
            prepareContentRules(remote: needsRemoteRule, activeLocalPort: nil) { [weak self] in
                guard let self, !self.isClosed else { return }
                self.webView.load(URLRequest(url: validURL))
            }
            return
        }

        // Remote loopback URL: reuse existing lease if same host & remotePort & still live.
        if let fwd = activeForward,
           fwd.host == effectiveHost,
           fwd.remotePort == parsed.port,
           Remotes.shared.forwards.contains(where: { $0.id == fwd.id && $0.localPort == fwd.localPort }),
           let forwardedURL = BrowserForwardLease.logicalToForwardedURL(validURL, localPort: fwd.localPort) {
            activeLogicalHost = parsed.host
            BrowserManager.shared.acquireForwardLease(
                surfaceID: surfaceID,
                forward: fwd,
                createdByBrowser: false,
                logicalHost: parsed.host
            )
            ensureWebViewReady()
            prepareContentRules(remote: true, activeLocalPort: fwd.localPort) { [weak self] in
                guard let self, !self.isClosed else { return }
                self.webView.load(URLRequest(url: forwardedURL))
            }
            return
        }

        // Need to open a forward off the main thread before loading WKWebView.
        releaseActiveForward()
        resolveGeneration &+= 1
        let gen = resolveGeneration
        let logicalHost = parsed.host

        Extensions.shared.userOpensForward(effectiveHost)
        let closes = Extensions.shared.forwardCloses
        let callJSON = JSON.encode(["op": "forward_open", "host": effectiveHost, "url": validURL.absoluteString])

        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            closes.wait(effectiveHost)
            let responseJSON = Core.shared.remoteCallRaw(callJSON)
            let forwardCheckRaw: String? = (responseJSON.flatMap(JSON.decode) as? [String: Any])
                .flatMap(ForwardInfo.init(json:))
                .flatMap { fwd in
                    Core.shared.remoteCallRaw(JSON.encode(["op": "forward_get", "id": NSNumber(value: fwd.id)]))
                }
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    let v = responseJSON.flatMap(JSON.decode) as? [String: Any]
                    let forwardCheckJSON = forwardCheckRaw.flatMap(JSON.decode)
                    Extensions.shared.userOpenedForward(effectiveHost, result: v)
                    let closeIfAbandonedNewForward: () -> Void = {
                        if jsonBool(v?["new"]) == true,
                           let fwd = ForwardInfo(json: v),
                           BrowserManager.shared.forwardLease.record(for: fwd.id) == nil {
                            BrowserManager.shared.closeForward(fwd.id)
                        }
                    }
                    guard let self, !self.isClosed, self.resolveGeneration == gen else {
                        closeIfAbandonedNewForward()
                        return
                    }

                    if let err = jsonString(v?["error"]) {
                        closeIfAbandonedNewForward()
                        self.tunnelErrorMessage = err
                        self.updateToolbarState()
                        return
                    }
                    guard let fwd = ForwardInfo(json: v),
                          let link = ForwardInfo.requestedLink(fwd, answer: forwardCheckJSON),
                          BrowserURLPolicy.validateWebURL(link) != nil,
                          let targetURL = BrowserForwardLease.logicalToForwardedURL(validURL, localPort: fwd.localPort)
                            ?? BrowserURLPolicy.validateWebURL(link) else {
                        closeIfAbandonedNewForward()
                        self.tunnelErrorMessage = "the forward closed before it could be used"
                        self.updateToolbarState()
                        return
                    }

                    let createdByBrowser = jsonBool(v?["new"]) == true
                    self.activeForward = fwd
                    self.activeLogicalHost = logicalHost
                    self.tunnelErrorMessage = nil
                    BrowserManager.shared.acquireForwardLease(
                        surfaceID: self.surfaceID,
                        forward: fwd,
                        createdByBrowser: createdByBrowser,
                        logicalHost: logicalHost
                    )
                    self.updateToolbarState()
                    self.ensureWebViewReady()
                    self.prepareContentRules(remote: true, activeLocalPort: fwd.localPort) { [weak self] in
                        guard let self, !self.isClosed, self.resolveGeneration == gen else { return }
                        self.webView.load(URLRequest(url: targetURL))
                    }
                }
            }
        }
    }

    func reload(hard: Bool = false) {
        guard !isClosed else { return }
        ensureWebViewReady()
        if tunnelErrorMessage != nil {
            load(logicalURL: logicalURLString, host: host)
            return
        }
        if hard {
            webView.reloadFromOrigin()
        } else {
            webView.reload()
        }
    }

    func noteForwardClosed() {
        guard !isClosed else { return }
        if activeForward != nil {
            activeForward = nil
            tunnelErrorMessage = "tunnel disconnected"
            updateToolbarState()
        }
    }

    func reconnectTunnelIfNeeded() {
        guard !isClosed, host != localHost,
              let parsed = BrowserURLPolicy.parseAuthority(from: logicalURLString),
              BrowserURLPolicy.isLoopbackHost(parsed.host) else {
            return
        }
        if activeForward == nil || tunnelErrorMessage != nil {
            load(logicalURL: logicalURLString, host: host)
        }
    }

    private func releaseActiveForward() {
        if activeForward != nil {
            activeForward = nil
            activeLogicalHost = nil
            BrowserManager.shared.releaseForwardLease(surfaceID: surfaceID)
        }
    }

    private func ensureWebViewReady() {
        _ = self.view
    }

    private func prepareContentRules(remote: Bool, activeLocalPort: Int?, completion: @escaping @MainActor @Sendable () -> Void) {
        ensureWebViewReady()
        let ucc = webView.configuration.userContentController
        if !remote {
            if installedRuleHostIsRemote || installedRuleList != nil {
                ucc.removeAllContentRuleLists()
                installedRuleList = nil
                installedRulePort = nil
                installedRuleHostIsRemote = false
            }
            completion()
            return
        }

        if installedRuleHostIsRemote && installedRuleList != nil && installedRulePort == activeLocalPort {
            completion()
            return
        }

        ruleCompileGeneration &+= 1
        let gen = ruleCompileGeneration
        let json = BrowserURLPolicy.remoteContentRuleListJSON(activeLocalPort: activeLocalPort)
        let ruleID = "thurm-remote-\(activeLocalPort.map(String.init) ?? "none")"

        WKContentRuleListStore.default().compileContentRuleList(
            forIdentifier: ruleID,
            encodedContentRuleList: json
        ) { [weak self] ruleList, error in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard let self, !self.isClosed, self.ruleCompileGeneration == gen else { return }
                    let ucc = self.webView.configuration.userContentController
                    ucc.removeAllContentRuleLists()
                    if let ruleList {
                        ucc.add(ruleList)
                        self.installedRuleList = ruleList
                        self.installedRulePort = activeLocalPort
                        self.installedRuleHostIsRemote = true
                    } else if let error {
                        tlog("browser \(self.surfaceID): content rule list compile failed: \(error.localizedDescription)")
                    }
                    completion()
                }
            }
        }
    }

    // MARK: - Explicit @MainActor Teardown (StrictConcurrency-safe)

    func teardown() {
        guard !isClosed else { return }
        isClosed = true
        resolveGeneration &+= 1
        ruleCompileGeneration &+= 1

        let cancelCallbacks = Array(activeWaitCancelTokens.values)
        activeWaitCancelTokens.removeAll()
        for cancel in cancelCallbacks {
            cancel()
        }

        telemetryPopover?.close()
        telemetryPopover = nil
        telemetryPopoverController = nil
        titleObservation?.invalidate()
        titleObservation = nil

        if isViewLoaded, let wv = webView {
            wv.stopLoading()
            wv.navigationDelegate = nil
            wv.uiDelegate = nil
            let ucc = wv.configuration.userContentController
            ucc.removeScriptMessageHandler(forName: "thurmConsole", contentWorld: .page)
            ucc.removeScriptMessageHandler(forName: "thurmNetwork", contentWorld: .page)
            ucc.removeScriptMessageHandler(forName: "thurmPicker", contentWorld: Self.inspectorWorld)
            ucc.removeAllUserScripts()
            ucc.removeAllContentRuleLists()
        }
        releaseActiveForward()
    }

    deinit {
        titleObservation?.invalidate()
    }

    // MARK: - Toolbar Actions & NSTextFieldDelegate

    @objc private func goBackAction() {
        onFocusRequested?()
        webView?.goBack()
    }

    @objc private func goForwardAction() {
        onFocusRequested?()
        webView?.goForward()
    }

    @objc private func reloadOrStopAction() {
        onFocusRequested?()
        if isLoading {
            webView?.stopLoading()
        } else {
            reload(hard: false)
        }
    }

    @objc private func tunnelBadgeClicked() {
        onFocusRequested?()
        load(logicalURL: logicalURLString, host: host)
    }

    @objc private func retryTunnelAction() {
        onFocusRequested?()
        load(logicalURL: logicalURLString, host: host)
    }

    @objc private func dismissTunnelBannerAction() {
        tunnelErrorMessage = nil
        updateToolbarState()
    }

    @objc func toggleConsolePopover() {
        onFocusRequested?()
        if let pop = telemetryPopover, pop.isShown {
            pop.close()
            return
        }
        let vc = BrowserTelemetryPopoverController(
            consoleEntries: { [weak self] in self?.consoleBuffer.snapshot() ?? [] },
            networkEntries: { [weak self] in self?.networkBuffer.snapshot() ?? [] },
            onClearConsole: { [weak self] in
                self?.consoleBuffer.clear()
                self?.updateToolbarState()
            },
            onClearNetwork: { [weak self] in
                self?.networkBuffer.clear()
                self?.updateToolbarState()
            }
        )
        let pop = NSPopover()
        pop.behavior = .transient
        pop.contentViewController = vc
        pop.contentSize = NSSize(width: 520, height: 340)
        telemetryPopoverController = vc
        telemetryPopover = pop
        if isAddressBarHidden {
            let anchor = NSRect(
                x: max(0, view.bounds.width - 32),
                y: max(0, view.bounds.height - 8),
                width: 24,
                height: 8
            )
            pop.show(relativeTo: anchor, of: view, preferredEdge: .minY)
        } else {
            pop.show(relativeTo: consoleButton.bounds, of: consoleButton, preferredEdge: .maxY)
        }
    }

    @objc private func togglePickElementAction() {
        onFocusRequested?()
        setPickElementMode(!isPickingElement)
    }

    func setPickElementMode(_ enabled: Bool) {
        guard !isClosed else { return }
        ensureWebViewReady()
        isPickingElement = enabled
        applyTheme()
        if enabled {
            webView.callAsyncJavaScript(
                BrowserScriptLibrary.pickerRuntimeJS,
                arguments: [:],
                in: nil,
                in: Self.inspectorWorld
            ) { [weak self] result in
                MainActor.assumeIsolated {
                    if case .failure(let err) = result {
                        tlog("browser \(self?.surfaceID ?? ""): picker failed: \(err.localizedDescription)")
                        self?.isPickingElement = false
                        self?.applyTheme()
                    }
                }
            }
        } else {
            webView.callAsyncJavaScript(
                BrowserScriptLibrary.cleanupPickerJS,
                arguments: [:],
                in: nil,
                in: Self.inspectorWorld
            ) { _ in }
        }
    }

    func focusAddressBar() {
        guard !isClosed else { return }
        _ = self.view
        if isAddressBarHidden {
            setAddressBarHidden(false)
        }
        addressField.lineBreakMode = .byTruncatingHead
        addressField.stringValue = logicalURLString
        if view.window?.makeFirstResponder(addressField) == true {
            addressField.currentEditor()?.selectAll(nil)
        } else {
            addressField.selectText(nil)
        }
    }

    @objc private func selectPairedPaneAction() {
        onFocusRequested?()
        let panes = BrowserManager.shared.availablePairingCandidates(preferredHost: host)
        let menu = NSMenu(title: "Paired Pane")
        if panes.isEmpty {
            let empty = NSMenuItem(title: "No open panes", action: nil, keyEquivalent: "")
            empty.isEnabled = false
            menu.addItem(empty)
        } else {
            for candidate in panes {
                let prefix = candidate.isAgent ? "Agent" : "Pane"
                let title = "\(prefix) \(candidate.key.description) — \(candidate.title)"
                let item = NSMenuItem(title: title, action: #selector(pickPairedPaneMenuItem(_:)), keyEquivalent: "")
                item.target = self
                item.representedObject = candidate.key
                item.state = (candidate.key == pairedPane) ? .on : .off
                menu.addItem(item)
            }
        }
        menu.popUp(positioning: nil, at: NSPoint(x: 0, y: pairButton.bounds.height + 2), in: pairButton)
    }

    @objc private func pickPairedPaneMenuItem(_ sender: NSMenuItem) {
        guard let key = sender.representedObject as? PaneKey else { return }
        pairedPane = key
        BrowserManager.shared.updateSpec(id: surfaceID) { spec in
            spec.pane = key.id
        }
        onStateChanged?()
    }

    func control(_ control: NSControl, textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
        if commandSelector == #selector(NSResponder.insertNewline(_:)) {
            submitAddressBar()
            return true
        }
        if commandSelector == #selector(NSResponder.cancelOperation(_:)) {
            view.window?.makeFirstResponder(webView)
            syncAddressFieldDisplay()
            return true
        }
        return false
    }

    private func submitAddressBar() {
        let raw = addressField.stringValue
        guard let url = BrowserURLPolicy.normalizeAddressBarInput(raw) else {
            NSSound.beep()
            addressField.stringValue = logicalURLString
            return
        }
        view.window?.makeFirstResponder(webView)
        load(logicalURL: url.absoluteString, host: host)
    }

    // MARK: - WKNavigationDelegate & WKUIDelegate

    func webView(
        _ webView: WKWebView,
        decidePolicyFor navigationAction: WKNavigationAction,
        decisionHandler: @escaping @MainActor @Sendable (WKNavigationActionPolicy) -> Void
    ) {
        let isMainFrame = navigationAction.targetFrame?.isMainFrame ?? true
        let url = navigationAction.request.url
        let decision = BrowserURLPolicy.navigationDecision(
            url: url,
            isMainFrame: isMainFrame,
            host: host,
            activeLocalPort: activeForward?.localPort
        )
        if decision == .cancel,
           isMainFrame,
           host != localHost,
           let url,
           BrowserURLPolicy.validateWebURL(url.absoluteString) != nil,
           let auth = BrowserURLPolicy.parseAuthorityHostPort(url),
           BrowserURLPolicy.isLoopbackHost(auth.host),
           auth.port != activeForward?.localPort {
            decisionHandler(.cancel)
            let nextURL = url.absoluteString
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    self?.load(logicalURL: nextURL, host: self?.host)
                }
            }
            return
        }
        decisionHandler(decision)
    }

    func webView(
        _ webView: WKWebView,
        decidePolicyFor navigationResponse: WKNavigationResponse,
        decisionHandler: @escaping @MainActor @Sendable (WKNavigationResponsePolicy) -> Void
    ) {
        let decision = BrowserURLPolicy.navigationDecision(
            url: navigationResponse.response.url,
            isMainFrame: navigationResponse.isForMainFrame,
            host: host,
            activeLocalPort: activeForward?.localPort
        )
        decisionHandler(decision == .allow ? .allow : .cancel)
    }

    func webView(_ webView: WKWebView, didStartProvisionalNavigation navigation: WKNavigation!) {
        isLoading = true
        updateToolbarState()
    }

    func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
        syncCommittedURLAndLeases()
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        isLoading = false
        syncCommittedURLAndLeases()
        syncTitle(webView.title ?? "")
        updateToolbarState()
        onStateChanged?()
    }

    private func syncTitle(_ rawTitle: String) {
        guard !isClosed else { return }
        let title = BrowserURLPolicy.sanitizedText(rawTitle, maxScalars: 256)
        guard !title.isEmpty, title != currentTitle else { return }
        currentTitle = title
        onTitleChanged?(title)
        onStateChanged?()
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        isLoading = false
        recordNavigationError(error)
        updateToolbarState()
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        isLoading = false
        recordNavigationError(error)
        updateToolbarState()
    }

    private func recordNavigationError(_ error: Error) {
        let nsErr = error as NSError
        if nsErr.domain == NSURLErrorDomain && nsErr.code == NSURLErrorCancelled {
            return
        }
        consoleBuffer.append(BrowserConsoleEntry(
            level: "error",
            message: "Navigation failed: \(error.localizedDescription)",
            source: logicalURLString,
            timestampMs: UInt64(Date().timeIntervalSince1970 * 1000)
        ))
        telemetryPopoverController?.refresh()
    }

    private func syncCommittedURLAndLeases() {
        canGoBack = webView.canGoBack
        canGoForward = webView.canGoForward
        guard let committed = webView.url,
              BrowserURLPolicy.validateWebURL(committed.absoluteString) != nil else {
            return
        }

        if let fwd = activeForward,
           let mapped = BrowserForwardLease.forwardedToLogicalURL(
               committed,
               logicalHost: activeLogicalHost ?? "localhost",
               remotePort: fwd.remotePort,
               localPort: fwd.localPort
           ) {
            logicalURLString = mapped.absoluteString
        } else {
            if activeForward != nil {
                // Navigated away from the forwarded server (e.g. external https:// link).
                releaseActiveForward()
                prepareContentRules(remote: host != localHost, activeLocalPort: nil) {}
            }
            logicalURLString = committed.absoluteString
        }
        syncAddressFieldDisplay()
        onURLChanged?(logicalURLString)
    }

    func webView(
        _ webView: WKWebView,
        createWebViewWith configuration: WKWebViewConfiguration,
        for navigationAction: WKNavigationAction,
        windowFeatures: WKWindowFeatures
    ) -> WKWebView? {
        if let url = navigationAction.request.url,
           let valid = BrowserURLPolicy.validateWebURL(url.absoluteString) {
            load(logicalURL: valid.absoluteString, host: host)
        }
        return nil
    }

    func webView(
        _ webView: WKWebView,
        runJavaScriptAlertPanelWithMessage message: String,
        initiatedByFrame frame: WKFrameInfo,
        completionHandler: @escaping @MainActor @Sendable () -> Void
    ) {
        completionHandler()
    }

    func webView(
        _ webView: WKWebView,
        runJavaScriptConfirmPanelWithMessage message: String,
        initiatedByFrame frame: WKFrameInfo,
        completionHandler: @escaping @MainActor @Sendable (Bool) -> Void
    ) {
        completionHandler(false)
    }

    func webView(
        _ webView: WKWebView,
        runJavaScriptTextInputPanelWithPrompt prompt: String,
        defaultText: String?,
        initiatedByFrame frame: WKFrameInfo,
        completionHandler: @escaping @MainActor @Sendable (String?) -> Void
    ) {
        completionHandler(nil)
    }

    // MARK: - Script Message Handler (BrowserScriptMessageTarget)

    func handleScriptMessage(name: String, body: Any) {
        guard !isClosed else { return }
        switch name {
        case "thurmConsole":
            if let entry = BrowserConsoleEntry(handlerBody: body) {
                consoleBuffer.append(entry)
                updateToolbarState()
                telemetryPopoverController?.refresh()
            }
        case "thurmNetwork":
            if let entry = BrowserNetworkEntry(handlerBody: body) {
                networkBuffer.append(entry)
                updateToolbarState()
                telemetryPopoverController?.refresh()
            }
        case "thurmPicker":
            handlePickerMessage(body)
        default:
            break
        }
    }

    private func handlePickerMessage(_ body: Any) {
        isPickingElement = false
        applyTheme()
        guard let dict = body as? [String: Any] else { return }
        if (dict["cancelled"] as? Bool) == true {
            return
        }
        let selector = BrowserURLPolicy.sanitizedText(dict["selector"] as? String ?? "", maxScalars: 512)
        let tagName = BrowserURLPolicy.sanitizedText(dict["tagName"] as? String ?? "div", maxScalars: 64)
        guard !selector.isEmpty else { return }

        var attrs: [String: String] = [:]
        if let rawAttrs = dict["attributes"] as? [String: Any] {
            for (k, v) in rawAttrs.prefix(24) {
                if let vs = v as? String {
                    attrs[BrowserURLPolicy.sanitizedText(k, maxScalars: 64)] = BrowserURLPolicy.sanitizedText(vs, maxScalars: 256)
                }
            }
        }
        var styles: [String: String] = [:]
        if let rawStyles = dict["computedStyles"] as? [String: Any] {
            for (k, v) in rawStyles.prefix(24) {
                if let vs = v as? String {
                    styles[BrowserURLPolicy.sanitizedText(k, maxScalars: 64)] = BrowserURLPolicy.sanitizedText(vs, maxScalars: 256)
                }
            }
        }

        let rectDict = dict["boundingRect"] as? [String: Any]
        let rect = CGRect(
            x: (rectDict?["x"] as? NSNumber)?.doubleValue ?? 0,
            y: (rectDict?["y"] as? NSNumber)?.doubleValue ?? 0,
            width: (rectDict?["width"] as? NSNumber)?.doubleValue ?? 0,
            height: (rectDict?["height"] as? NSNumber)?.doubleValue ?? 0
        )

        let textPreview = BrowserURLPolicy.sanitizedText(dict["textPreview"] as? String ?? "", maxScalars: 512)
        let pageURL = BrowserURLPolicy.sanitizedText(dict["pageURL"] as? String ?? logicalURLString, maxScalars: 2048)
        let pageTitle = BrowserURLPolicy.sanitizedText(dict["pageTitle"] as? String ?? currentTitle, maxScalars: 256)
        let recentErrors = Array(consoleBuffer.snapshot().filter { $0.level == "error" }.suffix(10))

        let bounds = webView.bounds
        let paddedRect = rect.insetBy(dx: -8, dy: -8).intersection(bounds)
        let snapRect = (!paddedRect.isNull && paddedRect.width >= 4 && paddedRect.height >= 4) ? paddedRect : bounds

        let snapshotConfig = WKSnapshotConfiguration()
        snapshotConfig.rect = snapRect
        snapshotConfig.afterScreenUpdates = true

        let finishWithPNG: @MainActor @Sendable (Data?) -> Void = { [weak self] png in
            guard let self, !self.isClosed else { return }
            let payload = BrowserPickPayload(
                selector: selector,
                tagName: tagName,
                attributes: attrs,
                textPreview: textPreview,
                boundingRect: rect,
                computedStyles: styles,
                consoleErrors: recentErrors,
                pageURL: pageURL,
                logicalURL: self.logicalURLString,
                host: self.host,
                pageTitle: pageTitle,
                note: "",
                pngData: png
            )
            self.deliverPickedPayload(payload, anchorRect: snapRect)
        }

        webView.takeSnapshot(with: snapshotConfig) { image, _ in
            guard let cgImage = image?.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
                DispatchQueue.main.async {
                    MainActor.assumeIsolated { finishWithPNG(nil) }
                }
                return
            }

            DispatchQueue.global(qos: .userInitiated).async {
                let png = Self.encodeBoundedPNG(cgImage: cgImage, maxBytes: Self.maxScreenshotPNGBytes)?.data
                DispatchQueue.main.async {
                    MainActor.assumeIsolated { finishWithPNG(png) }
                }
            }
        }
    }

    private func deliverPickedPayload(_ payload: BrowserPickPayload, anchorRect: NSRect) {
        if let onPickedElement {
            onPickedElement(payload, webView, anchorRect)
        } else {
            BrowserManager.shared.presentSendToAgentConfirmation(payload: payload, from: self, anchorRect: anchorRect)
        }
    }

    // MARK: - Programmatic Automation APIs

    func consoleEntries(level: String?, limit: Int?, clear: Bool) -> [[String: Any]] {
        let all = consoleBuffer.snapshot()
        let filtered: [BrowserConsoleEntry]
        if let level, level != "all" {
            filtered = all.filter { $0.level == level }
        } else {
            filtered = all
        }
        let limited = limit.map { Array(filtered.suffix(max(1, min($0, 500)))) } ?? filtered
        if clear {
            consoleBuffer.clear()
            updateToolbarState()
            telemetryPopoverController?.refresh()
        }
        return limited.map(\.jsonObject)
    }

    func networkEntries(status: String?, failed: Bool, limit: Int?, clear: Bool) -> [[String: Any]] {
        let all = networkBuffer.snapshot()
        let filtered = all.filter { entry in
            if failed && entry.error == nil && entry.status < 400 {
                return false
            }
            if let status, !status.isEmpty {
                if status.hasSuffix("xx"), status.count == 3, let first = status.first?.wholeNumberValue {
                    if entry.status / 100 != first { return false }
                } else if let code = Int(status) {
                    if entry.status != code { return false }
                }
            }
            return true
        }
        let limited = limit.map { Array(filtered.suffix(max(1, min($0, 500)))) } ?? filtered
        if clear {
            networkBuffer.clear()
            updateToolbarState()
            telemetryPopoverController?.refresh()
        }
        return limited.map(\.jsonObject)
    }

    func evaluateScript(
        _ script: String,
        completion: @escaping @MainActor @Sendable (Result<[String: Any], BrowserScriptError>) -> Void
    ) {
        guard !isClosed else {
            completion(.failure(.closed))
            return
        }
        ensureWebViewReady()
        webView.callAsyncJavaScript(
            BrowserScriptLibrary.evalWrapperJS,
            arguments: ["source": script],
            in: nil,
            in: .page
        ) { result in
            MainActor.assumeIsolated {
                switch result {
                case .success(let raw):
                    if let dict = raw as? [String: Any] {
                        completion(.success([
                            "value": dict["value"] ?? NSNull(),
                            "type": dict["type"] as? String ?? "unknown",
                        ]))
                    } else {
                        completion(.success(["value": raw, "type": "unknown"]))
                    }
                case .failure(let err):
                    completion(.failure(.evaluationFailed(err.localizedDescription)))
                }
            }
        }
    }

    func clickElement(
        selector: String,
        timeoutMs: Int,
        completion: @escaping @MainActor @Sendable (Result<[String: Any], BrowserScriptError>) -> Void
    ) -> (() -> Void) {
        let clampedTimeout = max(0, min(timeoutMs, 120_000))
        let deadline = Date().addingTimeInterval(TimeInterval(clampedTimeout) / 1000.0)
        let token = UUID()
        var finished = false

        let finish: @MainActor (Result<[String: Any], BrowserScriptError>) -> Void = { [weak self] outcome in
            guard !finished else { return }
            finished = true
            self?.activeWaitCancelTokens.removeValue(forKey: token)
            completion(outcome)
        }

        let cancel: () -> Void = { [weak self] in
            guard !finished else { return }
            finished = true
            self?.activeWaitCancelTokens.removeValue(forKey: token)
            completion(.failure(.cancelled))
        }
        activeWaitCancelTokens[token] = cancel

        func attempt() {
            guard !finished else { return }
            guard !self.isClosed else {
                finish(.failure(.closed))
                return
            }
            self.ensureWebViewReady()
            self.webView.callAsyncJavaScript(
                BrowserScriptLibrary.clickElementJS,
                arguments: ["selector": selector],
                in: nil,
                in: Self.inspectorWorld
            ) { result in
                MainActor.assumeIsolated {
                    guard !finished else { return }
                    switch result {
                    case .success(let raw):
                        if let dict = raw as? [String: Any], (dict["found"] as? Bool) == true {
                            finish(.success([
                                "clicked": true,
                                "tag": dict["tag"] as? String ?? "",
                                "selector": selector,
                            ]))
                            return
                        }
                        if Date() >= deadline {
                            finish(.failure(.elementNotFound(selector)))
                            return
                        }
                        DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) {
                            MainActor.assumeIsolated { attempt() }
                        }
                    case .failure(let err):
                        finish(.failure(.evaluationFailed(err.localizedDescription)))
                    }
                }
            }
        }

        attempt()
        return cancel
    }

    func waitForCondition(
        selector: String?,
        visible: Bool,
        text: String?,
        load: Bool,
        urlSubstring: String?,
        timeoutMs: Int,
        completion: @escaping @MainActor @Sendable (Result<[String: Any], BrowserScriptError>) -> Void
    ) -> (() -> Void) {
        let clampedTimeout = max(1, min(timeoutMs, 120_000))
        let deadline = Date().addingTimeInterval(TimeInterval(clampedTimeout) / 1000.0)
        let token = UUID()
        var finished = false

        let finish: @MainActor (Result<[String: Any], BrowserScriptError>) -> Void = { [weak self] outcome in
            guard !finished else { return }
            finished = true
            self?.activeWaitCancelTokens.removeValue(forKey: token)
            completion(outcome)
        }

        let cancel: () -> Void = { [weak self] in
            guard !finished else { return }
            finished = true
            self?.activeWaitCancelTokens.removeValue(forKey: token)
            completion(.failure(.cancelled))
        }
        activeWaitCancelTokens[token] = cancel

        let args: [String: Any] = [
            "selector": selector ?? "",
            "visible": visible,
            "text": text ?? "",
            "requireLoad": load,
            "urlSubstr": urlSubstring ?? "",
        ]

        func poll() {
            guard !finished else { return }
            guard !self.isClosed else {
                finish(.failure(.closed))
                return
            }
            self.ensureWebViewReady()
            self.webView.callAsyncJavaScript(
                BrowserScriptLibrary.waitConditionJS,
                arguments: args,
                in: nil,
                in: Self.inspectorWorld
            ) { result in
                MainActor.assumeIsolated {
                    guard !finished else { return }
                    switch result {
                    case .success(let raw):
                        let dict = raw as? [String: Any]
                        let satisfied = (dict?["satisfied"] as? Bool) == true
                        let pageTitle = BrowserURLPolicy.sanitizedText(
                            dict?["title"] as? String ?? self.currentTitle,
                            maxScalars: 256
                        )
                        if satisfied {
                            finish(.success([
                                "satisfied": true,
                                "url": self.logicalURLString,
                                "title": pageTitle,
                            ]))
                            return
                        }
                        if Date() >= deadline {
                            finish(.success([
                                "satisfied": false,
                                "timed_out": true,
                                "url": self.logicalURLString,
                                "title": pageTitle,
                            ]))
                            return
                        }
                        DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) {
                            MainActor.assumeIsolated { poll() }
                        }
                    case .failure:
                        if Date() >= deadline {
                            finish(.success([
                                "satisfied": false,
                                "timed_out": true,
                                "url": self.logicalURLString,
                                "title": self.currentTitle,
                            ]))
                            return
                        }
                        DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) {
                            MainActor.assumeIsolated { poll() }
                        }
                    }
                }
            }
        }

        poll()
        return cancel
    }

    func captureScreenshot(
        selector: String?,
        fullPage: Bool,
        completion: @escaping @MainActor @Sendable (Result<[String: Any], BrowserScriptError>) -> Void
    ) {
        guard !isClosed else {
            completion(.failure(.closed))
            return
        }
        ensureWebViewReady()

        if let selector, !selector.isEmpty {
            webView.callAsyncJavaScript(
                BrowserScriptLibrary.elementBoundingRectJS,
                arguments: ["selector": selector],
                in: nil,
                in: Self.inspectorWorld
            ) { [weak self] result in
                MainActor.assumeIsolated {
                    guard let self, !self.isClosed else {
                        completion(.failure(.closed))
                        return
                    }
                    switch result {
                    case .failure(let err):
                        completion(.failure(.evaluationFailed(err.localizedDescription)))
                    case .success(let raw):
                        guard let dict = raw as? [String: Any],
                              (dict["found"] as? Bool) == true else {
                            completion(.failure(.elementNotFound(selector)))
                            return
                        }
                        let rawRect = CGRect(
                            x: (dict["x"] as? NSNumber)?.doubleValue ?? 0,
                            y: (dict["y"] as? NSNumber)?.doubleValue ?? 0,
                            width: (dict["width"] as? NSNumber)?.doubleValue ?? 0,
                            height: (dict["height"] as? NSNumber)?.doubleValue ?? 0
                        )
                        let clamped = rawRect.intersection(self.webView.bounds)
                        guard !clamped.isNull, clamped.width >= 1, clamped.height >= 1 else {
                            completion(.failure(.snapshotFailed("element is outside the visible viewport")))
                            return
                        }
                        self.snapshotRect(clamped, completion: completion)
                    }
                }
            }
            return
        }

        if fullPage {
            let pdfConfig = WKPDFConfiguration()
            webView.createPDF(configuration: pdfConfig) { [weak self] result in
                MainActor.assumeIsolated {
                    guard let self, !self.isClosed else {
                        completion(.failure(.closed))
                        return
                    }
                    switch result {
                    case .success(let pdfData):
                        let surfaceID = self.surfaceID
                        let logicalURL = self.logicalURLString
                        DispatchQueue.global(qos: .userInitiated).async {
                            guard let encoded = Self.renderFullPagePDFToBoundedPNG(pdfData: pdfData, maxBytes: Self.maxScreenshotPNGBytes) else {
                                DispatchQueue.main.async {
                                    MainActor.assumeIsolated {
                                        completion(.failure(.snapshotFailed("could not render full-page screenshot")))
                                    }
                                }
                                return
                            }
                            DispatchQueue.main.async {
                                MainActor.assumeIsolated {
                                    completion(.success([
                                        "png_base64": encoded.data.base64EncodedString(),
                                        "width": encoded.width,
                                        "height": encoded.height,
                                        "id": surfaceID,
                                        "url": logicalURL,
                                    ]))
                                }
                            }
                        }
                    case .failure:
                        self.snapshotRect(nil, completion: completion)
                    }
                }
            }
            return
        }

        snapshotRect(nil, completion: completion)
    }

    private func snapshotRect(
        _ rect: CGRect?,
        completion: @escaping @MainActor @Sendable (Result<[String: Any], BrowserScriptError>) -> Void
    ) {
        let config = WKSnapshotConfiguration()
        if let rect {
            config.rect = rect
        }
        config.afterScreenUpdates = true
        let surfaceID = self.surfaceID
        let logicalURL = self.logicalURLString

        webView.takeSnapshot(with: config) { image, error in
            if let error {
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        completion(.failure(.snapshotFailed(error.localizedDescription)))
                    }
                }
                return
            }
            guard let cgImage = image?.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        completion(.failure(.snapshotFailed("could not capture webview bitmap")))
                    }
                }
                return
            }
            DispatchQueue.global(qos: .userInitiated).async {
                guard let encoded = Self.encodeBoundedPNG(cgImage: cgImage, maxBytes: Self.maxScreenshotPNGBytes) else {
                    DispatchQueue.main.async {
                        MainActor.assumeIsolated {
                            completion(.failure(.snapshotFailed("screenshot exceeds maximum PNG size")))
                        }
                    }
                    return
                }
                DispatchQueue.main.async {
                    MainActor.assumeIsolated {
                        completion(.success([
                            "png_base64": encoded.data.base64EncodedString(),
                            "width": encoded.width,
                            "height": encoded.height,
                            "id": surfaceID,
                            "url": logicalURL,
                        ]))
                    }
                }
            }
        }
    }

    nonisolated static func renderFullPagePDFToBoundedPNG(pdfData: Data, maxBytes: Int) -> (data: Data, width: Int, height: Int)? {
        guard let doc = PDFDocument(data: pdfData), let page = doc.page(at: 0) else {
            return nil
        }
        let bounds = page.bounds(for: .mediaBox)
        guard bounds.width > 0, bounds.height > 0 else {
            return nil
        }
        let s = min(1.0, 4096.0 / bounds.width, 16384.0 / bounds.height)
        let width = max(1, Int((bounds.width * s).rounded()))
        let height = max(1, Int((bounds.height * s).rounded()))
        guard let colorSpace = CGColorSpace(name: CGColorSpace.sRGB),
              let ctx = CGContext(
                  data: nil,
                  width: width,
                  height: height,
                  bitsPerComponent: 8,
                  bytesPerRow: 0,
                  space: colorSpace,
                  bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
              ) else {
            return nil
        }
        ctx.setFillColor(NSColor.white.cgColor)
        ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))
        ctx.scaleBy(x: s, y: s)
        ctx.translateBy(x: -bounds.minX, y: -bounds.minY)
        page.draw(with: .mediaBox, to: ctx)
        guard let cgImage = ctx.makeImage() else { return nil }
        return encodeBoundedPNG(cgImage: cgImage, maxBytes: maxBytes)
    }

    nonisolated private static func encodeBoundedPNG(cgImage: CGImage, maxBytes: Int) -> (data: Data, width: Int, height: Int)? {
        var current = cgImage
        for step in 0..<7 {
            if let data = encodePNGData(cgImage: current), data.count <= maxBytes {
                return (data, current.width, current.height)
            }
            if step == 6 { break }
            let nextW = max(1, Int(Double(current.width) * 0.75))
            let nextH = max(1, Int(Double(current.height) * 0.75))
            guard let scaled = downscaleCGImage(current, width: nextW, height: nextH) else {
                break
            }
            current = scaled
        }
        return nil
    }

    nonisolated private static func encodePNGData(cgImage: CGImage) -> Data? {
        let out = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(out as CFMutableData, UTType.png.identifier as CFString, 1, nil) else {
            return nil
        }
        CGImageDestinationAddImage(dest, cgImage, nil)
        guard CGImageDestinationFinalize(dest) else { return nil }
        return out as Data
    }

    nonisolated private static func downscaleCGImage(_ image: CGImage, width: Int, height: Int) -> CGImage? {
        guard let colorSpace = CGColorSpace(name: CGColorSpace.sRGB),
              let ctx = CGContext(
                  data: nil,
                  width: width,
                  height: height,
                  bitsPerComponent: 8,
                  bytesPerRow: 0,
                  space: colorSpace,
                  bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
              ) else {
            return nil
        }
        ctx.interpolationQuality = .high
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: width, height: height))
        return ctx.makeImage()
    }
}

// MARK: - Console & Network Inspector Popover

@MainActor
private final class BrowserTelemetryPopoverController: NSViewController {
    private let consoleEntries: () -> [BrowserConsoleEntry]
    private let networkEntries: () -> [BrowserNetworkEntry]
    private let onClearConsole: () -> Void
    private let onClearNetwork: () -> Void

    private let segmented = NSSegmentedControl(labels: ["Console", "Network"], trackingMode: .selectOne, target: nil, action: nil)
    private let clearButton = NSButton(title: "Clear", target: nil, action: nil)
    private let scrollView = NSScrollView()
    private let textView = NSTextView()

    init(
        consoleEntries: @escaping () -> [BrowserConsoleEntry],
        networkEntries: @escaping () -> [BrowserNetworkEntry],
        onClearConsole: @escaping () -> Void,
        onClearNetwork: @escaping () -> Void
    ) {
        self.consoleEntries = consoleEntries
        self.networkEntries = networkEntries
        self.onClearConsole = onClearConsole
        self.onClearNetwork = onClearNetwork
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func loadView() {
        let root = NSView(frame: NSRect(x: 0, y: 0, width: 520, height: 340))
        self.view = root

        segmented.selectedSegment = 0
        segmented.target = self
        segmented.action = #selector(tabChanged)
        segmented.translatesAutoresizingMaskIntoConstraints = false

        clearButton.bezelStyle = .rounded
        clearButton.controlSize = .small
        clearButton.target = self
        clearButton.action = #selector(clearClicked)
        clearButton.translatesAutoresizingMaskIntoConstraints = false

        scrollView.hasVerticalScroller = true
        scrollView.borderType = .noBorder
        scrollView.translatesAutoresizingMaskIntoConstraints = false

        textView.isEditable = false
        textView.isSelectable = true
        textView.font = .monospacedSystemFont(ofSize: 11, weight: .regular)
        textView.drawsBackground = false
        textView.textContainerInset = NSSize(width: 8, height: 8)
        scrollView.documentView = textView

        root.addSubview(segmented)
        root.addSubview(clearButton)
        root.addSubview(scrollView)

        NSLayoutConstraint.activate([
            segmented.topAnchor.constraint(equalTo: root.topAnchor, constant: 8),
            segmented.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: 10),
            clearButton.centerYAnchor.constraint(equalTo: segmented.centerYAnchor),
            clearButton.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -10),
            scrollView.topAnchor.constraint(equalTo: segmented.bottomAnchor, constant: 8),
            scrollView.leadingAnchor.constraint(equalTo: root.leadingAnchor),
            scrollView.trailingAnchor.constraint(equalTo: root.trailingAnchor),
            scrollView.bottomAnchor.constraint(equalTo: root.bottomAnchor),
        ])

        refresh()
    }

    @objc private func tabChanged() {
        refresh()
    }

    @objc private func clearClicked() {
        if segmented.selectedSegment == 0 {
            onClearConsole()
        } else {
            onClearNetwork()
        }
        refresh()
    }

    func refresh() {
        guard isViewLoaded else { return }
        if segmented.selectedSegment == 0 {
            let entries = consoleEntries()
            if entries.isEmpty {
                textView.string = "No console entries captured."
            } else {
                textView.string = entries.map { e in
                    let loc = e.source.isEmpty ? "" : " (\(e.source):\(e.line))"
                    return "[\(e.level.uppercased())] \(e.message)\(loc)"
                }.joined(separator: "\n")
            }
        } else {
            let entries = networkEntries()
            if entries.isEmpty {
                textView.string = "No network requests captured."
            } else {
                textView.string = entries.map { e in
                    let err = e.error.map { " [\($0)]" } ?? ""
                    return "\(e.method) \(e.status) \(e.durationMs)ms \(e.resourceType) \(e.url)\(err)"
                }.joined(separator: "\n")
            }
        }
    }
}
