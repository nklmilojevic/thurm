import AppKit
import SwiftUI

// MARK: - Tone Palette Mapping

@MainActor
extension PluginBadgeTone {
    func nsColor(in chrome: ChromePalette) -> NSColor {
        switch self {
        case .neutral: return chrome.contentSecondary
        case .accent: return chrome.accent
        case .success: return chrome.success
        case .warning: return chrome.warning
        case .danger: return chrome.danger
        }
    }

    func color(in chrome: ChromePalette) -> Color {
        Color(nsColor: nsColor(in: chrome))
    }

    func textColor(in chrome: ChromePalette, defaultPrimary: Bool = false) -> Color {
        switch self {
        case .neutral:
            return Color(nsColor: defaultPrimary ? chrome.contentPrimary : chrome.contentSecondary)
        default:
            return Color(nsColor: nsColor(in: chrome))
        }
    }

    func pillFillNSColor(in chrome: ChromePalette) -> NSColor {
        switch self {
        case .neutral:
            return chrome.control
        default:
            return nsColor(in: chrome).withAlphaComponent(chrome.isDark ? 0.16 : 0.12)
        }
    }

    func pillStrokeNSColor(in chrome: ChromePalette) -> NSColor {
        switch self {
        case .neutral:
            return chrome.stroke
        default:
            return nsColor(in: chrome).withAlphaComponent(chrome.isDark ? 0.34 : 0.28)
        }
    }
}

// MARK: - Safe Markdown Parser & Renderer

enum PluginWidgetMarkdown {
    enum InlineSpan: Equatable, Sendable {
        case text(String)
        case bold(String)
        case italic(String)
        case code(String)
        case link(label: String, url: URL)
    }

    enum Block: Equatable, Sendable {
        case heading(level: Int, spans: [InlineSpan])
        case bullet(spans: [InlineSpan])
        case paragraph(spans: [InlineSpan])
    }

    struct IdentifiedBlock: Identifiable, Equatable, Sendable {
        let id: String
        let block: Block
    }

    private static let maxCachedMarkdownEntries = 64
    @MainActor private static var parsedCache: [Data: [IdentifiedBlock]] = [:]
    @MainActor private static var cacheInsertionOrder: [Data] = []
    @MainActor private(set) static var cacheMissParseCountForTesting: Int = 0

    @MainActor
    static func resetCacheForTesting() {
        parsedCache.removeAll()
        cacheInsertionOrder.removeAll()
        cacheMissParseCountForTesting = 0
    }

    @MainActor
    static func cachedIdentifiedBlocks(for raw: String) -> [IdentifiedBlock] {
        if raw.utf8.count <= PluginWidgetBounds.maxMarkdownBytes {
            let rawKey = Data(raw.utf8)
            if let cached = parsedCache[rawKey] {
                return cached
            }
        }
        let sanitized = PluginWidgetSanitizer.sanitizeText(
            raw,
            allowMultiline: true,
            maxBytes: PluginWidgetBounds.maxMarkdownBytes
        )
        let cacheKey = Data(sanitized.utf8)
        if let cached = parsedCache[cacheKey] {
            return cached
        }
        cacheMissParseCountForTesting += 1
        let identified = identify(parseSanitized(sanitized))
        if parsedCache.count >= maxCachedMarkdownEntries, let oldest = cacheInsertionOrder.first {
            cacheInsertionOrder.removeFirst()
            parsedCache.removeValue(forKey: oldest)
        }
        parsedCache[cacheKey] = identified
        cacheInsertionOrder.append(cacheKey)
        return identified
    }

    @MainActor
    static var cacheEntryCountForTesting: Int { parsedCache.count }

    static func identify(_ blocks: [Block]) -> [IdentifiedBlock] {
        var counts: [String: Int] = [:]
        counts.reserveCapacity(blocks.count)
        return blocks.map { block in
            let base = blockKey(block)
            let occurrence = counts[base, default: 0]
            counts[base] = occurrence + 1
            let id = "\(occurrence):\(base)"
            return IdentifiedBlock(id: id, block: block)
        }
    }

    private static func blockKey(_ block: Block) -> String {
        switch block {
        case .heading(let level, let spans):
            return "h\(level):\(spanSummary(spans))"
        case .bullet(let spans):
            return "b:\(spanSummary(spans))"
        case .paragraph(let spans):
            return "p:\(spanSummary(spans))"
        }
    }

    private static func spanSummary(_ spans: [InlineSpan]) -> String {
        var out = ""
        for span in spans {
            switch span {
            case .text(let s), .bold(let s), .italic(let s), .code(let s):
                out.append(s)
            case .link(let label, let url):
                out.append(label)
                out.append("|")
                out.append(url.absoluteString)
            }
            if out.count >= 64 {
                break
            }
        }
        return String(out.prefix(64))
    }

    static func parse(_ raw: String) -> [Block] {
        let sanitized = PluginWidgetSanitizer.sanitizeText(
            raw,
            allowMultiline: true,
            maxBytes: PluginWidgetBounds.maxMarkdownBytes
        )
        return parseSanitized(sanitized)
    }

    private static func parseSanitized(_ sanitized: String) -> [Block] {
        guard !sanitized.isEmpty else { return [] }

        let lines = sanitized.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        var blocks: [Block] = []
        var paragraphBuffer: [String] = []

        func flushParagraph() {
            guard !paragraphBuffer.isEmpty else { return }
            let joined = paragraphBuffer.joined(separator: " ")
            let spans = parseInline(joined)
            if !spans.isEmpty {
                blocks.append(.paragraph(spans: spans))
            }
            paragraphBuffer.removeAll(keepingCapacity: true)
        }

        for line in lines {
            let trimmed = line.trimmingCharacters(in: CharacterSet(charactersIn: " \t"))
            if trimmed.isEmpty {
                flushParagraph()
                continue
            }
            if trimmed.hasPrefix("### ") {
                flushParagraph()
                blocks.append(.heading(level: 3, spans: parseInline(String(trimmed.dropFirst(4)))))
            } else if trimmed.hasPrefix("## ") {
                flushParagraph()
                blocks.append(.heading(level: 2, spans: parseInline(String(trimmed.dropFirst(3)))))
            } else if trimmed.hasPrefix("# ") {
                flushParagraph()
                blocks.append(.heading(level: 1, spans: parseInline(String(trimmed.dropFirst(2)))))
            } else if trimmed.hasPrefix("- ") || trimmed.hasPrefix("* ") {
                flushParagraph()
                blocks.append(.bullet(spans: parseInline(String(trimmed.dropFirst(2)))))
            } else {
                paragraphBuffer.append(trimmed)
            }
        }
        flushParagraph()
        return blocks
    }

    static func parseInline(_ raw: String) -> [InlineSpan] {
        var spans: [InlineSpan] = []
        var buffer = ""
        var index = raw.startIndex

        func flushBuffer() {
            if !buffer.isEmpty {
                spans.append(.text(buffer))
                buffer.removeAll(keepingCapacity: true)
            }
        }

        while index < raw.endIndex {
            // Link: [label](url)
            if raw[index] == "[",
               let closeBracket = raw[raw.index(after: index)...].firstIndex(of: "]"),
               raw.index(after: closeBracket) < raw.endIndex,
               raw[raw.index(after: closeBracket)] == "(",
               let closeParen = raw[raw.index(after: raw.index(after: closeBracket))...].firstIndex(of: ")")
            {
                let label = String(raw[raw.index(after: index)..<closeBracket])
                let urlStart = raw.index(after: raw.index(after: closeBracket))
                let href = String(raw[urlStart..<closeParen])
                flushBuffer()
                if let safeURL = PluginWidgetSanitizer.sanitizeURL(href), !label.isEmpty {
                    spans.append(.link(label: label, url: safeURL))
                } else {
                    // Invalid/unsafe URL scheme renders strictly as inert plain text.
                    spans.append(.text("[\(label)](\(href))"))
                }
                index = raw.index(after: closeParen)
                continue
            }

            // Bold: **text**
            if raw[index...].hasPrefix("**") {
                let contentStart = raw.index(index, offsetBy: 2)
                if let endRange = raw.range(of: "**", range: contentStart..<raw.endIndex),
                   endRange.lowerBound > contentStart
                {
                    flushBuffer()
                    spans.append(.bold(String(raw[contentStart..<endRange.lowerBound])))
                    index = endRange.upperBound
                    continue
                }
            }

            // Inline code: `text`
            if raw[index] == "`" {
                let contentStart = raw.index(after: index)
                if let end = raw[contentStart...].firstIndex(of: "`"), end > contentStart {
                    flushBuffer()
                    spans.append(.code(String(raw[contentStart..<end])))
                    index = raw.index(after: end)
                    continue
                }
            }

            // Italic: *text*
            if raw[index] == "*" {
                let contentStart = raw.index(after: index)
                if let end = raw[contentStart...].firstIndex(of: "*"), end > contentStart {
                    flushBuffer()
                    spans.append(.italic(String(raw[contentStart..<end])))
                    index = raw.index(after: end)
                    continue
                }
            }

            buffer.append(raw[index])
            index = raw.index(after: index)
        }
        flushBuffer()
        return spans
    }
}

