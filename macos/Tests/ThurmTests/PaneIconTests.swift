import XCTest
@testable import Thurm

final class PaneIconTests: XCTestCase {
    /// Each tile further back is smaller, still centered, and peeks out higher than the one in
    /// front of it.
    func testCardsBehindShrinkAndRise() {
        let size: CGFloat = 20
        let front = NSRect(x: 0, y: 0, width: size, height: size)
        var previous = front
        for depth in 1...PaneIcon.maxBehind {
            let card = PaneIcon.card(depth, size: size)
            XCTAssertLessThan(card.width, previous.width)
            XCTAssertEqual(card.width, card.height)
            XCTAssertEqual(card.midX, front.midX, accuracy: 0.001)
            XCTAssertLessThan(card.minY, previous.minY)
            previous = card
        }
    }

    /// The tiles behind only peek: each one stays mostly hidden behind the one in front.
    func testCardsBehindOnlyPeek() {
        let size: CGFloat = 20
        for depth in 1...PaneIcon.maxBehind {
            let card = PaneIcon.card(depth, size: size)
            let inFront = depth == 1 ? NSRect(x: 0, y: 0, width: size, height: size) : PaneIcon.card(depth - 1, size: size)
            XCTAssertGreaterThan(inFront.minY - card.minY, 1)
            XCTAssertLessThan(inFront.minY - card.minY, size * 0.2)
        }
        XCTAssertLessThanOrEqual(-PaneIcon.card(PaneIcon.maxBehind, size: size).minY, 6,
                                 "the deepest tile must fit above the tile in a 26pt tab pill")
    }

    @MainActor
    func testOpenCodePaneIconInitializesAndDraws() throws {
        let info = try XCTUnwrap(PaneInfo(json: [
            "id": 1,
            "title": "opencode",
            "alive": true,
            "agent": [
                "name": "OpenCode",
                "kind": "OpenCode",
                "status": "Working",
            ],
        ]))
        let icon = PaneIcon(info)
        XCTAssertEqual(icon, .opencode)

        let glyph = icon.glyph(size: 16)
        XCTAssertEqual(glyph.size, NSSize(width: 16, height: 16))
        XCTAssertNotNil(glyph.tiffRepresentation)

        let tile = icon.tile(size: 20)
        XCTAssertEqual(tile.size, NSSize(width: 20, height: 20))
        XCTAssertNotNil(tile.tiffRepresentation)
    }

    /// Tiles stay strictly clipped to their rounded silhouette (no outer stroke halo) and light
    /// their top rim brighter than their bottom edge.
    @MainActor
    func testTileClipsInsideSilhouetteAndLightsTopRim() throws {
        func rasterize(_ image: NSImage) throws -> NSBitmapImageRep {
            let w = Int(image.size.width * 2)
            let h = Int(image.size.height * 2)
            let rep = try XCTUnwrap(NSBitmapImageRep(
                bitmapDataPlanes: nil, pixelsWide: w, pixelsHigh: h,
                bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
            ))
            rep.size = image.size
            NSGraphicsContext.saveGraphicsState()
            NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
            image.draw(in: NSRect(origin: .zero, size: image.size))
            NSGraphicsContext.restoreGraphicsState()
            return rep
        }
        func luma(_ rep: NSBitmapImageRep, x: Int, y: Int) throws -> CGFloat {
            let c = try XCTUnwrap(rep.colorAt(x: x, y: y)?.usingColorSpace(.sRGB))
            return 0.2126 * c.redComponent + 0.7152 * c.greenComponent + 0.0722 * c.blueComponent
        }

        for icon in [PaneIcon.agy, .shell, .claude, .codex] {
            let rep = try rasterize(icon.tile(size: 18))
            let corner = try XCTUnwrap(rep.colorAt(x: 0, y: 0))
            XCTAssertEqual(corner.alphaComponent, 0, accuracy: 0.01,
                           "\(icon) corner should stay transparent with no outside stroke bleed")

            let midX = rep.pixelsWide / 2
            let topEdge = try XCTUnwrap(rep.colorAt(x: midX, y: 0)?.usingColorSpace(.sRGB))
            let botEdge = try XCTUnwrap(rep.colorAt(x: midX, y: rep.pixelsHigh - 1)?.usingColorSpace(.sRGB))
            XCTAssertEqual(topEdge.alphaComponent, 1, accuracy: 0.02)
            XCTAssertEqual(botEdge.alphaComponent, 1, accuracy: 0.02)
            XCTAssertGreaterThan(try luma(rep, x: midX, y: 0),
                                 try luma(rep, x: midX, y: rep.pixelsHigh - 1),
                                 "\(icon) top rim should be brighter than bottom edge")
        }
    }
}
