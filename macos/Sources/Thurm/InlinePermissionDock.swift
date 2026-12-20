import AppKit
import SwiftUI

/// Collapsible, theme-reactive inline permission & agent interrupt dock shared between
/// `TerminalView` (non-resizing bottom overlay) and `AgentChatPaneView` (pinned bottom stack).
struct InlinePermissionDock: View {
    /// Per-prompt UI state that automatically resets whenever `PromptIdentity` changes.
    struct DockState: Equatable, Sendable {
        private(set) var identity: PromptIdentity?
        var isCollapsed: Bool = false
        var denyReasonOpen: Bool = false
        var denyReasonDraft: String = ""
        var validationError: String? = nil

        mutating func adopt(_ next: PromptIdentity?) {
            guard identity != next else { return }
            identity = next
            isCollapsed = false
            denyReasonOpen = false
            denyReasonDraft = ""
            validationError = nil
        }
    }

    let prompt: PermissionPrompt?
    let agentName: String?
    let agentStatus: AgentStatus?
    let supportsPermissionActions: Bool
    let supportsInterrupt: Bool
    var showWorkingInterruptPill: Bool = true
    let isSubmitting: Bool
    let isInterrupting: Bool
    let errorMessage: String?
    let chrome: ChromeColors
    @Binding var dockState: DockState
    let onAction: (PermissionAction) -> Void
    let onInterrupt: () -> Void
    var onDismissError: (() -> Void)? = nil
    var onFocusRequested: ((Bool) -> Void)? = nil

    @FocusState private var denyReasonFocused: Bool

    nonisolated static let collapseButtonAccessibilityLabel = "Collapse permission dock"
    nonisolated static let dismissErrorButtonAccessibilityLabel = "Dismiss error"
    nonisolated static let denyEditorActionTitles = ["Send Denial", "Cancel"]

    nonisolated static func actionTitles(
        supportsPermissionActions: Bool,
        supportsInterrupt: Bool,
        denyReasonOpen: Bool
    ) -> [String] {
        var titles = ["Allow Once"]
        if supportsPermissionActions {
            titles.append("Allow for Session")
        }
        titles.append("Deny")
        if supportsPermissionActions {
            titles.append(denyReasonOpen ? "Hide Reason" : "Deny with Reason…")
        }
        if supportsInterrupt {
            titles.append("Interrupt")
        }
        return titles
    }

    nonisolated static func expandButtonAccessibilityLabel(agentName: String) -> String {
        "Expand permission prompt for \(agentName)"
    }

    /// Posts a high-priority VoiceOver announcement; overridable in unit tests.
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

    nonisolated static func permissionAnnouncement(for prompt: PermissionPrompt, agentName: String?) -> String {
        let name: String = {
            if let agentName {
                let clean = TerminalURLPolicy.sanitizedDisplayString(agentName, maxScalars: WaitingAgentCandidate.maxAgentNameScalars)
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                if !clean.isEmpty { return clean }
            }
            let title = TerminalURLPolicy.sanitizedDisplayString(prompt.title, maxScalars: WaitingAgentCandidate.maxTitleScalars)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            return title.isEmpty ? "Agent" : title
        }()
        if let verbatim = prompt.trimmedVerbatimRequest, !verbatim.isEmpty {
            let clean = TerminalURLPolicy.sanitizedDisplayString(verbatim, maxScalars: 120)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            if !clean.isEmpty {
                return "\(name) needs permission: \(clean)"
            }
        }
        return "\(name) needs permission"
    }

    nonisolated static func errorAnnouncement(_ message: String) -> String? {
        let trimmed = TerminalURLPolicy.sanitizedDisplayString(message, maxScalars: WaitingAgentCandidate.maxReplyErrorScalars)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        return "Permission error: \(trimmed)"
    }

    nonisolated static func hasUnsafeApprovalScalars(_ prompt: PermissionPrompt) -> Bool {
        guard let verbatim = prompt.trimmedVerbatimRequest else { return false }
        return TerminalURLPolicy.escapedApprovalDisplayString(verbatim).hadUnsafeScalars
    }

