import CoreGraphics
import CoreText
import Metal
#if THURM_RUST_RENDERER
import CThurm

final class RustRows {
    let handle: OpaquePointer

    init?(device: MTLDevice, fonts: [CTFont], thicken: CGFloat?) {
        defer { withExtendedLifetime((device, fonts)) {} }
        guard fonts.count == 4,
              let rows = thurm_rows_new(Unmanaged.passUnretained(device as AnyObject).toOpaque(),
                                        Unmanaged.passUnretained(fonts[0]).toOpaque(),
                                        Unmanaged.passUnretained(fonts[1]).toOpaque(),
                                        Unmanaged.passUnretained(fonts[2]).toOpaque(),
                                        Unmanaged.passUnretained(fonts[3]).toOpaque(),
                                        Double(thicken ?? .nan)) else { return nil }
        handle = rows
    }

    deinit { thurm_rows_free(handle) }

    func texture(color: Bool) -> MTLTexture? {
        guard let raw = thurm_rows_texture(handle, color) else { return nil }
        return Unmanaged<AnyObject>.fromOpaque(raw).takeUnretainedValue() as? MTLTexture
    }
}
#endif

/// A texture atlas filled with a simple shelf packer. Glyph coordinates are stored in
/// texel units and sampled with `coord::pixel`, so growing the atlas (which only adds rows at
/// the bottom) never invalidates existing entries.
final class GlyphAtlas: MacOSMainActor {
    typealias TextureFactory = (MTLDevice, MTLPixelFormat, Int, Int) -> MTLTexture?

    let device: MTLDevice
    let pixelFormat: MTLPixelFormat
    let bytesPerPixel: Int
    private let makeTexture: TextureFactory
    private let isGPUInFlight: () -> Bool

    private(set) var texture: MTLTexture
    private(set) var width: Int
    private(set) var height: Int

    private var cursorX = 1
    private var cursorY = 1
    private var shelfHeight = 0

    /// Incremented whenever the atlas had to be wiped; cached entries become invalid.
    private(set) var epoch = 0

    #if os(iOS)
    nonisolated static let maxHeight = 4096
    #else
    nonisolated static let maxHeight = 8192
    #endif

    convenience init?(device: MTLDevice, pixelFormat: MTLPixelFormat, bytesPerPixel: Int, size: Int = 1024) {
        self.init(
            device: device,
            pixelFormat: pixelFormat,
            bytesPerPixel: bytesPerPixel,
            size: size,
            textureFactory: GlyphAtlas.defaultMakeTexture,
            gpuInFlightCheck: {
                MetalContext.shared.flatMap {
                    $0.device.registryID == device.registryID ? $0.hasInFlightWork : nil
                } ?? false
            }
        )
    }

    internal init?(device: MTLDevice,
                   pixelFormat: MTLPixelFormat,
                   bytesPerPixel: Int,
                   size: Int,
                   textureFactory: @escaping TextureFactory,
                   gpuInFlightCheck: @escaping () -> Bool) {
        guard let tex = textureFactory(device, pixelFormat, size, size) else {
            return nil
        }
        self.device = device
        self.pixelFormat = pixelFormat
        self.bytesPerPixel = bytesPerPixel
        self.makeTexture = textureFactory
        self.isGPUInFlight = gpuInFlightCheck
        self.texture = tex
        self.width = size
        self.height = size
    }

