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
        let shaper = try XCTUnwrap(FontShaper(config: cfg, fontSize: 14, scale: 2, device: device))
        let resolvedFamily = CTFontCopyFamilyName(shaper.styleFonts[0]) as String
        XCTAssertEqual(
            resolvedFamily.caseInsensitiveCompare(family),
            .orderedSame,
            "Expected font family '\(family)' to resolve, got '\(resolvedFamily)'"
        )
        return shaper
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

    @discardableResult
    private func assertFastMatchesCoreText(
        shaper: FontShaper,
        cells: [thurm_cell],
        clusters: [Int: String] = [:],
        file: StaticString = #filePath,
        line: UInt = #line
    ) -> [ShapedGlyph] {
        shaper.purgeCaches()
        shaper.bypassASCIIFastPathForTesting = false
        let fast = cells.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: clusters) }

        shaper.purgeCaches()
        shaper.bypassASCIIFastPathForTesting = true
        let coreText = cells.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: clusters) }
        shaper.bypassASCIIFastPathForTesting = false

        XCTAssertEqual(fast, coreText, file: file, line: line)
        return fast
    }

    func testASCIIFastPathMatchesCoreTextAcrossMenloAndJetBrainsMono() throws {
        let samples = [
            "Hello, world! 42 items in /usr/local/bin/thurm-daemon",
            "Compiling thurm-ffi v0.40.0 (/Users/dev/thurm/crates/thurm-ffi/src/lib.rs)",
            "func compute(a: Int, b: Int) -> Int { return a != b && a <= b || a >= 0 ? a + b : 0 }",
            "x === y; a !== b; foo::bar; // comment /* block */ |> pipe <| back << >>",
            "Timestamp 12:30:45 hex 0xDEADBEEF 0XFF res 1920x1080 www.example.com",
            "A:B HTTP:80 TODO:1 A:0 0:A",
            "Uppercase grave A` B` Z` and lowercase a` and fi fl ff ffi ffl fb fh fk fj ft st ct",
            "   leading and   multiple   spaces   trailing   ",
            "!\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~",
            "Mixed ASCII ✓ check and emoji 🚀 plus 中文 CJK and trailing plain ascii",
        ]

        let configs: [(String, [String])] = [
            ("Menlo", []),
            ("Menlo", ["-calt", "-liga", "-dlig"]),
            ("Menlo", ["-calt", "-liga", "-dlig", "-clig"]),
            ("JetBrains Mono", []),
            ("JetBrains Mono", ["-calt", "-liga", "-dlig"]),
            ("JetBrains Mono", ["-calt", "-liga", "-dlig", "-clig"]),
            ("JetBrains Mono", ["zero"]),
            ("JetBrains Mono", ["-calt", "-liga", "-dlig", "zero"]),
            ("JetBrains Mono", ["-calt", "-liga", "-dlig", "-clig", "zero"]),
            ("Helvetica Neue", []),
            ("Hoefler Text", []),
        ]

        for (family, features) in configs {
            let shaper = try makeShaper(family: family, features: features)
            shaper.resetFastPathCountersForTesting()
            for sample in samples {
                // Single regular style
                assertFastMatchesCoreText(shaper: shaper, cells: makeCells(sample))
                // Mixed bold/italic/bold-italic runs every 5 cols (including across punctuation pairs)
                assertFastMatchesCoreText(
                    shaper: shaper,
                    cells: makeCells(sample, styleForCol: { UInt16(($0 / 5) % 4) })
                )
            }
            if family == "Menlo" || family == "JetBrains Mono" {
                XCTAssertGreaterThan(
                    shaper.asciiRowFastPathHitsForTesting,
                    0,
                    "Expected tryShapeASCIIRow fast-path hits for \(family) \(features)"
                )
                XCTAssertGreaterThan(
                    shaper.asciiRunFastPathHitsForTesting,
                    0,
                    "Expected tryShapeASCIIRun fast-path hits for \(family) \(features)"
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

        // Targeted ligature-context check on JetBrains Mono: disabling only calt/liga/dlig leaves
        // clig active so ligature-context rows must bypass the fast path, while also disabling clig
        // allows the row fast path to hit.
        let ligRow = makeCells("a -> b != c")
        let partialDisable = try makeShaper(family: "JetBrains Mono", features: ["-calt", "-liga", "-dlig"])
        partialDisable.resetFastPathCountersForTesting()
        assertFastMatchesCoreText(shaper: partialDisable, cells: ligRow)
        XCTAssertEqual(partialDisable.asciiRowFastPathHitsForTesting, 0)
        XCTAssertEqual(partialDisable.asciiRunFastPathHitsForTesting, 0)

        let fullDisable = try makeShaper(family: "JetBrains Mono", features: ["-calt", "-liga", "-dlig", "-clig"])
        fullDisable.resetFastPathCountersForTesting()
        assertFastMatchesCoreText(shaper: fullDisable, cells: ligRow)
        XCTAssertGreaterThan(fullDisable.asciiRowFastPathHitsForTesting, 0)
    }

    func testASCIIFastPathBypassesNonAllowlistedOpenTypeFeatures() throws {
        let cases: [(family: String, features: [String], text: String)] = [
            ("Helvetica Neue", ["-calt", "-liga", "-dlig", "frac"], "1/2 3/4 5/8"),
            ("Helvetica Neue", ["-calt", "-liga", "-dlig", "ordn"], "1a 2o 1st 2nd"),
            ("Hoefler Text", ["-calt", "-liga", "-dlig", "frac"], "1/2 3/4"),
            ("Hoefler Text", ["-calt", "-liga", "-dlig", "ordn"], "1a 2o"),
            ("JetBrains Mono", ["-calt", "-liga", "-dlig", "frac"], "1/2 3/4"),
            ("JetBrains Mono", ["-calt", "-liga", "-dlig", "ordn"], "1a 2o"),
        ]

        for testCase in cases {
            let shaper = try makeShaper(family: testCase.family, features: testCase.features)
            shaper.resetFastPathCountersForTesting()
            assertFastMatchesCoreText(shaper: shaper, cells: makeCells(testCase.text))
            XCTAssertEqual(
                shaper.asciiRowFastPathHitsForTesting,
                0,
                "Unsafe enabled feature \(testCase.features) must bypass tryShapeASCIIRow"
            )
            XCTAssertEqual(
                shaper.asciiRunFastPathHitsForTesting,
                0,
                "Unsafe enabled feature \(testCase.features) must bypass tryShapeASCIIRun"
            )
        }
    }

    func testASCIIFastPathMatchesCoreTextWithClustersWideAndNerdFontIcons() throws {
        let shaper = try makeShaper(family: "JetBrains Mono")
        shaper.resetFastPathCountersForTesting()

        // Combining cluster on col 5 with distinct styles on prefix (regular), cluster run (bold,
        // skipped by `hasCluster` before `tryShapeASCIIRun`; `startCount > 0` rollback is exercised
        // by the wide and icon cases below), and suffix (italic).
        let clusterCells = makeCells("cafe e test", styleForCol: { col in
            if col < 4 { return 0 }
            if col < 7 { return CellFlag.bold }
            return CellFlag.italic
        })
        assertFastMatchesCoreText(shaper: shaper, cells: clusterCells, clusters: [5: "e\u{0301}"])
        XCTAssertGreaterThan(shaper.asciiRunFastPathHitsForTesting, 0)

        // Pure-ASCII multi-scalar cluster (`clusters: [5: "ae"]`) in a distinct style run must match
        // CoreText and record zero `asciiRunFastPathHitsForTesting` increment on the cluster run
        // (only the regular prefix and italic suffix runs hit the ASCII run fast path).
        let beforeASCIIClusterHits = shaper.asciiRunFastPathHitsForTesting
        let asciiClusterCells = makeCells("pre  a  end", styleForCol: { col in
            if col < 4 { return 0 }
            if col < 7 { return CellFlag.bold }
            return CellFlag.italic
        })
        assertFastMatchesCoreText(shaper: shaper, cells: asciiClusterCells, clusters: [5: "ae"])
        XCTAssertEqual(shaper.asciiRunFastPathHitsForTesting - beforeASCIIClusterHits, 2)

        // Single-run row containing only pure-ASCII text + pure-ASCII multi-scalar cluster at col 5
        // must record zero fast-path hits.
        let beforeSingleRunClusterHits = shaper.asciiRunFastPathHitsForTesting
        let beforeSingleRunRowHits = shaper.asciiRowFastPathHitsForTesting
        assertFastMatchesCoreText(shaper: shaper, cells: makeCells("helloa world"), clusters: [5: "ae"])
        XCTAssertEqual(shaper.asciiRunFastPathHitsForTesting, beforeSingleRunClusterHits)
        XCTAssertEqual(shaper.asciiRowFastPathHitsForTesting, beforeSingleRunRowHits)

        // Wide cell + wideSpacer alongside distinct-style ASCII runs, including a bold run that starts
        // with ASCII ("ok") and then hits a wide CJK glyph so tryShapeASCIIRun rolls back from startCount > 0.
        let beforeWideHits = shaper.asciiRunFastPathHitsForTesting
        var wideCells = makeCells("hi ok  end", styleForCol: { col in
            if col < 3 { return 0 }
            if col < 7 { return CellFlag.bold }
            return CellFlag.italic
        })
        wideCells[5].ch = 0x4E2D // 中
        wideCells[5].flags |= CellFlag.wide
        wideCells[6].ch = 32
        wideCells[6].flags |= CellFlag.wideSpacer
        assertFastMatchesCoreText(shaper: shaper, cells: wideCells)
        XCTAssertGreaterThan(shaper.asciiRunFastPathHitsForTesting, beforeWideHits)

        // Nerd Font icon followed by space (span 2) and followed by text (span 1), with distinct styles
        // so pure ASCII prefix/suffix hit tryShapeASCIIRun while the icon run rolls back to CoreText.
        let beforeIconHits = shaper.asciiRunFastPathHitsForTesting
        var iconCells = makeCells("pre ab  cd y end", styleForCol: { col in
            if col < 4 { return 0 }
            if col < 12 { return CellFlag.bold }
            return CellFlag.italic
        })
        iconCells[6].ch = 0xF015 // Nerd Font home icon followed by space (span 2)
        iconCells[10].ch = 0xF015 // Nerd Font home icon followed by text (span 1)
        let iconGlyphs = assertFastMatchesCoreText(shaper: shaper, cells: iconCells)
        XCTAssertGreaterThan(shaper.asciiRunFastPathHitsForTesting, beforeIconHits)
        let iconAt6 = iconGlyphs.filter { $0.col == 6 }
        XCTAssertEqual(iconAt6.count, 1)
        XCTAssertEqual(iconAt6.first?.span, 2)
        let iconAt10 = iconGlyphs.filter { $0.col == 10 }
        XCTAssertEqual(iconAt10.count, 1)
        XCTAssertEqual(iconAt10.first?.span, 1)
    }

    func testFontIdCacheReturnsConsistentIdsForStyleFonts() throws {
        let shaper = try makeShaper(family: "JetBrains Mono")
        let ids = shaper.styleFonts.map { shaper.fontId($0) }
        XCTAssertEqual(ids.count, 4)
        for (idx, font) in shaper.styleFonts.enumerated() {
            XCTAssertEqual(shaper.fontId(font), ids[idx])
            XCTAssertEqual(shaper.font(ids[idx]) as AnyObject === font as AnyObject, true)
        }

        // Register a non-primary fallback CTFont and verify repeated lookups hit `fontPtrIndex`.
        let fallback1 = CTFontCreateWithName("Menlo-Regular" as CFString, 28, nil)
        let fallbackId1 = shaper.fontId(fallback1)
        XCTAssertFalse(ids.contains(fallbackId1))
        XCTAssertEqual(shaper.fontId(fallback1), fallbackId1)
        XCTAssertTrue(shaper.font(fallbackId1) as AnyObject === fallback1 as AnyObject)

        // Create a distinct CTFont instance with the exact same PostScript name and size
        // (differing only in cascade metadata so CoreText does not intern the pointer)
        // and verify `fontIndex` resolves it to the same fontId.
        let cascade = [
            CTFontDescriptorCreateWithAttributes([kCTFontFamilyNameAttribute as String: "Helvetica"] as CFDictionary),
        ]
        let distinctDesc = CTFontDescriptorCreateWithAttributes([
            kCTFontNameAttribute as String: CTFontCopyPostScriptName(fallback1) as String,
            kCTFontCascadeListAttribute as String: cascade,
        ] as CFDictionary)
        let fallback2 = CTFontCreateWithFontDescriptor(distinctDesc, CTFontGetSize(fallback1), nil)
        XCTAssertEqual(CTFontCopyPostScriptName(fallback2) as String, CTFontCopyPostScriptName(fallback1) as String)
        XCTAssertEqual(CTFontGetSize(fallback2), CTFontGetSize(fallback1))
        XCTAssertNotEqual(ObjectIdentifier(fallback2), ObjectIdentifier(fallback1))
        XCTAssertEqual(shaper.fontId(fallback2), fallbackId1)
    }
}