@MainActor
private struct PluginWidgetMarkdownView: View {
    let blocks: [PluginWidgetMarkdown.IdentifiedBlock]
    let chrome: ChromePalette
    let onOpenURL: (URL) -> Void

    init(text: String, chrome: ChromePalette, onOpenURL: @escaping (URL) -> Void) {
        self.blocks = PluginWidgetMarkdown.cachedIdentifiedBlocks(for: text)
        self.chrome = chrome
        self.onOpenURL = onOpenURL
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            ForEach(blocks) { entry in
                switch entry.block {
                case .heading(let level, let spans):
                    let size: CGFloat = level == 1 ? 13.5 : (level == 2 ? 12.5 : 12)
                    Text(attributed(spans, baseSize: size, boldDefault: true))
                        .fixedSize(horizontal: false, vertical: true)
                case .bullet(let spans):
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Text("•")
                            .font(.system(size: 11.5, weight: .semibold))
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        Text(attributed(spans, baseSize: 11.5, boldDefault: false))
                            .fixedSize(horizontal: false, vertical: true)
                    }
                case .paragraph(let spans):
                    Text(attributed(spans, baseSize: 11.5, boldDefault: false))
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .environment(\.openURL, OpenURLAction { url in
            guard let safeURL = PluginWidgetSanitizer.sanitizeURL(url.absoluteString) else {
                return .discarded
            }
            onOpenURL(safeURL)
            return .handled
        })
    }

    private func attributed(_ spans: [PluginWidgetMarkdown.InlineSpan], baseSize: CGFloat, boldDefault: Bool) -> AttributedString {
        var result = AttributedString()
        for span in spans {
            switch span {
            case .text(let s):
                var part = AttributedString(s)
                part[AttributeScopes.SwiftUIAttributes.FontAttribute.self] = .system(size: baseSize, weight: boldDefault ? .semibold : .regular)
                part[AttributeScopes.SwiftUIAttributes.ForegroundColorAttribute.self] = Color(nsColor: chrome.contentPrimary)
                result.append(part)
            case .bold(let s):
                var part = AttributedString(s)
                part[AttributeScopes.SwiftUIAttributes.FontAttribute.self] = .system(size: baseSize, weight: .semibold)
                part[AttributeScopes.SwiftUIAttributes.ForegroundColorAttribute.self] = Color(nsColor: chrome.contentPrimary)
                result.append(part)
            case .italic(let s):
                var part = AttributedString(s)
                part[AttributeScopes.SwiftUIAttributes.FontAttribute.self] = .system(size: baseSize, weight: boldDefault ? .semibold : .regular).italic()
                part[AttributeScopes.SwiftUIAttributes.ForegroundColorAttribute.self] = Color(nsColor: chrome.contentPrimary)
                result.append(part)
            case .code(let s):
                var part = AttributedString(s)
                part[AttributeScopes.SwiftUIAttributes.FontAttribute.self] = .system(size: max(10.5, baseSize - 0.5), design: .monospaced)
                part[AttributeScopes.SwiftUIAttributes.ForegroundColorAttribute.self] = Color(nsColor: chrome.accent)
                part[AttributeScopes.SwiftUIAttributes.BackgroundColorAttribute.self] = Color(nsColor: chrome.control)
                result.append(part)
            case .link(let label, let url):
                var part = AttributedString(label)
                part[AttributeScopes.SwiftUIAttributes.FontAttribute.self] = .system(size: baseSize, weight: .medium)
                part[AttributeScopes.SwiftUIAttributes.ForegroundColorAttribute.self] = Color(nsColor: chrome.accent)
                part[AttributeScopes.SwiftUIAttributes.UnderlineStyleAttribute.self] = .single
                part[AttributeScopes.FoundationAttributes.LinkAttribute.self] = url
                result.append(part)
            }
        }
        return result
    }
}

// MARK: - Stable Widget Identities

struct StablePluginElement<Element>: Identifiable {
    let id: String
    let element: Element
}

enum PluginWidgetIdentity {
    static func stableNodes(_ nodes: [PluginWidgetNode]) -> [StablePluginElement<PluginWidgetNode>] {
        disambiguate(nodes) { nodeBaseKey($0, depth: 0) }
    }

    static func stableListItems(_ items: [PluginListItem]) -> [StablePluginElement<PluginListItem>] {
        disambiguate(items) { item in
            if let explicit = item.id, !explicit.isEmpty {
                return "id:\(explicit)"
            }
            let sub = item.subtitle ?? ""
            return "item:\(item.title.utf8.count):\(item.title):\(sub)"
        }
    }

    private static func disambiguate<T>(
        _ items: [T],
        baseKey: (T) -> String
    ) -> [StablePluginElement<T>] {
        var counts: [String: Int] = [:]
        counts.reserveCapacity(items.count)
        return items.map { item in
            let base = baseKey(item)
            let occurrence = counts[base, default: 0]
            counts[base] = occurrence + 1
            let id = "\(occurrence):\(base)"
            return StablePluginElement(id: id, element: item)
        }
    }

    private static func nodeBaseKey(_ node: PluginWidgetNode, depth: Int) -> String {
        switch node {
        case .section(let title, _):
            return "section:\(title ?? "")"
        case .row(let children):
            return rowIdentityKey(children, depth: depth)
        case .text(let text, _, let style, _):
            return "text:\(style.rawValue):\(String(text.prefix(48)))"
        case .markdown(let text):
            return "markdown:\(String(text.prefix(48)))"
        case .keyValue(let key, _, _, _):
            return "kv:\(key)"
        case .progress(_, _, let label, _, let style, _):
            return "progress:\(style.rawValue):\(label ?? "")"
        case .list(let title, _, _):
            return "list:\(title ?? "")"
        case .button(let id, let label, _, _, _, _):
            return "button:\(id.isEmpty ? label : id)"
        case .table(let id, let columns, _, _, _, _):
            return "table:\(id ?? columns.map(\.id).joined(separator: ","))"
        case .tabs(let id, _, _):
            return "tabs:\(id)"
        case .code(_, let lang, let startLine):
            return "code:\(lang ?? ""):\(startLine ?? 1)"
        case .diff(_, let path):
            return "diff:\(path ?? "")"
        case .stats(let items):
            return "stats:\(items.map(\.label).joined(separator: ","))"
        case .badge(let text, _, _):
            return "badge:\(text)"
        case .input(let id, _, _, _):
            return "input:\(id)"
        case .unknown:
            return "unknown"
        }
    }

    private static func rowIdentityKey(_ children: [PluginWidgetNode], depth: Int) -> String {
        guard depth < PluginWidgetBounds.maxDepth, !children.isEmpty else {
            return "row"
        }
        let childKeys = children.map { child -> String in
            let key = rowChildIdentityKey(child, depth: depth + 1)
            return "\(key.utf8.count):\(key)"
        }.joined(separator: ",")
        return "row(\(children.count))[\(childKeys)]"
    }

