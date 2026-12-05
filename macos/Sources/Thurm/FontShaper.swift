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

/// One positioned glyph of a shaped row.
struct ShapedGlyph: Sendable {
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

/// Fonts, cell metrics, shaping (CoreText, with ligatures and fallback) and the glyph atlas for
/// one backing scale factor. All metrics are in device pixels.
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
            let g = shaper.glyphs.gray
            let gray = "\(g.width)×\(g.height) (epoch \(g.epoch))"
            let color = shaper.glyphs.color.map { "\($0.width)×\($0.height) (epoch \($0.epoch))" }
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
        rowCache.purge()
        scratchKey.removeAll(keepingCapacity: false)
        scratchUnits.removeAll(keepingCapacity: false)
        scratchMap.removeAll(keepingCapacity: false)
        scratchBlankAfter.removeAll(keepingCapacity: false)
        boxCache.removeAll(keepingCapacity: false)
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

    private var fontList: [CTFont] = []
    private var fontIndex: [String: Int] = [:]
    /// Font ids of the Nerd Font symbols fallback (their glyphs are fitted to the cell).
    private var symbolFonts: Set<Int> = []
    private var rowCache = ShapeRowCache()
    private var scratchKey: [UInt32] = []
    private var scratchUnits: [UniChar] = []
    private var scratchMap: [Int] = []
    private var scratchBlankAfter: [Bool] = []

    internal var rowCacheCountForTesting: Int { rowCache.currentCount }
    internal var oldRowCacheCountForTesting: Int { rowCache.previousCount }
    internal var rowCacheBytesForTesting: Int { rowCache.currentBytes }
    internal func rotateRowCacheForTesting() {
        rowCache.rotate()
    }
    private var boxCache: [UInt32: [BoxRect]] = [:]
    private let fontAttributeKey = NSAttributedString.Key(rawValue: kCTFontAttributeName as String)

    init?(config: any FontSettings, fontSize: CGFloat, scale: CGFloat, device: MTLDevice,
          glyphCache: GlyphCache? = nil) {
        let resolvedCache: GlyphCache?
        if let glyphCache {
            resolvedCache = glyphCache
        } else {
            resolvedCache = GlyphCache(device: device,
                                       thicken: config.fontThicken ? config.thickenStrength : nil)
        }
        guard let cache = resolvedCache else { return nil }
        self.glyphs = cache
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

    // MARK: Font registry

    func fontId(_ font: CTFont) -> Int {
        let name = CTFontCopyPostScriptName(font) as String
        let key = "\(name)|\(CTFontGetSize(font))"
        if let id = fontIndex[key] { return id }
        fontList.append(font)
        let id = fontList.count - 1
        fontIndex[key] = id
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
        scratchKey.removeAll(keepingCapacity: true)
        if scratchKey.capacity < cols { scratchKey.reserveCapacity(cols) }
        var anyText = !clusters.isEmpty
        for c in 0..<cols {
            let cell = cells[c]
            if cell.flags & CellFlag.wideSpacer != 0 {
                scratchKey.append(0xFFFF_FFFF)
                continue
            }
            let scalar = FontShaper.shapedScalar(cell)
            if scalar != 32 { anyText = true }
            let style = UInt32(cell.flags & 3)
            let wide: UInt32 = (cell.flags & CellFlag.wide) != 0 ? (1 << 23) : 0
            scratchKey.append(scalar | (style << 21) | wide)
        }
        if !anyText { return [] }

        let hash = ShapeKey.contentHash(cells: scratchKey, clusters: clusters)
        if let cached = rowCache.lookup(hash: hash, cells: scratchKey, clusters: clusters) {
            return cached
        }

        var out: [ShapedGlyph] = []
        var runStyle = -1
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
                    shapeRun(scratchUnits, scratchMap, style: runStyle, blankAfter: scratchBlankAfter, into: &out)
                }
                scratchUnits.removeAll(keepingCapacity: true)
                scratchMap.removeAll(keepingCapacity: true)
                runStyle = style
            }
            if let cluster = cluster {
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
            shapeRun(scratchUnits, scratchMap, style: runStyle, blankAfter: scratchBlankAfter, into: &out)
        }

        let keyCopy = Array(scratchKey)
        let bytes = keyCopy.count * 4 + clusters.count * 32
            + out.count * MemoryLayout<ShapedGlyph>.stride + 96
        rowCache.store(hash: hash, key: ShapeKey(cells: keyCopy, clusters: clusters), glyphs: out, bytes: bytes)
        return out
    }

    /// Shapes one run of identically styled text. `map[i]` is the column of UTF-16 unit `i`.
    /// `blankAfter[c]`: the cell after column `c` is empty (a Nerd Font icon may use it).
    private func shapeRun(_ units: [UniChar], _ map: [Int], style: Int, blankAfter: [Bool],
                          into out: inout [ShapedGlyph]) {
        guard !units.isEmpty, units.contains(where: { $0 != 32 }) else { return }
        let baseFont = styleFonts[max(0, min(3, style))]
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
            let isColor = CTFontGetSymbolicTraits(runFont).contains(.traitColorGlyphs)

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
}
