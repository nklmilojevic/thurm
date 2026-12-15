import Foundation
import SwiftUI
#if os(macOS)
import AppKit
#endif

/// Single-pass lexical syntax highlighter with hard length caps and `BoundedValueCache` memoization.
/// Colors are derived purely from `ChromeColors` so every theme and unit test stays isolated from
/// global theme stores.
enum SyntaxHighlighter: Sendable {
    static let maxLineLength = 2_000
    static let maxBlockBytes = 65_536
    static let asyncHighlightThresholdBytes = 4_096

    enum Language: String, Hashable, Sendable, CaseIterable {
        case swift
        case rust
        case go
        case typescript
        case javascript
        case python
        case json
        case yaml
        case toml
        case shell
        case sql
        case c
        case markdown
        case diff
        case plain

        nonisolated static func detect(languageHint: String?) -> Language {
            guard let raw = languageHint?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
                  !raw.isEmpty else {
                return .plain
            }
            let normalized = raw.split(whereSeparator: { $0.isWhitespace || $0 == "," }).first.map(String.init) ?? raw
            switch normalized {
            case "swift": return .swift
            case "rust", "rs": return .rust
            case "go", "golang": return .go
            case "typescript", "ts", "tsx", "mts", "cts": return .typescript
            case "javascript", "js", "jsx", "mjs", "cjs": return .javascript
            case "python", "py", "py3": return .python
            case "json", "jsonc", "jsonl": return .json
            case "yaml", "yml": return .yaml
            case "toml": return .toml
            case "shell", "sh", "bash", "zsh", "fish", "shellsession", "console": return .shell
            case "sql", "sqlite", "postgres", "postgresql", "mysql": return .sql
            case "c", "cpp", "c++", "cc", "cxx", "h", "hpp", "hh", "objc", "obj-c", "m", "mm": return .c
            case "markdown", "md", "mdx": return .markdown
            case "diff", "patch", "udiff": return .diff
            default: return .plain
            }
        }

        nonisolated static func detect(forPath path: String) -> Language {
            let trimmed = path.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else { return .plain }
            let lastComponent = (trimmed as NSString).lastPathComponent.lowercased()
            switch lastComponent {
            case "dockerfile", "makefile", "justfile", "gemfile", "podfile", ".bashrc", ".zshrc":
                return .shell
            case "cargo.lock":
                return .toml
            case "package.json", "tsconfig.json":
                return .json
            default:
                break
            }
            let ext = (lastComponent as NSString).pathExtension
            return detect(languageHint: ext)
        }
    }

    enum TokenKind: Hashable, Sendable {
        case plain
        case keyword
        case type
        case string
        case comment
        case number
        case property
    }

    struct Token: Equatable, Sendable {
        let kind: TokenKind
        var text: String
    }

    struct Palette: Sendable {
        let plain: Color
        let comment: Color
        let keyword: Color
        let string: Color
        let number: Color
        let type: Color
        let property: Color

        nonisolated init(chrome: ChromeColors, background: ChromeRGBA) {
            plain = Color(chrome: chrome.contentPrimary)
            comment = chrome.readableColor(chrome.contentTertiary, on: background, minimumContrast: 3.2)
            keyword = chrome.readableColor(chrome.accent ?? ChromeRGBA(0x0A84FF), on: background, minimumContrast: 4.5)
            string = chrome.readableColor(chrome.success ?? ChromeRGBA(0x30D158), on: background, minimumContrast: 4.5)
            number = chrome.readableColor(chrome.warning ?? ChromeRGBA(0xFF9F0A), on: background, minimumContrast: 4.5)
            type = chrome.readableColor(chrome.info ?? ChromeRGBA(0x5AC8FA), on: background, minimumContrast: 4.5)
            property = chrome.readableColor(chrome.danger ?? ChromeRGBA(0xFF453A), on: background, minimumContrast: 4.5)
        }

        nonisolated func color(for kind: TokenKind) -> Color {
            switch kind {
            case .plain: plain
            case .comment: comment
            case .keyword: keyword
            case .string: string
            case .number: number
            case .type: type
            case .property: property
            }
        }
    }

    nonisolated static func language(forPath path: String) -> Language {
        Language.detect(forPath: path)
    }

