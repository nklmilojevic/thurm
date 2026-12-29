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
        guard let metalDevice = MTLCreateSystemDefaultDevice() else {
            throw XCTSkip("no Metal device")
        }
        device = metalDevice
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
            } else {
                XCTAssertEqual(
                    shaper.asciiRowFastPathHitsForTesting,
                    0,
                    "Unverified font family \(family) must stay on CoreText for rows"
                )
                XCTAssertEqual(
                    shaper.asciiRunFastPathHitsForTesting,
                    0,
                    "Unverified font family \(family) must stay on CoreText for runs"
                )
            }
            // Cross-style punctuation boundary (`-` regular, `>` bold) must match CoreText.
            assertFastMatchesCoreText(
                shaper: shaper,
                cells: makeCells("a->b != c", styleForCol: { $0 % 2 == 0 ? 0 : CellFlag.bold })
            )
            // Hidden cells and procedural box-drawing cells must match CoreText and emit no glyphs.
            let glyphs = assertFastMatchesCoreText(
                shaper: shaper,
                cells: makeCells("secret─│box", extraFlagsForCol: { $0 < 6 ? CellFlag.hidden : 0 })
            )
            XCTAssertEqual(glyphs.map(\.col), [8, 9, 10])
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
        // Positive controls on JetBrains Mono: same ASCII inputs and disabled ligature flags
        // hit tryShapeASCIIRow (pure ASCII row) and tryShapeASCIIRun (mixed-style ASCII prefix +
        // non-ASCII suffix) without unsafe features, and drop to 0 hits once `frac` or `ordn` is added.
        let baseFeatures = ["-calt", "-liga", "-dlig", "-clig"]
        let controlCases: [(feature: String, rowText: String, runText: String, runSplitCol: Int)] = [
            ("frac", "1/2 3/4", "1/2 ✓", 4),
            ("ordn", "1a 2o", "1a ✓", 3),
        ]
        for control in controlCases {
            let baseline = try makeShaper(family: "JetBrains Mono", features: baseFeatures)
            baseline.resetFastPathCountersForTesting()
            assertFastMatchesCoreText(shaper: baseline, cells: makeCells(control.rowText))
            XCTAssertGreaterThan(
                baseline.asciiRowFastPathHitsForTesting,
                0,
                "Baseline JetBrains Mono row for \(control.feature) must hit tryShapeASCIIRow"
            )

            baseline.resetFastPathCountersForTesting()
            let mixedCells = makeCells(control.runText, styleForCol: { $0 < control.runSplitCol ? 0 : CellFlag.bold })
            assertFastMatchesCoreText(shaper: baseline, cells: mixedCells)
            XCTAssertEqual(baseline.asciiRowFastPathHitsForTesting, 0)
            XCTAssertGreaterThan(
                baseline.asciiRunFastPathHitsForTesting,
                0,
                "Baseline JetBrains Mono mixed run for \(control.feature) must hit tryShapeASCIIRun"
            )

            let gated = try makeShaper(family: "JetBrains Mono", features: baseFeatures + [control.feature])
            gated.resetFastPathCountersForTesting()
            assertFastMatchesCoreText(shaper: gated, cells: makeCells(control.rowText))
            assertFastMatchesCoreText(shaper: gated, cells: mixedCells)
            XCTAssertEqual(
                gated.asciiRowFastPathHitsForTesting,
                0,
                "Enabling \(control.feature) must bypass tryShapeASCIIRow"
            )
            XCTAssertEqual(
                gated.asciiRunFastPathHitsForTesting,
                0,
                "Enabling \(control.feature) must bypass tryShapeASCIIRun"
            )
        }

        let cases: [(family: String, features: [String], text: String)] = [
            ("Helvetica Neue", ["-calt", "-liga", "-dlig", "frac"], "1/2 3/4 5/8"),
            ("Helvetica Neue", ["-calt", "-liga", "-dlig", "ordn"], "1a 2o 1st 2nd"),
            ("Hoefler Text", ["-calt", "-liga", "-dlig", "frac"], "1/2 3/4"),
            ("Hoefler Text", ["-calt", "-liga", "-dlig", "ordn"], "1a 2o"),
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

    func testSparseASCIIRowSizesAllocationByGlyphCountAndAccountsForCapacity() throws {
        let shaper = try makeShaper(family: "JetBrains Mono")
        shaper.purgeCaches()
        shaper.resetFastPathCountersForTesting()

        let cols = 240
        let sparseText = "abc" + String(repeating: " ", count: cols - 3)
        let cells = makeCells(sparseText)
        let glyphs = cells.withUnsafeBufferPointer { shaper.shapeRow($0, clusters: [:]) }

        XCTAssertEqual(shaper.asciiRowFastPathHitsForTesting, 1)
        XCTAssertEqual(glyphs.count, 3)
        XCTAssertLessThanOrEqual(
            glyphs.capacity,
            16,
            "Sparse 240-col ASCII row must not reserve a full-width ShapedGlyph buffer (got capacity \(glyphs.capacity))"
        )
        let minExpectedBytes = cols * 4 + glyphs.capacity * MemoryLayout<ShapedGlyph>.stride + 96
        let fullWidthBytes = cols * 4 + cols * MemoryLayout<ShapedGlyph>.stride + 96
        XCTAssertGreaterThanOrEqual(shaper.rowCacheBytesForTesting, minExpectedBytes)
        XCTAssertLessThan(shaper.rowCacheBytesForTesting, fullWidthBytes / 2)
    }

    func testContextualSubstitutionFontStaysOnCoreTextForMixedLetterOperator() throws {
        let familyName = "ThurmCaltTestMono"
        let fontData = Self.makeContextualPlusTestFont(family: familyName)
        let tempURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("thurm-calt-test-\(UUID().uuidString).ttf")
        try fontData.write(to: tempURL)
        defer { try? FileManager.default.removeItem(at: tempURL) }

        var regErr: Unmanaged<CFError>?
        let registered = CTFontManagerRegisterFontsForURL(tempURL as CFURL, .process, &regErr)
        XCTAssertTrue(registered, "Failed to register synthetic calt test font: \(String(describing: regErr?.takeRetainedValue()))")
        defer { CTFontManagerUnregisterFontsForURL(tempURL as CFURL, .process, nil) }

        let shaper = try makeShaper(family: familyName)
        shaper.resetFastPathCountersForTesting()

        // First verify the fixture actually triggers CoreText contextual substitution on "a+b":
        // glyph for '+' in "a+b" must differ from isolated '+' in " + " (like Fira Code's plus.lc).
        let isolatedGlyphs = assertFastMatchesCoreText(shaper: shaper, cells: makeCells(" + "))
        let contextualGlyphs = assertFastMatchesCoreText(shaper: shaper, cells: makeCells("a+b"))
        XCTAssertEqual(shaper.asciiRowFastPathHitsForTesting, 0, "Unverified contextual font must stay on CoreText")
        XCTAssertEqual(shaper.asciiRunFastPathHitsForTesting, 0, "Unverified contextual font must stay on CoreText")

        let isolatedPlus = try XCTUnwrap(isolatedGlyphs.first(where: { $0.col == 1 }))
        let contextualPlus = try XCTUnwrap(contextualGlyphs.first(where: { $0.col == 1 }))
        XCTAssertNotEqual(
            contextualPlus.glyph,
            isolatedPlus.glyph,
            "Synthetic calt fixture must substitute '+' in 'a+b' (got glyph \(contextualPlus.glyph) vs isolated \(isolatedPlus.glyph))"
        )

        // Also verify mixed-style configuration: verified JetBrains Mono regular + unverified
        // contextual italic keeps regular runs on fast path and italic "a+b" runs on CoreText.
        let cfg = AppConfig()
        cfg.fontFamily = "JetBrains Mono"
        cfg.fontFamilyItalic = familyName
        cfg.nerdFontSymbols = true
        let mixedShaper = try XCTUnwrap(FontShaper(config: cfg, fontSize: 14, scale: 2, device: device))
        mixedShaper.resetFastPathCountersForTesting()
        let mixedRow = makeCells("ok a+b", styleForCol: { $0 < 3 ? 0 : CellFlag.italic })
        let mixedGlyphs = assertFastMatchesCoreText(shaper: mixedShaper, cells: mixedRow)
        XCTAssertEqual(mixedShaper.asciiRowFastPathHitsForTesting, 0)
        XCTAssertGreaterThan(mixedShaper.asciiRunFastPathHitsForTesting, 0)
        let mixedPlus = try XCTUnwrap(mixedGlyphs.first(where: { $0.col == 4 }))
        XCTAssertEqual(mixedPlus.glyph, contextualPlus.glyph)
    }

    /// Builds a minimal valid TrueType font whose `GSUB` `calt` feature substitutes glyph 4 ('+')
    /// with glyph 5 (`plus.lc`) whenever preceded by glyph 2 ('a'), matching Fira Code's `a+b` rule.
    private static func makeContextualPlusTestFont(family: String) -> Data {
        func u16(_ v: UInt16) -> [UInt8] { [UInt8(v >> 8), UInt8(v & 0xFF)] }
        func i16(_ v: Int16) -> [UInt8] { u16(UInt16(bitPattern: v)) }
        func u32(_ v: UInt32) -> [UInt8] {
            [UInt8((v >> 24) & 0xFF), UInt8((v >> 16) & 0xFF), UInt8((v >> 8) & 0xFF), UInt8(v & 0xFF)]
        }
        func tagBytes(_ s: String) -> [UInt8] { Array(s.utf8.prefix(4)) }

        // Minimal simple glyph contour (1 triangle) so non-space glyphs are valid drawable outlines.
        let simpleGlyph: [UInt8] =
            i16(1) + i16(100) + i16(0) + i16(500) + i16(600) + // numberOfContours=1, bbox
            u16(2) + // endPtsOfContours[0] = 2
            u16(0) + // instructionLength = 0
            [0x01, 0x01, 0x01] + // flags: on-curve, 16-bit deltas
            i16(100) + i16(400) + i16(-200) + // x deltas
            i16(0) + i16(0) + i16(600) // y deltas
        let paddedGlyph = simpleGlyph + (simpleGlyph.count % 2 == 1 ? [0] : [])

        // 6 glyphs: 0=.notdef, 1=space (empty), 2='a', 3='b', 4='+', 5=plus.lc
        var glyf: [UInt8] = []
        var locaOffsets: [UInt16] = []
        for gid in 0..<6 {
            locaOffsets.append(UInt16(glyf.count / 2))
            if gid != 1 {
                glyf.append(contentsOf: paddedGlyph)
            }
        }
        locaOffsets.append(UInt16(glyf.count / 2))
        var loca: [UInt8] = []
        for off in locaOffsets { loca.append(contentsOf: u16(off)) }

        // head (54 bytes)
        let head: [UInt8] =
            u32(0x0001_0000) + u32(0x0001_0000) + // version, fontRevision
            u32(0) + u32(0x5F0F_3CF5) + // checkSumAdjustment (patched later), magicNumber
            u16(0x000B) + u16(1000) + // flags, unitsPerEm
            [UInt8](repeating: 0, count: 16) + // created, modified
            i16(0) + i16(-200) + i16(600) + i16(800) + // xMin, yMin, xMax, yMax
            u16(0) + u16(8) + i16(2) + i16(0) + i16(0) // macStyle, lowestRecPPEM, fontDirectionHint, indexToLocFormat=0, glyphDataFormat

        // hhea (36 bytes)
        let hhea: [UInt8] =
            u32(0x0001_0000) + i16(800) + i16(-200) + i16(0) + // version, ascent, descent, lineGap
            u16(600) + i16(0) + i16(0) + i16(600) + // advanceWidthMax, minLSB, minRSB, xMaxExtent
            i16(1) + i16(0) + i16(0) + // caretSlopeRise, Run, Offset
            i16(0) + i16(0) + i16(0) + i16(0) + // reserved
            i16(0) + u16(6) // metricDataFormat, numberOfHMetrics=6

        // maxp (32 bytes, version 1.0)
        let maxp: [UInt8] =
            u32(0x0001_0000) + u16(6) + u16(3) + u16(1) +
            [UInt8](repeating: 0, count: 22)

        // hmtx (6 * 4 = 24 bytes)
        var hmtx: [UInt8] = []
        for _ in 0..<6 { hmtx.append(contentsOf: u16(600) + i16(0)) }

        // OS/2 (version 4, 96 bytes)
        let os2: [UInt8] =
            u16(4) + i16(600) + u16(400) + u16(5) + u16(0) + // version, xAvgCharWidth, weight, width, fsType
            i16(650) + i16(600) + i16(0) + i16(75) + // subscript
            i16(650) + i16(600) + i16(0) + i16(350) + // superscript
            i16(50) + i16(300) + i16(0) + // strikeout, familyClass
            [2, 11, 6, 9, 2, 2, 4, 3, 2, 4] + // panose (monospace)
            u32(1) + u32(0) + u32(0) + u32(0) + // ulUnicodeRange1..4
            tagBytes("THRM") + // achVendID
            u16(0x0040) + u16(0x0020) + u16(0x0062) + // fsSelection (REGULAR), firstChar, lastChar
            i16(800) + i16(-200) + i16(0) + u16(800) + u16(200) + // typo/win metrics
            u32(1) + u32(0) + // ulCodePageRange1..2
            i16(500) + i16(700) + u16(0) + u16(0x0020) + u16(2) // xHeight, capHeight, defaultChar, breakChar, maxContext

        // post (version 3.0, 32 bytes, isFixedPitch=1)
        let post: [UInt8] =
            u32(0x0003_0000) + u32(0) + i16(-100) + i16(50) + u32(1) +
            u32(0) + u32(0) + u32(0) + u32(0)

        // cmap (Format 4): 0x20->1, 0x2B->4, 0x61..0x62->2..3, sentinel 0xFFFF
        let endCodes: [UInt16] = [0x0020, 0x002B, 0x0062, 0xFFFF]
        let startCodes: [UInt16] = [0x0020, 0x002B, 0x0061, 0xFFFF]
        let idDeltas: [Int16] = [1 - 0x20, 4 - 0x2B, 2 - 0x61, 1]
        let idRangeOffsets: [UInt16] = [0, 0, 0, 0]
        let segCount = UInt16(endCodes.count)
        let segCountX2 = segCount * 2
        var fmt4: [UInt8] = u16(4) + u16(0) + u16(0) + u16(segCountX2) + u16(8) + u16(2) + u16(0)
        for v in endCodes { fmt4.append(contentsOf: u16(v)) }
        fmt4.append(contentsOf: u16(0)) // reservedPad
        for v in startCodes { fmt4.append(contentsOf: u16(v)) }
        for v in idDeltas { fmt4.append(contentsOf: i16(v)) }
        for v in idRangeOffsets { fmt4.append(contentsOf: u16(v)) }
        let fmt4Len = u16(UInt16(fmt4.count))
        fmt4[2] = fmt4Len[0]; fmt4[3] = fmt4Len[1]
        let cmapSubtableOffset: UInt32 = 4 + 2 * 8
        let cmap: [UInt8] =
            u16(0) + u16(2) + // version, numTables=2
            u16(0) + u16(3) + u32(cmapSubtableOffset) + // Unicode BMP
            u16(3) + u16(1) + u32(cmapSubtableOffset) + // Windows Unicode BMP
            fmt4

        // name table (Windows Unicode BMP UTF-16BE)
        let nameEntries: [(UInt16, String)] = [
            (1, family),
            (2, "Regular"),
            (4, "\(family) Regular"),
            (6, "\(family)-Regular"),
        ]
        var stringStorage: [UInt8] = []
        var nameRecords: [UInt8] = []
        for (nameID, str) in nameEntries {
            let off = UInt16(stringStorage.count)
            var utf16Bytes: [UInt8] = []
            for u in str.utf16 { utf16Bytes.append(contentsOf: u16(u)) }
            stringStorage.append(contentsOf: utf16Bytes)
            nameRecords.append(contentsOf: u16(3) + u16(1) + u16(0x0409) + u16(nameID) + u16(UInt16(utf16Bytes.count)) + u16(off))
        }
        let nameHeaderAndRecordsLen = UInt16(6 + nameRecords.count)
        let name: [UInt8] = u16(0) + u16(UInt16(nameEntries.count)) + u16(nameHeaderAndRecordsLen) + nameRecords + stringStorage

        // GSUB v1.0:
        // ScriptList: DFLT and latn -> ScriptTable(defaultLangSys -> feature 0 'calt')
        // FeatureList: feature 0 'calt' -> lookup 0
        // LookupList:
        //   Lookup 0: ChainingContextSubst Format 3: backtrack=[glyph 2 'a'], input=[glyph 4 '+'], subst=(seqIdx=0, lookup=1)
        //   Lookup 1: SingleSubst Format 2: coverage=[glyph 4 '+'] -> [glyph 5 'plus.lc']
        let langSys: [UInt8] = u16(0) + u16(0xFFFF) + u16(1) + u16(0) // lookupOrder, reqFeature, featureCount=1, featureIndex=0
        let scriptTable: [UInt8] = u16(4) + u16(0) + langSys // defaultLangSysOffset=4, langSysCount=0
        let scriptTableOffset = UInt16(2 + 2 * 6) // scriptCount + 2 records
        let scriptList: [UInt8] =
            u16(2) +
            tagBytes("DFLT") + u16(scriptTableOffset) +
            tagBytes("latn") + u16(scriptTableOffset) +
            scriptTable

        let featureTable: [UInt8] = u16(0) + u16(1) + u16(0) // featureParams, lookupCount=1, lookupIndex=0
        let featureList: [UInt8] =
            u16(1) + tagBytes("calt") + u16(8) + featureTable

        // Lookup 0 subtable (ChainingContextSubst Format 3):
        // header (2) + backtrackCount(2) + backtrackOff(2) + inputCount(2) + inputOff(2) +
        // lookaheadCount(2) + substCount(2) + SequenceLookupRecord(4) = 18 bytes
        let covA: [UInt8] = u16(1) + u16(1) + u16(2) // Format 1, glyphCount=1, [2 ('a')] (6 bytes)
        let covPlus: [UInt8] = u16(1) + u16(1) + u16(4) // Format 1, glyphCount=1, [4 ('+')] (6 bytes)
        let chainSubtable: [UInt8] =
            u16(3) + // substFormat=3
            u16(1) + u16(18) + // backtrackGlyphCount=1, offset=18 (covA)
            u16(1) + u16(24) + // inputGlyphCount=1, offset=24 (covPlus)
            u16(0) + // lookaheadGlyphCount=0
            u16(1) + u16(0) + u16(1) + // substCount=1, sequenceIndex=0, lookupListIndex=1
            covA + covPlus
        let lookup0: [UInt8] = u16(6) + u16(0) + u16(1) + u16(8) + chainSubtable

        // Lookup 1 subtable (SingleSubst Format 2):
        // header(2) + coverageOff(2) + glyphCount(2) + substGlyph[0](2) = 8 bytes
        let singleSubtable: [UInt8] = u16(2) + u16(8) + u16(1) + u16(5) + covPlus
        let lookup1: [UInt8] = u16(1) + u16(0) + u16(1) + u16(8) + singleSubtable

        let lookup0Off = UInt16(2 + 2 * 2) // 6
        let lookup1Off = lookup0Off + UInt16(lookup0.count)
        let lookupList: [UInt8] = u16(2) + u16(lookup0Off) + u16(lookup1Off) + lookup0 + lookup1

        let scriptListOff: UInt16 = 10
        let featureListOff = scriptListOff + UInt16(scriptList.count)
        let lookupListOff = featureListOff + UInt16(featureList.count)
        let gsub: [UInt8] =
            u16(1) + u16(0) + u16(scriptListOff) + u16(featureListOff) + u16(lookupListOff) +
            scriptList + featureList + lookupList

        let tables: [(String, [UInt8])] = [
            ("GSUB", gsub),
            ("OS/2", os2),
            ("cmap", cmap),
            ("glyf", glyf),
            ("head", head),
            ("hhea", hhea),
            ("hmtx", hmtx),
            ("loca", loca),
            ("maxp", maxp),
            ("name", name),
            ("post", post),
        ]

        func tableChecksum(_ bytes: [UInt8]) -> UInt32 {
            var sum: UInt32 = 0
            var i = 0
            while i < bytes.count {
                let b0 = UInt32(bytes[i])
                let b1 = i + 1 < bytes.count ? UInt32(bytes[i + 1]) : 0
                let b2 = i + 2 < bytes.count ? UInt32(bytes[i + 2]) : 0
                let b3 = i + 3 < bytes.count ? UInt32(bytes[i + 3]) : 0
                sum = sum &+ ((b0 << 24) | (b1 << 16) | (b2 << 8) | b3)
                i += 4
            }
            return sum
        }

        let numTables = UInt16(tables.count)
        var entrySelector: UInt16 = 0
        var searchRange: UInt16 = 16
        while searchRange * 2 <= numTables * 16 {
            searchRange *= 2
            entrySelector += 1
        }
        let rangeShift = numTables * 16 - searchRange

        var sfnt: [UInt8] = u32(0x0001_0000) + u16(numTables) + u16(searchRange) + u16(entrySelector) + u16(rangeShift)
        var dataOffset = UInt32(12 + tables.count * 16)
        var headOffset = 0
        var body: [UInt8] = []
        for (tag, content) in tables {
            if tag == "head" { headOffset = Int(dataOffset) }
            sfnt.append(contentsOf: tagBytes(tag) + u32(tableChecksum(content)) + u32(dataOffset) + u32(UInt32(content.count)))
            body.append(contentsOf: content)
            let pad = (4 - (content.count % 4)) % 4
            if pad > 0 { body.append(contentsOf: [UInt8](repeating: 0, count: pad)) }
            dataOffset += UInt32(content.count + pad)
        }
        sfnt.append(contentsOf: body)

        let totalSum = tableChecksum(sfnt)
        let adjustment = u32(0xB1B0_AFBA &- totalSum)
        for i in 0..<4 {
            sfnt[headOffset + 8 + i] = adjustment[i]
        }
        return Data(sfnt)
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
