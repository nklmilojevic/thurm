import AppKit
import QuartzCore

/// Non-activating, click-through floating HUD pill showing active modal keymap or pending
/// multi-key sequence prefix and up to 6 matching next-key hints.
@MainActor
final class PendingKeysHUDView: NSView {
    private let card = NSView()
    private let headerStack = NSStackView()
    private let modeBadgeContainer = NSView()
    private let modeBadgeLabel = NSTextField(labelWithString: "")
    private let prefixLabel = NSTextField(labelWithString: "")
    private let hintsStack = NSStackView()
    private var currentState: PendingKeysHUDState?

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        translatesAutoresizingMaskIntoConstraints = false
        wantsLayer = true

        card.wantsLayer = true
        card.translatesAutoresizingMaskIntoConstraints = false
        addSubview(card)

        modeBadgeContainer.wantsLayer = true
        modeBadgeContainer.translatesAutoresizingMaskIntoConstraints = false
        modeBadgeLabel.font = .monospacedSystemFont(ofSize: 10.5, weight: .bold)
        modeBadgeLabel.lineBreakMode = .byTruncatingTail
        modeBadgeLabel.translatesAutoresizingMaskIntoConstraints = false
        modeBadgeContainer.addSubview(modeBadgeLabel)
        NSLayoutConstraint.activate([
            modeBadgeLabel.leadingAnchor.constraint(equalTo: modeBadgeContainer.leadingAnchor, constant: 7),
            modeBadgeLabel.trailingAnchor.constraint(equalTo: modeBadgeContainer.trailingAnchor, constant: -7),
            modeBadgeLabel.topAnchor.constraint(equalTo: modeBadgeContainer.topAnchor, constant: 2.5),
            modeBadgeLabel.bottomAnchor.constraint(equalTo: modeBadgeContainer.bottomAnchor, constant: -2.5),
        ])

        prefixLabel.font = .monospacedSystemFont(ofSize: 12.5, weight: .semibold)
        prefixLabel.setContentCompressionResistancePriority(.required, for: .horizontal)

        headerStack.orientation = .horizontal
        headerStack.spacing = 8
        headerStack.alignment = .centerY
        headerStack.translatesAutoresizingMaskIntoConstraints = false
        headerStack.addArrangedSubview(modeBadgeContainer)
        headerStack.addArrangedSubview(prefixLabel)

        hintsStack.orientation = .vertical
        hintsStack.spacing = 4
        hintsStack.alignment = .leading
        hintsStack.translatesAutoresizingMaskIntoConstraints = false

        let rootStack = NSStackView(views: [headerStack, hintsStack])
        rootStack.orientation = .vertical
        rootStack.spacing = 7
        rootStack.alignment = .leading
        rootStack.translatesAutoresizingMaskIntoConstraints = false
        card.addSubview(rootStack)