    /// Allow is permitted ONLY when exact un-summarized tool/command text is available and contains
    /// no unsafe control/format scalars that could obscure what the user approves.
    nonisolated static func canAllow(_ prompt: PermissionPrompt) -> Bool {
        prompt.hasVerbatimRequest && !hasUnsafeApprovalScalars(prompt)
    }

    nonisolated static func canAllowForSession(
        _ prompt: PermissionPrompt,
        supportsPermissionActions: Bool
    ) -> Bool {
        supportsPermissionActions && canAllow(prompt)
    }

    private func color(_ rgba: ChromeRGBA) -> Color {
        Color(nsColor: NSColor(chrome: rgba))
    }

    private var accentColor: Color {
        chrome.accent.map(color) ?? .accentColor
    }

    private var warningColor: Color {
        chrome.warning.map(color) ?? .orange
    }

    private var dangerColor: Color {
        chrome.danger.map(color) ?? .red
    }

    private func effectiveState(for prompt: PermissionPrompt) -> DockState {
        if dockState.identity == prompt.identity {
            return dockState
        }
        var fresh = DockState()
        fresh.adopt(prompt.identity)
        return fresh
    }

    private func resolvedAgentName(for prompt: PermissionPrompt) -> String {
        if let agentName {
            let clean = TerminalURLPolicy.sanitizedDisplayString(agentName, maxScalars: WaitingAgentCandidate.maxAgentNameScalars)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            if !clean.isEmpty { return clean }
        }
        let title = TerminalURLPolicy.sanitizedDisplayString(prompt.title, maxScalars: WaitingAgentCandidate.maxTitleScalars)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        return title.isEmpty ? "Agent" : title
    }

    private struct PromptAnnouncementKey: Equatable {
        let identity: PromptIdentity
        let verbatimRequest: String?
    }

    private var promptAnnouncementKey: PromptAnnouncementKey? {
        guard let prompt else { return nil }
        return PromptAnnouncementKey(identity: prompt.identity, verbatimRequest: prompt.trimmedVerbatimRequest)
    }

    private var activeErrorMessage: String? {
        let candidate = dockState.validationError ?? errorMessage
        guard let candidate, !candidate.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        return candidate
    }

    var body: some View {
        Group {
            if let prompt {
                let state = effectiveState(for: prompt)
                if state.isCollapsed {
                    collapsedPill(for: prompt)
                } else {
                    expandedCard(for: prompt, state: state)
                }
            } else if showWorkingInterruptPill, agentStatus == .working, supportsInterrupt {
                workingInterruptPill
            }
        }
        .onAppear {
            dockState.adopt(prompt?.identity)
            if let prompt {
                Self.announcementPoster(Self.permissionAnnouncement(for: prompt, agentName: agentName))
            }
            if let activeErrorMessage, let msg = Self.errorAnnouncement(activeErrorMessage) {
                Self.announcementPoster(msg)
            }
        }
        .onChange(of: prompt?.identity) { _, next in
            let wasEditing = dockState.denyReasonOpen
            dockState.adopt(next)
            if wasEditing && next == nil {
                denyReasonFocused = false
                onFocusRequested?(false)
            }
        }
        .onChange(of: promptAnnouncementKey) { _, next in
            if next != nil, let prompt {
                Self.announcementPoster(Self.permissionAnnouncement(for: prompt, agentName: agentName))
            }
        }
        .onChange(of: activeErrorMessage) { _, next in
            if let next, let msg = Self.errorAnnouncement(next) {
                Self.announcementPoster(msg)
            }
        }
    }

    // MARK: Collapsed Pill