    nonisolated private static func defaultMakeTexture(device: MTLDevice, format: MTLPixelFormat,
                                                       width: Int, height: Int) -> MTLTexture? {
        let desc = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: format, width: width, height: height,
                                                            mipmapped: false)
        desc.usage = [.shaderRead]
        return device.makeTexture(descriptor: desc)
    }

    /// Reserves a `w`×`h` region (with a 1 texel gutter). Nil when it can never fit or when
    /// growing/wiping failed transiently (in which case shelf cursors remain untouched).
    func reserve(width w: Int, height h: Int) -> (x: Int, y: Int)? {
        guard w > 0, h > 0, w + 2 <= width, h + 2 <= GlyphAtlas.maxHeight else { return nil }
        var nextX = cursorX
        var nextY = cursorY
        var nextShelfHeight = shelfHeight
        if nextX + w + 1 > width {
            nextX = 1
            nextY += nextShelfHeight + 1
            nextShelfHeight = 0
        }
        if nextY + h + 1 > height {
            if !grow(toAtLeast: nextY + h + 1) {
                guard h + 2 <= height, wipe() else { return nil }
                nextX = 1
                nextY = 1
                nextShelfHeight = 0
            }
        }
        let origin = (x: nextX, y: nextY)
        cursorX = nextX + w + 1
        cursorY = nextY
        shelfHeight = max(nextShelfHeight, h)
        return origin
    }

    /// Copies `w`×`h` pixels (tightly packed rows) into the atlas at (x, y).
    func upload(x: Int, y: Int, width w: Int, height h: Int, bytes: [UInt8]) {
        let rowBytes = w * bytesPerPixel
        guard bytes.count >= rowBytes * h else { return }
        // No wait for the GPU: frames in flight only sample regions uploaded before them, and
        // space is reused only after `wipe()`, which starts a new texture.
        bytes.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return }
            texture.replace(region: MTLRegionMake2D(x, y, w, h), mipmapLevel: 0,
                            withBytes: base, bytesPerRow: rowBytes)
        }
    }

    private func grow(toAtLeast needed: Int) -> Bool {
        var newHeight = height
        while newHeight < needed { newHeight *= 2 }
        newHeight = min(newHeight, GlyphAtlas.maxHeight)
        guard newHeight >= needed, newHeight > height,
              let newTex = makeTexture(device, pixelFormat, width, newHeight)
        else { return false }
        let oldTex = texture
        let oldHeight = height
        let sharedCtx = MetalContext.shared.flatMap { $0.device.registryID == device.registryID ? $0 : nil }
        guard let queue = sharedCtx?.queue ?? device.makeCommandQueue(),
              let commands = queue.makeCommandBuffer(),
              let blit = commands.makeBlitCommandEncoder()
        else { return false }
        blit.copy(from: oldTex,
                  sourceSlice: 0,
                  sourceLevel: 0,
                  sourceOrigin: MTLOrigin(x: 0, y: 0, z: 0),
                  sourceSize: MTLSize(width: width, height: oldHeight, depth: 1),
                  to: newTex,
                  destinationSlice: 0,
                  destinationLevel: 0,
                  destinationOrigin: MTLOrigin(x: 0, y: 0, z: 0))
        blit.endEncoding()
        if let ctx = sharedCtx {
            // Enqueued and committed under MetalContext's lock ahead of subsequent render passes.
            ctx.commit(commands, countsAsFrame: false)
        } else {
            commands.commit()
        }
        // Waited for either way: `upload` writes the new texture from the CPU right after this
        // returns, and a glyph reserved across the old height would otherwise land in rows the
        // copy then overwrites with old texels. Growth is rare (the height doubles).
        commands.waitUntilCompleted()
        // A failed copy is not published: glyphs cached against the old texture would be missing
        // from the new one with no epoch change. Returning false makes `reserve` wipe instead.
        guard commands.status == .completed else { return false }
        height = newHeight
        texture = newTex
        return true
    }

    /// Clears everything (atlas full at max size). Callers drop their caches via `epoch`. A
    /// new texture keeps frames in flight sampling the old one intact. When allocation fails
    /// while GPU frames are still in flight, returns `false` without blocking on `waitForGPU()`
    /// so the caller retries after backoff.
    private func wipe() -> Bool {
        if let tex = makeTexture(device, pixelFormat, width, height) {
            texture = tex
            cursorX = 1
            cursorY = 1
            shelfHeight = 0
            epoch += 1
            return true
        }
        if isGPUInFlight() {
            return false
        }
        cursorX = 1
        cursorY = 1
        shelfHeight = 0
        epoch += 1
        return true
    }
}

// MARK: - Glyph cache

struct GlyphKey: Hashable, Sendable {
    let font: Int
    let glyph: CGGlyph
    /// Fit into this many cells (Nerd Font icons), 0 = natural size.
    var span: UInt8 = 0
}

/// Box a constrained glyph is fitted into: `span` cells, with the baseline at `baseline`
/// pixels from the cell top.
struct CellBox: Sendable {
    let width: Int
    let height: Int
    let baseline: Int
}

/// Location of a rasterized glyph. `left`/`top` place the bitmap relative to the pen position
/// on the baseline (top is measured upwards), in pixels.
struct GlyphEntry: Sendable {
    let x: Float
    let y: Float
    let w: Float
    let h: Float
    let left: Float
    let top: Float
    let color: Bool

    var isEmpty: Bool { w <= 0 || h <= 0 }