    /// Derives child identity inside a `.row` from stable semantic identifiers (button IDs,
    /// progress labels, key-value keys, section/list titles) while using only structural roles
    /// for volatile text/markdown nodes so live status text updates do not replace the row.
    private static func rowChildIdentityKey(_ node: PluginWidgetNode, depth: Int) -> String {
        switch node {
        case .section(let title, _):
            return "section:\(title ?? "")"
        case .row(let children):
            return rowIdentityKey(children, depth: depth)
        case .text(_, _, let style, let multiline):
            return "text:\(style.rawValue):\(multiline ? "m" : "s")"
        case .markdown:
            return "markdown"
        case .keyValue(let key, _, _, _):
            return "kv:\(key)"
        case .progress(_, _, let label, _, let style, _):
            return "progress:\(style.rawValue):\(label ?? "")"
        case .list(let title, _, _):
            return "list:\(title ?? "")"
        case .button(let id, let label, _, _, _, _):
            return "button:\(id.isEmpty ? label : id)"
        case .table(let id, let columns, _, _, _, _):
            return "table:\(id ?? String(columns.count))"
        case .tabs(let id, _, _):
            return "tabs:\(id)"
        case .code(_, let lang, _):
            return "code:\(lang ?? "")"
        case .diff(_, let path):
            return "diff:\(path ?? "")"
        case .stats(let items):
            return "stats:\(items.count)"
        case .badge:
            return "badge"
        case .input(let id, _, _, _):
            return "input:\(id)"
        case .unknown:
            return "unknown"
        }
    }
}

@MainActor
struct CommandLensPopoverView: View {
    let lens: CommandLensView
    let chrome: ChromePalette
    let onCopyRaw: () -> Void
    let onShowRaw: () -> Void
    var onOpenURL: (URL) -> Void = { url in
        if let safe = PluginWidgetSanitizer.sanitizeURL(url.absoluteString) {
            NSWorkspace.shared.open(safe)
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: "sparkles.rectangle.stack")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.accent))
                Text(PluginWidgetSanitizer.sanitizeText(lens.title, maxBytes: PluginWidgetBounds.maxTitleBytes))
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                    .lineLimit(1)
                Text(PluginWidgetSanitizer.sanitizeId(lens.lensId) ?? "")
                    .font(.system(size: 10, design: .monospaced))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    .lineLimit(1)
                Spacer(minLength: 8)
                Button("Copy Raw", action: onCopyRaw)
                    .buttonStyle(.borderless)
                    .font(.system(size: 11, weight: .medium))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                Button("Raw", action: onShowRaw)
                    .buttonStyle(.borderless)
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.accent))
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(Color(nsColor: chrome.surfaceRaised))

            Divider()
                .overlay(Color(nsColor: chrome.stroke))

            ScrollView {
                VStack(alignment: .leading, spacing: 10) {
                    let entries = PluginWidgetIdentity.stableNodes(
                        Array(lens.nodes.prefix(PluginWidgetBounds.blockMaxNodes))
                    )
                    ForEach(entries) { entry in
                        WidgetNodeView(
                            node: entry.element,
                            depth: 1,
                            chrome: chrome,
                            interaction: PluginWidgetInteraction(readOnly: true, onOpenURL: onOpenURL)
                        )
                    }
                }
                .padding(12)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .frame(maxHeight: 420)
        }
        .frame(minWidth: 420, maxWidth: 640)
        .background(Color(nsColor: chrome.surface))
    }
}

@MainActor
enum CommandLensPresentation {
    static func makePopover(
        lens: CommandLensView,
        chrome: ChromePalette,
        onCopyRaw: @escaping () -> Void,
        onClose: @escaping () -> Void
    ) -> NSPopover {
        let popover = NSPopover()
        popover.behavior = .transient
        popover.animates = true
        let root = CommandLensPopoverView(
            lens: lens,
            chrome: chrome,
            onCopyRaw: onCopyRaw,
            onShowRaw: { [weak popover] in
                popover?.close()
                onClose()
            }
        )
        let host = NSHostingController(rootView: root)
        popover.contentViewController = host
        return popover
    }
}

/// Interactive callbacks for extended widget nodes (used by full-pane plugin blocks).
struct PluginWidgetInteraction {
    var readOnly: Bool = false
    var onButton: (String) -> Void = { _ in }
    var onInputSubmit: ((_ controlId: String, _ value: String) -> Void)? = nil
    var onTabSelect: ((_ controlId: String, _ tabId: String) -> Void)? = nil
    var onTableSelect: ((_ controlId: String?, _ rowId: String) -> Void)? = nil
    var onListSelect: ((_ itemId: String) -> Void)? = nil
    var onOpenURL: (URL) -> Void = { NSWorkspace.shared.open($0) }
    /// When true, button nodes render as inert static labels (used by fire-and-forget flow cards
    /// that have no action channel).
    var buttonsDisplayOnly: Bool = false
}

private struct PluginProgressBarFillShape: Shape {
    var fraction: CGFloat

    var animatableData: CGFloat {
        get { fraction }
        set { fraction = newValue }
    }

    func path(in rect: CGRect) -> Path {
        guard fraction.isFinite else { return Path() }
        let clamped = min(1, max(0, fraction))
        guard clamped > 0, rect.width > 0, rect.height > 0 else { return Path() }
        let fillRect = CGRect(
            x: rect.minX,
            y: rect.minY,
            width: rect.width * clamped,
            height: rect.height
        )
        return Capsule().path(in: fillRect)
    }
}

// MARK: - Recursive Widget Node & Inspector Panel Views

@MainActor
struct PluginPanelView: View {
    let panel: PluginPanelInfo
    let pane: PaneKey
    let chrome: ChromePalette
    let onTriggerButton: (_ panel: PluginPanelInfo, _ buttonId: String) -> Void
    var onOpenURL: (URL) -> Void = { NSWorkspace.shared.open($0) }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 10) {
                headerCard
                if panel.nodes.isEmpty {
                    emptyState
                } else {
                    let bounded = PluginWidgetIdentity.stableNodes(
                        Array(panel.nodes.prefix(PluginWidgetBounds.maxNodesPerPanel))
                    )
                    ForEach(bounded) { entry in
                        WidgetNodeView(
                            node: entry.element,
                            depth: 1,
                            chrome: chrome,
                            onButtonAction: { buttonId in
                                onTriggerButton(panel, buttonId)
                            },
                            onOpenURL: onOpenURL
                        )
                    }
                }
            }
            .padding(12)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .background(Color(nsColor: chrome.surface))
    }

    private var headerCard: some View {
        HStack(spacing: 8) {
            Image(systemName: PluginWidgetIcons.resolveSFSymbol(panel.icon))
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(Color(nsColor: chrome.accent))
                .frame(width: 22, height: 22)
                .background(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .fill(Color(nsColor: chrome.accent.withAlphaComponent(chrome.isDark ? 0.16 : 0.12)))
                )
            VStack(alignment: .leading, spacing: 1) {
                Text(PluginWidgetSanitizer.sanitizeText(panel.title, maxBytes: PluginWidgetBounds.maxTitleBytes))
                    .font(.system(size: 12.5, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                    .lineLimit(1)
                Text(panelMetaSubtitle)
                    .font(.system(size: 10.5))
                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    .lineLimit(1)
            }
            Spacer(minLength: 4)
        }
    }

    private var panelMetaSubtitle: String {
        let scope = panel.pane.map { "Pane \($0)" } ?? "Global"
        return "\(panel.plugin) · \(scope)"
    }

    private var emptyState: some View {
        Text("No content in this panel.")
            .font(.system(size: 11.5))
            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(12)
            .background(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(Color(nsColor: chrome.control))
            )
            .overlay {
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.75)
            }
    }
}

@MainActor
struct WidgetNodeView: View {
    let node: PluginWidgetNode
    let depth: Int
    let chrome: ChromePalette
    let interaction: PluginWidgetInteraction

    init(
        node: PluginWidgetNode,
        depth: Int,
        chrome: ChromePalette,
        onButtonAction: @escaping (String) -> Void,
        onOpenURL: @escaping (URL) -> Void
    ) {
        self.node = node
        self.depth = depth
        self.chrome = chrome
        self.interaction = PluginWidgetInteraction(onButton: onButtonAction, onOpenURL: onOpenURL)
    }

    init(
        node: PluginWidgetNode,
        depth: Int,
        chrome: ChromePalette,
        interaction: PluginWidgetInteraction
    ) {
        self.node = node
        self.depth = depth
        self.chrome = chrome
        self.interaction = interaction
    }

    @ViewBuilder
    var body: some View {
        if depth > PluginWidgetBounds.maxDepth {
            EmptyView()
        } else {
            switch node {
            case .section(let title, let children):
                VStack(alignment: .leading, spacing: 8) {
                    if let title, !title.isEmpty {
                        Text(PluginWidgetSanitizer.sanitizeText(title, maxBytes: PluginWidgetBounds.maxTitleBytes))
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                            .lineLimit(1)
                    }
                    if depth < PluginWidgetBounds.maxDepth {
                        ForEach(PluginWidgetIdentity.stableNodes(children)) { entry in
                            childView(for: entry.element)
                        }
                    }
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color(nsColor: chrome.control))
                )
                .overlay {
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.75)
                }

            case .row(let children):
                HStack(alignment: .center, spacing: 8) {
                    if depth < PluginWidgetBounds.maxDepth {
                        ForEach(PluginWidgetIdentity.stableNodes(children)) { entry in
                            childView(for: entry.element)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)

            default:
                WidgetLeafNodeView(
                    node: node,
                    chrome: chrome,
                    interaction: interaction
                )
            }
        }
    }

    @ViewBuilder
    private func childView(for child: PluginWidgetNode) -> some View {
        switch child {
        case .section, .row:
            // Break Swift's recursive opaque return type cycle only on nested containers.
            AnyView(
                WidgetNodeView(
                    node: child,
                    depth: depth + 1,
                    chrome: chrome,
                    interaction: interaction
                )
            )
        default:
            WidgetLeafNodeView(
                node: child,
                chrome: chrome,
                interaction: interaction
            )
        }
    }
}

@MainActor
private struct WidgetLeafNodeView: View {
    let node: PluginWidgetNode
    let chrome: ChromePalette
    let interaction: PluginWidgetInteraction

