import Foundation

/// Routes file previews and web/file links to the bundled (or user-installed) Leaf plugin when
/// Leaf is active on the pane's daemon host.
enum LeafViewer {
    struct Action: Equatable, Sendable {
        let name: String
        let argsJSON: String
    }

    /// Returns the Leaf action to open/preview a file path on the target host, or `nil` when Leaf
    /// is not available there.
    static func fileAction(
        path: String,
        hasAction: (String) -> Bool
    ) -> Action? {
        let trimmed = path.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !trimmed.contains("\0"), !trimmed.hasSuffix("/") else { return nil }
        let ext = URL(fileURLWithPath: trimmed).pathExtension.lowercased()
        let actionName: String
        if ext == "excalidraw", hasAction("leaf.board") {
            actionName = "leaf.board"
        } else if (ext == "diff" || ext == "patch"), hasAction("leaf.diff") {
            actionName = "leaf.diff"
        } else if hasAction("leaf.open") {
            actionName = "leaf.open"
        } else {
            return nil
        }
        return Action(name: actionName, argsJSON: JSON.encode(["target": trimmed]))
    }

    /// Resolves a `FilePreviewRequest` to a Leaf action on its pane's host, or `nil` when Leaf is
    /// unavailable or the reference is not a previewable file.
    static func fileAction(
        for request: FilePreviewRequest,
        hasAction: (String) -> Bool
    ) -> Action? {
        guard hasAction("leaf.open") || hasAction("leaf.board") || hasAction("leaf.diff") else {
            return nil
        }
        let resolvedPath: String
        if request.isRemote {
            guard let paths = try? request.reference.remotePaths(),
                  let target = paths.last ?? paths.first
            else { return nil }
            resolvedPath = target
        } else {
            guard let url = try? request.reference.localFile(cwd: request.cwd, isRemote: false) else {
                return nil
            }
            resolvedPath = url.path
        }
        return fileAction(path: resolvedPath, hasAction: hasAction)
    }

    /// Returns the Leaf action to open an `http` / `https` URL on the target host, or `nil` when
    /// the URL is not HTTP(S) or Leaf is not active on that host.
    ///
    /// GitHub PR/issue URLs route to `leaf.pr`; websites prefer Leaf's WebKit website view
    /// (`leaf.browser`), falling back to `leaf.open` (reader mode) on hosts without `leaf.browser`.
    static func webLinkAction(
        url: URL,
        hasAction: (String) -> Bool
    ) -> Action? {
        guard let scheme = url.scheme?.lowercased(), scheme == "http" || scheme == "https" else {
            return nil
        }
        let raw = url.absoluteString
        if isGitHubPROrIssue(url), hasAction("leaf.pr") {
            return Action(name: "leaf.pr", argsJSON: JSON.encode(["target": raw]))
        }
        if hasAction("leaf.browser") {
            return Action(name: "leaf.browser", argsJSON: JSON.encode(["url": raw]))
        }
        guard hasAction("leaf.open") else { return nil }
        return Action(name: "leaf.open", argsJSON: JSON.encode(["target": raw]))
    }

    /// Returns `leaf.browser` (website view) for an `http` / `https` URL when available on the
    /// target host.
    static func browserAction(
        url: URL,
        hasAction: (String) -> Bool
    ) -> Action? {
        guard let scheme = url.scheme?.lowercased(), scheme == "http" || scheme == "https",
              hasAction("leaf.browser")
        else { return nil }
        return Action(name: "leaf.browser", argsJSON: JSON.encode(["url": url.absoluteString]))
    }

    /// Returns `leaf.open` (reader view) for an `http` / `https` URL when available on the target
    /// host.
    static func readerAction(
        url: URL,
        hasAction: (String) -> Bool
    ) -> Action? {
        guard let scheme = url.scheme?.lowercased(), scheme == "http" || scheme == "https",
              hasAction("leaf.open")
        else { return nil }
        return Action(name: "leaf.open", argsJSON: JSON.encode(["target": url.absoluteString]))
    }

    /// Matches `https://github.com/<owner>/<repo>/pull/<number>` and `/issues/<number>`.
    static func isGitHubPROrIssue(_ url: URL) -> Bool {
        guard let host = url.host?.lowercased(),
              host == "github.com" || host == "www.github.com"
        else { return false }
        let parts = url.pathComponents.filter { $0 != "/" }
        guard parts.count >= 4 else { return false }
        let kind = parts[2]
        guard kind == "pull" || kind == "issues" else { return false }
        return !parts[3].isEmpty && parts[3].allSatisfy(\.isNumber)
    }
}