    private func collapsedPill(for prompt: PermissionPrompt) -> some View {
        let name = resolvedAgentName(for: prompt)
        let pillContent = HStack(spacing: 8) {
            Button {
                dockState.adopt(prompt.identity)
                dockState.isCollapsed = false
            } label: {
                HStack(spacing: 7) {
                    Image(systemName: "exclamationmark.shield.fill")
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(warningColor)
                        .accessibilityHidden(true)
                    Text("\(name) needs approval")
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(color(chrome.contentPrimary))
                        .lineLimit(1)
                    Image(systemName: "chevron.up")
                        .font(.system(size: 10, weight: .bold))
                        .foregroundStyle(color(chrome.contentSecondary))
                        .accessibilityHidden(true)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(Self.expandButtonAccessibilityLabel(agentName: name))
            .help("Expand permission prompt")

            Divider()
                .frame(height: 14)
                .overlay { color(chrome.divider) }

            Button("Deny") {
                onAction(.deny)
            }
            .buttonStyle(.plain)
            .font(.system(size: 11.5, weight: .semibold))
            .foregroundStyle(dangerColor)
            .disabled(isSubmitting)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 6)
        .floatingGlassCapsule(
            tint: warningColor.opacity(chrome.isDark ? 0.24 : 0.16),
            fallbackFill: color(chrome.surfaceRaised).opacity(0.96),
            fallbackStroke: warningColor.opacity(0.55),
            fallbackStrokeWidth: 0.75,
            fallbackShadowColor: .black.opacity(chrome.isDark ? 0.35 : 0.14),
            fallbackShadowRadius: 8,
            fallbackShadowY: 3,
            interactive: true
        )

        return Group {
            if #available(macOS 26, *) {
                GlassEffectContainer(spacing: 8) {
                    pillContent
                }
            } else {
                pillContent
            }
        }
    }

    // MARK: Expanded Permission Card

    private func expandedCard(for prompt: PermissionPrompt, state: DockState) -> some View {
        let shape = RoundedRectangle(cornerRadius: 10, style: .continuous)
        let activeError = state.validationError ?? errorMessage
        let rawHeader = prompt.title.trimmingCharacters(in: .whitespacesAndNewlines)
        let headerTitle = rawHeader.isEmpty
            ? resolvedAgentName(for: prompt)
            : TerminalURLPolicy.sanitizedDisplayString(rawHeader, maxScalars: WaitingAgentCandidate.maxTitleScalars)

        return VStack(alignment: .leading, spacing: 8) {
            // Header
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 7) {
                    permissionHeaderIdentity(for: prompt, headerTitle: headerTitle)
                    Spacer(minLength: 4)
                    permissionCollapseButton(for: prompt)
                }
                VStack(alignment: .leading, spacing: 5) {
                    HStack(spacing: 6) {
                        Image(systemName: "exclamationmark.shield.fill")
                            .font(.system(size: 12.5, weight: .semibold))
                            .foregroundStyle(warningColor)
                            .accessibilityHidden(true)

                        Text("Permission needed")
                            .font(.system(size: 10.5, weight: .semibold))
                            .foregroundStyle(warningColor)
                            .lineLimit(1)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(
                                Capsule(style: .continuous)
                                    .fill(warningColor.opacity(0.14))
                            )

                        Spacer(minLength: 2)
                        permissionCollapseButton(for: prompt)
                    }
                    Text(headerTitle)
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(color(chrome.contentPrimary))
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                    if !prompt.hasVerbatimRequest {
                        unverifiedBadge
                    }
                }
            }

            // Inline error banner
            if let activeError, !activeError.isEmpty {
                HStack(spacing: 6) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.system(size: 11))
                        .foregroundStyle(dangerColor)
                        .accessibilityHidden(true)
                    Text(activeError)
                        .font(.system(size: 11.5))
                        .foregroundStyle(color(chrome.contentPrimary))
                        .lineLimit(2)
                    Spacer(minLength: 4)
                    Button {
                        dockState.validationError = nil
                        onDismissError?()
                    } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(color(chrome.contentTertiary))
                            .accessibilityHidden(true)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(Self.dismissErrorButtonAccessibilityLabel)
                    .help("Dismiss error")
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .fill(dangerColor.opacity(0.14))
                )
            }

            // Verbatim Request Box (never uses AI summary or pane text for Allow context)
            verbatimRequestBox(for: prompt)

            // Inline Deny with Reason input
            if supportsPermissionActions && state.denyReasonOpen {
                denyReasonRow(for: prompt, state: state)
            }

            // Action Row
            actionRow(for: prompt, state: state)
        }
        .padding(11)
        .background(
            shape.fill(color(chrome.surfaceRaised).opacity(0.97))
        )
        .overlay {
            shape.strokeBorder(color(chrome.divider).opacity(0.9), lineWidth: 0.5)
        }
        .overlay {
            shape.strokeBorder(warningColor.opacity(0.38), lineWidth: 0.5)
        }
        .shadow(color: .black.opacity(chrome.isDark ? 0.36 : 0.14), radius: 12, y: 4)
        .frame(maxWidth: 560)
    }

    @ViewBuilder
    private func verbatimRequestBox(for prompt: PermissionPrompt) -> some View {
        let boxShape = RoundedRectangle(cornerRadius: 7, style: .continuous)
        if let verbatim = prompt.trimmedVerbatimRequest {
            let display = TerminalURLPolicy.escapedApprovalDisplayString(verbatim)
            VStack(alignment: .leading, spacing: 6) {
                ScrollView(.vertical) {
                    Text(display.text)
                        .font(.system(size: 11.5, design: .monospaced))
                        .foregroundStyle(color(chrome.contentPrimary))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.horizontal, 9)
                        .padding(.vertical, 7)
                }
                .frame(maxHeight: 110)
                .fixedSize(horizontal: false, vertical: true)
                .background(boxShape.fill(color(chrome.surface)))
                .overlay { boxShape.strokeBorder(color(chrome.stroke), lineWidth: 0.5) }

                if display.hadUnsafeScalars {
                    HStack(spacing: 5) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .font(.system(size: 10.5))
                            .foregroundStyle(warningColor)
                            .accessibilityHidden(true)
                        Text("Control or format characters are shown as escapes — inspect in terminal before approving.")
                            .font(.system(size: 11))
                            .foregroundStyle(color(chrome.contentSecondary))
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            }
        } else {
            HStack(spacing: 6) {
                Image(systemName: "eye")
                    .font(.system(size: 11))
                    .foregroundStyle(color(chrome.contentSecondary))
                    .accessibilityHidden(true)
                Text("Exact tool command unavailable — verify in terminal before approving")
                    .font(.system(size: 11.5))
                    .foregroundStyle(color(chrome.contentSecondary))
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 7)
            .background(boxShape.fill(color(chrome.surface)))
            .overlay { boxShape.strokeBorder(color(chrome.stroke), lineWidth: 0.5) }
        }
    }

    @ViewBuilder
    private func permissionHeaderIdentity(for prompt: PermissionPrompt, headerTitle: String) -> some View {
        Image(systemName: "exclamationmark.shield.fill")
            .font(.system(size: 12.5, weight: .semibold))
            .foregroundStyle(warningColor)
            .accessibilityHidden(true)

        Text("Permission needed")
            .font(.system(size: 10.5, weight: .semibold))
            .foregroundStyle(warningColor)
            .lineLimit(1)
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(
                Capsule(style: .continuous)
                    .fill(warningColor.opacity(0.14))
            )

        Text(headerTitle)
            .font(.system(size: 12, weight: .semibold))
            .foregroundStyle(color(chrome.contentPrimary))
            .lineLimit(1)

        if !prompt.hasVerbatimRequest {
            unverifiedBadge
        }
    }

    private var unverifiedBadge: some View {
        HStack(spacing: 3) {
            Image(systemName: "eye.slash")
                .font(.system(size: 9.5, weight: .semibold))
                .accessibilityHidden(true)
            Text("Unverified")
                .font(.system(size: 10, weight: .medium))
                .lineLimit(1)
        }
        .foregroundStyle(color(chrome.contentSecondary))
        .padding(.horizontal, 6)
        .padding(.vertical, 2)
        .background(
            Capsule(style: .continuous)
                .fill(color(chrome.control))
        )
        .help("Exact tool command unavailable — Allow is disabled until details arrive.")
    }

    private func permissionCollapseButton(for prompt: PermissionPrompt) -> some View {
        Button {
            dockState.adopt(prompt.identity)
            if dockState.denyReasonOpen {
                dockState.denyReasonOpen = false
                denyReasonFocused = false
                onFocusRequested?(false)
            }
            dockState.isCollapsed = true
        } label: {
            Image(systemName: "chevron.down")
                .font(.system(size: 11, weight: .bold))
                .foregroundStyle(color(chrome.contentSecondary))
                .frame(width: 22, height: 22)
                .contentShape(Rectangle())
                .accessibilityHidden(true)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Self.collapseButtonAccessibilityLabel)
        .help("Collapse permission dock")
    }

    private func denyReasonRow(for prompt: PermissionPrompt, state: DockState) -> some View {
        let draftBinding = Binding<String>(
            get: {
                dockState.identity == prompt.identity ? dockState.denyReasonDraft : ""
            },
            set: { newValue in
                dockState.adopt(prompt.identity)
                dockState.denyReasonDraft = newValue
                dockState.validationError = nil
            }
        )
        let byteCount = state.denyReasonDraft.utf8.count
        let fieldShape = RoundedRectangle(cornerRadius: 6, style: .continuous)

        return AdaptiveDenyReasonLayout(spacing: 6) {
            TextField("Tell the agent why or what to do instead…", text: draftBinding)
                .textFieldStyle(.plain)
                .font(.system(size: 12))
                .foregroundStyle(color(chrome.contentPrimary))
                .focused($denyReasonFocused)
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(fieldShape.fill(color(chrome.canvas)))
                .overlay { fieldShape.strokeBorder(color(chrome.strokeStrong), lineWidth: 0.5) }
                .onSubmit {
                    submitDenyWithReason(for: prompt)
                }
                .onExitCommand {
                    cancelDenyWithReason(for: prompt)
                }

            InlineWrappingRowLayout(horizontalSpacing: 6, verticalSpacing: 5) {
                if byteCount > 3500 {
                    Text("\(byteCount)/\(PermissionAction.maxDenialReasonBytes)")
                        .font(.system(size: 10.5, design: .monospaced))
                        .foregroundStyle(byteCount > PermissionAction.maxDenialReasonBytes ? dangerColor : color(chrome.contentSecondary))
                }

                Button("Send Denial") {
                    submitDenyWithReason(for: prompt)
                }
                .buttonStyle(.borderedProminent)
                .tint(dangerColor)
                .controlSize(.small)
                .disabled(isSubmitting)

                Button("Cancel") {
                    cancelDenyWithReason(for: prompt)
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .disabled(isSubmitting)
            }
        }
        .onAppear {
            denyReasonFocused = true
            onFocusRequested?(true)
        }
    }

    private func actionRow(for prompt: PermissionPrompt, state: DockState) -> some View {
        let canAllow = Self.canAllow(prompt) && !isSubmitting
        let canAllowSession = Self.canAllowForSession(prompt, supportsPermissionActions: supportsPermissionActions) && !isSubmitting

        return ViewThatFits(in: .horizontal) {
            HStack(spacing: 7) {
                actionButtons(for: prompt, state: state, canAllow: canAllow, canAllowSession: canAllowSession)
                Spacer(minLength: 4)
                if supportsInterrupt {
                    interruptActionButton
                }
            }

            InlineWrappingRowLayout(horizontalSpacing: 7, verticalSpacing: 6) {
                actionButtons(for: prompt, state: state, canAllow: canAllow, canAllowSession: canAllowSession)
                if supportsInterrupt {
                    interruptActionButton
                }
            }
        }
    }

    @ViewBuilder
    private func actionButtons(
        for prompt: PermissionPrompt,
        state: DockState,
        canAllow: Bool,
        canAllowSession: Bool
    ) -> some View {
        Button("Allow Once") {
            onAction(.allowOnce)
        }
        .buttonStyle(.borderedProminent)
        .tint(accentColor)
        .controlSize(.small)
        .disabled(!canAllow)
        .recordRenderedLabel("Allow Once")
        .help(
            Self.hasUnsafeApprovalScalars(prompt)
                ? "Contains escaped control characters — inspect in terminal before approving"
                : (prompt.hasVerbatimRequest ? "Allow this request once" : "Requires exact tool command from daemon")
        )

        if supportsPermissionActions {
            Button("Allow for Session") {
                onAction(.allowForSession)
            }
            .buttonStyle(.bordered)
            .controlSize(.small)
            .disabled(!canAllowSession)
            .recordRenderedLabel("Allow for Session")
            .help(
                Self.hasUnsafeApprovalScalars(prompt)
                    ? "Contains escaped control characters — inspect in terminal before approving"
                    : (prompt.hasVerbatimRequest ? "Allow similar requests for this session" : "Requires exact tool command from daemon")
            )
        }

        Button("Deny") {
            onAction(.deny)
        }
        .buttonStyle(.bordered)
        .controlSize(.small)
        .disabled(isSubmitting)
        .recordRenderedLabel("Deny")

        if supportsPermissionActions {
            let denyTitle = state.denyReasonOpen ? "Hide Reason" : "Deny with Reason…"
            Button(denyTitle) {
                dockState.adopt(prompt.identity)
                dockState.denyReasonOpen.toggle()
                dockState.validationError = nil
                let open = dockState.denyReasonOpen
                denyReasonFocused = open
                onFocusRequested?(open)
            }
            .buttonStyle(.plain)
            .font(.system(size: 11.5, weight: .medium))
            .foregroundStyle(color(chrome.contentSecondary))
            .disabled(isSubmitting)
            .recordRenderedLabel(denyTitle)
        }
    }

    private var interruptActionButton: some View {
        Button {
            onInterrupt()
        } label: {
            if isInterrupting {
                ProgressView()
                    .controlSize(.mini)
            } else {
                Text("Interrupt")
            }
        }
        .buttonStyle(.plain)
        .font(.system(size: 11.5, weight: .medium))
        .foregroundStyle(dangerColor)
        .disabled(isSubmitting || isInterrupting)
    }

    // MARK: Working Agent Interrupt Pill

    private var workingInterruptPill: some View {
        Group {
            if #available(macOS 26, *) {
                GlassEffectContainer(spacing: 6) {
                    workingInterruptPillRow
                }
            } else {
                workingInterruptPillRow
            }
        }
    }

    private var workingInterruptPillRow: some View {
        HStack(spacing: 6) {
            if let errorMessage, !errorMessage.isEmpty {
                HStack(spacing: 5) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.system(size: 10.5))
                        .foregroundStyle(dangerColor)
                        .accessibilityHidden(true)
                    Text(errorMessage)
                        .font(.system(size: 11))
                        .foregroundStyle(color(chrome.contentPrimary))
                        .lineLimit(1)
                    Button {
                        onDismissError?()
                    } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 9.5, weight: .semibold))
                            .foregroundStyle(color(chrome.contentTertiary))
                            .accessibilityHidden(true)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(Self.dismissErrorButtonAccessibilityLabel)
                    .help("Dismiss error")
                }
                .padding(.horizontal, 9)
                .padding(.vertical, 5)
                .floatingGlassCapsule(
                    tint: dangerColor.opacity(chrome.isDark ? 0.24 : 0.16),
                    fallbackFill: color(chrome.surfaceRaised).opacity(0.94),
                    fallbackStroke: dangerColor.opacity(0.4),
                    fallbackStrokeWidth: 0.5,
                    interactive: true
                )
            }

            Button {
                onInterrupt()
            } label: {
                HStack(spacing: 5) {
                    if isInterrupting {
                        ProgressView()
                            .controlSize(.mini)
                    } else {
                        Image(systemName: "stop.circle.fill")
                            .font(.system(size: 11.5, weight: .semibold))
                            .foregroundStyle(dangerColor)
                            .accessibilityHidden(true)
                    }
                    Text(isInterrupting ? "Interrupting…" : "Interrupt")
                        .font(.system(size: 11.5, weight: .medium))
                        .foregroundStyle(color(chrome.contentPrimary))
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
                .floatingGlassCapsule(
                    tint: color(chrome.surfaceRaised).opacity(chrome.isDark ? 0.35 : 0.48),
                    fallbackFill: color(chrome.surfaceRaised).opacity(0.92),
                    fallbackStroke: color(chrome.divider),
                    fallbackStrokeWidth: 0.5,
                    fallbackShadowColor: .black.opacity(chrome.isDark ? 0.3 : 0.12),
                    fallbackShadowRadius: 6,
                    fallbackShadowY: 2,
                    interactive: true
                )
            }
            .buttonStyle(.plain)
            .disabled(isInterrupting)
        }
    }

    // MARK: Actions

    private func submitDenyWithReason(for prompt: PermissionPrompt) {
        dockState.adopt(prompt.identity)
        switch PermissionAction.sanitizeDenialReason(dockState.denyReasonDraft) {
        case .success(let clean):
            dockState.validationError = nil
            dockState.denyReasonOpen = false
            dockState.denyReasonDraft = ""
            denyReasonFocused = false
            onFocusRequested?(false)
            onAction(.denyWithReason(clean))
        case .failure(let err):
            dockState.validationError = err.localizedDescription
        }
    }

    private func cancelDenyWithReason(for prompt: PermissionPrompt) {
        dockState.adopt(prompt.identity)
        dockState.denyReasonOpen = false
        dockState.validationError = nil
        denyReasonFocused = false
        onFocusRequested?(false)
    }
}