    nonisolated static func tokenize(_ text: String, language: Language) -> [Token] {
        guard !text.isEmpty else { return [] }
        guard language != .plain, text.utf8.count <= maxBlockBytes else {
            return [Token(kind: .plain, text: text)]
        }

        var tokens: [Token] = []
        tokens.reserveCapacity(min(256, max(8, text.count / 6)))
        let lines = text.split(separator: "\n", omittingEmptySubsequences: false)
        var inBlockComment = false

        for (lineIndex, line) in lines.enumerated() {
            if lineIndex > 0 {
                appendToken(Token(kind: inBlockComment ? .comment : .plain, text: "\n"), into: &tokens)
            }
            if line.isEmpty { continue }
            if line.count > maxLineLength {
                appendToken(Token(kind: inBlockComment ? .comment : .plain, text: String(line)), into: &tokens)
                continue
            }
            tokenizeLine(line, language: language, inBlockComment: &inBlockComment, into: &tokens)
        }
        return tokens
    }

    nonisolated static func attributedString(
        for text: String,
        language: Language,
        chrome: ChromeColors,
        background: ChromeRGBA,
        cache: SyntaxHighlightCache = .shared
    ) -> AttributedString {
        let tokens = cache.tokens(for: text, language: language)
        let palette = Palette(chrome: chrome, background: background)
        return attributedString(tokens: tokens, palette: palette)
    }

    nonisolated static func attributedString(tokens: [Token], palette: Palette) -> AttributedString {
        var result = AttributedString()
        for token in tokens {
            var segment = AttributedString(token.text)
            segment[AttributeScopes.SwiftUIAttributes.ForegroundColorAttribute.self] = palette.color(for: token.kind)
            result.append(segment)
        }
        return result
    }

    #if os(macOS)
    @MainActor
    struct NSColorPalette: Sendable {
        let plain: NSColor
        let comment: NSColor
        let keyword: NSColor
        let string: NSColor
        let number: NSColor
        let type: NSColor
        let property: NSColor

        init(chrome: ChromeColors, background: ChromeRGBA, increasedContrast: Bool? = nil) {
            plain = NSColor(chrome: chrome.contentPrimary)
            comment = NSColor(chrome: chrome.readableRGBA(
                chrome.contentTertiary,
                on: background,
                minimumContrast: 3.2,
                increasedContrast: increasedContrast
            ))
            keyword = NSColor(chrome: chrome.readableRGBA(
                chrome.accent ?? ChromeRGBA(0x0A84FF),
                on: background,
                minimumContrast: 4.5,
                increasedContrast: increasedContrast
            ))
            string = NSColor(chrome: chrome.readableRGBA(
                chrome.success ?? ChromeRGBA(0x30D158),
                on: background,
                minimumContrast: 4.5,
                increasedContrast: increasedContrast
            ))
            number = NSColor(chrome: chrome.readableRGBA(
                chrome.warning ?? ChromeRGBA(0xFF9F0A),
                on: background,
                minimumContrast: 4.5,
                increasedContrast: increasedContrast
            ))
            type = NSColor(chrome: chrome.readableRGBA(
                chrome.info ?? ChromeRGBA(0x5AC8FA),
                on: background,
                minimumContrast: 4.5,
                increasedContrast: increasedContrast
            ))
            property = NSColor(chrome: chrome.readableRGBA(
                chrome.danger ?? ChromeRGBA(0xFF453A),
                on: background,
                minimumContrast: 4.5,
                increasedContrast: increasedContrast
            ))
        }

        func color(for kind: TokenKind) -> NSColor {
            switch kind {
            case .plain: plain
            case .comment: comment
            case .keyword: keyword
            case .string: string
            case .number: number
            case .type: type
            case .property: property
            }
        }
    }

    struct TabExpansionSpan: Equatable, Sendable {
        let rawUTF16Offset: Int
        let renderedUTF16Offset: Int
        let spaceCount: Int
    }

    struct RenderedLineAttribution {
        let attributedString: NSAttributedString
        let renderedUTF16Length: Int
        let renderedPrefixUTF16Length: Int
        let rawPrefixUTF16Length: Int
        let wasTruncated: Bool
        let tabSpans: [TabExpansionSpan]

        func renderedOffset(forRawUTF16 rawOffset: Int) -> Int {
            if rawOffset <= 0 { return 0 }
            if wasTruncated && rawOffset > rawPrefixUTF16Length {
                return renderedUTF16Length
            }
            if tabSpans.isEmpty {
                return min(rawOffset, renderedPrefixUTF16Length)
            }
            var delta = 0
            for span in tabSpans {
                if rawOffset <= span.rawUTF16Offset { break }
                delta += (span.spaceCount - 1)
            }
            return min(rawOffset + delta, renderedPrefixUTF16Length)
        }