    @ViewBuilder
    var body: some View {
        switch node {
        case .unknown, .section, .row:
            EmptyView()

        case .text(let text, let tone, let style, let multiline):
            let clean = PluginWidgetSanitizer.sanitizeText(
                text,
                allowMultiline: multiline,
                maxBytes: multiline ? PluginWidgetBounds.maxMarkdownBytes : PluginWidgetBounds.maxShortTextBytes
            )
            Text(clean)
                .font(font(for: style))
                .foregroundStyle(tone.textColor(in: chrome, defaultPrimary: style != .caption))
                .lineLimit(multiline ? nil : 1)
                .fixedSize(horizontal: false, vertical: multiline)
                .textSelection(.enabled)

        case .markdown(let text):
            PluginWidgetMarkdownView(text: text, chrome: chrome, onOpenURL: interaction.onOpenURL)

        case .keyValue(let key, let value, let tone, let monospace):
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(PluginWidgetSanitizer.sanitizeText(key, maxBytes: PluginWidgetBounds.maxTitleBytes))
                    .font(.system(size: 11.5, weight: .medium))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    .lineLimit(1)
                Spacer(minLength: 8)
                Text(PluginWidgetSanitizer.sanitizeText(value, maxBytes: PluginWidgetBounds.maxShortTextBytes))
                    .font(monospace ? .system(size: 11.5, design: .monospaced) : .system(size: 11.5))
                    .foregroundStyle(tone.textColor(in: chrome, defaultPrimary: true))
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .textSelection(.enabled)
            }

        case .progress(let value, let maxValue, let label, let sublabel, let style, let tone):
            progressView(
                value: value,
                maxValue: maxValue,
                label: label,
                sublabel: sublabel,
                style: style,
                tone: tone
            )

        case .list(let title, let items, let emptyText):
            listView(title: title, items: items, emptyText: emptyText)

        case .button(let id, let label, let icon, let style, let disabled, _):
            buttonView(id: id, label: label, icon: icon, style: style, disabled: disabled)

        case .table(let id, let columns, let rows, let emptyText, let selectable, let selectedRow):
            PluginTableWidgetView(
                tableId: id,
                columns: columns,
                rows: rows,
                emptyText: emptyText,
                selectable: selectable,
                selectedRow: selectedRow,
                chrome: chrome,
                onSelectRow: interaction.onTableSelect
            )

        case .tabs(let id, let tabs, let active):
            PluginTabsWidgetView(
                controlId: id,
                tabs: tabs,
                active: active,
                chrome: chrome,
                onSelectTab: interaction.onTabSelect
            )

        case .code(let text, let lang, let startLine):
            PluginCodeWidgetView(text: text, lang: lang, startLine: startLine, chrome: chrome)

        case .diff(let text, let path):
            PluginDiffWidgetView(text: text, path: path, chrome: chrome)

        case .stats(let items):
            PluginStatsWidgetView(items: items, chrome: chrome)

        case .badge(let text, let tone, let icon):
            inlineBadgeView(text: text, tone: tone, icon: icon)

        case .input(let id, let value, let placeholder, let submitLabel):
            PluginInputWidgetView(
                controlId: id,
                initialValue: value,
                placeholder: placeholder,
                submitLabel: submitLabel,
                chrome: chrome,
                onSubmit: interaction.onInputSubmit
            )
        }
    }

    private func inlineBadgeView(text: String, tone: PluginBadgeTone, icon: String?) -> some View {
        let clean = PluginWidgetSanitizer.sanitizeText(text, maxBytes: PluginWidgetBounds.maxTitleBytes)
        let symbol = PluginWidgetIcons.resolveOptionalSFSymbol(icon)
        return HStack(spacing: 4) {
            if let symbol {
                Image(systemName: symbol)
                    .font(.system(size: 10, weight: .semibold))
            }
            Text(clean)
                .font(.system(size: 10.5, weight: .semibold))
                .lineLimit(1)
        }
        .foregroundStyle(tone.textColor(in: chrome, defaultPrimary: true))
        .padding(.horizontal, 7)
        .padding(.vertical, 3)
        .background(Capsule().fill(Color(nsColor: tone.pillFillNSColor(in: chrome))))
        .overlay {
            Capsule().strokeBorder(Color(nsColor: tone.pillStrokeNSColor(in: chrome)), lineWidth: 0.5)
        }
    }

    private func font(for style: PluginTextStyle) -> Font {
        switch style {
        case .body: return .system(size: 12)
        case .caption: return .system(size: 11)
        case .mono: return .system(size: 11.5, design: .monospaced)
        }
    }

    @ViewBuilder
    private func progressView(
        value: Double,
        maxValue: Double,
        label: String?,
        sublabel: String?,
        style: PluginProgressStyle,
        tone: PluginBadgeTone
    ) -> some View {
        let safeMax = (maxValue.isFinite && maxValue > 0) ? maxValue : 1.0
        let safeVal = (value.isFinite && value >= 0) ? value : 0
        let fraction = min(1.0, max(0.0, safeVal / safeMax))
        let tint = tone == .neutral ? Color(nsColor: chrome.accent) : tone.color(in: chrome)
        let track = Color(nsColor: chrome.control)

        switch style {
        case .ring:
            HStack(spacing: 8) {
                TodoProgressRing(progress: fraction, tint: tint, track: track, size: 22, lineWidth: 2.5)
                if label != nil || sublabel != nil {
                    VStack(alignment: .leading, spacing: 1) {
                        if let label, !label.isEmpty {
                            Text(PluginWidgetSanitizer.sanitizeText(label, maxBytes: PluginWidgetBounds.maxShortTextBytes))
                                .font(.system(size: 11.5, weight: .medium))
                                .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                                .lineLimit(1)
                        }
                        if let sublabel, !sublabel.isEmpty {
                            Text(PluginWidgetSanitizer.sanitizeText(sublabel, maxBytes: PluginWidgetBounds.maxShortTextBytes))
                                .font(.system(size: 10.5))
                                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                                .lineLimit(1)
                        }
                    }
                }
            }
        case .bar:
            VStack(alignment: .leading, spacing: 4) {
                if label != nil || sublabel != nil {
                    HStack(spacing: 6) {
                        if let label, !label.isEmpty {
                            Text(PluginWidgetSanitizer.sanitizeText(label, maxBytes: PluginWidgetBounds.maxShortTextBytes))
                                .font(.system(size: 11.5, weight: .medium))
                                .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                                .lineLimit(1)
                        }
                        Spacer(minLength: 4)
                        if let sublabel, !sublabel.isEmpty {
                            Text(PluginWidgetSanitizer.sanitizeText(sublabel, maxBytes: PluginWidgetBounds.maxShortTextBytes))
                                .font(.system(size: 10.5).monospacedDigit())
                                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                                .lineLimit(1)
                        }
                    }
                }
                ZStack(alignment: .leading) {
                    Capsule()
                        .fill(track)
                    PluginProgressBarFillShape(fraction: fraction)
                        .fill(tint)
                }
                .frame(height: 5)
                .clipShape(Capsule())
            }
        }
    }

    @ViewBuilder
    private func listView(title: String?, items: [PluginListItem], emptyText: String?) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            if let title, !title.isEmpty {
                Text(PluginWidgetSanitizer.sanitizeText(title, maxBytes: PluginWidgetBounds.maxShortTextBytes))
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    .lineLimit(1)
            }
            if items.isEmpty {
                let fallback = emptyText.flatMap { $0.isEmpty ? nil : $0 } ?? "No items"
                Text(PluginWidgetSanitizer.sanitizeText(fallback, maxBytes: PluginWidgetBounds.maxShortTextBytes))
                    .font(.system(size: 11.5))
                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
            } else {
                let capped = PluginWidgetIdentity.stableListItems(
                    Array(items.prefix(PluginWidgetBounds.maxListItems))
                )
                VStack(alignment: .leading, spacing: 5) {
                    ForEach(capped) { entry in
                        let item = entry.element
                        let rowContent = HStack(alignment: .center, spacing: 7) {
                            if let symbol = PluginWidgetIcons.resolveOptionalSFSymbol(item.icon) {
                                Image(systemName: symbol)
                                    .font(.system(size: 11, weight: .medium))
                                    .foregroundStyle(item.tone.textColor(in: chrome, defaultPrimary: false))
                                    .frame(width: 14)
                            }
                            VStack(alignment: .leading, spacing: 1) {
                                Text(PluginWidgetSanitizer.sanitizeText(item.title, maxBytes: PluginWidgetBounds.maxShortTextBytes))
                                    .font(.system(size: 11.5, weight: .medium))
                                    .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                                    .lineLimit(1)
                                if let subtitle = item.subtitle, !subtitle.isEmpty {
                                    Text(PluginWidgetSanitizer.sanitizeText(subtitle, maxBytes: PluginWidgetBounds.maxShortTextBytes))
                                        .font(.system(size: 10.5))
                                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                                        .lineLimit(1)
                                }
                            }
                            Spacer(minLength: 4)
                            if let badge = item.badge, !badge.isEmpty {
                                Text(PluginWidgetSanitizer.sanitizeText(badge, maxBytes: PluginWidgetBounds.maxShortTextBytes))
                                    .font(.system(size: 10, weight: .semibold))
                                    .foregroundStyle(item.tone.textColor(in: chrome, defaultPrimary: false))
                                    .lineLimit(1)
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 2)
                                    .background(
                                        Capsule()
                                            .fill(Color(nsColor: item.tone.pillFillNSColor(in: chrome)))
                                    )
                                    .overlay {
                                        Capsule()
                                            .strokeBorder(Color(nsColor: item.tone.pillStrokeNSColor(in: chrome)), lineWidth: 0.5)
                                    }
                            }
                        }
                        if let onListSelect = interaction.onListSelect,
                           let itemId = item.id, !itemId.isEmpty {
                            Button {
                                onListSelect(itemId)
                            } label: {
                                rowContent
                                    .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                        } else {
                            rowContent
                        }
                    }
                }
            }
        }
    }

    @ViewBuilder
    private func buttonView(
        id: String,
        label: String,
        icon: String?,
        style: PluginButtonStyle,
        disabled: Bool
    ) -> some View {
        let cleanLabel = PluginWidgetSanitizer.sanitizeText(label, maxBytes: PluginWidgetBounds.maxTitleBytes)
        let symbol = PluginWidgetIcons.resolveOptionalSFSymbol(icon)

        let fg: Color = {
            switch style {
            case .primary: return Color(nsColor: chrome.isDark ? chrome.canvas : .white)
            case .secondary: return Color(nsColor: chrome.contentPrimary)
            case .destructive: return Color(nsColor: chrome.danger)
            }
        }()
        let bg: Color = {
            switch style {
            case .primary: return Color(nsColor: chrome.accent)
            case .secondary: return Color(nsColor: chrome.controlHover)
            case .destructive: return Color(nsColor: chrome.danger.withAlphaComponent(chrome.isDark ? 0.18 : 0.12))
            }
        }()
        let border: Color = {
            switch style {
            case .primary: return Color(nsColor: chrome.accent)
            case .secondary: return Color(nsColor: chrome.strokeStrong)
            case .destructive: return Color(nsColor: chrome.danger.withAlphaComponent(0.35))
            }
        }()

        let labelView = HStack(spacing: 5) {
            if let symbol {
                Image(systemName: symbol)
                    .font(.system(size: 11, weight: .semibold))
            }
            Text(cleanLabel)
                .font(.system(size: 11.5, weight: .semibold))
                .lineLimit(1)
        }
        .foregroundStyle(fg)
        .padding(.horizontal, 10)
        .padding(.vertical, 5)
        .background(
            RoundedRectangle(cornerRadius: 6, style: .continuous)
                .fill(bg)
        )
        .overlay {
            RoundedRectangle(cornerRadius: 6, style: .continuous)
                .strokeBorder(border, lineWidth: 0.75)
        }

        if interaction.buttonsDisplayOnly {
            labelView
                .opacity(0.65)
                .accessibilityLabel(cleanLabel)
                .accessibilityHint("Display only")
        } else {
            let isDisabled = disabled || interaction.readOnly
            Button {
                guard !isDisabled else { return }
                interaction.onButton(id)
            } label: {
                labelView
                    .opacity(isDisabled ? 0.45 : 1.0)
            }
            .buttonStyle(.plain)
            .disabled(isDisabled || id.isEmpty)
        }
    }
}

