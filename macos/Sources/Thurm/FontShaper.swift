#if canImport(AppKit)
import AppKit
#else
import UIKit
#endif
import CoreText
import Metal
import CThurm

/// The font settings shaping needs, from the app's config (`AppConfig` on the Mac).
protocol FontSettings {
    var fontFamily: String { get }
    /// A face of `fontFamily` by its style name ("Semi-Condensed"); nil = the regular face.
    var fontStyle: String? { get }
    var fontFallback: [String] { get }
    var fontFamilyBold: String? { get }
    var fontFamilyItalic: String? { get }
    var fontFamilyBoldItalic: String? { get }
    var lineHeight: CGFloat { get }
    var letterSpacing: CGFloat { get }
    var fontThicken: Bool { get }
    /// 0...1.
    var thickenStrength: CGFloat { get }
    var nerdFontSymbols: Bool { get }
    var fontFeatures: [String] { get }
}

extension FontSettings {
    var fontStyle: String? { nil }
}

#if DEBUG
/// One positioned glyph of a shaped row.
struct ShapedGlyph: Equatable, Sendable {
    /// Grid column of the glyph's cluster.
    var col: Int
    /// Pixel offset from the column's left edge (non zero for ligature pieces and marks).
    var x: Float
    /// Pixel offset from the baseline, positive upwards.
    var y: Float
    var font: Int
    var glyph: CGGlyph
    var color: Bool
    /// Nerd Font icon from the symbols fallback: fit into this many cells (0 = draw as is).
    var span: UInt8 = 0
}

struct ShapeKey: Hashable, Sendable {
    var cells: [UInt32]
    var clusters: [Int: String]

    static func contentHash(cells: [UInt32], clusters: [Int: String]) -> Int {
        var hasher = Hasher()
        hasher.combine(cells.count)
        cells.withUnsafeBytes { hasher.combine(bytes: $0) }
        if !clusters.isEmpty { hasher.combine(clusters) }
        return hasher.finalize()
    }

    func matches(cells: [UInt32], clusters: [Int: String]) -> Bool {
        self.cells == cells && self.clusters == clusters
    }
}

/// Two-generation hash-bucket cache for shaped rows: when the current generation fills up (by rows
/// or by bytes) it becomes `previous`, and rows still in use promote back on their next hit.
internal struct ShapeRowCache: Sendable {
    private struct CachedRow: Sendable {
        let key: ShapeKey
        let glyphs: [ShapedGlyph]
        let bytes: Int
    }

    private struct RowBucket: Sendable {
        var first: CachedRow
        var overflow: [CachedRow] = []
    }

    private var current: [Int: RowBucket] = [:]
    private var previous: [Int: RowBucket] = [:]
    private(set) var currentCount = 0
    private(set) var previousCount = 0
    private(set) var currentBytes = 0
    let maxEntries: Int
    let maxBytes: Int

    init(maxEntries: Int = 4096, maxBytes: Int = 6 << 20) {
        self.maxEntries = maxEntries
        self.maxBytes = maxBytes
    }

    mutating func lookup(hash: Int, cells: [UInt32], clusters: [Int: String]) -> [ShapedGlyph]? {
        if let bucket = current[hash] {
            if bucket.first.key.matches(cells: cells, clusters: clusters) {
                return bucket.first.glyphs
            }
            for entry in bucket.overflow where entry.key.matches(cells: cells, clusters: clusters) {
                return entry.glyphs
            }
        }
        if var bucket = previous.removeValue(forKey: hash) {
            if bucket.first.key.matches(cells: cells, clusters: clusters) {
                let hit = bucket.first
                if !bucket.overflow.isEmpty {
                    bucket.first = bucket.overflow.removeFirst()
                    previous[hash] = bucket
                }
                previousCount = max(0, previousCount - 1)
                storeEntry(hash: hash, entry: hit)
                return hit.glyphs
            }
            if let idx = bucket.overflow.firstIndex(where: { $0.key.matches(cells: cells, clusters: clusters) }) {
                let hit = bucket.overflow.remove(at: idx)
                previous[hash] = bucket
                previousCount = max(0, previousCount - 1)
                storeEntry(hash: hash, entry: hit)
                return hit.glyphs
            }
            previous[hash] = bucket
        }
        return nil
    }

    mutating func store(hash: Int, key: ShapeKey, glyphs: [ShapedGlyph], bytes: Int) {
        storeEntry(hash: hash, entry: CachedRow(key: key, glyphs: glyphs, bytes: bytes))
    }

    private mutating func storeEntry(hash: Int, entry: CachedRow) {
        if currentCount >= maxEntries || currentBytes + entry.bytes > maxBytes {
            rotate()
        }
        if var bucket = current.removeValue(forKey: hash) {
            if bucket.first.key == entry.key
                || bucket.overflow.contains(where: { $0.key == entry.key }) {
                current[hash] = bucket
                return
            }
            bucket.overflow.append(entry)
            current[hash] = bucket
        } else {
            current[hash] = RowBucket(first: entry)
        }
        currentCount += 1
        currentBytes += entry.bytes
    }

    mutating func rotate() {
        previous = current
        previousCount = currentCount
        current = [:]
        currentCount = 0
        currentBytes = 0
    }

    mutating func purge() {
        current.removeAll(keepingCapacity: false)
        previous.removeAll(keepingCapacity: false)
        currentCount = 0
        previousCount = 0
        currentBytes = 0
    }
}
#endif

/// Resolves style fonts and pixel metrics for one backing scale. Rust owns
/// the shaped rows and glyph atlases for this fixed set of faces.
final class FontShaper: MacOSMainActor {
    // MARK: Shared instances (one per backing scale)

    private static var instances: [CGFloat: FontShaper] = [:]

    /// The current font settings and size (points), read when an instance is made. The app
    /// sets it at launch.
    #if os(macOS)
    static var settings: (@MainActor () -> (any FontSettings, CGFloat))?
    #else
    static var settings: (() -> (any FontSettings, CGFloat))?
    #endif