        func rawOffset(forRenderedUTF16 renderedOffset: Int, fullRawUTF16Length: Int) -> Int {
            if renderedOffset <= 0 { return 0 }
            if wasTruncated && renderedOffset >= renderedPrefixUTF16Length {
                return fullRawUTF16Length
            }
            if tabSpans.isEmpty {
                return min(renderedOffset, fullRawUTF16Length)
            }
            var delta = 0
            for span in tabSpans {
                if renderedOffset <= span.renderedUTF16Offset { break }
                let tabEndRendered = span.renderedUTF16Offset + span.spaceCount
                if renderedOffset < tabEndRendered {
                    let mid = span.renderedUTF16Offset + span.spaceCount / 2
                    return renderedOffset <= mid ? span.rawUTF16Offset : min(fullRawUTF16Length, span.rawUTF16Offset + 1)
                }
                delta += (span.spaceCount - 1)
            }
            return min(max(0, renderedOffset - delta), fullRawUTF16Length)
        }
    }

    @MainActor
    static func nsAttributedString(
        marker: String,
        markerColor: NSColor,
        tokens: [Token],
        palette: NSColorPalette,
        font: NSFont,
        maxChars: Int = 4_096
    ) -> NSAttributedString {
        nsAttributedStringWithMapping(
            marker: marker,
            markerColor: markerColor,
            tokens: tokens,
            palette: palette,
            font: font,
            maxChars: maxChars
        ).attributedString
    }

    @MainActor
    static func nsAttributedStringWithMapping(
        marker: String,
        markerColor: NSColor,
        tokens: [Token],
        palette: NSColorPalette,
        font: NSFont,
        maxChars: Int = 4_096
    ) -> RenderedLineAttribution {
        let limit = max(0, maxChars)
        if limit == 0 {
            let hasAny = !marker.isEmpty || tokens.contains { !$0.text.isEmpty }
            return RenderedLineAttribution(
                attributedString: NSAttributedString(),
                renderedUTF16Length: 0,
                renderedPrefixUTF16Length: 0,
                rawPrefixUTF16Length: 0,
                wasTruncated: hasAny,
                tabSpans: []
            )
        }

        let result = NSMutableAttributedString()
        var column = 0
        var emittedChars = 0
        var rawUTF16 = 0
        var renderedUTF16 = 0
        var lastCharRawDelta = 0
        var lastCharRenderedDelta = 0
        var lastSegmentColor = markerColor
        var wasTruncated = false
        var tabSpans: [TabExpansionSpan] = []

        func popLastEmittedCharIfNeeded() {
            guard limit > 1, emittedChars >= limit, lastCharRenderedDelta > 0, result.length >= lastCharRenderedDelta else {
                if limit == 1 {
                    result.deleteCharacters(in: NSRange(location: 0, length: result.length))
                    rawUTF16 = 0
                    renderedUTF16 = 0
                    tabSpans.removeAll()
                }
                return
            }
            result.deleteCharacters(in: NSRange(location: result.length - lastCharRenderedDelta, length: lastCharRenderedDelta))
            rawUTF16 = max(0, rawUTF16 - lastCharRawDelta)
            renderedUTF16 = max(0, renderedUTF16 - lastCharRenderedDelta)
            while let lastSpan = tabSpans.last, lastSpan.renderedUTF16Offset >= renderedUTF16 {
                tabSpans.removeLast()
            }
        }

        func appendSegment(_ text: String, color: NSColor) -> Bool {
            guard !text.isEmpty else { return true }
            lastSegmentColor = color

            if !text.utf8.contains(0x09) && emittedChars + text.count <= limit {
                result.append(NSAttributedString(string: text, attributes: [
                    .font: font,
                    .foregroundColor: color,
                ]))
                let charCount = text.count
                let u16Count = text.utf16.count
                column += charCount
                emittedChars += charCount
                rawUTF16 += u16Count
                renderedUTF16 += u16Count
                if let lastChar = text.last {
                    let lastU16 = lastChar.utf16.count
                    lastCharRawDelta = lastU16
                    lastCharRenderedDelta = lastU16
                }
                return true
            }

            var chunk = ""
            chunk.reserveCapacity(min(text.count, max(0, limit - emittedChars)))
            func flushChunk() {
                guard !chunk.isEmpty else { return }
                result.append(NSAttributedString(string: chunk, attributes: [
                    .font: font,
                    .foregroundColor: color,
                ]))
                chunk.removeAll(keepingCapacity: true)
            }

            for ch in text {
                if ch == "\t" {
                    let spaces = 4 - (column % 4)
                    if emittedChars + spaces > limit {
                        flushChunk()
                        if emittedChars >= limit {
                            popLastEmittedCharIfNeeded()
                        }
                        wasTruncated = true
                        return false
                    }
                    tabSpans.append(TabExpansionSpan(
                        rawUTF16Offset: rawUTF16,
                        renderedUTF16Offset: renderedUTF16,
                        spaceCount: spaces
                    ))
                    chunk.append(String(repeating: " ", count: spaces))
                    column += spaces
                    emittedChars += spaces
                    rawUTF16 += 1
                    renderedUTF16 += spaces
                    lastCharRawDelta = 1
                    lastCharRenderedDelta = spaces
                } else {
                    if emittedChars + 1 > limit {
                        flushChunk()
                        popLastEmittedCharIfNeeded()
                        wasTruncated = true
                        return false
                    }
                    let u16 = ch.utf16.count
                    chunk.append(ch)
                    column += 1
                    emittedChars += 1
                    rawUTF16 += u16
                    renderedUTF16 += u16
                    lastCharRawDelta = u16
                    lastCharRenderedDelta = u16
                }
            }
            flushChunk()
            return true
        }

        var completed = appendSegment(marker, color: markerColor)
        if completed {
            for token in tokens {
                if !appendSegment(token.text, color: palette.color(for: token.kind)) {
                    completed = false
                    break
                }
            }
        }

        let rawPrefix = rawUTF16
        let renderedPrefix = renderedUTF16
        if wasTruncated {
            result.append(NSAttributedString(string: "…", attributes: [
                .font: font,
                .foregroundColor: lastSegmentColor,
            ]))
        }

        return RenderedLineAttribution(
            attributedString: result,
            renderedUTF16Length: result.length,
            renderedPrefixUTF16Length: renderedPrefix,
            rawPrefixUTF16Length: rawPrefix,
            wasTruncated: wasTruncated,
            tabSpans: tabSpans
        )
    }
    #endif

