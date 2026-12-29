import AppKit
import SwiftUI

/// Whether a phone could reach this Mac with the code as it is.
enum PairingReach: Equatable, Sendable {
    case checking
    case reachable
    /// Only over SSH, where a login does not find `thurm`.
    case needsCLI
    /// Only at an SSH address the user entered, which does not answer from here.
    case unconfirmed
    case unreachable

    static func evaluate(hasTailnet: Bool, hasIroh: Bool, hasSSH: Bool, remoteLogin: Bool?, cliReady: Bool?,
                         customAddress: Bool = false, awaitingRelay: Bool = false, loading: Bool) -> PairingReach {
        // A phone added now would never learn of the Iroh route.
        if awaitingRelay { return .checking }
        if hasTailnet || hasIroh { return .reachable }
        if hasSSH && remoteLogin == true { return cliReady == false ? .needsCLI : .reachable }
        if hasSSH && remoteLogin == false && customAddress { return .unconfirmed }
        return loading || (hasSSH && remoteLogin == nil) ? .checking : .unreachable
    }

    /// Whether a code would give the phone a way in, to this Mac or to a remote host.
    func allowsCode(canPair: Bool, loading: Bool, remotes: Bool) -> Bool {
        guard !loading, self != .checking else { return false }
        return remotes || (canPair && self != .unreachable)
    }
}

extension PairingPhase {
    /// Which screen it is: a change of this, and not of a renewed code or a host's row, is news.
    var screen: String {
        switch self {
        case .preparing: return "preparing"
        case .ready: return "ready"
        case .offline: return "offline"
        case .reconnecting: return "connected"
        case .connected(let nameTaken): return nameTaken == nil ? "connected" : "naming"
        case .approval(let approval, _): return "approval \(approval.request)"
        case .adding: return "adding"
        case .joined: return "joined"
        case .removed: return "removed"
        case .problem: return "problem"
        }
    }

    var title: String {
        switch self {
        case .preparing(.phoneLeft), .ready(_, _, _, notice: .phoneLeft): return "The phone disconnected"
        case .preparing, .ready: return "Scan with Thurm on your iPhone or iPad"
        case .offline: return "Scan, then paste the key the app shows"
        case .connected(nil), .reconnecting: return "Continue on your iPhone or iPad"
        case .connected(.some): return "Choose a name on your iPhone or iPad"
        case .approval(let approval, _):
            return approval.routes.hasMac
                ? "Allow \(approval.device) to use this Mac's terminals?"
                : "Allow \(approval.device) to use your remote hosts?"
        case .adding(let device, _): return "Adding \(device)\u{2026}"
        case .joined(let device, let hosts):
            return hosts.contains { $0.state == .added } ? "\(device) is ready" : "One step left for \(device)"
        case .removed(let removal):
            return removal.failures.isEmpty ? "\(removal.device) was removed" : "\(removal.device) was not removed everywhere"
        case .problem(let problem):
            switch problem {
            case .twoDevices: return "Two devices used this code"
            case .broken: return "Pairing stopped working"
            case .declined(let device): return "\(device) was not added"
            case .refused: return "This phone could not be added"
            case .notAdded(let device, _): return "\(device) could not be added"
            }
        }
    }

    var detail: [String] {
        switch self {
        case .preparing(.phoneLeft), .ready(_, _, _, notice: .phoneLeft):
            return ["Return to Thurm on it to continue, or scan again."]
        case .preparing, .ready, .connected(nil), .reconnecting, .adding: return []
        case .offline: return ["The pairing relay could not be reached."]
        case .connected(let taken?): return ["Another device here is already named \(taken)."]
        case .approval(let approval, _): return approval.detail
        case .joined(_, let hosts):
            return hosts.count == 1 && hosts[0].message == nil ? ["It can reach \(hosts[0].name) now."] : []
        case .removed(let removal):
            return removal.failures
                + (removal.keepsEarlier ? ["It keeps the access it had before."] : [])
                + (removal.keepsTailnet ? ["Access over Tailscale stays until your tailnet policy changes."] : [])
        case .problem(let problem):
            switch problem {
            case .twoDevices: return ["Neither was added. Make sure only your phone sees the new code."]
            case .broken: return ["Nothing was added."]
            case .declined: return ["You can show a new code at any time."]
            case .refused(let why): return [why]
            case .notAdded: return []
            }
        }
    }

    /// What a yes takes away from other devices.
    var warnings: [String] {
        if case .approval(let approval, _) = self { return approval.warnings }
        return []
    }