    static func shared(scale: CGFloat) -> FontShaper? {
        let s = max(1, scale)
        if let existing = instances[s] { return existing }
        guard let ctx = MetalContext.shared, let (config, fontSize) = settings?() else { return nil }
        guard let shaper = FontShaper(config: config, fontSize: fontSize,
                                      scale: s, device: ctx.device)
        else { return nil }
        instances[s] = shaper
        return shaper
    }

    /// Drops every instance (font or config change); views fetch new ones.
    static func invalidateAll() {
        instances.removeAll()
    }

    /// Read-only snapshot of already-initialized glyph atlas dimensions without allocating new shapers.
    static func cachedAtlasSummaries() -> [(scale: CGFloat, gray: String, color: String?)] {
        instances.keys.sorted().compactMap { scale in
            guard let shaper = instances[scale] else { return nil }
            guard let g = shaper.glyphs.grayTexture else { return nil }
            let gray = "\(g.width)×\(g.height) (epoch \(shaper.glyphs.grayTextureEpoch))"
            let color = shaper.glyphs.colorTexture.map { "\($0.width)×\($0.height) (epoch \(shaper.glyphs.colorTextureEpoch))" }
            return (scale: scale, gray: gray, color: color)
        }
    }

    /// Drops shaped-row and box-drawing caches across all shared shapers (e.g. under iOS memory
    /// pressure) without reallocating the live glyph atlases.
    static func purgeRowCaches() {
        for shaper in instances.values {
            shaper.purgeCaches()
        }
    }

    /// Drops this shaper's shaped-row and box-drawing caches.
    func purgeCaches() {
        if let rows = glyphs.rustRows { thurm_rows_clear(rows.handle) }
        #if DEBUG
        rowCache.purge()
        scratchKey.removeAll(keepingCapacity: false)
        scratchUnits.removeAll(keepingCapacity: false)
        scratchMap.removeAll(keepingCapacity: false)
        scratchBlankAfter.removeAll(keepingCapacity: false)
        boxCache.removeAll(keepingCapacity: false)
        #endif
    }

    /// Family of the bundled icon font (Resources/fonts/SymbolsNerdFontMono-Regular.ttf).
    nonisolated static let symbolsFamily = "Symbols Nerd Font Mono"

