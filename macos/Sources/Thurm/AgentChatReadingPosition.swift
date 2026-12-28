import SwiftUI

struct ChatVisibleRows: PreferenceKey {
    static let defaultValue: [String: CGRect] = [:]

    static func reduce(value: inout [String: CGRect], nextValue: () -> [String: CGRect]) {
        value.merge(nextValue(), uniquingKeysWith: { _, latest in latest })
    }
}

/// Keep the observed row and the in-progress restore separate. A lazy stack can
/// briefly report a completely different set of rows after inserting history.
@MainActor
final class AgentChatReadingPosition {
    struct Anchor: Equatable {
        let id: String
        let y: CGFloat
        let height: CGFloat

        func targetY(height newHeight: CGFloat, resized: Bool) -> CGFloat {
            guard resized, height > 0, y < 0 else { return y }
            return y * newHeight / height
        }
    }

    weak var probe: NSView?
    private var frames: [String: CGRect] = [:]
    private(set) var anchor: Anchor?
    private var restoration: Task<Void, Never>?
    private var scrolling = false
    private(set) var isFollowing = false
    private var capture: Task<Void, Never>?

    var scrollView: NSScrollView? { probe?.enclosingScrollView }

    func observe(_ rows: [String: CGRect]) {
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
        anchor = Anchor(id: row.key, y: row.value.minY, height: row.value.height)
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

    func latest(using proxy: ScrollViewProxy) {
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

    func restore(using proxy: ScrollViewProxy, resized: Bool) {
        guard !scrolling, let anchor else { return }
        cancel()
        restoration = Task { @MainActor [weak self] in
            guard let self, !Task.isCancelled else { return }
            if frames[anchor.id] == nil {
                proxy.scrollTo(anchor.id, anchor: .top)
            }
            // Wait for lazy row creation and any subsequent height correction.
            for _ in 0..<5 {
                do { try await Task.sleep(for: .milliseconds(24)) } catch { return }
                guard let scrollView else { break }
                guard let frame = frames[anchor.id] else {
                    proxy.scrollTo(anchor.id, anchor: .top)
                    continue
                }
                let delta = frame.minY - anchor.targetY(height: frame.height, resized: resized)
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

struct ChatScrollProbe: NSViewRepresentable {
    let reading: AgentChatReadingPosition

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        reading.probe = view
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {}
}