    var secondDeviceWarning: String? {
        switch self {
        case .adding(let device, _): return "Another device used the same code. Check that \(device) is yours."
        case .joined(let device, _):
            return "Another device used the same code. "
                + (removable.isEmpty ? "Check that \(device) is yours." : "If \(device) is not yours, remove it.")
        case .problem(.notAdded(let device, _)) where !removable.isEmpty:
            return "Another device used the same code. If \(device) is not yours, remove it."
        default: return nil
        }
    }

    /// The hosts with something to say about each.
    var hosts: [PhonePairing.HostReport] {
        switch self {
        case .adding(_, let hosts), .problem(.notAdded(_, let hosts)): return hosts
        case .joined(_, let hosts): return hosts.count == 1 && hosts[0].message == nil ? [] : hosts
        default: return []
        }
    }

    static let publicRelays = "Your relay does not let pairing in, so only this step uses n0's."
    static let listPhone = "Your relay refused the pairing, so check that it lets this phone in. If it has an allowlist of Iroh IDs, this one must be on it."

    /// `detail`, with what the user's relay has to do with it.
    func detail(relayRefused: Bool) -> [String] {
        self == .offline && relayRefused
            ? ["Your relay does not let pairing in, and n0's relays could not be reached."] : detail
    }

    func announcement(secondDevice: Bool, relayRefused: Bool = false, phoneToList: Bool = false) -> String {
        var relay: [String] = []
        if case .ready = self, relayRefused { relay = [Self.publicRelays] }
        if case .joined = self, phoneToList { relay = [Self.listPhone] }
        return ([title] + detail(relayRefused: relayRefused) + relay + warnings + (secondDevice ? [secondDeviceWarning].compactMap(\.self) : []) + hosts.compactMap { host in host.message.map { "\(host.name): \($0)" } })
            .joined(separator: " ")
    }
}

extension PhonePairing.Routes {
    var hasMac: Bool { hasSSH || hasTailnet || hasIroh }
}

extension PairingApproval {
    var detail: [String] {
        var lines: [String] = []
        let remotes = routes.remoteNames
        if routes.hasMac && !remotes.isEmpty { lines.append("It can also use \(remotes.formatted(.list(type: .and))).") }
        if !routes.hasMac { lines.append("These are \(remotes.formatted(.list(type: .and))).") }
        if routes.trustSync { lines.append("It syncs your list of hosts.") }
        if !replace && !unread.isEmpty {
            // This Mac comes first, and here starts the sentence.
            let hosts = unread.contains(.mac) ? "T" + names(unread).dropFirst() : names(unread)
            lines.append("\(hosts) did not list its devices yet. If another \(device) is there, this one is not added.")
        }
        return lines
    }

    var warnings: [String] {
        var lines: [String] = []
        if !replaces.isEmpty { lines.append("This replaces the other \(device) on \(names(replaces)).") }
        let unseen = replace ? unread.subtracting(replaces) : []
        if !unseen.isEmpty { lines.append("Any other device named \(device) on \(names(unseen)) is replaced.") }
        return lines
    }

    private func names(_ places: Set<PhonePairing.Place>) -> String {
        ((places.contains(.mac) ? ["this Mac"] : [])
            + routes.remoteNames.filter { places.contains(.remote($0)) }).formatted(.list(type: .and))
    }
}

enum PairingCodeImage {
    case loading
    case image(NSImage)
    case failed
    /// No phone could reach this Mac.
    case unreachable
}

/// The pairing sheet's layout: one screen per phase, in one size.
struct PairingPanel<Extras: View>: View {
    static var size: CGSize { CGSize(width: 480, height: 580) }

    var phase: PairingPhase
    var code: PairingCodeImage = .loading
    var reach: PairingReach = .reachable
    /// Custom relay host the pairing goes through; nil for n0's.
    var relay: String?
    var canTurnOnIroh = false
    var turningOnIroh = false
    var irohError: String?
    /// That relay does not let pairing in, so it goes through n0's.
    var relayRefused = false
    /// The Iroh id of the phone just added, for that relay's allowlist.
    var phoneToList: String?
    var secondDevice = false
    var removing = false
    var actions = Actions()
    @ViewBuilder var extras: (ScrollViewProxy) -> Extras
    @Environment(\.settingsTheme) private var theme
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    struct Actions {
        var allow: () -> Void = {}
        var decline: () -> Void = {}
        var restart: () -> Void = {}
        var remove: () -> Void = {}
        var close: () -> Void = {}
        var turnOnIroh: () -> Void = {}
        var installCLI: () -> Void = {}
        var copyLink: () -> Void = {}
    }

