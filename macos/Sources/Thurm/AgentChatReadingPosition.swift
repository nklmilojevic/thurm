import SwiftUI

struct ChatTranscriptContext {
    let reading: AgentChatReadingPosition
    let space: Namespace.ID
    let rowID: String
}

extension EnvironmentValues {
    @Entry var chatTranscript: ChatTranscriptContext?
}

enum ChatLocation: Hashable {
    case row(String)
    case block(row: String, segment: String)
    case activity(UInt64)
    case step(UInt64)

    init(_ item: AgentChatDisplayItem) {
        if case .activity(let group) = item {
            self = .activity(group.firstSeq)
        } else {
            self = .row(item.id)
        }
    }

    func resolve(in items: [AgentChatDisplayItem]) -> (id: String, location: Self)? {
        switch self {
        case .row(let id), .block(let id, _): return (id, self)
        case .activity(let seq), .step(let seq):
            for case .activity(let group) in items where group.steps.contains(where: { $0.seq == seq }) {
                if case .step = self { return (group.id, self) }
                return (group.id, .activity(group.firstSeq))
            }
            return nil
        }
    }
}

struct ChatVisibleRows: PreferenceKey {
    static let defaultValue: [ChatLocation: CGRect] = [:]

    static func reduce(value: inout [ChatLocation: CGRect], nextValue: () -> [ChatLocation: CGRect]) {
        value.merge(nextValue(), uniquingKeysWith: { _, latest in latest })
    }
}

/// Keep the observed row and the in-progress restore separate. A lazy stack can
/// briefly report a completely different set of rows after inserting history.
@MainActor
final class AgentChatReadingPosition {
    struct Passage {
        let segment: String
        let character: Int
        let lineY: CGFloat
    }

    struct Anchor {
        let location: ChatLocation
        let y: CGFloat
        let passage: Passage?
    }

    typealias Prose = SelectableProseTextView.ProseNSTextView
    let prose = NSHashTable<Prose>.weakObjects()
    weak var probe: NSView?
    private var frames: [ChatLocation: CGRect] = [:]
    private(set) var anchor: Anchor?
    private var restoration: Task<Void, Never>?
    private var scrolling = false
    private(set) var isFollowing = false
    private var capture: Task<Void, Never>?

    var scrollView: NSScrollView? { probe?.enclosingScrollView }

    func observe(_ rows: [ChatLocation: CGRect]) {
        frames = rows
        capture?.cancel()
        guard restoration == nil else { return }
        // SwiftUI reports new frames before the corresponding onChange callback.
        capture = Task { @MainActor [weak self] in
            guard !Task.isCancelled else { return }
            self?.captureAnchor()
        }
    }

    private func captureAnchor() {
        guard let scrollView, scrollView.bounds.height > 0,
              let row = frames.filter({ $0.value.maxY > 0 && $0.value.minY < scrollView.bounds.height })
                .min(by: { $0.value.minY < $1.value.minY }) else { return }
        if case .activity = row.key, row.value.minY < 0,
           let step = frames.filter({ key, frame in
               guard case .step = key else { return false }
               return frame.maxY > 0 && frame.minY < min(row.value.maxY, scrollView.bounds.height)
           }).min(by: { $0.value.minY < $1.value.minY }) {
            anchor = Anchor(location: step.key, y: step.value.minY, passage: nil)
            return
        }
        var passage: Passage?
        if case .row(let id) = row.key, row.value.minY < 0 {
            if let block = frames.first(where: { key, frame in
                guard case .block(let rowID, _) = key else { return false }
                return rowID == id && frame.minY <= 0 && frame.maxY > 0
            }) {
                anchor = Anchor(location: block.key, y: block.value.minY, passage: nil)
                return
            }
            let clip = scrollView.contentView
            for text in prose.allObjects where text.rowID == id {
                let top = text.convert(clip.bounds, from: clip).minY
                guard top >= 0, top < text.bounds.height,
                      let layout = text.layoutManager, let container = text.textContainer,
                      layout.numberOfGlyphs > 0 else { continue }
                let point = CGPoint(x: 0, y: top - text.textContainerOrigin.y)
                let glyph = layout.glyphIndex(for: point, in: container)
                guard glyph < layout.numberOfGlyphs else { continue }
                let character = layout.characterIndexForGlyph(at: glyph)
                if let y = text.lineY(character: character, in: clip) {
                    passage = Passage(segment: text.segmentID, character: character, lineY: y)
                    break
                }
            }
        }
        anchor = Anchor(location: row.key, y: row.value.minY, passage: passage)
    }