    static let empty = GlyphEntry(x: 0, y: 0, w: 0, h: 0, left: 0, top: 0, color: false)
}

/// Rasterizes glyphs with CoreGraphics into an R8 (coverage) atlas and a lazily allocated BGRA
/// atlas for color (emoji) fonts.
final class GlyphCache: MacOSMainActor {
    typealias ContextFactory = (UnsafeMutableRawPointer?, Int, Int, Int, CGColorSpace, UInt32) -> CGContext?

    private let device: MTLDevice
    #if THURM_RUST_RENDERER
    private(set) var rustRows: RustRows?
    #endif

    var grayTexture: MTLTexture? {
        #if THURM_RUST_RENDERER
        if let texture = rustRows?.texture(color: false) { return texture }
        #endif
        return gray?.texture
    }

    var colorTexture: MTLTexture? {
        #if THURM_RUST_RENDERER
        if let rustRows { return rustRows.texture(color: true) }
        #endif
        return color?.texture
    }

    var grayTextureEpoch: Int {
        #if THURM_RUST_RENDERER
        if let rustRows { return Int(truncatingIfNeeded: thurm_rows_epoch(rustRows.handle, false)) }
        #endif
        return gray?.epoch ?? 0
    }

    var colorTextureEpoch: Int {
        #if THURM_RUST_RENDERER
        if let rustRows { return Int(truncatingIfNeeded: thurm_rows_epoch(rustRows.handle, true)) }
        #endif
        return color?.epoch ?? 0
    }

    private let gray: GlyphAtlas?
    /// Allocated on the first color glyph so emoji-free sessions avoid the BGRA atlas upfront.
    private(set) var color: GlyphAtlas?
    private var grayEntries: [GlyphKey: GlyphEntry] = [:]
    private var colorEntries: [GlyphKey: GlyphEntry] = [:]
    private var grayEpoch = 0
    private var colorEpoch = 0
    private let graySpace = CGColorSpace(name: CGColorSpace.linearGray) ?? CGColorSpaceCreateDeviceGray()
    private let rgbSpace = CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB()
    /// Font smoothing strength (0...1) when thickening, nil = off.
    private let thicken: CGFloat?
    private let makeColorAtlas: (MTLDevice) -> GlyphAtlas?
    private let makeContext: ContextFactory

    /// Fraction of font pixel size used as the outline stroke width on non-macOS Apple platforms
    /// (iOS/iPadOS), where CoreGraphics ignores `setShouldSmoothFonts` on `alphaOnly` bitmaps.
    ///
    /// At `strength = 0.5` (`0.018 × em`), a 12 pt @ 3× glyph (36 px) gets a ~0.65 px stroke,
    /// closely matching macOS CoreText's default full font smoothing coverage. Spans `0.8%` (`0`)
    /// to `2.8%` (`1`) so thickening can be dialed lighter or heavier.
    nonisolated static func strokeWidthFraction(forThicken strength: CGFloat) -> CGFloat {
        let finite = strength.isNaN ? 0 : strength
        let clamped = min(1, max(0, finite))
        return 0.008 + 0.020 * clamped
    }

    /// Outline stroke width in device pixels for iOS geometric thickening (`0` when off).
    nonisolated static func strokeWidthPixels(for font: CTFont, thicken: CGFloat?) -> CGFloat {
        guard let thicken, !thicken.isNaN else { return 0 }
        let pixelSize = CTFontGetSize(font)
        guard pixelSize.isFinite, pixelSize > 0 else { return 0 }
        return pixelSize * strokeWidthFraction(forThicken: thicken)
    }

    convenience init?(device: MTLDevice, thicken: CGFloat?, fonts: [CTFont]? = nil) {
        #if THURM_RUST_RENDERER
        if RustRenderer.enabled, let fonts,
           let rows = RustRows(device: device, fonts: fonts, thicken: thicken) {
            self.init(device: device, thicken: thicken, gray: nil, colorAtlasFactory: { _ in nil })
            rustRows = rows
            return
        }
        #endif
        guard let g = GlyphAtlas(device: device, pixelFormat: .r8Unorm, bytesPerPixel: 1) else {
            return nil
        }
        self.init(
            device: device,
            thicken: thicken,
            gray: g,
            colorAtlasFactory: { GlyphAtlas(device: $0, pixelFormat: .bgra8Unorm, bytesPerPixel: 4) },
            contextFactory: GlyphCache.defaultMakeContext
        )
    }