        NSLayoutConstraint.activate([
            card.leadingAnchor.constraint(equalTo: leadingAnchor),
            card.trailingAnchor.constraint(equalTo: trailingAnchor),
            card.topAnchor.constraint(equalTo: topAnchor),
            card.bottomAnchor.constraint(equalTo: bottomAnchor),

            rootStack.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 12),
            rootStack.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -12),
            rootStack.topAnchor.constraint(equalTo: card.topAnchor, constant: 9),
            rootStack.bottomAnchor.constraint(equalTo: card.bottomAnchor, constant: -9),
        ])
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var isFlipped: Bool { true }

    /// Strictly click-through: never steals mouse clicks or focus from the terminal.
    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        if let state = currentState {
            apply(state: state)
        } else {
            applyTheme()
        }
    }

    func apply(state: PendingKeysHUDState) {
        currentState = state
        if let mode = state.modeName, !mode.isEmpty {
            modeBadgeLabel.stringValue = "MODE: \(mode.uppercased())"
            modeBadgeContainer.isHidden = false
        } else {
            modeBadgeContainer.isHidden = true
        }

        if !state.pendingPrefix.isEmpty {
            prefixLabel.stringValue = "\(state.pendingPrefix) …"
            prefixLabel.isHidden = false
        } else {
            prefixLabel.isHidden = true
        }

        for v in hintsStack.arrangedSubviews {
            hintsStack.removeArrangedSubview(v)
            v.removeFromSuperview()
        }

        effectiveAppearance.performAsCurrentDrawingAppearance {
            let chrome = SessionManager.shared.config.chrome
            for hint in state.hints.prefix(6) {
                hintsStack.addArrangedSubview(makeHintRow(key: hint.key, label: hint.label,
                                                          isPrefix: hint.isPrefix, chrome: chrome))
            }
            hintsStack.addArrangedSubview(makeHintRow(key: "⎋", label: state.cancelLabel,
                                                      isPrefix: false, chrome: chrome, muted: true))
        }
        applyTheme()
    }

    private func makeHintRow(key: String, label: String, isPrefix: Bool,
                             chrome: ChromePalette, muted: Bool = false) -> NSView {
        let row = NSStackView()
        row.orientation = .horizontal
        row.spacing = 8
        row.alignment = .centerY

        let keyBox = NSView()
        keyBox.wantsLayer = true
        keyBox.layer?.cornerRadius = 4
        keyBox.layer?.backgroundColor = (muted ? chrome.control : chrome.iconTile).cgColor
        keyBox.layer?.borderWidth = 0.5
        keyBox.layer?.borderColor = chrome.stroke.cgColor
        keyBox.translatesAutoresizingMaskIntoConstraints = false

        let keyLabel = NSTextField(labelWithString: key)
        keyLabel.font = .monospacedSystemFont(ofSize: 11, weight: .semibold)
        keyLabel.textColor = muted ? chrome.contentSecondary : chrome.contentPrimary
        keyLabel.translatesAutoresizingMaskIntoConstraints = false
        keyBox.addSubview(keyLabel)
        NSLayoutConstraint.activate([
            keyLabel.leadingAnchor.constraint(equalTo: keyBox.leadingAnchor, constant: 5),
            keyLabel.trailingAnchor.constraint(equalTo: keyBox.trailingAnchor, constant: -5),
            keyLabel.topAnchor.constraint(equalTo: keyBox.topAnchor, constant: 1.5),
            keyLabel.bottomAnchor.constraint(equalTo: keyBox.bottomAnchor, constant: -1.5),
            keyBox.widthAnchor.constraint(greaterThanOrEqualToConstant: 22),
        ])

        let text = isPrefix ? "\(label) ›" : label
        let actionLabel = NSTextField(labelWithString: text)
        actionLabel.font = .systemFont(ofSize: 11.5, weight: muted ? .regular : .medium)
        actionLabel.textColor = muted ? chrome.contentTertiary : (isPrefix ? chrome.accent : chrome.contentSecondary)
        actionLabel.lineBreakMode = .byTruncatingTail

        row.addArrangedSubview(keyBox)
        row.addArrangedSubview(actionLabel)
        return row
    }

    private func applyTheme() {
        effectiveAppearance.performAsCurrentDrawingAppearance {
            let chrome = SessionManager.shared.config.chrome
            card.layer?.backgroundColor = chrome.surfaceRaised.withAlphaComponent(0.95).cgColor
            card.layer?.cornerRadius = ChromeRadius.control + 2
            card.layer?.borderWidth = 1
            card.layer?.borderColor = chrome.strokeStrong.cgColor
            card.layer?.shadowColor = NSColor.black.cgColor
            card.layer?.shadowOpacity = chrome.isDark ? 0.45 : 0.18
            card.layer?.shadowRadius = 10
            card.layer?.shadowOffset = CGSize(width: 0, height: -2)

            modeBadgeContainer.layer?.backgroundColor = chrome.accentContainer.cgColor
            modeBadgeContainer.layer?.cornerRadius = 5
            modeBadgeLabel.textColor = chrome.accent
            prefixLabel.textColor = chrome.contentPrimary
        }
    }
}

/// Manages a window's floating Pending-Key & Active-Mode HUD lifecycle without leaking timers or views.
@MainActor
final class PendingKeysIndicatorController {
    private var hudView: PendingKeysHUDView?
    private var hideGeneration: UInt64 = 0
    private(set) var currentState: PendingKeysHUDState?

    var isVisible: Bool {
        guard let hudView else { return false }
        return hudView.superview != nil && !hudView.isHidden && hudView.alphaValue > 0.01
    }

    func show(_ state: PendingKeysHUDState, in hostView: NSView?) {
        currentState = state
        hideGeneration &+= 1
        guard let hostView else { return }

        let view: PendingKeysHUDView
        if let existing = hudView {
            view = existing
        } else {
            view = PendingKeysHUDView(frame: .zero)
            hudView = view
        }

        if view.superview !== hostView {
            view.removeFromSuperview()
            view.alphaValue = 0
            hostView.addSubview(view, positioned: .above, relativeTo: nil)
            NSLayoutConstraint.activate([
                view.trailingAnchor.constraint(equalTo: hostView.trailingAnchor, constant: -16),
                view.bottomAnchor.constraint(equalTo: hostView.bottomAnchor, constant: -16),
                view.widthAnchor.constraint(lessThanOrEqualToConstant: 320),
            ])
        } else if hostView.subviews.last !== view {
            hostView.addSubview(view, positioned: .above, relativeTo: nil)
        }

        view.isHidden = false
        view.apply(state: state)

        let dur = Motion.duration(Motion.fast)
        if dur == 0 {
            view.alphaValue = 1
        } else {
            NSAnimationContext.runAnimationGroup { ctx in
                ctx.duration = dur
                ctx.timingFunction = Motion.timingFunction
                view.animator().alphaValue = 1
            }
        }
    }

    func dismiss(immediate: Bool = false) {
        currentState = nil
        hideGeneration &+= 1
        let gen = hideGeneration
        guard let view = hudView else { return }
        let dur = immediate ? 0 : Motion.duration(Motion.fast)
        if dur == 0 {
            view.alphaValue = 0
            view.removeFromSuperview()
            hudView = nil
            return
        }
        NSAnimationContext.runAnimationGroup({ ctx in
            ctx.duration = dur
            ctx.timingFunction = Motion.timingFunction
            view.animator().alphaValue = 0
        }, completionHandler: { [weak self, weak view] in
            MainActor.assumeIsolated {
                guard let self, self.hideGeneration == gen else { return }
                view?.removeFromSuperview()
                if self.hudView === view { self.hudView = nil }
            }
        })
    }
}
