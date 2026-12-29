import Foundation

/// Unique identity of a permission prompt scoped to its daemon (`PaneKey`) and prompt id.
struct PromptIdentity: Hashable, Sendable {
    let pane: PaneKey
    let id: UInt64
}

/// Active permission prompt for a pane, preserving the daemon's un-summarized `request` text.
struct PermissionPrompt: Identifiable, Equatable, Sendable {
    let pane: PaneKey
    let id: UInt64
    var title: String
    var body: String
    /// Exact un-summarized tool/command text from `Event::NotifyPrompt` / `Response::PendingPrompt`.
    /// Never synthesized from `body`, AI summaries, or pane output.
    var verbatimRequest: String?
    var receivedAt: Date

    init(
        pane: PaneKey,
        id: UInt64,
        title: String,
        body: String,
        verbatimRequest: String? = nil,
        receivedAt: Date = Date()
    ) {
        self.pane = pane
        self.id = id
        self.title = title
        self.body = body
        self.verbatimRequest = verbatimRequest
        self.receivedAt = receivedAt
    }

    var identity: PromptIdentity {
        PromptIdentity(pane: pane, id: id)
    }

    /// Trimmed exact un-summarized tool/command text, or `nil` when absent/blank.
    var trimmedVerbatimRequest: String? {
        guard let trimmed = verbatimRequest?.trimmingCharacters(in: .whitespacesAndNewlines),
              !trimmed.isEmpty else { return nil }
        return trimmed
    }

    /// True iff exact un-summarized tool/command text is available for safe Allow review.
    var hasVerbatimRequest: Bool {
        trimmedVerbatimRequest != nil
    }
}

/// Extended permission action (`thurm_proto::PermissionAction`, `CAP_PERMISSION_ACTIONS`).
enum PermissionAction: Equatable, Sendable {
    case allowOnce
    case allowForSession
    case deny
    case denyWithReason(String)

    var wireJSON: Any {
        switch self {
        case .allowOnce:
            return "AllowOnce"
        case .allowForSession:
            return "AllowForSession"
        case .deny:
            return "Deny"
        case .denyWithReason(let reason):
            return ["DenyWithReason": ["reason": reason]]
        }
    }

    var isAllow: Bool {
        self == .allowOnce || self == .allowForSession
    }

    /// Matches `thurmd::agents::sanitize_denial_reason` (`agents.rs:1159-1172`):
    /// normalizes CR/LF to space, rejects remaining C0+C1 control chars, trims whitespace,
    /// and rejects empty or > 4096 UTF-8 bytes.
    static let maxDenialReasonBytes = 4096

    enum DenialReasonError: Error, Equatable, LocalizedError, Sendable {
        case empty
        case controlCharacters
        case tooLong

        var errorDescription: String? {
            switch self {
            case .empty:
                return "Enter a reason before sending."
            case .controlCharacters:
                return "Denial reason cannot contain control characters."
            case .tooLong:
                return "Denial reason is too long (maximum 4096 bytes)."
            }
        }
    }

    static func sanitizeDenialReason(_ raw: String) -> Result<String, DenialReasonError> {
        let normalized = raw
            .replacingOccurrences(of: "\r\n", with: " ")
            .replacingOccurrences(of: "\r", with: " ")
            .replacingOccurrences(of: "\n", with: " ")
        if normalized.unicodeScalars.contains(where: { isControlScalar($0) }) {
            return .failure(.controlCharacters)
        }
        let trimmed = normalized.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return .failure(.empty)
        }
        guard trimmed.utf8.count <= maxDenialReasonBytes else {
            return .failure(.tooLong)
        }
        return .success(trimmed)
    }

    /// Matches Rust `char::is_control`: C0 (`U+0000..=U+001F`), DEL (`U+007F`), and C1 (`U+0080..=U+009F`).
    private static func isControlScalar(_ scalar: Unicode.Scalar) -> Bool {
        let v = scalar.value
        return v <= 0x1F || v == 0x7F || (v >= 0x80 && v <= 0x9F)
    }
}

/// Outcome of interrupting a working agent (`Request::InterruptAgent`, `CAP_AGENT_INTERRUPT`).
enum InterruptOutcome: Equatable, Sendable {
    case interrupted
    case unsupported
    case attachedTerminal
    case noWorkingAgent
    case paneExited
    case unreachable
    case failed(String)

    var userMessage: String? {
        switch self {
        case .interrupted:
            return nil
        case .unsupported:
            return "This daemon does not support agent interrupt."
        case .attachedTerminal:
            return "Pane input belongs to an attached terminal."
        case .noWorkingAgent:
            return "No working agent in pane."
        case .paneExited:
            return "Pane is no longer running."
        case .unreachable:
            return "Daemon is not reachable."
        case .failed(let message):
            return message
        }
    }
}

/// Typed errors for `GetPendingPrompt` and `AnswerPermissionWith` requests.
enum PermissionRequestError: Error, Equatable, LocalizedError, Sendable {
    case unsupported
    case unreachable
    case stalePrompt
    case sessionApprovalUnsupported
    case denialReasonUnsupported
    case attachedTerminal
    case invalidDenialReason(String)
    case daemonError(String)

    var errorDescription: String? {
        switch self {
        case .unsupported:
            return "This daemon does not support this permission action."
        case .unreachable:
            return "Daemon is not connected."
        case .stalePrompt:
            return "That permission prompt is no longer showing."
        case .sessionApprovalUnsupported:
            return "This permission prompt does not offer session approval."
        case .denialReasonUnsupported:
            return "This permission prompt does not accept a denial reason."
        case .attachedTerminal:
            return "Pane input belongs to an attached terminal."
        case .invalidDenialReason(let reason):
            return reason
        case .daemonError(let message):
            return message
        }
    }

    static func fromDaemonError(_ message: String) -> PermissionRequestError {
        let lower = message.lowercased()
        if lower.contains("no longer showing") || lower.contains("no such pane") {
            return .stalePrompt
        }
        if lower.contains("attached terminal") {
            return .attachedTerminal
        }
        if lower.contains("does not offer session approval") {
            return .sessionApprovalUnsupported
        }
        if lower.contains("does not accept a denial reason") {
            return .denialReasonUnsupported
        }
        if lower.contains("invalid denial reason") || lower.contains("denial reason is too long") {
            return .invalidDenialReason(message)
        }
        if lower.contains("does not know") || lower.contains("unknown request") || lower.contains("does not support") {
            return .unsupported
        }
        return .daemonError(message)
    }
}