// MARK: - AppKit Compact Badge Pill Strip (PaneHeader & Sidebar)

@MainActor
final class PluginBadgePillView: NSView {
    enum Style {
        case pill
        case header
    }

    private let iconView = NSImageView()
    private let label = NSTextField(labelWithString: "")
    private var iconWidthConstraint: NSLayoutConstraint!
    private var labelLeadingToIcon: NSLayoutConstraint!
    private var labelLeadingToEdge: NSLayoutConstraint!
    private var heightConstraint: NSLayoutConstraint!
    private var maxWidthConstraint: NSLayoutConstraint!

    private let pillHeight: CGFloat
    private let fontSize: CGFloat
    private let maxWidth: CGFloat
    private let style: Style

    init(height: CGFloat = 19, fontSize: CGFloat = 10.5, maxWidth: CGFloat = 112, style: Style = .pill) {
        self.pillHeight = height
        self.fontSize = fontSize
        self.maxWidth = maxWidth
        self.style = style
        super.init(frame: .zero)
        wantsLayer = true
        clipsToBounds = true
        switch style {
        case .pill:
            layer?.cornerRadius = height / 2
            layer?.borderWidth = 0.5
        case .header:
            layer?.cornerRadius = 5
            layer?.borderWidth = 0
        }
        setContentHuggingPriority(.required, for: .horizontal)
        setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        iconView.imageScaling = .scaleProportionallyDown
        iconView.setContentHuggingPriority(.required, for: .horizontal)
        iconView.setContentCompressionResistancePriority(.required, for: .horizontal)
        iconView.translatesAutoresizingMaskIntoConstraints = false

        label.font = .systemFont(ofSize: fontSize, weight: style == .header ? .medium : .semibold)
        label.lineBreakMode = .byTruncatingTail
        label.maximumNumberOfLines = 1
        label.cell?.wraps = false
        label.cell?.usesSingleLineMode = true
        label.setContentHuggingPriority(.required, for: .horizontal)
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        label.translatesAutoresizingMaskIntoConstraints = false

        addSubview(iconView)
        addSubview(label)

        let horizontalPadding: CGFloat = style == .header ? 6 : 7
        let iconSize = style == .header ? max(11, fontSize + 1) : max(10, fontSize)
        iconWidthConstraint = iconView.widthAnchor.constraint(equalToConstant: 0)
        labelLeadingToIcon = label.leadingAnchor.constraint(equalTo: iconView.trailingAnchor, constant: 4)
        labelLeadingToEdge = label.leadingAnchor.constraint(equalTo: leadingAnchor, constant: horizontalPadding)
        heightConstraint = heightAnchor.constraint(equalToConstant: height)
        maxWidthConstraint = widthAnchor.constraint(lessThanOrEqualToConstant: maxWidth)

        NSLayoutConstraint.activate([
            heightConstraint,
            maxWidthConstraint,
            iconView.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 6),
            iconView.centerYAnchor.constraint(equalTo: centerYAnchor),
            iconWidthConstraint,
            iconView.heightAnchor.constraint(equalToConstant: iconSize),
            label.centerYAnchor.constraint(equalTo: centerYAnchor),
            label.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -horizontalPadding),
            labelLeadingToEdge,
        ])
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    var badgeText: String { label.stringValue }
    var borderWidthForTesting: CGFloat { layer?.borderWidth ?? 0 }
    var cornerRadiusForTesting: CGFloat { layer?.cornerRadius ?? 0 }

    func setActiveMaxWidth(_ width: CGFloat?) {
        maxWidthConstraint.constant = min(maxWidth, max(0, width ?? maxWidth))
    }

    func configure(_ badge: PluginBadgeInfo, chrome: ChromePalette) {
        let cleanText = PluginWidgetSanitizer.sanitizeText(badge.text, maxBytes: PluginWidgetBounds.maxTitleBytes)
        label.stringValue = cleanText
        let toneNS = badge.tone.nsColor(in: chrome)
        switch style {
        case .pill:
            label.textColor = badge.tone == .neutral ? chrome.contentPrimary : toneNS
            layer?.backgroundColor = badge.tone.pillFillNSColor(in: chrome).cgColor
            layer?.borderColor = badge.tone.pillStrokeNSColor(in: chrome).cgColor
        case .header:
            label.textColor = badge.tone == .neutral
                ? chrome.contentSecondary
                : toneNS.withAlphaComponent(0.92)
            layer?.borderColor = nil
            layer?.backgroundColor = badge.tone == .neutral
                ? nil
                : toneNS.withAlphaComponent(chrome.isDark ? 0.12 : 0.09).cgColor
        }

        let iconPointSize = style == .header ? fontSize : max(9, fontSize - 1)
        let iconWeight: NSFont.Weight = style == .header ? .medium : .semibold
        let iconWidth = style == .header ? max(11, fontSize + 1) : max(10, fontSize)
        if let img = PluginWidgetIcons.nsImage(
            for: badge.icon,
            pointSize: iconPointSize,
            weight: iconWeight,
            defaultFallback: nil
        ) {
            iconView.image = img
            iconView.contentTintColor = style == .header
                ? (badge.tone == .neutral ? chrome.contentSecondary : toneNS.withAlphaComponent(0.88))
                : toneNS
            iconView.isHidden = false
            iconWidthConstraint.constant = iconWidth
            labelLeadingToEdge.isActive = false
            labelLeadingToIcon.isActive = true
        } else {
            iconView.image = nil
            iconView.isHidden = true
            iconWidthConstraint.constant = 0
            labelLeadingToIcon.isActive = false
            labelLeadingToEdge.isActive = true
        }

        let tipRaw = badge.tooltip.flatMap { $0.isEmpty ? nil : $0 } ?? cleanText
        let cleanTip = PluginWidgetSanitizer.sanitizeText(tipRaw, maxBytes: PluginWidgetBounds.maxShortTextBytes)
        toolTip = cleanTip.isEmpty ? nil : cleanTip

        setAccessibilityElement(true)
        setAccessibilityRole(.staticText)
        setAccessibilityLabel(cleanTip.isEmpty ? cleanText : "\(cleanText), \(cleanTip)")
    }
}