    internal init(device: MTLDevice,
                  thicken: CGFloat?,
                  gray: GlyphAtlas?,
                  colorAtlasFactory: @escaping (MTLDevice) -> GlyphAtlas?,
                  contextFactory: @escaping ContextFactory = GlyphCache.defaultMakeContext) {
        self.device = device
        self.thicken = thicken
        self.gray = gray
        self.makeColorAtlas = colorAtlasFactory
        self.makeContext = contextFactory
    }

    nonisolated private static func defaultMakeContext(data: UnsafeMutableRawPointer?, width: Int, height: Int,
                                                       bytesPerRow: Int, space: CGColorSpace,
                                                       bitmapInfo: UInt32) -> CGContext? {
        CGContext(data: data, width: width, height: height, bitsPerComponent: 8,
                  bytesPerRow: bytesPerRow, space: space, bitmapInfo: bitmapInfo)
    }

    private func syncEpochs() {
        if let gray, gray.epoch != grayEpoch {
            grayEntries.removeAll()
            grayEpoch = gray.epoch
        }
        let currentColorEpoch = color?.epoch ?? 0
        if currentColorEpoch != colorEpoch {
            colorEntries.removeAll()
            colorEpoch = currentColorEpoch
        }
    }

    private func ensureColorAtlas() -> GlyphAtlas? {
        if let color { return color }
        guard let c = makeColorAtlas(device) else {
            return nil
        }
        color = c
        return c
    }

    func entry(for key: GlyphKey, font: CTFont, isColor: Bool, cell: CellBox? = nil) -> GlyphEntry {
        lookup(for: key, font: font, isColor: isColor, cell: cell) ?? .empty
    }

    /// Like `entry`, but nil when the glyph hit a transient atlas or context allocation failure
    /// and is worth retrying on a later frame. A glyph that is permanently empty (no bounds,
    /// nothing to draw, or too large to ever fit the atlas) comes back as a cached `.empty`,
    /// so callers don't keep redrawing for it.
    func lookup(for key: GlyphKey, font: CTFont, isColor: Bool, cell: CellBox? = nil) -> GlyphEntry? {
        #if THURM_RUST_RENDERER
        // Synthetic text and fallback rows must use the same textures as Rust rows.
        if let rustRows {
            defer { withExtendedLifetime(font) {} }
            var e = thurm_row_glyph()
            guard thurm_rows_lookup(rustRows.handle, Unmanaged.passUnretained(font).toOpaque(),
                                    key.glyph, isColor, key.span, UInt16(clamping: cell?.width ?? 0),
                                    UInt16(clamping: cell?.height ?? 0),
                                    UInt16(clamping: cell?.baseline ?? 0), &e) else { return nil }
            return GlyphEntry(x: e.x, y: e.y, w: e.w, h: e.h, left: e.left, top: e.top, color: e.color)
        }
        #endif
        syncEpochs()
        if isColor {
            if let e = colorEntries[key] { return e }
        } else {
            if let e = grayEntries[key] { return e }
        }
        let box = key.span > 0 ? cell.map { CellBox(width: $0.width * Int(key.span), height: $0.height,
                                                     baseline: $0.baseline) } : nil
        guard let e = rasterize(glyph: key.glyph, font: font, isColor: isColor, fit: box) else {
            // Transient allocation failure: leave uncached so later frames retry.
            return nil
        }
        // Rasterizing may wipe its atlas and bump its epoch; flush stale entries of that atlas
        // before recording the freshly uploaded entry.
        syncEpochs()
        if isColor {
            colorEntries[key] = e
        } else {
            grayEntries[key] = e
        }
        return e
    }