/// Wraps action controls across multiple rows when narrow widths cannot fit them on one line.
private struct InlineWrappingRowLayout: SwiftUI.Layout {
    var horizontalSpacing: CGFloat = 7
    var verticalSpacing: CGFloat = 6

    private func computeRows(maxWidth: CGFloat, subviews: Subviews) -> (rows: [[(index: Int, size: CGSize)]], totalHeight: CGFloat, maxRowWidth: CGFloat) {
        let limit = maxWidth.isFinite ? max(0, maxWidth) : CGFloat.greatestFiniteMagnitude
        var rows: [[(index: Int, size: CGSize)]] = []
        var current: [(index: Int, size: CGSize)] = []
        var currentWidth: CGFloat = 0
        var rowHeight: CGFloat = 0
        var totalHeight: CGFloat = 0
        var maxRowWidth: CGFloat = 0

        for idx in subviews.indices {
            let natural = subviews[idx].sizeThatFits(.unspecified)
            let itemSize: CGSize
            if natural.width > limit && limit.isFinite && limit > 0 {
                itemSize = subviews[idx].sizeThatFits(ProposedViewSize(width: limit, height: nil))
            } else {
                itemSize = natural
            }
            let needed = current.isEmpty ? itemSize.width : currentWidth + horizontalSpacing + itemSize.width
            if !current.isEmpty && needed > limit {
                rows.append(current)
                totalHeight += rowHeight + verticalSpacing
                maxRowWidth = max(maxRowWidth, currentWidth)
                current = [(idx, itemSize)]
                currentWidth = itemSize.width
                rowHeight = itemSize.height
            } else {
                current.append((idx, itemSize))
                currentWidth = needed
                rowHeight = max(rowHeight, itemSize.height)
            }
        }
        if !current.isEmpty {
            rows.append(current)
            totalHeight += rowHeight
            maxRowWidth = max(maxRowWidth, currentWidth)
        }
        return (rows, totalHeight, maxRowWidth)
    }

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let width = proposal.width ?? .infinity
        let layout = computeRows(maxWidth: width, subviews: subviews)
        let resolvedWidth = width.isFinite ? min(width, max(layout.maxRowWidth, 0)) : layout.maxRowWidth
        return CGSize(width: resolvedWidth, height: layout.totalHeight)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        let layout = computeRows(maxWidth: bounds.width, subviews: subviews)
        var y = bounds.minY
        for row in layout.rows {
            var x = bounds.minX
            let rowHeight = row.map(\.size.height).max() ?? 0
            for item in row {
                let yOffset = (rowHeight - item.size.height) / 2
                subviews[item.index].place(
                    at: CGPoint(x: x, y: y + yOffset),
                    anchor: .topLeading,
                    proposal: ProposedViewSize(width: item.size.width, height: item.size.height)
                )
                x += item.size.width + horizontalSpacing
            }
            y += rowHeight + verticalSpacing
        }
    }
}