    func cancel() {
        capture?.cancel()
        isFollowing = false
        restoration?.cancel()
        restoration = nil
    }

    func beginScrolling() {
        scrolling = true
        cancel()
    }

    func endScrolling() {
        scrolling = false
        observe(frames)
    }

    func showMatch(_ item: AgentChatDisplayItem, using proxy: ScrollViewProxy) {
        cancel()
        let location = ChatLocation(item)
        let id = item.id
        withAnimation(.easeInOut(duration: 0.2)) {
            proxy.scrollTo(id, anchor: .center)
        }
        // A newly prepended lazy row may not have a scroll target until the next layout.
        restoration = Task { @MainActor [weak self] in
            for delay in [220, 32, 32] {
                do { try await Task.sleep(for: .milliseconds(delay)) } catch { return }
                guard let self, let scrollView else { break }
                if let frame = frames[location], frame.maxY > 0, frame.minY < scrollView.bounds.height { break }
                proxy.scrollTo(id, anchor: .center)
            }
            self?.restoration = nil
            self?.captureAnchor()
        }
    }

    func latest(using proxy: ScrollViewProxy, explicit: Bool = false) {
        if explicit { scrolling = false }
        guard !scrolling else { return }
        cancel()
        isFollowing = true
        proxy.scrollTo("bottom-anchor", anchor: .bottom)
        restoration = Task { @MainActor [weak self] in
            for _ in 0..<5 {
                do { try await Task.sleep(for: .milliseconds(24)) } catch { return }
                guard let scroll = self?.scrollView, let document = scroll.documentView else { break }
                let clip = scroll.contentView
                let end = max(0, document.bounds.maxY - clip.bounds.height)
                if abs(clip.bounds.minY - end) > 0.5 {
                    clip.scroll(to: CGPoint(x: clip.bounds.minX, y: end))
                    scroll.reflectScrolledClipView(clip)
                }
            }
            self?.restoration = nil
            self?.isFollowing = false
            self?.captureAnchor()
        }
    }

    func restore(using proxy: ScrollViewProxy, items: [AgentChatDisplayItem]) {
        guard !scrolling, let anchor, let (id, location) = anchor.location.resolve(in: items) else { return }
        cancel()
        restoration = Task { @MainActor [weak self] in
            guard let self, !Task.isCancelled else { return }
            if frames[location] == nil {
                proxy.scrollTo(id, anchor: .top)
            }
            // Wait for lazy row creation and any subsequent height correction.
            for _ in 0..<5 {
                do { try await Task.sleep(for: .milliseconds(24)) } catch { return }
                guard let scrollView else { break }
                guard let frame = frames[location] else {
                    proxy.scrollTo(id, anchor: .top)
                    continue
                }
                var delta = frame.minY - anchor.y
                if let passage = anchor.passage,
                   let text = prose.allObjects.first(where: { $0.rowID == id && $0.segmentID == passage.segment }),
                   let y = text.lineY(character: passage.character, in: scrollView.contentView) {
                    delta = y - passage.lineY
                }
                if abs(delta) > 0.5 {
                    let clip = scrollView.contentView
                    clip.scroll(to: CGPoint(x: clip.bounds.minX, y: clip.bounds.minY + delta))
                    scrollView.reflectScrolledClipView(clip)
                }
            }
            restoration = nil
            observe(frames)
        }
    }
}

private extension SelectableProseTextView.ProseNSTextView {
    func lineY(character: Int, in clip: NSClipView) -> CGFloat? {
        guard let layout = layoutManager, character < (textStorage?.length ?? 0) else { return nil }
        let glyph = layout.glyphIndexForCharacter(at: character)
        let rect = layout.lineFragmentRect(forGlyphAt: glyph, effectiveRange: nil)
        return clip.convert(rect, from: self).minY + textContainerOrigin.y - clip.bounds.minY
    }
}

struct ChatScrollProbe: NSViewRepresentable {
    let reading: AgentChatReadingPosition

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        reading.probe = view
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {}
}