    // MARK: - Single-Pass Line Scanner

    private nonisolated static func appendToken(_ token: Token, into tokens: inout [Token]) {
        guard !token.text.isEmpty else { return }
        if !tokens.isEmpty, tokens[tokens.count - 1].kind == token.kind {
            tokens[tokens.count - 1].text.append(token.text)
        } else {
            tokens.append(token)
        }
    }

    private nonisolated static func tokenizeLine(
        _ line: Substring,
        language: Language,
        inBlockComment: inout Bool,
        into tokens: inout [Token]
    ) {
        if language == .diff {
            if line.hasPrefix("@@") {
                appendToken(Token(kind: .type, text: String(line)), into: &tokens)
            } else if line.hasPrefix("+") {
                appendToken(Token(kind: .string, text: String(line)), into: &tokens)
            } else if line.hasPrefix("-") {
                appendToken(Token(kind: .property, text: String(line)), into: &tokens)
            } else {
                appendToken(Token(kind: .plain, text: String(line)), into: &tokens)
            }
            return
        }

        if language == .markdown {
            let trimmed = line.drop(while: { $0 == " " || $0 == "\t" })
            if trimmed.hasPrefix("#") {
                appendToken(Token(kind: .keyword, text: String(line)), into: &tokens)
                return
            }
        }

        var i = line.startIndex
        let end = line.endIndex

        while i < end {
            if inBlockComment {
                if let closeIdx = findTwoChar(line, from: i, first: "*", second: "/") {
                    let afterClose = line.index(closeIdx, offsetBy: 2)
                    appendToken(Token(kind: .comment, text: String(line[i..<afterClose])), into: &tokens)
                    inBlockComment = false
                    i = afterClose
                } else {
                    appendToken(Token(kind: .comment, text: String(line[i..<end])), into: &tokens)
                    i = end
                }
                continue
            }

            let ch = line[i]
            let next = line.index(after: i)

            // Line comments
            if supportsSlashComments(language), ch == "/", next < end {
                let nch = line[next]
                if nch == "/" {
                    appendToken(Token(kind: .comment, text: String(line[i..<end])), into: &tokens)
                    return
                }
                if nch == "*" {
                    let searchFrom = line.index(after: next)
                    if let closeIdx = findTwoChar(line, from: searchFrom, first: "*", second: "/") {
                        let afterClose = line.index(closeIdx, offsetBy: 2)
                        appendToken(Token(kind: .comment, text: String(line[i..<afterClose])), into: &tokens)
                        i = afterClose
                    } else {
                        appendToken(Token(kind: .comment, text: String(line[i..<end])), into: &tokens)
                        inBlockComment = true
                        return
                    }
                    continue
                }
            }

            if supportsHashComments(language), ch == "#" {
                appendToken(Token(kind: .comment, text: String(line[i..<end])), into: &tokens)
                return
            }

            if language == .sql, ch == "-", next < end, line[next] == "-" {
                appendToken(Token(kind: .comment, text: String(line[i..<end])), into: &tokens)
                return
            }

            // Strings (`"..."`, `'...'`, `` `...` ``)
            if ch == "\"" || (ch == "`" && supportsBacktickStrings(language)) {
                var j = next
                while j < end {
                    let c = line[j]
                    if c == "\\" {
                        let afterEsc = line.index(after: j)
                        j = afterEsc < end ? line.index(after: afterEsc) : end
                        continue
                    }
                    if c == ch {
                        j = line.index(after: j)
                        break
                    }
                    j = line.index(after: j)
                }
                let literal = String(line[i..<j])
                // JSON/YAML keys followed by `:` get property styling.
                if (language == .json || language == .yaml), ch == "\"",
                   followedByColon(line, from: j) {
                    appendToken(Token(kind: .property, text: literal), into: &tokens)
                } else {
                    appendToken(Token(kind: .string, text: literal), into: &tokens)
                }
                i = j
                continue
            }

            if ch == "'", let afterSingle = singleQuotedLiteralEnd(in: line, from: i, language: language) {
                appendToken(Token(kind: .string, text: String(line[i..<afterSingle])), into: &tokens)
                i = afterSingle
                continue
            }

            // Directives / attributes (`@State`, `#if`, `$VAR`)
            if (ch == "@" || (ch == "#" && !supportsHashComments(language)) || (ch == "$" && language == .shell)),
               next < end, isIdentifierStart(line[next]) {
                var j = line.index(after: next)
                while j < end, isIdentifierPart(line[j]) {
                    j = line.index(after: j)
                }
                appendToken(Token(kind: .property, text: String(line[i..<j])), into: &tokens)
                i = j
                continue
            }

            // Numbers
            if ch.isASCII && ch.isNumber && isNumberBoundaryBefore(line, index: i) {
                var j = next
                while j < end, isNumberContinuation(line, at: j) {
                    j = line.index(after: j)
                }
                appendToken(Token(kind: .number, text: String(line[i..<j])), into: &tokens)
                i = j
                continue
            }

            // Identifiers / Keywords / Types / YAML-TOML keys
            if isIdentifierStart(ch) {
                var j = next
                while j < end, isIdentifierPart(line[j]) {
                    j = line.index(after: j)
                }
                let word = String(line[i..<j])
                let kind = classifyIdentifier(
                    word,
                    language: language,
                    followedByColon: followedByColon(line, from: j),
                    followedByEquals: followedByEquals(line, from: j)
                )
                appendToken(Token(kind: kind, text: word), into: &tokens)
                i = j
                continue
            }

            // Other punctuation / whitespace
            var j = next
            while j < end {
                let c = line[j]
                if c == "/" || c == "#" || c == "-" || c == "\"" || c == "'" || c == "`"
                    || c == "@" || c == "$" || isIdentifierStart(c) || (c.isASCII && c.isNumber) {
                    break
                }
                j = line.index(after: j)
            }
            appendToken(Token(kind: .plain, text: String(line[i..<j])), into: &tokens)
            i = j
        }
    }

