import CoreText
import CThurm
import Metal
import XCTest
@testable import Thurm

@MainActor
final class FontShaperFastPathTests: XCTestCase {
    private var device: MTLDevice!

    override func setUp() async throws {
        try await super.setUp()
        device = try XCTUnwrap(MTLCreateSystemDefaultDevice(), "no Metal device")
        let fontDir = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("Resources/fonts")
        for file in [
            "JetBrainsMono-Regular.ttf",
            "JetBrainsMono-Bold.ttf",
            "JetBrainsMono-Italic.ttf",
            "JetBrainsMono-BoldItalic.ttf",
            "SymbolsNerdFontMono-Regular.ttf",
        ] {
            CTFontManagerRegisterFontsForURL(fontDir.appendingPathComponent(file) as CFURL, .process, nil)
        }
    }

    private func makeShaper(family: String, features: [String] = []) throws -> FontShaper {
        let cfg = AppConfig()
        cfg.fontFamily = family
        cfg.fontFeatures = features
        cfg.nerdFontSymbols = true
        return try XCTUnwrap(FontShaper(config: cfg, fontSize: 14, scale: 2, device: device))
    }

    private func makeCells(
        _ text: String,
        styleForCol: (Int) -> UInt16 = { _ in 0 },
        extraFlagsForCol: (Int) -> UInt16 = { _ in 0 }
    ) -> [thurm_cell] {
        var cells: [thurm_cell] = []
        for (idx, scalar) in text.unicodeScalars.enumerated() {
            var cell = thurm_cell()
            cell.ch = scalar.value
            cell.fg = 0xCDD6F4
            cell.bg = 0x1E1E2E
            cell.ul = kNoColor
            cell.flags = CellFlag.defaultBackground | (styleForCol(idx) & 3) | extraFlagsForCol(idx)
            cells.append(cell)
        }
        return cells
    }

    private func assertFastMatchesCoreText(
        shaper: FontShaper,
        cells: [thurm_cell],
        clusters: [Int: String] = [:],
        file: StaticString = #filePath,
        line: UInt = #line
    ) {
        shaper.purgeCaches()
        shaper.bypassASCIIFastPathForTesting = false
        let fast = cells.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: clusters) }

        shaper.purgeCaches()
        shaper.bypassASCIIFastPathForTesting = true
        let coreText = cells.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: clusters) }
        shaper.bypassASCIIFastPathForTesting = false

        XCTAssertEqual(fast, coreText, file: file, line: line)
    }

    func testASCIIFastPathMatchesCoreTextAcrossMenloAndJetBrainsMono() throws {
        let samples = [
            "Hello, world! 42 items in /usr/local/bin/thurm-daemon",
            "Compiling thurm-ffi v0.40.0 (/Users/dev/thurm/crates/thurm-ffi/src/lib.rs)",
            "func compute(a: Int, b: Int) -> Int { return a != b && a <= b || a >= 0 ? a + b : 0 }",
            "x === y; a !== b; foo::bar; // comment /* block */ |> pipe <| back << >>",
            "Timestamp 12:30:45 hex 0xDEADBEEF 0XFF res 1920x1080 www.example.com",
            "Uppercase grave A` B` Z` and lowercase a` and fi fl ff ffi ffl",
            "   leading and   multiple   spaces   trailing   ",
            "!\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~",
            "Mixed ASCII ✓ check and emoji 🚀 plus 中文 CJK and trailing plain ascii",
        ]

        let configs: [(String, [String])] = [
            ("Menlo", []),
            ("Menlo", ["-calt", "-liga", "-dlig"]),
            ("JetBrains Mono", []),
            ("JetBrains Mono", ["-calt", "-liga", "-dlig"]),
            ("JetBrains Mono", ["zero"]),
            ("JetBrains Mono", ["-calt", "-liga", "-dlig", "zero"]),
            ("Helvetica Neue", []),
        ]

        for (family, features) in configs {
            let shaper = try makeShaper(family: family, features: features)
            for sample in samples {
                // Single regular style
                assertFastMatchesCoreText(shaper: shaper, cells: makeCells(sample))
                // Mixed bold/italic/bold-italic runs every 5 cols (including across punctuation pairs)
                assertFastMatchesCoreText(
                    shaper: shaper,
                    cells: makeCells(sample, styleForCol: { UInt16(($0 / 5) % 4) })
                )
            }
            // Cross-style punctuation boundary (`-` regular, `>` bold) must match CoreText.
            assertFastMatchesCoreText(
                shaper: shaper,
                cells: makeCells("a->b != c", styleForCol: { $0 % 2 == 0 ? 0 : CellFlag.bold })
            )
            // Hidden cells and procedural box-drawing cells must match CoreText.
            assertFastMatchesCoreText(
                shaper: shaper,
                cells: makeCells("secret─│box", extraFlagsForCol: { $0 < 6 ? CellFlag.hidden : 0 })
            )
        }
    }

    func testASCIIFastPathMatchesCoreTextWithClustersWideAndNerdFontIcons() throws {
        let shaper = try makeShaper(family: "JetBrains Mono")

        // Combining cluster on col 4 with ASCII before & after.
        let clusterCells = makeCells("cafe e test")
        assertFastMatchesCoreText(shaper: shaper, cells: clusterCells, clusters: [5: "e\u{0301}"])

        // Wide cell + wideSpacer alongside ASCII.
        var wideCells = makeCells("hi  end")
        wideCells[2].ch = 0x4E2D // 中
        wideCells[2].flags |= CellFlag.wide
        wideCells[3].ch = 32
        wideCells[3].flags |= CellFlag.wideSpacer
        assertFastMatchesCoreText(shaper: shaper, cells: wideCells)

        // Nerd Font icon followed by space (span 2) and followed by text (span 1).
        var iconCells = makeCells("x  y z")
        iconCells[1].ch = 0xF015 // Nerd Font home icon
        iconCells[4].ch = 0xF015
        assertFastMatchesCoreText(shaper: shaper, cells: iconCells)
    }

    func testFontIdCacheReturnsConsistentIdsForStyleFonts() throws {
        let shaper = try makeShaper(family: "JetBrains Mono")
        let ids = shaper.styleFonts.map { shaper.fontId($0) }
        XCTAssertEqual(ids.count, 4)
        for (idx, font) in shaper.styleFonts.enumerated() {
            XCTAssertEqual(shaper.fontId(font), ids[idx])
            XCTAssertEqual(shaper.font(ids[idx]) as AnyObject === font as AnyObject, true)
        }
    }
}