    var body: some View {
        VStack(spacing: 0) {
            ZStack {
                if phase.showsCode {
                    codeScreen.transition(.opacity)
                } else {
                    messageScreen.id(phase.screen).transition(.opacity)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .animation(reduceMotion ? nil : .easeInOut(duration: 0.2), value: phase.screen)
            ThemedHairline()
            footer
                .padding(16)
        }
        .frame(width: Self.size.width, height: Self.size.height)
        .background(theme.windowBackground)
    }

    // MARK: Code

    private var codeScreen: some View {
        ScrollViewReader { proxy in
            ScrollView {
                VStack(spacing: 14) {
                    if case .unreachable = code {
                        unreachable
                    } else {
                        heading
                        codeImage
                        if phase != .offline { relayLine }
                        if reach == .needsCLI {
                            notice("An SSH login on this Mac does not find thurm.", button: "Install Command-Line Tool",
                                   action: actions.installCLI)
                        } else if reach == .unreachable {
                            notice("The phone can reach your remote hosts, but not this Mac.",
                                   button: canTurnOnIroh ? "Turn On Iroh" : nil, action: actions.turnOnIroh)
                        } else if reach == .unconfirmed {
                            notice("SSH does not answer on this Mac at the port you entered. Check that your phone can reach the address.",
                                   button: nil, action: {})
                        }
                    }
                    extras(proxy).padding(.top, 2)
                }
                .padding(24)
            }
            .scrollBounceBehavior(.basedOnSize)
        }
    }

    private var heading: some View {
        VStack(spacing: 6) {
            Text(phase.title)
                .font(.title2.weight(.semibold))
                .foregroundStyle(theme.primaryText)
                .accessibilityAddTraits(.isHeader)
            ForEach(phase.detail(relayRefused: relayRefused), id: \.self) { line in
                Text(line).font(.callout).foregroundStyle(theme.secondaryText)
            }
        }
        .multilineTextAlignment(.center)
        .fixedSize(horizontal: false, vertical: true)
    }

    private var codeImage: some View {
        var shown = code
        if case .preparing = phase { shown = .loading }
        // Offline the code is followed by the field to paste the key in: leave it room.
        var side: CGFloat = 308
        if phase == .offline { if case .image(let image) = shown { side = PairingCode.compactSide(image) } else { side = 232 } }
        return PairingCode(code: shown, side: side, copyLink: actions.copyLink)
    }

    private var relayLine: some View {
        HStack(spacing: 7) {
            if case .ready(_, let until, let shownFor, _) = phase {
                ExpiryRing(until: until, shownFor: shownFor)
            }
            Text(relayRefused
                 ? PairingPhase.publicRelays
                 : "Pairing connects through \(relay ?? "n0's relay").")
                .font(.caption)
                .foregroundStyle(theme.secondaryText)
        }
        .frame(height: 16)
    }

    private var unreachable: some View {
        VStack(spacing: 12) {
            symbol("wifi.slash", theme.secondaryText)
            Text("Your phone can't reach this Mac yet")
                .font(.title2.weight(.semibold))
                .foregroundStyle(theme.primaryText)
                .accessibilityAddTraits(.isHeader)
            Text(irohError ?? (canTurnOnIroh || turningOnIroh
                 ? "Iroh connects your devices directly, without an account. Remote Login or Tailscale works too."
                 : "Turn on Remote Login in System Settings \u{203A} General \u{203A} Sharing, or Tailscale in Settings \u{203A} Remotes."))
                .foregroundStyle(theme.secondaryText)
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
            if turningOnIroh {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Turning on Iroh\u{2026}").foregroundStyle(theme.secondaryText)
                }
                .frame(height: 28)
            } else if canTurnOnIroh {
                Button("Turn On Iroh", action: actions.turnOnIroh)
                    .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                    .frame(height: 28)
            }
        }
        .frame(maxWidth: 360, minHeight: 370)
    }

    private func notice(_ text: String, button: String?, action: @escaping () -> Void) -> some View {
        HStack(spacing: 10) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(theme.warningOnSoft)
                .accessibilityHidden(true)
            Text(text)
                .font(.callout)
                .foregroundStyle(theme.primaryText)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 4)
            if turningOnIroh && reach == .unreachable {
                ProgressView().controlSize(.small)
            } else if let button {
                Button(button, action: action).buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            }
        }
        .padding(10)
        .background(RoundedRectangle(cornerRadius: 9, style: .continuous).fill(theme.warningSoft))
    }

    // MARK: Messages