@MainActor
final class PluginBadgeStripView: NSStackView {
    private let pillHeight: CGFloat
    private let fontSize: CGFloat
    private let maxPillWidth: CGFloat
    private let style: PluginBadgePillView.Style
    private var renderedBadges: [PluginBadgeInfo] = []
    private var renderedIsDark: Bool?

    var badgeTexts: [String] {
        arrangedSubviews.compactMap { ($0 as? PluginBadgePillView)?.badgeText }
    }

    var visibleBadgeTexts: [String] {
        guard !isHidden else { return [] }
        return arrangedSubviews.compactMap { view in
            guard let pill = view as? PluginBadgePillView, !pill.isHidden else { return nil }
            return pill.badgeText
        }
    }

    var pillViewsForTesting: [PluginBadgePillView] {
        arrangedSubviews.compactMap { $0 as? PluginBadgePillView }
    }

    init(
        pillHeight: CGFloat = 19,
        fontSize: CGFloat = 10.5,
        maxPillWidth: CGFloat = 112,
        spacing: CGFloat = 4,
        style: PluginBadgePillView.Style = .pill
    ) {
        self.pillHeight = pillHeight
        self.fontSize = fontSize
        self.maxPillWidth = maxPillWidth
        self.style = style
        super.init(frame: .zero)
        orientation = .horizontal
        self.spacing = spacing
        alignment = .centerY
        clipsToBounds = true
        setHuggingPriority(.required, for: .horizontal)
        setClippingResistancePriority(.defaultLow, for: .horizontal)
        setContentHuggingPriority(.required, for: .horizontal)
        setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        isHidden = true
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override var intrinsicContentSize: NSSize {
        if isHidden || arrangedSubviews.isEmpty {
            return NSSize(width: 0, height: pillHeight)
        }
        return super.intrinsicContentSize
    }

    func update(badges: [PluginBadgeInfo], chrome: ChromePalette) {
        if badges == renderedBadges && renderedIsDark == chrome.isDark {
            isHidden = badges.isEmpty
            invalidateIntrinsicContentSize()
            return
        }
        renderedBadges = badges
        renderedIsDark = chrome.isDark

        while arrangedSubviews.count > badges.count {
            let v = arrangedSubviews.last!
            removeArrangedSubview(v)
            v.removeFromSuperview()
        }
        while arrangedSubviews.count < badges.count {
            addArrangedSubview(PluginBadgePillView(
                height: pillHeight,
                fontSize: fontSize,
                maxWidth: maxPillWidth,
                style: style
            ))
        }
        for (idx, badge) in badges.enumerated() {
            let pill = arrangedSubviews[idx] as? PluginBadgePillView
            pill?.setActiveMaxWidth(nil)
            pill?.isHidden = false
            pill?.configure(badge, chrome: chrome)
        }
        isHidden = badges.isEmpty
        invalidateIntrinsicContentSize()
    }

    /// Hides trailing pills that exceed `maxWidth` so `NSStackView` never triggers unsatisfiable
    /// Auto Layout constraints or overflows into sibling views. When `minTruncatedWidth` is set,
    /// a single leading pill may truncate down to `minTruncatedWidth` before hiding.
    @discardableResult
    func fitWithin(maxWidth: CGFloat, minTruncatedWidth: CGFloat? = nil) -> NSSize {
        let pills = arrangedSubviews.compactMap { $0 as? PluginBadgePillView }
        guard !pills.isEmpty else { return .zero }
        for pill in pills {
            pill.setActiveMaxWidth(nil)
        }
        var usedWidth: CGFloat = 0
        var maxHeight: CGFloat = 0
        var visibleCount = 0
        for (idx, pill) in pills.enumerated() {
            let pillSize = pill.fittingSize
            let gap = visibleCount > 0 ? spacing : 0
            let remaining = maxWidth - usedWidth - gap
            if pillSize.width <= remaining {
                pill.isHidden = false
                usedWidth += gap + pillSize.width
                maxHeight = max(maxHeight, pillSize.height)
                visibleCount += 1
            } else if visibleCount == 0,
                      let minTrunc = minTruncatedWidth,
                      remaining >= minTrunc,
                      minTrunc > 0
            {
                pill.setActiveMaxWidth(remaining)
                pill.isHidden = false
                let clampedSize = pill.fittingSize
                let clampedWidth = min(remaining, clampedSize.width)
                usedWidth += clampedWidth
                maxHeight = max(maxHeight, clampedSize.height)
                visibleCount += 1
                for j in (idx + 1)..<pills.count {
                    pills[j].isHidden = true
                }
                break
            } else {
                for j in idx..<pills.count {
                    pills[j].isHidden = true
                }
                break
            }
        }
        return visibleCount > 0 ? NSSize(width: usedWidth, height: maxHeight) : .zero
    }
}

// MARK: - Extended Widget Node Views

@MainActor
private struct PluginTableWidgetView: View {
    let tableId: String?
    let columns: [PluginTableColumn]
    let rows: [PluginTableRow]
    let emptyText: String?
    let selectable: Bool
    let selectedRow: String?
    let chrome: ChromePalette
    let onSelectRow: ((_ controlId: String?, _ rowId: String) -> Void)?

    private func alignment(for align: PluginTableAlign) -> Alignment {
        switch align {
        case .left: return .leading
        case .center: return .center
        case .right: return .trailing
        }
    }

    private func columnWeight(_ col: PluginTableColumn) -> Double {
        if let w = col.widthWeight, w.isFinite, w > 0 {
            return w
        }
        return 1.0
    }

    private func weightedColumnWidth(col: PluginTableColumn, totalWidth: CGFloat, spacing: CGFloat, count: Int) -> CGFloat {
        let visible = columns.prefix(PluginWidgetBounds.maxTableColumns)
        let usable = max(0, totalWidth - spacing * CGFloat(max(0, count - 1)))
        let weights = visible.map { columnWeight($0) }
        guard let maxWeight = weights.max(), maxWeight.isFinite, maxWeight > 0 else {
            return usable / CGFloat(max(1, count))
        }
        let normalizedTotal = weights.reduce(0.0) { $0 + ($1 / maxWeight) }
        guard normalizedTotal.isFinite, normalizedTotal > 0 else {
            return usable / CGFloat(max(1, count))
        }
        let ratio = (columnWeight(col) / maxWeight) / normalizedTotal
        guard ratio.isFinite, ratio >= 0 else {
            return usable / CGFloat(max(1, count))
        }
        return usable * CGFloat(ratio)
    }

    @State private var measuredWidth: CGFloat = 0