    /// Makes the fonts shipped in the app bundle available to this process.
    nonisolated static func registerBundledFonts() {
        guard let dir = Bundle.main.resourceURL?.appendingPathComponent("fonts"),
              let files = try? FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)
        else { return }
        for url in files where ["ttf", "otf"].contains(url.pathExtension.lowercased()) {
            var error: Unmanaged<CFError>?
            if !CTFontManagerRegisterFontsForURL(url as CFURL, .process, &error) {
                tlog("could not register \(url.lastPathComponent): \(String(describing: error?.takeRetainedValue()))")
            }
        }
    }

    // MARK: Properties

    let scale: CGFloat
    /// regular, bold, italic, bold-italic.
    let styleFonts: [CTFont]
    let cellWidth: Int
    let cellHeight: Int
    /// Distance from the cell top to the baseline.
    let baseline: Int
    /// Underline offset below the baseline and thickness.
    let underlineOffset: Int
    let lineThickness: Int
    /// Strikeout offset above the baseline.
    let strikeOffset: Int
    let glyphs: GlyphCache

    #if DEBUG
    private var fontList: [CTFont] = []
    private var fontIndex: [String: Int] = [:]
    /// Pointer-identity cache for retained `CTFont` instances in `fontList`.
    private var fontPtrIndex: [ObjectIdentifier: Int] = [:]
    /// Cached `.traitColorGlyphs` flag per `fontList` entry.
    private var fontIsColor: [Bool] = []
    /// Font ids of the Nerd Font symbols fallback (their glyphs are fitted to the cell).
    private var symbolFonts: Set<Int> = []
    /// Precomputed fast-path tables for the four primary `styleFonts` (0..<4).
    private var styleFontIds: [Int] = []
    private var styleIsColor: [Bool] = []
    private var styleIsSymbol: [Bool] = []
    private var styleHasFLigatures: [Bool] = []
    private var styleASCIIFastPathEnabled: [Bool] = []
    /// Flat 4 * 128 table mapping `(style * 128 + asciiScalar)` to `CGGlyph` (0 = use CoreText).
    private var asciiGlyphs: [CGGlyph] = []
    private let ligaturesDisabled: Bool
    private let asciiFastPathDisabledByFeatures: Bool
    private var rowCache = ShapeRowCache()
    private var scratchKey: [UInt32] = []
    private var scratchUnits: [UniChar] = []
    private var scratchMap: [Int] = []
    private var scratchBlankAfter: [Bool] = []

    internal var bypassASCIIFastPathForTesting = false
    internal private(set) var asciiRowFastPathHitsForTesting = 0
    internal private(set) var asciiRunFastPathHitsForTesting = 0
    internal func resetFastPathCountersForTesting() {
        asciiRowFastPathHitsForTesting = 0
        asciiRunFastPathHitsForTesting = 0
    }
    internal var rowCacheCountForTesting: Int { rowCache.currentCount }
    internal var oldRowCacheCountForTesting: Int { rowCache.previousCount }
    internal var rowCacheBytesForTesting: Int { rowCache.currentBytes }
    internal func rotateRowCacheForTesting() {
        rowCache.rotate()
    }
    private var boxCache: [UInt32: [BoxRect]] = [:]
    private let fontAttributeKey = NSAttributedString.Key(rawValue: kCTFontAttributeName as String)
    #endif

    init?(config: any FontSettings, fontSize: CGFloat, scale: CGFloat, device: MTLDevice,
          glyphCache: GlyphCache? = nil) {
        self.scale = scale
        let pixelSize = max(4, fontSize) * scale

        let (regular, descriptor, styled) = FontShaper.makeBaseFont(config: config, pixelSize: pixelSize)
        let extras = FontShaper.extraAttributes(config: config)
        func face(_ name: String?, _ traits: CTFontSymbolicTraits) -> CTFont {
            if let name, let font = FontShaper.resolve(name, size: pixelSize, extra: extras) { return font }
            // Only beside the chosen style: a style the family lacks changes nothing.
            if styled,
               let font = FontShaper.sibling(of: regular, traits: traits, size: pixelSize, extra: extras) {
                return font
            }
            return FontShaper.variant(of: regular, descriptor: descriptor, traits: traits, size: pixelSize)
        }
        let bold = face(config.fontFamilyBold, .traitBold)
        let italic = face(config.fontFamilyItalic, .traitItalic)
        let boldItalic = face(config.fontFamilyBoldItalic ?? config.fontFamilyBold, [.traitBold, .traitItalic])
        styleFonts = [regular, bold, italic, boldItalic]
        #if DEBUG
        ligaturesDisabled = FontShaper.areLigaturesDisabled(config.fontFeatures)
        asciiFastPathDisabledByFeatures = FontShaper.hasUnsafeEnabledFeature(config.fontFeatures)
        #endif

        // Cell metrics from the primary font.
        let ascent = CTFontGetAscent(regular)
        let descent = CTFontGetDescent(regular)
        let leading = CTFontGetLeading(regular)
        var chars: [UniChar] = [0x4D] // "M"
        var mGlyph: [CGGlyph] = [0]
        var advance: CGFloat = pixelSize * 0.6
        if CTFontGetGlyphsForCharacters(regular, &chars, &mGlyph, 1) {
            var size = CGSize.zero
            advance = CGFloat(CTFontGetAdvancesForGlyphs(regular, .horizontal, &mGlyph, &size, 1))
        }
        cellWidth = max(1, Int((advance + config.letterSpacing * scale).rounded()))
        let natural = ascent + descent + leading
        cellHeight = max(1, Int(ceil(ceil(natural) * max(0.5, config.lineHeight))))
        let topPad = (CGFloat(cellHeight) - natural) / 2
        baseline = max(1, min(cellHeight - 1, Int((topPad + leading / 2 + ascent).rounded())))

        let thickness = max(1, Int(CTFontGetUnderlineThickness(regular).rounded()))
        lineThickness = thickness
        var ulOffset = max(1, Int((-CTFontGetUnderlinePosition(regular)).rounded()))
        if baseline + ulOffset + thickness > cellHeight {
            ulOffset = max(0, cellHeight - baseline - thickness)
        }
        underlineOffset = ulOffset
        strikeOffset = max(1, Int((CTFontGetXHeight(regular) / 2).rounded()))

        let strength = config.fontThicken ? config.thickenStrength : nil
        guard let cache = glyphCache ?? GlyphCache(device: device, thicken: strength, fonts: styleFonts) else {
            return nil
        }
        glyphs = cache
        #if DEBUG
        buildASCIIFastTables()
        #endif
    }

    // MARK: Font construction

    /// OpenType feature settings: "calt" / "+calt" enable, "-calt" disable, "cv01=2" value.
    nonisolated static func featureSettings(_ list: [String]) -> [[String: Any]] {
        var out: [[String: Any]] = []
        for raw in list {
            var tag = raw.trimmingCharacters(in: .whitespaces)
            var value = 1
            if tag.hasPrefix("-") {
                value = 0
                tag.removeFirst()
            } else if tag.hasPrefix("+") {
                tag.removeFirst()
            }
            if let eq = tag.firstIndex(of: "=") {
                value = Int(tag[tag.index(after: eq)...]) ?? 1
                tag = String(tag[..<eq])
            }
            guard tag.count == 4 else { continue }
            out.append([
                kCTFontOpenTypeFeatureTag as String: tag,
                kCTFontOpenTypeFeatureValue as String: value,
            ])
        }
        return out
    }

    /// OpenType features and the fallback cascade (user fallbacks, then the bundled icons).
    nonisolated private static func extraAttributes(config: any FontSettings) -> [String: Any] {
        var attrs: [String: Any] = [:]
        let features = featureSettings(config.fontFeatures)
        if !features.isEmpty { attrs[kCTFontFeatureSettingsAttribute as String] = features }
        var families = config.fontFallback
        // Icons before the system cascade, which has no Nerd Font glyphs.
        if config.nerdFontSymbols { families.append(symbolsFamily) }
        let cascade: [CTFontDescriptor] = families.map { family in
            CTFontDescriptorCreateWithAttributes([kCTFontFamilyNameAttribute as String: family] as CFDictionary)
        }
        if !cascade.isEmpty { attrs[kCTFontCascadeListAttribute as String] = cascade }
        return attrs
    }

    /// A family ("TX02 Nerd Font") or a single face by its full or PostScript name
    /// ("TX-02 Retina ExtraCondensed"), like Ghostty's font-family. Nil when not installed.
    nonisolated private static func resolve(_ name: String, size: CGFloat, extra: [String: Any]) -> CTFont? {
        return resolveWithDescriptor(name, size: size, extra: extra)?.0
    }

    nonisolated private static func resolveWithDescriptor(_ name: String, size: CGFloat,
                                                          extra: [String: Any]) -> (CTFont, CTFontDescriptor)? {
        let same = { (a: String, b: String) in a.caseInsensitiveCompare(b) == .orderedSame }
        var byFamily = extra
        byFamily[kCTFontFamilyNameAttribute as String] = name
        let familyDesc = CTFontDescriptorCreateWithAttributes(byFamily as CFDictionary)
        // Upright and regular weight asked for outright: with a cascade list, iOS otherwise
        // picks any face of the family (Bold, Italic). A family without an upright face gets its
        // nearest one; the plain match is for when Core Text answers with another family.
        let upright = CTFontDescriptorCreateCopyWithSymbolicTraits(familyDesc, [], styleTraits)
        for desc in [upright, familyDesc].compactMap({ $0 }) {
            let familyFont = CTFontCreateWithFontDescriptor(desc, size, nil)
            if same(CTFontCopyFamilyName(familyFont) as String, name) { return (familyFont, desc) }
        }
        var byName = extra
        byName[kCTFontNameAttribute as String] = name
        let nameDesc = CTFontDescriptorCreateWithAttributes(byName as CFDictionary)
        let nameFont = CTFontCreateWithFontDescriptor(nameDesc, size, nil)
        let names = [CTFontCopyFullName(nameFont), CTFontCopyPostScriptName(nameFont),
                     CTFontCopyDisplayName(nameFont)].map { $0 as String }
        if names.contains(where: { same($0, name) }) { return (nameFont, nameDesc) }
        return nil
    }

    #if canImport(AppKit)
    /// The terminal font as an NSFont (point size), for UI that should match the grid.
    nonisolated static func terminalFont(config: any FontSettings, size: CGFloat) -> NSFont {
        let (font, _, _) = makeBaseFont(config: config, pixelSize: size)
        return font as NSFont
    }
    #endif

    /// Resolves the configured font (then the fallbacks, then Menlo), with features and the
    /// fallback cascade list applied, and whether it is the face `fontStyle` names.
    nonisolated private static func makeBaseFont(config: any FontSettings,
                                                 pixelSize: CGFloat) -> (CTFont, CTFontDescriptor, styled: Bool) {
        let extra = extraAttributes(config: config)
        if let style = config.fontStyle,
           let (font, desc) = face(config.fontFamily, style: style, size: pixelSize, extra: extra) {
            return (font, desc, true)
        }
        var candidates = [config.fontFamily]
        candidates.append(contentsOf: config.fontFallback)
        candidates.append("Menlo")
        for name in candidates where !name.isEmpty {
            if let (font, desc) = resolveWithDescriptor(name, size: pixelSize, extra: extra) {
                return (font, desc, false)
            }
            tlog("font \"\(name)\" not available")
        }
        #if canImport(AppKit)
        let system = NSFont.monospacedSystemFont(ofSize: pixelSize, weight: .regular) as CTFont
        #else
        let system = UIFont.monospacedSystemFont(ofSize: pixelSize, weight: .regular) as CTFont
        #endif
        return (system, CTFontCopyFontDescriptor(system), false)
    }

    /// The traits that pick a style face: italic alone must not come out bold.
    nonisolated private static let styleTraits: CTFontSymbolicTraits = [.traitBold, .traitItalic]

    nonisolated private static func variant(of base: CTFont, descriptor: CTFontDescriptor,
                                            traits: CTFontSymbolicTraits, size: CGFloat) -> CTFont {
        if let desc = CTFontDescriptorCreateCopyWithSymbolicTraits(descriptor, traits, styleTraits) {
            let font = CTFontCreateWithFontDescriptor(desc, size, nil)
            if CTFontGetSymbolicTraits(font).contains(traits) { return font }
        }
        if let font = CTFontCreateCopyWithSymbolicTraits(base, size, nil, traits, traits) {
            return font
        }
        return base
    }

    /// The faces of an installed family.
    nonisolated static func faces(ofFamily family: String) -> [CTFontDescriptor] {
        let desc = CTFontDescriptorCreateWithAttributes([kCTFontFamilyNameAttribute as String: family] as CFDictionary)
        let mandatory = Set([kCTFontFamilyNameAttribute as String]) as CFSet
        return CTFontDescriptorCreateMatchingFontDescriptors(desc, mandatory) as? [CTFontDescriptor] ?? []
    }

    nonisolated static func styleName(_ desc: CTFontDescriptor) -> String {
        CTFontDescriptorCopyAttribute(desc, kCTFontStyleNameAttribute) as? String ?? ""
    }

    nonisolated private static func traitValue(_ desc: CTFontDescriptor, _ key: CFString) -> Double {
        let traits = CTFontDescriptorCopyAttribute(desc, kCTFontTraitsAttribute) as? [String: Any]
        return (traits?[key as String] as? NSNumber)?.doubleValue ?? 0
    }

    nonisolated private static func symbolicTraits(_ desc: CTFontDescriptor) -> CTFontSymbolicTraits {
        let traits = CTFontDescriptorCopyAttribute(desc, kCTFontTraitsAttribute) as? [String: Any]
        return CTFontSymbolicTraits(rawValue: (traits?[kCTFontSymbolicTrait as String] as? NSNumber)?.uint32Value ?? 0)
    }

    /// The words of a style name that tell faces of one weight and slant apart ("Retina
    /// ExtraCondensed Oblique" → retina, extracondensed).
    nonisolated private static func styleWords(_ desc: CTFontDescriptor) -> Set<String> {
        let words = styleName(desc).lowercased().split(whereSeparator: \.isWhitespace).map(String.init)
        return Set(words).subtracting(["italic", "oblique", "regular"])
    }

    /// A face by its PostScript name, with the features and the fallback cascade.
    nonisolated private static func named(_ desc: CTFontDescriptor, size: CGFloat, extra: [String: Any]) -> (CTFont, CTFontDescriptor)? {
        guard let name = CTFontDescriptorCopyAttribute(desc, kCTFontNameAttribute) as? String else { return nil }
        var attrs = extra
        attrs[kCTFontNameAttribute as String] = name
        let named = CTFontDescriptorCreateWithAttributes(attrs as CFDictionary)
        return (CTFontCreateWithFontDescriptor(named, size, nil), named)
    }

    /// The face of `family` whose style name is `style`. Nil when the family has none (or
    /// `family` names a single face).
    nonisolated private static func face(_ family: String, style: String, size: CGFloat,
                                         extra: [String: Any]) -> (CTFont, CTFontDescriptor)? {
        let match = faces(ofFamily: family).first {
            styleName($0).caseInsensitiveCompare(style) == .orderedSame
        }
        guard let match else {
            tlog("font style \"\(style)\" not in \"\(family)\"")
            return nil
        }
        return named(match, size: size, extra: extra)
    }

    /// Core Text's weight trait of a Bold face (`NSFont.Weight.bold`).
    nonisolated private static let boldWeight = 0.4

    /// The face of `base`'s family with `traits` most like `base`: the same width (by its trait,
    /// then by the words of its style name, as TX-02's Condensed and ExtraCondensed share one
    /// width trait), then the weight nearest to `base`'s, or to bold for bold. Italic must match;
    /// a face asked for bold must be bold. Nil when the family has no such face.
    nonisolated static func sibling(of base: CTFont, traits: CTFontSymbolicTraits, size: CGFloat,
                                    extra: [String: Any]) -> CTFont? {
        let baseDesc = CTFontCopyFontDescriptor(base)
        let words = styleWords(baseDesc)
        let width = traitValue(baseDesc, kCTFontWidthTrait)
        let baseWeight = traitValue(baseDesc, kCTFontWeightTrait)
        let weight = traits.contains(.traitBold) ? max(baseWeight, boldWeight) : baseWeight
        let italic = traits.contains(.traitItalic)
        let family = CTFontCopyFamilyName(base) as String
        let ranked = faces(ofFamily: family).compactMap { desc -> (CTFontDescriptor, (Int, Int, Int, Double))? in
            let sym = symbolicTraits(desc)
            guard sym.contains(.traitItalic) == italic, sym.contains(traits) else { return nil }
            let own = styleWords(desc)
            let shared = own.intersection(words).count
            let widthOff = Int((abs(traitValue(desc, kCTFontWidthTrait) - width) * 100).rounded())
            let weightOff = abs(traitValue(desc, kCTFontWeightTrait) - weight)
            return (desc, (widthOff, -shared, own.count - shared, weightOff))
        }
        guard let best = ranked.min(by: { $0.1 < $1.1 }) else { return nil }
        return named(best.0, size: size, extra: extra)?.0
    }

    #if DEBUG
    // MARK: Reference shaper for parity tests

    /// OpenType feature tags verified to perform only context-free single-glyph substitutions on
    /// ASCII so isolated-scalar lookup matches CoreText. Any other enabled feature (`val != 0`,
    /// e.g. `frac`, `ordn`, `smcp`, `ss01`) bypasses the ASCII fast path.
    nonisolated private static let asciiSafeEnabledFeatures: Set<String> = [
        "zero", "tnum", "lnum", "onum", "pnum",
    ]

    /// Font families whose OpenType ASCII substitutions are verified to be covered by
    /// `triggersLigatureContext`, `asciiSafeEnabledFeatures`, and the startup probes below.
    /// Other user-selected faces (such as Fira Code, which applies contextual `calt` rules like
    /// `plus.lc` in `a+b`) remain on CoreText for both row and run shaping.
    nonisolated private static let verifiedASCIIFastPathFamilies: Set<String> = [
        "jetbrains mono",
        "menlo",
        "sf mono",
        ".sf ns mono",
    ]

    nonisolated private static func areLigaturesDisabled(_ list: [String]) -> Bool {
        var values: [String: Int] = [:]
        for entry in featureSettings(list) {
            if let tag = entry[kCTFontOpenTypeFeatureTag as String] as? String,
               let val = entry[kCTFontOpenTypeFeatureValue as String] as? Int {
                values[tag] = val
            }
        }
        return values["calt"] == 0
            && values["liga"] == 0
            && values["dlig"] == 0
            && values["clig"] == 0
            && (values["hlig"] ?? 0) == 0
    }

    nonisolated private static func hasUnsafeEnabledFeature(_ list: [String]) -> Bool {
        var values: [String: Int] = [:]
        for entry in featureSettings(list) {
            if let tag = entry[kCTFontOpenTypeFeatureTag as String] as? String,
               let val = entry[kCTFontOpenTypeFeatureValue as String] as? Int {
                values[tag] = val
            }
        }
        for (tag, val) in values where val != 0 {
            if !asciiSafeEnabledFeatures.contains(tag) {
                return true
            }
        }
        return false
    }

    private func buildASCIIFastTables() {
        styleFontIds = styleFonts.map { fontId($0) }
        styleIsColor = styleFontIds.map { fontIsColor[$0] }
        styleIsSymbol = styleFontIds.map { symbolFonts.contains($0) }
        styleHasFLigatures = [Bool](repeating: false, count: styleFonts.count)
        styleASCIIFastPathEnabled = [Bool](repeating: !asciiFastPathDisabledByFeatures, count: styleFonts.count)
        if asciiFastPathDisabledByFeatures {
            asciiGlyphs = []
            return
        }
        asciiGlyphs = [CGGlyph](repeating: 0, count: styleFonts.count * 128)

        // Shape every printable ASCII scalar isolated by spaces once per style so allowlisted
        // single-char OpenType features (e.g. `zero`, `tnum`, `onum`) match CoreText identically.
        var spacedUnits: [UniChar] = []
        spacedUnits.reserveCapacity(94 * 2)
        for ch in 0x21...0x7E {
            if !spacedUnits.isEmpty { spacedUnits.append(32) }
            spacedUnits.append(UniChar(ch))
        }
        let spacedString = String(utf16CodeUnits: spacedUnits, count: spacedUnits.count)

        for style in 0..<styleFonts.count {
            let baseFont = styleFonts[style]
            let familyName = (CTFontCopyFamilyName(baseFont) as String).lowercased()
            guard FontShaper.verifiedASCIIFastPathFamilies.contains(familyName) else {
                styleASCIIFastPathEnabled[style] = false
                continue
            }
            let expectedFid = styleFontIds[style]
            let attr = NSAttributedString(string: spacedString, attributes: [fontAttributeKey: baseFont])
            let line = CTLineCreateWithAttributedString(attr as CFAttributedString)
            let runs = CTLineGetGlyphRuns(line) as! [CTRun]

            var counts = [UInt8](repeating: 0, count: 128)
            var glyphs = [CGGlyph](repeating: 0, count: 128)
            var valid = [Bool](repeating: true, count: 128)

            for run in runs {
                let count = CTRunGetGlyphCount(run)
                if count <= 0 { continue }
                var runFont = baseFont
                let attrs = CTRunGetAttributes(run) as NSDictionary
                if let value = attrs[kCTFontAttributeName as String] {
                    runFont = value as! CTFont
                }
                let fid = fontId(runFont)
                var glyphIds = [CGGlyph](repeating: 0, count: count)
                var positions = [CGPoint](repeating: .zero, count: count)
                var indices = [CFIndex](repeating: 0, count: count)
                let all = CFRange(location: 0, length: 0)
                CTRunGetGlyphs(run, all, &glyphIds)
                CTRunGetPositions(run, all, &positions)
                CTRunGetStringIndices(run, all, &indices)

                for i in 0..<count {
                    let si = indices[i]
                    guard si >= 0, si < spacedUnits.count else { continue }
                    let u = Int(spacedUnits[si])
                    if u == 32 || u >= 128 { continue }
                    if counts[u] < 2 { counts[u] += 1 }
                    if fid != expectedFid || positions[i].y != 0 || glyphIds[i] == 0 {
                        valid[u] = false
                    } else {
                        glyphs[u] = glyphIds[i]
                    }
                }
            }

            let baseOffset = style * 128
            for ch in 0x21...0x7E where counts[ch] == 1 && valid[ch] {
                asciiGlyphs[baseOffset + ch] = glyphs[ch]
            }

            func probeMatchesIsolated(_ probe: String) -> Bool {
                let probeUnits = Array(probe.utf16)
                var expected: [CGGlyph] = []
                expected.reserveCapacity(probeUnits.count)
                for u in probeUnits where u != 32 {
                    guard u < 128 else { return false }
                    let g = asciiGlyphs[baseOffset + Int(u)]
                    if g == 0 { return false }
                    expected.append(g)
                }
                let probeAttr = NSAttributedString(string: probe, attributes: [fontAttributeKey: baseFont])
                let probeLine = CTLineCreateWithAttributedString(probeAttr as CFAttributedString)
                let probeRuns = CTLineGetGlyphRuns(probeLine) as! [CTRun]
                var produced: [CGGlyph] = []
                produced.reserveCapacity(expected.count)
                for run in probeRuns {
                    let count = CTRunGetGlyphCount(run)
                    if count <= 0 { continue }
                    var runFont = baseFont
                    let attrs = CTRunGetAttributes(run) as NSDictionary
                    if let value = attrs[kCTFontAttributeName as String] {
                        runFont = value as! CTFont
                    }
                    if fontId(runFont) != expectedFid { return false }
                    var glyphIds = [CGGlyph](repeating: 0, count: count)
                    var positions = [CGPoint](repeating: .zero, count: count)
                    var indices = [CFIndex](repeating: 0, count: count)
                    let all = CFRange(location: 0, length: 0)
                    CTRunGetGlyphs(run, all, &glyphIds)
                    CTRunGetPositions(run, all, &positions)
                    CTRunGetStringIndices(run, all, &indices)
                    for i in 0..<count {
                        let si = indices[i]
                        if si >= 0, si < probeUnits.count, probeUnits[si] == 32 { continue }
                        if positions[i].y != 0 { return false }
                        produced.append(glyphIds[i])
                    }
                }
                return produced == expected
            }

            if !probeMatchesIsolated("fi fl ff fb fh fk fj ft") {
                styleHasFLigatures[style] = true
            }
            if !probeMatchesIsolated("st ct Th Qu ae oe im mi il li rn wm mw av va To We 'a' \"a\" a+b A+B a-b a*b Hello world [TODO]") {
                styleASCIIFastPathEnabled[style] = false
            }
            if ligaturesDisabled,
               styleASCIIFastPathEnabled[style],
               !probeMatchesIsolated("-> != == <= >= :: 12:30 0xFF www") {
                styleASCIIFastPathEnabled[style] = false
            }
        }
    }

    func fontId(_ font: CTFont) -> Int {
        if styleFontIds.count == 4 {
            if font === styleFonts[0] { return styleFontIds[0] }
            if font === styleFonts[1] { return styleFontIds[1] }
            if font === styleFonts[2] { return styleFontIds[2] }
            if font === styleFonts[3] { return styleFontIds[3] }
        }
        let ptr = ObjectIdentifier(font)
        if let id = fontPtrIndex[ptr] { return id }
        let name = CTFontCopyPostScriptName(font) as String
        let key = "\(name)|\(CTFontGetSize(font))"
        if let id = fontIndex[key] { return id }
        fontList.append(font)
        let id = fontList.count - 1
        fontIndex[key] = id
        fontPtrIndex[ptr] = id
        fontIsColor.append(CTFontGetSymbolicTraits(font).contains(.traitColorGlyphs))
        if (CTFontCopyFamilyName(font) as String) == FontShaper.symbolsFamily { symbolFonts.insert(id) }
        return id
    }

    func font(_ id: Int) -> CTFont {
        (id >= 0 && id < fontList.count) ? fontList[id] : styleFonts[0]
    }

    // MARK: Box drawing

    func boxRects(for ch: UInt32) -> [BoxRect] {
        if let cached = boxCache[ch] { return cached }
        let rects = BoxDrawing.rects(for: ch, width: cellWidth, height: cellHeight, light: lineThickness)
        boxCache[ch] = rects
        return rects
    }

    // MARK: Shaping

    /// The scalar that takes part in shaping for `cell`; 32 for anything drawn as blank
    /// (empty, hidden, control characters, procedural box drawing).
    nonisolated static func shapedScalar(_ cell: thurm_cell) -> UInt32 {
        let ch = cell.ch
        if ch <= 32 || ch == 0x7F || cell.flags & CellFlag.hidden != 0 { return 32 }
        if ch > 0x10FFFF || (ch >= 0xD800 && ch <= 0xDFFF) { return 32 }
        if BoxDrawing.isProcedural(ch) { return 32 }
        return ch
    }

    /// Shapes one grid row. Cached by content, so unchanged rows are not reshaped.
    func shapeRow(_ cells: UnsafeBufferPointer<thurm_cell>, clusters: [Int: String]) -> [ShapedGlyph] {
        let cols = cells.count
        // Keep concealed text out of Core Text and the cache.
        let clusters = clusters.isEmpty ? clusters : clusters.filter {
            cells.indices.contains($0.key) && cells[$0.key].flags & CellFlag.hidden == 0
        }
        scratchKey.removeAll(keepingCapacity: true)
        if scratchKey.capacity < cols { scratchKey.reserveCapacity(cols) }
        var drawableCount = 0
        for c in 0..<cols {
            let cell = cells[c]
            if cell.flags & CellFlag.wideSpacer != 0 {
                scratchKey.append(0xFFFF_FFFF)
                continue
            }
            let scalar = FontShaper.shapedScalar(cell)
            if scalar != 32 { drawableCount += 1 }
            let style = UInt32(cell.flags & 3)
            let wide: UInt32 = (cell.flags & CellFlag.wide) != 0 ? (1 << 23) : 0
            scratchKey.append(scalar | (style << 21) | wide)
        }
        if drawableCount == 0 && clusters.isEmpty { return [] }

        let hash = ShapeKey.contentHash(cells: scratchKey, clusters: clusters)
        if let cached = rowCache.lookup(hash: hash, cells: scratchKey, clusters: clusters) {
            return cached
        }

        var out: [ShapedGlyph] = []
        if clusters.isEmpty, tryShapeASCIIRow(cells, expectedGlyphCount: drawableCount, into: &out) {
            let keyCopy = Array(scratchKey)
            let bytes = keyCopy.capacity * 4 + out.capacity * MemoryLayout<ShapedGlyph>.stride + 96
            rowCache.store(hash: hash, key: ShapeKey(cells: keyCopy, clusters: clusters), glyphs: out, bytes: bytes)
            return out
        }
        out.removeAll(keepingCapacity: true)

        var runStyle = -1
        var runHasCluster = false
        scratchBlankAfter.removeAll(keepingCapacity: true)
        if scratchBlankAfter.capacity < cols { scratchBlankAfter.reserveCapacity(cols) }
        for c in 0..<cols {
            if c + 1 < cols {
                let next = cells[c + 1]
                scratchBlankAfter.append(next.flags & CellFlag.wideSpacer == 0
                    && FontShaper.shapedScalar(next) == 32
                    && clusters[c + 1] == nil)
            } else {
                scratchBlankAfter.append(false)
            }
        }
        scratchUnits.removeAll(keepingCapacity: true)
        scratchMap.removeAll(keepingCapacity: true)
        if scratchUnits.capacity < cols + 8 { scratchUnits.reserveCapacity(cols + 8) }
        if scratchMap.capacity < cols + 8 { scratchMap.reserveCapacity(cols + 8) }

        for c in 0..<cols {
            let cell = cells[c]
            if cell.flags & CellFlag.wideSpacer != 0 { continue }
            let scalar = FontShaper.shapedScalar(cell)
            let cluster = clusters[c]
            let blank = scalar == 32 && cluster == nil
            if blank {
                // Spaces never break a style run.
                scratchUnits.append(32)
                scratchMap.append(c)
                continue
            }
            let style = Int(cell.flags & 3)
            if style != runStyle {
                if runStyle >= 0 {
                    shapeRun(scratchUnits, scratchMap, style: runStyle, hasCluster: runHasCluster,
                             blankAfter: scratchBlankAfter, into: &out)
                }
                scratchUnits.removeAll(keepingCapacity: true)
                scratchMap.removeAll(keepingCapacity: true)
                runStyle = style
                runHasCluster = false
            }
            if let cluster = cluster {
                runHasCluster = true
                for u in cluster.utf16 {
                    scratchUnits.append(u)
                    scratchMap.append(c)
                }
            } else if let us = Unicode.Scalar(scalar) {
                for u in us.utf16 {
                    scratchUnits.append(u)
                    scratchMap.append(c)
                }
            }
        }
        if runStyle >= 0 {
            shapeRun(scratchUnits, scratchMap, style: runStyle, hasCluster: runHasCluster,
                     blankAfter: scratchBlankAfter, into: &out)
        }

        let keyCopy = Array(scratchKey)
        let bytes = keyCopy.capacity * 4 + clusters.count * 32
            + out.capacity * MemoryLayout<ShapedGlyph>.stride + 96
        rowCache.store(hash: hash, key: ShapeKey(cells: keyCopy, clusters: clusters), glyphs: out, bytes: bytes)
        return out
    }

    @inline(__always)
    private nonisolated static func isASCIIAlnum(_ ch: UInt32) -> Bool {
        (ch >= 0x30 && ch <= 0x39) || (ch >= 0x41 && ch <= 0x5A) || (ch >= 0x61 && ch <= 0x7A)
    }

    @inline(__always)
    private nonisolated static func isASCIIDigit(_ ch: UInt32) -> Bool {
        ch >= 0x30 && ch <= 0x39
    }

    @inline(__always)
    private nonisolated static func isASCIIHexDigit(_ ch: UInt32) -> Bool {
        (ch >= 0x30 && ch <= 0x39) || (ch >= 0x41 && ch <= 0x46) || (ch >= 0x61 && ch <= 0x66)
    }

    @inline(__always)
    private func triggersLigatureContext(prevPrev: UInt32, prev: UInt32, cur: UInt32, style: Int) -> Bool {
        if prev == 0 { return false }
        if !Self.isASCIIAlnum(prev) && !Self.isASCIIAlnum(cur) { return true }
        if styleHasFLigatures[style] && prev == 0x66 && cur >= 0x61 && cur <= 0x7A {
            return true
        }
        if prevPrev != 0 {
            if prev == 0x3A && Self.isASCIIAlnum(prevPrev) && Self.isASCIIAlnum(cur) { return true }
            if (prev == 0x78 || prev == 0x58) && Self.isASCIIDigit(prevPrev) && Self.isASCIIHexDigit(cur) {
                return true
            }
            if prevPrev == 0x77 && prev == 0x77 && cur == 0x77 { return true }
        }
        return false
    }

    private func tryShapeASCIIRow(_ cells: UnsafeBufferPointer<thurm_cell>,
                                  expectedGlyphCount: Int,
                                  into out: inout [ShapedGlyph]) -> Bool {
        if asciiFastPathDisabledByFeatures || bypassASCIIFastPathForTesting { return false }
        let cols = cells.count
        out.reserveCapacity(expectedGlyphCount)
        var activeStyle = -1
        var prevPrev: UInt32 = 0
        var prev: UInt32 = 0
        let checkLigatures = !ligaturesDisabled

        for c in 0..<cols {
            let cell = cells[c]
            let flags = cell.flags
            if flags & (CellFlag.wideSpacer | CellFlag.wide) != 0 { return false }
            let scalar = FontShaper.shapedScalar(cell)
            if scalar == 32 {
                prevPrev = 0
                prev = 0
                continue
            }
            if scalar < 0x21 || scalar > 0x7E || scalar == 0x60 { return false }
            let style = Int(flags & 3)
            if styleIsSymbol[style] || !styleASCIIFastPathEnabled[style] { return false }
            if style != activeStyle {
                activeStyle = style
                prevPrev = 0
                prev = 0
            } else if checkLigatures {
                if triggersLigatureContext(prevPrev: prevPrev, prev: prev, cur: scalar, style: style) {
                    return false
                }
            } else if styleHasFLigatures[style] && prev == 0x66 && scalar >= 0x61 && scalar <= 0x7A {
                return false
            }
            let glyph = asciiGlyphs[(style << 7) | Int(scalar)]
            if glyph == 0 { return false }
            out.append(ShapedGlyph(col: c, x: 0, y: 0,
                                   font: styleFontIds[style],
                                   glyph: glyph,
                                   color: styleIsColor[style],
                                   span: 0))
            prevPrev = prev
            prev = scalar
        }
        asciiRowFastPathHitsForTesting += 1
        return true
    }

    private func tryShapeASCIIRun(_ units: [UniChar], _ map: [Int], style: Int, into out: inout [ShapedGlyph]) -> Bool {
        if asciiFastPathDisabledByFeatures || bypassASCIIFastPathForTesting
            || styleIsSymbol[style] || !styleASCIIFastPathEnabled[style] {
            return false
        }
        let baseOffset = style << 7
        let fid = styleFontIds[style]
        let isColor = styleIsColor[style]
        let checkLigatures = !ligaturesDisabled
        var prevPrev: UInt32 = 0
        var prev: UInt32 = 0
        let startCount = out.count

        for i in 0..<units.count {
            let scalar = UInt32(units[i])
            if scalar == 32 {
                prevPrev = 0
                prev = 0
                continue
            }
            if scalar < 0x21 || scalar > 0x7E || scalar == 0x60 {
                out.removeSubrange(startCount..<out.count)
                return false
            }
            if checkLigatures {
                if triggersLigatureContext(prevPrev: prevPrev, prev: prev, cur: scalar, style: style) {
                    out.removeSubrange(startCount..<out.count)
                    return false
                }
            } else if styleHasFLigatures[style] && prev == 0x66 && scalar >= 0x61 && scalar <= 0x7A {
                out.removeSubrange(startCount..<out.count)
                return false
            }
            let glyph = asciiGlyphs[baseOffset | Int(scalar)]
            if glyph == 0 {
                out.removeSubrange(startCount..<out.count)
                return false
            }
            out.append(ShapedGlyph(col: map[i], x: 0, y: 0,
                                   font: fid,
                                   glyph: glyph,
                                   color: isColor,
                                   span: 0))
            prevPrev = prev
            prev = scalar
        }
        asciiRunFastPathHitsForTesting += 1
        return true
    }

    /// Shapes one run of identically styled text. `map[i]` is the column of UTF-16 unit `i`.
    /// `blankAfter[c]`: the cell after column `c` is empty (a Nerd Font icon may use it).
    private func shapeRun(_ units: [UniChar], _ map: [Int], style: Int, hasCluster: Bool,
                          blankAfter: [Bool], into out: inout [ShapedGlyph]) {
        guard !units.isEmpty, units.contains(where: { $0 != 32 }) else { return }
        let clampedStyle = max(0, min(3, style))
        if !hasCluster, tryShapeASCIIRun(units, map, style: clampedStyle, into: &out) {
            return
        }
        let baseFont = styleFonts[clampedStyle]
        let string = String(utf16CodeUnits: units, count: units.count)
        let attributed = NSAttributedString(string: string, attributes: [fontAttributeKey: baseFont])
        let line = CTLineCreateWithAttributedString(attributed as CFAttributedString)
        let runs = CTLineGetGlyphRuns(line) as! [CTRun]

        // Pen x of the first glyph of each column's cluster, so that every glyph is positioned
        // relative to its own cell and the grid never drifts.
        var clusterStart: [Int: CGFloat] = [:]
        for run in runs {
            let count = CTRunGetGlyphCount(run)
            if count <= 0 { continue }
            var runFont = baseFont
            let attrs = CTRunGetAttributes(run) as NSDictionary
            if let value = attrs[kCTFontAttributeName as String] {
                runFont = value as! CTFont
            }
            let fid = fontId(runFont)
            let isColor = fontIsColor[fid]

            var glyphIds = [CGGlyph](repeating: 0, count: count)
            var positions = [CGPoint](repeating: .zero, count: count)
            var indices = [CFIndex](repeating: 0, count: count)
            let all = CFRange(location: 0, length: 0)
            CTRunGetGlyphs(run, all, &glyphIds)
            CTRunGetPositions(run, all, &positions)
            CTRunGetStringIndices(run, all, &indices)

            for i in 0..<count {
                let si = indices[i]
                guard si >= 0, si < map.count else { continue }
                if units[si] == 32 { continue }
                let col = map[si]
                let p = positions[i]
                let startX: CGFloat
                if let s = clusterStart[col] {
                    startX = s
                } else {
                    clusterStart[col] = p.x
                    startX = p.x
                }
                // Icons are fitted to their cell (two when the next one is empty), like Ghostty.
                let span: UInt8 = symbolFonts.contains(fid)
                    ? (col < blankAfter.count && blankAfter[col] ? 2 : 1) : 0
                out.append(ShapedGlyph(col: col,
                                       x: span > 0 ? 0 : Float(p.x - startX),
                                       y: span > 0 ? 0 : Float(p.y),
                                       font: fid,
                                       glyph: glyphIds[i],
                                       color: isColor,
                                       span: span))
            }
        }
    }
    #endif
}