    private nonisolated static func findTwoChar(
        _ s: Substring,
        from start: Substring.Index,
        first: Character,
        second: Character
    ) -> Substring.Index? {
        var idx = start
        while idx < s.endIndex {
            let next = s.index(after: idx)
            if s[idx] == first, next < s.endIndex, s[next] == second {
                return idx
            }
            idx = next
        }
        return nil
    }

    private nonisolated static func supportsSlashComments(_ lang: Language) -> Bool {
        switch lang {
        case .swift, .rust, .go, .typescript, .javascript, .c, .json: true
        case .python, .yaml, .toml, .shell, .sql, .markdown, .diff, .plain: false
        }
    }

    private nonisolated static func supportsHashComments(_ lang: Language) -> Bool {
        switch lang {
        case .python, .yaml, .toml, .shell: true
        case .swift, .rust, .go, .typescript, .javascript, .json, .sql, .c, .markdown, .diff, .plain: false
        }
    }

    private nonisolated static func supportsBacktickStrings(_ lang: Language) -> Bool {
        switch lang {
        case .javascript, .typescript, .go, .shell, .sql, .markdown: true
        case .swift, .rust, .python, .json, .yaml, .toml, .c, .diff, .plain: false
        }
    }

    private nonisolated static func supportsSingleQuoteStrings(_ lang: Language) -> Bool {
        switch lang {
        case .markdown, .diff, .plain:
            return false
        case .rust:
            return false // Handled separately by `rustCharLiteralEnd`.
        case .swift, .go, .typescript, .javascript, .python, .json, .yaml, .toml, .shell, .sql, .c:
            return true
        }
    }