    var body: some View {
        let visibleCols = Array(columns.prefix(PluginWidgetBounds.maxTableColumns))
        VStack(alignment: .leading, spacing: 0) {
            if !visibleCols.isEmpty {
                HStack(spacing: 8) {
                    ForEach(Array(visibleCols.enumerated()), id: \.offset) { _, col in
                        let w = measuredWidth > 0
                            ? weightedColumnWidth(col: col, totalWidth: max(0, measuredWidth - 20), spacing: 8, count: visibleCols.count)
                            : nil
                        Text(PluginWidgetSanitizer.sanitizeText(col.label, maxBytes: PluginWidgetBounds.maxTitleBytes))
                            .font(.system(size: 10.5, weight: .semibold))
                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                            .lineLimit(1)
                            .frame(width: w, alignment: alignment(for: col.align))
                            .frame(maxWidth: w == nil ? .infinity : nil, alignment: alignment(for: col.align))
                    }
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(Color(nsColor: chrome.control))
                Divider().background(Color(nsColor: chrome.stroke))
            }
            if rows.isEmpty {
                Text(PluginWidgetSanitizer.sanitizeText(emptyText ?? "No rows", maxBytes: PluginWidgetBounds.maxShortTextBytes))
                    .font(.system(size: 11.5))
                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
            } else {
                ForEach(Array(rows.prefix(PluginWidgetBounds.maxTableRows).enumerated()), id: \.offset) { idx, row in
                    let isSelected = row.id != nil && row.id == selectedRow
                    let rowContent = HStack(spacing: 8) {
                        ForEach(Array(visibleCols.enumerated()), id: \.offset) { cIdx, col in
                            let cellText = cIdx < row.cells.count ? row.cells[cIdx] : ""
                            let w = measuredWidth > 0
                                ? weightedColumnWidth(col: col, totalWidth: max(0, measuredWidth - 20), spacing: 8, count: visibleCols.count)
                                : nil
                            Text(PluginWidgetSanitizer.sanitizeText(cellText, maxBytes: PluginWidgetBounds.maxShortTextBytes))
                                .font(.system(size: 11.5))
                                .foregroundStyle(row.tone.textColor(in: chrome, defaultPrimary: true))
                                .lineLimit(1)
                                .frame(width: w, alignment: alignment(for: col.align))
                                .frame(maxWidth: w == nil ? .infinity : nil, alignment: alignment(for: col.align))
                        }
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 5)
                    .background(isSelected ? Color(nsColor: chrome.accent.withAlphaComponent(chrome.isDark ? 0.22 : 0.14)) : (idx % 2 == 1 ? Color(nsColor: chrome.control.withAlphaComponent(0.45)) : Color.clear))
                    .contentShape(Rectangle())

                    if selectable, let onSelectRow, let rid = row.id, !rid.isEmpty {
                        Button {
                            onSelectRow(tableId, rid)
                        } label: {
                            rowContent
                        }
                        .buttonStyle(.plain)
                        .accessibilityAddTraits(isSelected ? [.isSelected] : [])
                    } else {
                        rowContent
                            .accessibilityElement(children: .combine)
                            .accessibilityAddTraits(isSelected ? [.isSelected] : [])
                    }
                }
            }
        }
        .background(
            GeometryReader { geo in
                Color.clear
                    .onAppear { measuredWidth = geo.size.width }
                    .onChange(of: geo.size.width) { _, newWidth in measuredWidth = newWidth }
            }
        )
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.75)
        }
    }
}

@MainActor
private struct PluginTabsWidgetView: View {
    let controlId: String
    let tabs: [PluginTabItem]
    let active: String?
    let chrome: ChromePalette
    let onSelectTab: ((String, String) -> Void)?

    private func tabLabel(_ tab: PluginTabItem, isActive: Bool) -> some View {
        HStack(spacing: 5) {
            if let symbol = PluginWidgetIcons.resolveOptionalSFSymbol(tab.icon) {
                Image(systemName: symbol)
                    .font(.system(size: 10.5, weight: .medium))
            }
            Text(PluginWidgetSanitizer.sanitizeText(tab.label, maxBytes: PluginWidgetBounds.maxTitleBytes))
                .font(.system(size: 11.5, weight: isActive ? .semibold : .medium))
                .lineLimit(1)
            if let badge = tab.badge, !badge.isEmpty {
                Text(PluginWidgetSanitizer.sanitizeText(badge, maxBytes: PluginWidgetBounds.maxTitleBytes))
                    .font(.system(size: 9.5, weight: .semibold))
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1)
                    .background(Capsule().fill(Color(nsColor: chrome.control)))
            }
        }
        .foregroundStyle(Color(nsColor: isActive ? chrome.contentPrimary : chrome.contentSecondary))
        .padding(.horizontal, 10)
        .padding(.vertical, 5)
        .background(
            RoundedRectangle(cornerRadius: 6, style: .continuous)
                .fill(isActive ? Color(nsColor: chrome.accent.withAlphaComponent(chrome.isDark ? 0.22 : 0.14)) : Color.clear)
        )
    }

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 4) {
                ForEach(Array(tabs.prefix(PluginWidgetBounds.maxTabs).enumerated()), id: \.offset) { _, tab in
                    let isActive = tab.id == active
                    if let onSelectTab {
                        Button {
                            onSelectTab(controlId, tab.id)
                        } label: {
                            tabLabel(tab, isActive: isActive)
                        }
                        .buttonStyle(.plain)
                        .accessibilityAddTraits(isActive ? [.isSelected] : [])
                    } else {
                        tabLabel(tab, isActive: isActive)
                            .accessibilityElement(children: .combine)
                            .accessibilityAddTraits(isActive ? [.isSelected] : [])
                    }
                }
            }
            .padding(3)
        }
        .background(RoundedRectangle(cornerRadius: 8, style: .continuous).fill(Color(nsColor: chrome.control)))
    }
}

@MainActor
private struct PluginCodeWidgetView: View {
    let text: String
    let lang: String?
    let startLine: UInt32?
    let chrome: ChromePalette

    var body: some View {
        let clean = PluginWidgetSanitizer.sanitizeText(text, allowMultiline: true, maxBytes: PluginWidgetBounds.maxCodeBytes)
        let lines = clean.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        let baseLine = startLine ?? 1
        VStack(alignment: .leading, spacing: 0) {
            if let lang, !lang.isEmpty {
                HStack {
                    Text(PluginWidgetSanitizer.sanitizeText(lang, maxBytes: PluginWidgetBounds.maxLangBytes))
                        .font(.system(size: 10, weight: .semibold, design: .monospaced))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    Spacer()
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 4)
                .background(Color(nsColor: chrome.control))
                Divider().background(Color(nsColor: chrome.stroke))
            }
            ScrollView(.horizontal, showsIndicators: true) {
                VStack(alignment: .leading, spacing: 1) {
                    ForEach(Array(lines.enumerated()), id: \.offset) { idx, line in
                        HStack(alignment: .firstTextBaseline, spacing: 10) {
                            if startLine != nil {
                                Text("\(UInt64(baseLine) + UInt64(idx))")
                                    .font(.system(size: 10.5, design: .monospaced))
                                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                                    .frame(minWidth: 24, alignment: .trailing)
                            }
                            Text(line.isEmpty ? " " : line)
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                                .textSelection(.enabled)
                        }
                    }
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .background(Color(nsColor: chrome.canvas))
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.75)
        }
    }
}

@MainActor
private struct PluginDiffWidgetView: View {
    let text: String
    let path: String?
    let chrome: ChromePalette

    private enum DiffLineKind {
        case hunk
        case added
        case removed
        case neutral
    }

    private static func parseHunkCounts(_ line: String) -> (oldCount: Int, newCount: Int)? {
        guard line.hasPrefix("@@ -") else { return nil }
        let afterPrefix = line.dropFirst(4)
        guard let closing = afterPrefix.range(of: " @@") else { return nil }
        let header = afterPrefix[..<closing.lowerBound]
        guard let plusRange = header.range(of: " +") else { return nil }
        let oldSpec = header[..<plusRange.lowerBound]
        let newSpec = header[plusRange.upperBound...]

        func parseCount(_ spec: Substring) -> Int? {
            let parts = spec.split(separator: ",", maxSplits: 1, omittingEmptySubsequences: false)
            guard parts.count == 1 || parts.count == 2,
                  let _ = Int(parts[0]) else { return nil }
            if parts.count == 1 { return 1 }
            guard let count = Int(parts[1]), count >= 0 else { return nil }
            return count
        }

        guard let oldCount = parseCount(oldSpec),
              let newCount = parseCount(newSpec) else { return nil }
        return (oldCount, newCount)
    }

    private static func isDiffFileHeader(_ line: String) -> Bool {
        line.hasPrefix("+++ ") || line.hasPrefix("--- ")
    }

    private static func isDiffSectionHeader(_ line: String) -> Bool {
        line.hasPrefix("diff ") || line.hasPrefix("index ") || isDiffFileHeader(line)
    }

    private static func classifyDiffLines(_ lines: [String]) -> [DiffLineKind] {
        var result: [DiffLineKind] = []
        result.reserveCapacity(lines.count)
        var inHunk = false
        var hasCounts = false
        var oldRemaining = 0
        var newRemaining = 0

        for line in lines {
            if line.hasPrefix("@@") {
                if let counts = parseHunkCounts(line) {
                    inHunk = true
                    hasCounts = true
                    oldRemaining = counts.oldCount
                    newRemaining = counts.newCount
                } else {
                    inHunk = true
                    hasCounts = false
                    oldRemaining = 0
                    newRemaining = 0
                }
                result.append(.hunk)
                continue
            }

            if inHunk {
                if hasCounts && oldRemaining == 0 && newRemaining == 0 {
                    inHunk = false
                    hasCounts = false
                } else if !hasCounts && isDiffSectionHeader(line) {
                    inHunk = false
                    result.append(.neutral)
                    continue
                } else if line.hasPrefix("+") {
                    if hasCounts && newRemaining > 0 { newRemaining -= 1 }
                    result.append(.added)
                    continue
                } else if line.hasPrefix("-") {
                    if hasCounts && oldRemaining > 0 { oldRemaining -= 1 }
                    result.append(.removed)
                    continue
                } else if line.hasPrefix(" ") {
                    if hasCounts {
                        if oldRemaining > 0 { oldRemaining -= 1 }
                        if newRemaining > 0 { newRemaining -= 1 }
                    }
                    result.append(.neutral)
                    continue
                } else if line.hasPrefix("\\") {
                    result.append(.neutral)
                    continue
                } else {
                    inHunk = false
                    hasCounts = false
                    oldRemaining = 0
                    newRemaining = 0
                    result.append(.neutral)
                    continue
                }
            }

            if isDiffSectionHeader(line) {
                result.append(.neutral)
            } else if line.hasPrefix("+") {
                result.append(.added)
            } else if line.hasPrefix("-") {
                result.append(.removed)
            } else {
                result.append(.neutral)
            }
        }
        return result
    }