    /// Rasterizes one glyph. With `fit`, the glyph is scaled to fit the box (keeping its aspect)
    /// and centered in it, and the entry is positioned relative to the cell's pen position.
    /// Returns `nil` on transient failures (color atlas allocation, `CGContext` creation, or
    /// `atlas.reserve` failure) so the caller does not cache `.empty` for that glyph.
    private func rasterize(glyph: CGGlyph, font: CTFont, isColor: Bool, fit: CellBox?) -> GlyphEntry? {
        var g = glyph
        var rect = CGRect.zero
        CTFontGetBoundingRectsForGlyphs(font, .horizontal, &g, &rect, 1)
        if rect.width <= 0 || rect.height <= 0
            || !rect.origin.x.isFinite || !rect.origin.y.isFinite
            || !rect.width.isFinite || !rect.height.isFinite {
            return .empty
        }
        // Where the (scaled) glyph goes, in pixels relative to the pen on the baseline.
        var scale: CGFloat = 1
        var target = rect
        if let box = fit {
            // A little breathing room, like Ghostty's icon padding.
            let bw = CGFloat(box.width) * 0.94
            let bh = CGFloat(box.height) * 0.88
            scale = min(bw / rect.width, bh / rect.height)
            let w = rect.width * scale
            let h = rect.height * scale
            // Center horizontally in the box, vertically in the cell (baseline coordinates).
            let x = (CGFloat(box.width) - w) / 2
            let cellBottom = -CGFloat(box.height - box.baseline)
            let y = cellBottom + (CGFloat(box.height) - h) / 2
            target = CGRect(x: x, y: y, width: w, height: h)
        }
        #if os(macOS)
        // Smoothing can grow a glyph by a pixel on every side.
        let pad = thicken != nil && !isColor ? 2 : 1
        #else
        let strokePx = !isColor ? Self.strokeWidthPixels(for: font, thicken: thicken) : 0
        // Outline stroke expands outward by half its width on every side.
        let pad = strokePx > 0 ? max(2, Int(ceil(strokePx * 0.5)) + 1) : 1
        #endif
        let left = Int(floor(target.minX)) - pad
        let bottom = Int(floor(target.minY)) - pad
        let w = Int(ceil(target.maxX)) - left + pad
        let h = Int(ceil(target.maxY)) - bottom + pad
        guard w > 0, h > 0, w < 2048, h < 2048 else { return .empty }

        guard let atlas = isColor ? ensureColorAtlas() : gray else { return nil }
        guard w + 2 <= atlas.width, h + 2 <= GlyphAtlas.maxHeight else { return .empty }
        let bpp = atlas.bytesPerPixel
        var buffer = [UInt8](repeating: 0, count: w * h * bpp)
        let drew: Bool = buffer.withUnsafeMutableBytes { raw -> Bool in
            let info: UInt32
            let space: CGColorSpace
            if isColor {
                info = CGImageAlphaInfo.premultipliedFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue
                space = rgbSpace
            } else {
                // Coverage only, as Ghostty does: font smoothing needs an alpha-only target.
                info = CGImageAlphaInfo.alphaOnly.rawValue
                space = graySpace
            }
            guard let ctx = makeContext(raw.baseAddress, w, h, w * bpp, space, info)
            else { return false }
            ctx.setAllowsAntialiasing(true)
            ctx.setShouldAntialias(true)
            ctx.setAllowsFontSubpixelPositioning(false)
            ctx.setShouldSubpixelPositionFonts(false)
            if !isColor {
                #if os(macOS)
                // "Thicken": CoreText font smoothing; the fill gray sets its strength.
                ctx.setAllowsFontSmoothing(thicken != nil)
                ctx.setShouldSmoothFonts(thicken != nil)
                ctx.setFillColor(gray: thicken ?? 1, alpha: 1)
                #else
                // iOS CoreGraphics ignores font smoothing on alpha-only bitmaps; thicken by
                // stroking the glyph outline slightly in device-pixel space.
                ctx.setAllowsFontSmoothing(false)
                ctx.setShouldSmoothFonts(false)
                ctx.setFillColor(gray: 1, alpha: 1)
                if strokePx > 0, scale.isFinite, scale > 1e-4 {
                    ctx.setTextDrawingMode(.fillStroke)
                    ctx.setStrokeColor(gray: 1, alpha: 1)
                    ctx.setLineWidth(strokePx / scale)
                    ctx.setLineJoin(.round)
                    ctx.setLineCap(.round)
                }
                #endif
            }
            // Map the glyph's own bounds onto the target rectangle.
            ctx.translateBy(x: target.minX - CGFloat(left), y: target.minY - CGFloat(bottom))
            ctx.scaleBy(x: scale, y: scale)
            var position = CGPoint(x: -rect.minX, y: -rect.minY)
            CTFontDrawGlyphs(font, &g, &position, 1, ctx)
            return true
        }
        guard drew else { return nil }
        guard let origin = atlas.reserve(width: w, height: h) else { return nil }
        atlas.upload(x: origin.x, y: origin.y, width: w, height: h, bytes: buffer)
        return GlyphEntry(x: Float(origin.x), y: Float(origin.y), w: Float(w), h: Float(h),
                          left: Float(left), top: Float(bottom + h), color: isColor)
    }
}