    private nonisolated static func singleQuotedLiteralEnd(
        in line: Substring,
        from quoteIdx: Substring.Index,
        language: Language
    ) -> Substring.Index? {
        if language == .rust {
            return rustCharLiteralEnd(in: line, from: quoteIdx)
        }
        guard supportsSingleQuoteStrings(language) else {
            return nil
        }
        var j = line.index(after: quoteIdx)
        while j < line.endIndex {
            let c = line[j]
            if c == "\\" {
                let afterEsc = line.index(after: j)
                guard afterEsc < line.endIndex else { return nil }
                j = line.index(after: afterEsc)
                continue
            }
            if c == "'" {
                return line.index(after: j)
            }
            j = line.index(after: j)
        }
        return nil
    }

    private nonisolated static func rustCharLiteralEnd(
        in line: Substring,
        from quoteIdx: Substring.Index
    ) -> Substring.Index? {
        let first = line.index(after: quoteIdx)
        guard first < line.endIndex else { return nil }
        let ch = line[first]
        guard ch != "'" else { return nil }

        if ch != "\\" {
            let close = line.index(after: first)
            guard close < line.endIndex, line[close] == "'" else { return nil }
            return line.index(after: close)
        }

        let esc = line.index(after: first)
        guard esc < line.endIndex else { return nil }
        switch line[esc] {
        case "n", "r", "t", "\\", "0", "'", "\"":
            let close = line.index(after: esc)
            guard close < line.endIndex, line[close] == "'" else { return nil }
            return line.index(after: close)
        case "x":
            var cur = line.index(after: esc)
            for _ in 0..<2 {
                guard cur < line.endIndex, line[cur].isASCII, line[cur].isHexDigit else { return nil }
                cur = line.index(after: cur)
            }
            guard cur < line.endIndex, line[cur] == "'" else { return nil }
            return line.index(after: cur)
        case "u":
            var cur = line.index(after: esc)
            guard cur < line.endIndex, line[cur] == "{" else { return nil }
            cur = line.index(after: cur)
            var hexCount = 0
            while cur < line.endIndex {
                let c = line[cur]
                if c.isASCII && c.isHexDigit {
                    hexCount += 1
                    guard hexCount <= 6 else { return nil }
                } else if c == "_" && hexCount > 0 {
                    // Rust allows underscores in `\u{...}` after the first hex digit.
                } else {
                    break
                }
                cur = line.index(after: cur)
            }
            guard hexCount >= 1, cur < line.endIndex, line[cur] == "}" else { return nil }
            cur = line.index(after: cur)
            guard cur < line.endIndex, line[cur] == "'" else { return nil }
            return line.index(after: cur)
        default:
            return nil
        }
    }

    private nonisolated static func isIdentifierStart(_ ch: Character) -> Bool {
        guard ch.isASCII, let scalar = ch.asciiValue else { return false }
        return (scalar >= 65 && scalar <= 90)
            || (scalar >= 97 && scalar <= 122)
            || scalar == 95
    }

    private nonisolated static func isIdentifierPart(_ ch: Character) -> Bool {
        isIdentifierStart(ch) || (ch.isASCII && ch.isNumber)
    }

    private nonisolated static func isNumberBoundaryBefore(_ line: Substring, index: Substring.Index) -> Bool {
        guard index > line.startIndex else { return true }
        let prev = line[line.index(before: index)]
        return !isIdentifierPart(prev)
    }

