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

    @MainActor
    func testThemedShellAndCategoryProcessIconsFollowTheme() throws {
        func srgb(_ color: NSColor) throws -> (r: CGFloat, g: CGFloat, b: CGFloat) {
            let c = try XCTUnwrap(color.usingColorSpace(.sRGB))
            return (c.redComponent, c.greenComponent, c.blueComponent)
        }
        func assertEqualColor(_ a: NSColor, _ b: NSColor, _ message: String,
                              file: StaticString = #filePath, line: UInt = #line) throws {
            let ca = try srgb(a), cb = try srgb(b)
            XCTAssertEqual(ca.r, cb.r, accuracy: 0.005, "\(message) r", file: file, line: line)
            XCTAssertEqual(ca.g, cb.g, accuracy: 0.005, "\(message) g", file: file, line: line)
            XCTAssertEqual(ca.b, cb.b, accuracy: 0.005, "\(message) b", file: file, line: line)
        }

        let mocha = Theme(name: "catppuccin-mocha", foreground: 0xcdd6f4, background: 0x1e1e2e,
                          cursor: 0xf5e0dc, cursorText: 0x1e1e2e, selectionForeground: 0x1e1e2e,
                          selectionBackground: 0xf5e0dc, palette: [])
        let chrome = ChromePalette(theme: mocha)

        // Shell and unknown running process adopt the theme tile and primary text color.
        for icon in [PaneIcon.shell, .program(nil)] {
            let themed = icon.tileColors(chrome: chrome, themed: true)
            try assertEqualColor(themed.fill, chrome.iconTile, "\(icon) themed fill")
            try assertEqualColor(themed.ink, chrome.contentPrimary, "\(icon) themed ink")

            let classic = icon.tileColors(chrome: chrome, themed: false)
            try assertEqualColor(classic.fill, NSColor(white: 0.11, alpha: 1), "\(icon) classic fill")
            try assertEqualColor(classic.ink, NSColor(srgbRed: 0.35, green: 0.85, blue: 0.4, alpha: 1),
                                 "\(icon) classic ink")
        }

        // Neutral category programs adopt the theme tile and text color (respecting custom ink if set).
        let git = ProgramMatch(id: "git", name: "Git", icon: "git", color: nil, ink: nil)
        let gitThemed = PaneIcon.program(git).tileColors(chrome: chrome, themed: true)
        try assertEqualColor(gitThemed.fill, chrome.iconTile, "category program themed fill")
        try assertEqualColor(gitThemed.ink, chrome.contentPrimary, "category program themed ink")

        let gitClassic = PaneIcon.program(git).tileColors(chrome: chrome, themed: false)
        try assertEqualColor(gitClassic.fill, NSColor(white: 0.11, alpha: 1), "category program classic fill")
        try assertEqualColor(gitClassic.ink, NSColor(white: 0.88, alpha: 1), "category program classic ink")

        let customInk = ProgramMatch(id: "custom", name: "Custom", icon: "build", color: nil, ink: 0xff5500)
        let customInkThemed = PaneIcon.program(customInk).tileColors(chrome: chrome, themed: true)
        try assertEqualColor(customInkThemed.fill, chrome.iconTile, "custom ink program themed fill")
        try assertEqualColor(customInkThemed.ink, colorFromRGB(0xff5500), "custom ink preserved")

        // Branded programs with an explicit fill color and agents keep their brand colors.
        let nvim = ProgramMatch(id: "neovim", name: "Neovim", icon: "neovim", color: 0x57a143, ink: 0xffffff)
        let nvimThemed = PaneIcon.program(nvim).tileColors(chrome: chrome, themed: true)
        try assertEqualColor(nvimThemed.fill, colorFromRGB(0x57a143), "branded program fill preserved")
        try assertEqualColor(nvimThemed.ink, colorFromRGB(0xffffff), "branded program ink preserved")

        let claudeThemed = PaneIcon.claude.tileColors(chrome: chrome, themed: true)
        let claudeClassic = PaneIcon.claude.tileColors(chrome: chrome, themed: false)
        try assertEqualColor(claudeThemed.fill, claudeClassic.fill, "agent fill unchanged")
        try assertEqualColor(claudeThemed.ink, claudeClassic.ink, "agent ink unchanged")
    }

    @MainActor
    func testThemedTilesDifferAcrossThemesAndKeepTopRimDepth() throws {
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

        let mocha = ChromePalette(theme: Theme(
            name: "catppuccin-mocha", foreground: 0xcdd6f4, background: 0x1e1e2e,
            cursor: 0xf5e0dc, cursorText: 0x1e1e2e, selectionForeground: 0x1e1e2e,
            selectionBackground: 0xf5e0dc, palette: []
        ))
        let latte = ChromePalette(theme: Theme(
            name: "catppuccin-latte", foreground: 0x4c4f69, background: 0xeff1f5,
            cursor: 0xdc8a78, cursorText: 0xeff1f5, selectionForeground: 0xeff1f5,
            selectionBackground: 0xdc8a78, palette: []
        ))

        let git = PaneIcon.program(ProgramMatch(id: "git", name: "Git", icon: "git", color: nil, ink: nil))
        for icon in [PaneIcon.shell, git] {
            let darkImg = icon.tile(size: 20, chrome: mocha, themed: true)
            let lightImg = icon.tile(size: 20, chrome: latte, themed: true)
            XCTAssertFalse(darkImg === lightImg, "\(icon) cache must separate themes")

            let darkRep = try rasterize(darkImg)
            let lightRep = try rasterize(lightImg)
            let midX = darkRep.pixelsWide / 2
            XCTAssertLessThan(try luma(darkRep, x: midX, y: darkRep.pixelsHigh - 4),
                              try luma(lightRep, x: midX, y: lightRep.pixelsHigh - 4),
                              "\(icon) dark tile should render darker than light tile")
            for rep in [darkRep, lightRep] {
                let corner = try XCTUnwrap(rep.colorAt(x: 0, y: 0))
                XCTAssertEqual(corner.alphaComponent, 0, accuracy: 0.01)
                XCTAssertGreaterThan(try luma(rep, x: midX, y: 0),
                                     try luma(rep, x: midX, y: rep.pixelsHigh - 1),
                                     "\(icon) top rim should stay brighter than bottom edge")
            }
        }
    }

    @MainActor
    func testAppConfigParsesThemeIcons() {
        let cfg = AppConfig()
        XCTAssertTrue(cfg.themeIcons)
        cfg.apply(["config": ["colors": ["theme_icons": false]]])
        XCTAssertFalse(cfg.themeIcons)
        cfg.apply(["config": ["colors": ["theme_icons": true]]])
        XCTAssertTrue(cfg.themeIcons)
    }
}