    private var messageScreen: some View {
        // Centered while it fits; hosts with a lot to say scroll.
        ViewThatFits(in: .vertical) {
            message
            ScrollView { message }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var message: some View {
        VStack(spacing: 18) {
            icon
            heading
            if !phase.hosts.isEmpty {
                SettingsCard {
                    ForEach(Array(phase.hosts.enumerated()), id: \.element.id) { index, host in
                        if index > 0 { ThemedHairline() }
                        HostReportRow(report: host).padding(.horizontal, 14).padding(.vertical, 10)
                    }
                }
            }
            ForEach(phase.warnings, id: \.self) { notice($0, button: nil, action: {}) }
            if secondDevice, let warning = phase.secondDeviceWarning {
                notice(warning, button: nil, action: {})
            }
            if case .joined = phase, let phoneToList { listPhone(phoneToList) }
            if case .approval(_, let deciding) = phase {
                // No default button: Return must never let a device in.
                HStack(spacing: 12) {
                    Button("Don't Allow", action: actions.decline)
                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                        .keyboardShortcut(.cancelAction)
                    Button("Allow", action: actions.allow)
                        .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                }
                .disabled(deciding)
                .padding(.top, 4)
            }
        }
        .padding(28)
    }

    private func listPhone(_ id: String) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(PairingPhase.listPhone)
                .font(.callout)
                .foregroundStyle(theme.primaryText)
                .fixedSize(horizontal: false, vertical: true)
            HStack(alignment: .top, spacing: 8) {
                Text(id)
                    .font(.system(.caption, design: .monospaced))
                    .foregroundStyle(theme.secondaryText)
                    .textSelection(.enabled)
                Spacer(minLength: 4)
                Button("Copy") { PasteboardCache.shared.writeString(id) }
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                    .accessibilityLabel("Copy the phone's Iroh ID")
            }
        }
        .padding(10)
        .background(RoundedRectangle(cornerRadius: 9, style: .continuous).fill(theme.warningSoft))
    }

    @ViewBuilder private var icon: some View {
        switch phase {
        case .joined(_, let hosts):
            hosts.contains { $0.state == .added }
                ? symbol("checkmark.circle.fill", theme.success)
                : symbol("hand.point.up.left.fill", theme.warning)
        case .problem(.declined): symbol("iphone.slash", theme.secondaryText)
        case .removed(let removal) where removal.failures.isEmpty: symbol("iphone.slash", theme.secondaryText)
        case .problem, .removed: symbol("exclamationmark.triangle.fill", theme.warning)
        default: symbol("iphone", theme.accent)
        }
    }

    private func symbol(_ name: String, _ color: Color) -> some View {
        Image(systemName: name)
            .font(.system(size: 64, weight: .light))
            .foregroundStyle(color)
            .frame(height: 84)
            .accessibilityHidden(true)
    }

    // MARK: Footer

    private var footer: some View {
        HStack(spacing: 8) {
            switch phase {
            case .approval:
                Color.clear
            case .joined:
                removeButton("Remove")
                Spacer()
                Button("Done", action: actions.close)
                    .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                    .disabled(removing)
                    .keyboardShortcut(.defaultAction)
            case .problem, .removed:
                if case .removed = phase { removeButton("Remove Again") } else { removeButton("Remove") }
                Spacer()
                closeButton
                Button(phase == .problem(.broken) ? "Try Again" : "New Code", action: actions.restart)
                    .buttonStyle(ThemedActionButtonStyle(variant: .prominent))
                    .disabled(removing)
                    .keyboardShortcut(.defaultAction)
            case .offline:
                Button("Try Again", action: actions.restart)
                    .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                Spacer()
                closeButton
            case .preparing, .ready, .connected, .reconnecting, .adding:
                Spacer()
                closeButton
            }
        }
        .frame(height: 28)
    }

    @ViewBuilder private func removeButton(_ title: String) -> some View {
        if !phase.removable.isEmpty {
            Button(title, action: actions.remove)
                .buttonStyle(ThemedActionButtonStyle(variant: .destructive))
                .disabled(removing)
            if removing { ProgressView().controlSize(.small) }
        }
    }

    private var closeButton: some View {
        Button("Close", action: actions.close)
            .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
            .disabled(removing)
            .keyboardShortcut(.cancelAction)
    }
}

/// A QR code, or its place while it is drawn.
struct PairingCode: View {
    var code: PairingCodeImage
    var side: CGFloat
    var copyLink: () -> Void
    @Environment(\.settingsTheme) private var theme

    /// The smaller size, unless that leaves a dot of the code under 1.5 points, too fine to scan.
    static func compactSide(_ image: NSImage) -> CGFloat {
        let dots = image.size.width / PhonePairing.qrDotSize
        return (232 - 28) / dots >= 1.5 ? 232 : 308
    }