    private nonisolated static func isNumberContinuation(_ line: Substring, at index: Substring.Index) -> Bool {
        let c = line[index]
        if c == "_" { return true }
        if c == "." {
            let next = line.index(after: index)
            return next < line.endIndex && line[next].isASCII && line[next].isNumber
        }
        guard let v = c.asciiValue else { return false }
        return (v >= 48 && v <= 57)
            || (v >= 65 && v <= 70)
            || (v >= 97 && v <= 102)
            || v == 120 || v == 88 // x/X
            || v == 98 || v == 66  // b/B
            || v == 111 || v == 79 // o/O
    }

    private nonisolated static func followedByColon(_ line: Substring, from index: Substring.Index) -> Bool {
        var idx = index
        while idx < line.endIndex, line[idx] == " " || line[idx] == "\t" {
            idx = line.index(after: idx)
        }
        return idx < line.endIndex && line[idx] == ":"
    }

    private nonisolated static func followedByEquals(_ line: Substring, from index: Substring.Index) -> Bool {
        var idx = index
        while idx < line.endIndex, line[idx] == " " || line[idx] == "\t" {
            idx = line.index(after: idx)
        }
        guard idx < line.endIndex, line[idx] == "=" else { return false }
        let next = line.index(after: idx)
        return next == line.endIndex || line[next] != "="
    }

    private nonisolated static func classifyIdentifier(
        _ word: String,
        language: Language,
        followedByColon: Bool,
        followedByEquals: Bool
    ) -> TokenKind {
        let normalized = language == .sql ? word.uppercased() : word

        if (language == .yaml && followedByColon) || (language == .toml && followedByEquals) {
            if !commonKeywords.contains(normalized) {
                return .property
            }
        }

        if language == .sql {
            if sqlKeywords.contains(normalized) { return .keyword }
            return .plain
        }

        if keywords(for: language).contains(normalized) {
            return .keyword
        }
        if literals.contains(normalized) {
            return .number
        }
        if builtinTypes.contains(normalized) || (word.first?.isUppercase == true && word.contains(where: \.isLowercase)) {
            return .type
        }
        return .plain
    }

    private nonisolated static func keywords(for language: Language) -> Set<String> {
        switch language {
        case .swift: swiftKeywords
        case .rust: rustKeywords
        case .go: goKeywords
        case .typescript, .javascript: jsKeywords
        case .python: pythonKeywords
        case .shell: shellKeywords
        case .c: cKeywords
        case .json, .yaml, .toml: configKeywords
        case .sql: sqlKeywords
        case .markdown, .diff, .plain: []
        }
    }

    private static let literals: Set<String> = [
        "true", "false", "nil", "null", "None", "True", "False", "undefined", "NaN", "self", "Self", "super", "this",
    ]

    private static let builtinTypes: Set<String> = [
        "Int", "Int8", "Int16", "Int32", "Int64", "UInt", "UInt8", "UInt16", "UInt32", "UInt64",
        "Double", "Float", "CGFloat", "Bool", "String", "Substring", "Character", "Data", "Date", "URL", "UUID",
        "Array", "Dictionary", "Set", "Optional", "Result", "Task", "View", "AnyView", "Color",
        "Option", "Vec", "Box", "Arc", "Rc", "HashMap", "HashSet", "BTreeMap", "PathBuf", "str",
        "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize", "f32", "f64", "bool", "char",
        "int", "float", "bytes", "dict", "list", "tuple", "set", "string", "number", "boolean", "any", "unknown", "never",
        "void", "size_t", "uint8_t", "uint16_t", "uint32_t", "uint64_t", "int32_t", "int64_t", "error", "byte", "rune",
    ]

    private static let commonKeywords: Set<String> = [
        "if", "else", "for", "while", "return", "break", "continue", "switch", "case", "default",
        "in", "as", "is", "true", "false", "null", "nil",
    ]

    private static let swiftKeywords: Set<String> = [
        "actor", "any", "as", "associatedtype", "async", "await", "break", "case", "catch", "class",
        "continue", "default", "defer", "deinit", "do", "else", "enum", "extension", "fallthrough",
        "fileprivate", "final", "for", "func", "guard", "if", "import", "in", "init", "inout",
        "internal", "is", "isolated", "lazy", "let", "mutating", "nonisolated", "nonmutating",
        "open", "operator", "override", "private", "protocol", "public", "repeat", "rethrows",
        "return", "some", "static", "struct", "subscript", "switch", "throw", "throws", "try",
        "typealias", "var", "weak", "where", "while",
    ]