    private func lineColors(for kind: DiffLineKind) -> (fg: Color, bg: Color) {
        switch kind {
        case .hunk:
            return (Color(nsColor: chrome.accent), Color(nsColor: chrome.accent.withAlphaComponent(chrome.isDark ? 0.12 : 0.08)))
        case .added:
            return (Color(nsColor: chrome.success), Color(nsColor: chrome.success.withAlphaComponent(chrome.isDark ? 0.14 : 0.10)))
        case .removed:
            return (Color(nsColor: chrome.danger), Color(nsColor: chrome.danger.withAlphaComponent(chrome.isDark ? 0.14 : 0.10)))
        case .neutral:
            return (Color(nsColor: chrome.contentPrimary), Color.clear)
        }
    }

    var body: some View {
        let clean = PluginWidgetSanitizer.sanitizeText(text, allowMultiline: true, maxBytes: PluginWidgetBounds.maxDiffBytes)
        let lines = clean.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        let kinds = Self.classifyDiffLines(lines)
        VStack(alignment: .leading, spacing: 0) {
            if let path, !path.isEmpty {
                HStack(spacing: 6) {
                    Image(systemName: "doc.text")
                        .font(.system(size: 10.5))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    Text(PluginWidgetSanitizer.sanitizeText(path, maxBytes: PluginWidgetBounds.maxShortTextBytes))
                        .font(.system(size: 11, weight: .medium, design: .monospaced))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .lineLimit(1)
                    Spacer()
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
                .background(Color(nsColor: chrome.control))
                Divider().background(Color(nsColor: chrome.stroke))
            }
            ScrollView(.horizontal, showsIndicators: true) {
                VStack(alignment: .leading, spacing: 0) {
                    ForEach(Array(lines.enumerated()), id: \.offset) { idx, line in
                        let colors = lineColors(for: kinds[idx])
                        Text(line.isEmpty ? " " : line)
                            .font(.system(size: 11, design: .monospaced))
                            .foregroundStyle(colors.fg)
                            .padding(.horizontal, 10)
                            .padding(.vertical, 1)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(colors.bg)
                            .textSelection(.enabled)
                    }
                }
                .padding(.vertical, 4)
            }
        }
        .background(Color(nsColor: chrome.canvas))
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.75)
        }
    }
}

@MainActor
private struct PluginStatsWidgetView: View {
    let items: [PluginStatItem]
    let chrome: ChromePalette

    var body: some View {
        let cols = [GridItem(.adaptive(minimum: 110, maximum: .infinity), spacing: 8)]
        LazyVGrid(columns: cols, alignment: .leading, spacing: 8) {
            ForEach(Array(items.prefix(PluginWidgetBounds.maxStats).enumerated()), id: \.offset) { _, item in
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 4) {
                        if let symbol = PluginWidgetIcons.resolveOptionalSFSymbol(item.icon) {
                            Image(systemName: symbol)
                                .font(.system(size: 10, weight: .semibold))
                                .foregroundStyle(item.tone.textColor(in: chrome, defaultPrimary: false))
                        }
                        Text(PluginWidgetSanitizer.sanitizeText(item.label, maxBytes: PluginWidgetBounds.maxTitleBytes))
                            .font(.system(size: 10.5, weight: .medium))
                            .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                            .lineLimit(1)
                    }
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Text(PluginWidgetSanitizer.sanitizeText(item.value, maxBytes: PluginWidgetBounds.maxTitleBytes))
                            .font(.system(size: 16, weight: .semibold))
                            .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                            .lineLimit(1)
                        if let delta = item.delta, !delta.isEmpty {
                            Text(PluginWidgetSanitizer.sanitizeText(delta, maxBytes: PluginWidgetBounds.maxTitleBytes))
                                .font(.system(size: 10, weight: .semibold))
                                .foregroundStyle(item.tone.textColor(in: chrome, defaultPrimary: false))
                                .lineLimit(1)
                        }
                    }
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(RoundedRectangle(cornerRadius: 8, style: .continuous).fill(Color(nsColor: chrome.control)))
                .overlay {
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.75)
                }
            }
        }
    }
}

@MainActor
private struct PluginInputWidgetView: View {
    let controlId: String
    let initialValue: String
    let placeholder: String?
    let submitLabel: String?
    let chrome: ChromePalette
    let onSubmit: ((String, String) -> Void)?

    @State private var draft: String

    private static func clamped(_ raw: String) -> String {
        PluginWidgetSanitizer.sanitizeText(raw, maxBytes: PluginWidgetBounds.maxInputBytes)
    }

    init(
        controlId: String,
        initialValue: String,
        placeholder: String?,
        submitLabel: String?,
        chrome: ChromePalette,
        onSubmit: ((String, String) -> Void)?
    ) {
        self.controlId = controlId
        self.initialValue = initialValue
        self.placeholder = placeholder
        self.submitLabel = submitLabel
        self.chrome = chrome
        self.onSubmit = onSubmit
        self._draft = State(initialValue: Self.clamped(initialValue))
    }

    private var byteCount: Int {
        draft.utf8.count
    }

    private var exceedsByteLimit: Bool {
        byteCount > PluginWidgetBounds.maxInputBytes
    }

    private func submit(using handler: (String, String) -> Void) {
        guard !exceedsByteLimit else { return }
        let clean = Self.clamped(draft)
        handler(controlId, clean)
    }

    var body: some View {
        let cleanPlaceholder = PluginWidgetSanitizer.sanitizeText(placeholder ?? "", maxBytes: PluginWidgetBounds.maxShortTextBytes)
        if let onSubmit {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    TextField(cleanPlaceholder, text: $draft)
                        .textFieldStyle(.plain)
                        .font(.system(size: 12))
                        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                        .padding(.horizontal, 8)
                        .padding(.vertical, 5)
                        .background(RoundedRectangle(cornerRadius: 6, style: .continuous).fill(Color(nsColor: chrome.canvas)))
                        .overlay {
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .strokeBorder(
                                    Color(nsColor: exceedsByteLimit ? chrome.danger : chrome.strokeStrong),
                                    lineWidth: 0.75
                                )
                        }
                        .onChange(of: initialValue) { _, newValue in
                            draft = Self.clamped(newValue)
                        }
                        .onSubmit {
                            submit(using: onSubmit)
                        }
                    if let submitLabel, !submitLabel.isEmpty {
                        Button(PluginWidgetSanitizer.sanitizeText(submitLabel, maxBytes: PluginWidgetBounds.maxTitleBytes)) {
                            submit(using: onSubmit)
                        }
                        .buttonStyle(.plain)
                        .disabled(exceedsByteLimit)
                        .opacity(exceedsByteLimit ? 0.45 : 1.0)
                        .font(.system(size: 11.5, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.isDark ? chrome.canvas : .white))
                        .padding(.horizontal, 10)
                        .padding(.vertical, 5)
                        .background(RoundedRectangle(cornerRadius: 6, style: .continuous).fill(Color(nsColor: chrome.accent)))
                    }
                }
                if exceedsByteLimit {
                    Text("Exceeds \(PluginWidgetBounds.maxInputBytes)-byte limit (\(byteCount) bytes).")
                        .font(.system(size: 10.5))
                        .foregroundStyle(Color(nsColor: chrome.danger))
                }
            }
        } else {
            let displayValue = Self.clamped(initialValue)
            if !displayValue.isEmpty || !cleanPlaceholder.isEmpty {
                Text(displayValue.isEmpty ? cleanPlaceholder : displayValue)
                    .font(.system(size: 12))
                    .foregroundStyle(Color(nsColor: displayValue.isEmpty ? chrome.contentTertiary : chrome.contentPrimary))
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 5)
                    .background(RoundedRectangle(cornerRadius: 6, style: .continuous).fill(Color(nsColor: chrome.canvas)))
                    .overlay {
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .strokeBorder(Color(nsColor: chrome.stroke), lineWidth: 0.75)
                    }
                    .textSelection(.enabled)
            }
        }
    }
}