    var body: some View {
        // Scanners need dark on white with a margin, whatever the theme.
        ZStack {
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .fill(isDrawn ? Color.white : theme.cardBackground)
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .strokeBorder(theme.cardBorder, lineWidth: theme.borderWidth)
            switch code {
            case .image(let image):
                Image(nsImage: image)
                    .interpolation(.none)
                    .resizable()
                    .padding(14)
                    .accessibilityLabel("Pairing code")
            case .failed:
                VStack(spacing: 10) {
                    Text("Too many remote hosts for one code. Send the link to your phone instead.")
                        .font(.callout)
                        .foregroundStyle(theme.secondaryText)
                        .multilineTextAlignment(.center)
                    Button("Copy Pairing Link", action: copyLink)
                        .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                }
                .padding(24)
            case .loading, .unreachable:
                ProgressView().accessibilityLabel("Making a pairing code")
            }
        }
        .frame(width: side, height: side)
    }

    private var isDrawn: Bool {
        if case .image = code { return true }
        return false
    }
}

extension PhonePairing.HostReport {
    /// This pairing gave the phone something there that can be taken away.
    var canRemove: Bool { !added.isEmpty }
}

/// Time left on the code. It renews itself, so this only shows that it is alive.
private struct ExpiryRing: View {
    var until: Date
    var shownFor: TimeInterval
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        TimelineView(.periodic(from: .now, by: 1)) { context in
            let left = max(0, min(1, until.timeIntervalSince(context.date) / max(shownFor, 1)))
            ZStack {
                Circle().stroke(theme.rowDivider, lineWidth: 2)
                Circle()
                    .trim(from: 0, to: left)
                    .stroke(theme.secondaryText, style: StrokeStyle(lineWidth: 2, lineCap: .round))
                    .rotationEffect(.degrees(-90))
            }
        }
        .frame(width: 12, height: 12)
        .help("The code renews itself while this is open.")
        .accessibilityHidden(true)
    }
}

/// One host of a pairing, as it goes.
struct HostReportRow: View {
    var report: PhonePairing.HostReport
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            status.frame(width: 16)
            VStack(alignment: .leading, spacing: 4) {
                Text(report.name).foregroundStyle(theme.primaryText)
                if let message = report.message {
                    Text(message)
                        .font(.caption)
                        .foregroundStyle(theme.secondaryText)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if let text = report.manualText {
                    HStack(alignment: .top, spacing: 8) {
                        Text(text)
                            .font(.system(.caption, design: .monospaced))
                            .foregroundStyle(theme.primaryText)
                            .lineLimit(3)
                            .textSelection(.enabled)
                        Spacer(minLength: 4)
                        Button("Copy") { PasteboardCache.shared.writeString(text) }
                            .buttonStyle(ThemedActionButtonStyle(variant: .secondary))
                            .accessibilityLabel("Copy the line for \(report.name)")
                    }
                }
            }
            Spacer(minLength: 0)
        }
        .accessibilityElement(children: .contain)
    }

    @ViewBuilder private var status: some View {
        switch report.state {
        case .adding: ProgressView().controlSize(.small).accessibilityLabel("Adding")
        case .added: symbol("checkmark.circle.fill", theme.success, "Added")
        case .manual: symbol("exclamationmark.triangle.fill", theme.warning, "Needs a step by hand")
        case .failed: symbol("xmark.octagon.fill", theme.danger, "Failed")
        }
    }

    private func symbol(_ name: String, _ color: Color, _ label: String) -> some View {
        Image(systemName: name).foregroundStyle(color).accessibilityLabel(label)
    }
}

/// A titled section of the pairing sheet that opens in place.
struct PairingSection<Content: View>: View {
    var title: String
    @Binding var isExpanded: Bool
    var scroll: ScrollViewProxy
    @ViewBuilder var content: Content
    @Environment(\.settingsTheme) private var theme
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Button {
                isExpanded.toggle()
                guard isExpanded else { return }
                // Once it has its height.
                DispatchQueue.main.async {
                    withAnimation(reduceMotion ? nil : .easeInOut(duration: 0.2)) { scroll.scrollTo(title, anchor: .top) }
                }
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "chevron.right")
                        .font(.caption2.weight(.semibold))
                        .rotationEffect(.degrees(isExpanded ? 90 : 0))
                        .frame(width: 10)
                        .accessibilityHidden(true)
                    Text(title)
                    Spacer()
                }
                .font(.callout)
                .foregroundStyle(theme.secondaryText)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityValue(isExpanded ? "Expanded" : "Collapsed")
            if isExpanded { content.padding(.leading, 16) }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .id(title)
    }
}