/// Keeps the denial TextField as a single view instance (preserving `@FocusState` on resize),
/// placing the action buttons alongside it when wide and stacking them below when narrow.
private struct AdaptiveDenyReasonLayout: SwiftUI.Layout {
    var spacing: CGFloat = 6
    private static let minInlineFieldWidth: CGFloat = 140

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        guard subviews.count == 2 else { return .zero }
        let width = proposal.width ?? .infinity
        let buttonsIdeal = subviews[1].sizeThatFits(.unspecified)
        let fieldIdeal = subviews[0].sizeThatFits(.unspecified)
        if width.isFinite && width >= Self.minInlineFieldWidth + spacing + buttonsIdeal.width {
            let fieldWidth = max(0, width - spacing - buttonsIdeal.width)
            let fieldSize = subviews[0].sizeThatFits(ProposedViewSize(width: fieldWidth, height: nil))
            return CGSize(width: width, height: max(fieldSize.height, buttonsIdeal.height))
        }
        if !width.isFinite {
            return CGSize(
                width: fieldIdeal.width + spacing + buttonsIdeal.width,
                height: max(fieldIdeal.height, buttonsIdeal.height)
            )
        }
        let fieldSize = subviews[0].sizeThatFits(ProposedViewSize(width: width, height: nil))
        let buttonsSize = subviews[1].sizeThatFits(ProposedViewSize(width: width, height: nil))
        return CGSize(width: width, height: fieldSize.height + spacing + buttonsSize.height)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        guard subviews.count == 2 else { return }
        let buttonsIdeal = subviews[1].sizeThatFits(.unspecified)
        if bounds.width >= Self.minInlineFieldWidth + spacing + buttonsIdeal.width {
            let fieldWidth = max(0, bounds.width - spacing - buttonsIdeal.width)
            let fieldSize = subviews[0].sizeThatFits(ProposedViewSize(width: fieldWidth, height: nil))
            let rowHeight = max(fieldSize.height, buttonsIdeal.height)
            subviews[0].place(
                at: CGPoint(x: bounds.minX, y: bounds.minY + (rowHeight - fieldSize.height) / 2),
                anchor: .topLeading,
                proposal: ProposedViewSize(width: fieldWidth, height: fieldSize.height)
            )
            subviews[1].place(
                at: CGPoint(x: bounds.minX + fieldWidth + spacing, y: bounds.minY + (rowHeight - buttonsIdeal.height) / 2),
                anchor: .topLeading,
                proposal: ProposedViewSize(width: buttonsIdeal.width, height: buttonsIdeal.height)
            )
        } else {
            let fieldSize = subviews[0].sizeThatFits(ProposedViewSize(width: bounds.width, height: nil))
            let buttonsSize = subviews[1].sizeThatFits(ProposedViewSize(width: bounds.width, height: nil))
            subviews[0].place(
                at: CGPoint(x: bounds.minX, y: bounds.minY),
                anchor: .topLeading,
                proposal: ProposedViewSize(width: bounds.width, height: fieldSize.height)
            )
            subviews[1].place(
                at: CGPoint(x: bounds.minX, y: bounds.minY + fieldSize.height + spacing),
                anchor: .topLeading,
                proposal: ProposedViewSize(width: bounds.width, height: buttonsSize.height)
            )
        }
    }
}