    private static let rustKeywords: Set<String> = [
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
        "extern", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut",
        "pub", "ref", "return", "static", "struct", "trait", "type", "unsafe", "use", "where", "while",
    ]

    private static let goKeywords: Set<String> = [
        "break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough",
        "for", "func", "go", "goto", "if", "import", "interface", "map", "package", "range",
        "return", "select", "struct", "switch", "type", "var",
    ]

    private static let jsKeywords: Set<String> = [
        "as", "async", "await", "break", "case", "catch", "class", "const", "continue", "debugger",
        "default", "delete", "do", "else", "enum", "export", "extends", "finally", "for", "from",
        "function", "if", "implements", "import", "in", "instanceof", "interface", "let", "new",
        "of", "package", "private", "protected", "public", "readonly", "return", "static", "switch",
        "throw", "try", "type", "typeof", "var", "void", "while", "with", "yield",
    ]

    private static let pythonKeywords: Set<String> = [
        "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
        "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in", "is",
        "lambda", "match", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
        "with", "yield",
    ]

    private static let shellKeywords: Set<String> = [
        "if", "then", "elif", "else", "fi", "case", "esac", "for", "select", "while", "until",
        "do", "done", "in", "function", "time", "export", "local", "readonly", "return", "exit",
        "break", "continue", "source", "echo", "printf", "set", "unset",
    ]

    private static let cKeywords: Set<String> = [
        "auto", "break", "case", "char", "const", "continue", "default", "do", "double", "else",
        "enum", "extern", "float", "for", "goto", "if", "inline", "int", "long", "register",
        "restrict", "return", "short", "signed", "sizeof", "static", "struct", "switch", "typedef",
        "union", "unsigned", "void", "volatile", "while", "class", "namespace", "template",
        "typename", "using", "virtual", "override", "final", "constexpr", "noexcept", "nullptr",
    ]

    private static let configKeywords: Set<String> = [
        "true", "false", "null", "yes", "no", "on", "off",
    ]

    private static let sqlKeywords: Set<String> = [
        "SELECT", "FROM", "WHERE", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE",
        "CREATE", "TABLE", "ALTER", "DROP", "INDEX", "VIEW", "JOIN", "INNER", "LEFT", "RIGHT",
        "FULL", "ON", "AS", "AND", "OR", "NOT", "IN", "IS", "NULL", "ORDER", "BY", "GROUP",
        "HAVING", "LIMIT", "OFFSET", "DISTINCT", "UNION", "ALL", "CASE", "WHEN", "THEN", "ELSE",
        "END", "EXISTS", "PRIMARY", "KEY", "FOREIGN", "REFERENCES", "BEGIN", "COMMIT", "ROLLBACK",
    ]
}

/// Pairs asynchronously computed highlighting tokens with the exact task key they were produced for
/// so stale tokens never render after source text or language changes.
struct KeyedHighlightState<Value: Sendable>: Sendable {
    let key: String
    let value: Value

    nonisolated func value(for currentKey: String) -> Value? {
        key == currentKey ? value : nil
    }
}

/// Thread-safe bounded cache for tokenized source blocks so SwiftUI body passes never re-scan.
final class SyntaxHighlightCache: Sendable {
    static let shared = SyntaxHighlightCache()
    static let maxEntries = 256

    private struct Key: Hashable, Sendable {
        let language: SyntaxHighlighter.Language
        let text: String
    }

    private let cache: BoundedValueCache<Key, [SyntaxHighlighter.Token]>

    nonisolated init(maxEntries: Int = SyntaxHighlightCache.maxEntries) {
        self.cache = BoundedValueCache<Key, [SyntaxHighlighter.Token]>(maxEntries: maxEntries)
    }

    nonisolated var entryCount: Int {
        cache.entryCount
    }

    nonisolated func tokens(for text: String, language: SyntaxHighlighter.Language) -> [SyntaxHighlighter.Token] {
        if language == .plain || text.utf8.count > SyntaxHighlighter.maxBlockBytes {
            return SyntaxHighlighter.tokenize(text, language: language)
        }
        return cache.getOrCompute(Key(language: language, text: text)) {
            SyntaxHighlighter.tokenize(text, language: language)
        }
    }
}
