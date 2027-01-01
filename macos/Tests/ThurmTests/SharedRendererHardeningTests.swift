import AppKit
import CoreGraphics
import CoreText
import Metal
import QuartzCore
import XCTest
@testable import Thurm
import CThurm

private final class HardeningMetalDrawable: NSObject, CAMetalDrawable {
    let texture: MTLTexture
    unowned let layer: CAMetalLayer
    let drawableID: Int = 0
    var presentedTime: CFTimeInterval = 0

    init(texture: MTLTexture, layer: CAMetalLayer) {
        self.texture = texture
        self.layer = layer
    }

    func present() { presentedTime = CACurrentMediaTime() }
    func present(at presentationTime: CFTimeInterval) { self.presentedTime = presentationTime }
    func present(afterMinimumDuration duration: CFTimeInterval) { presentedTime = CACurrentMediaTime() }
    func addPresentedHandler(_ block: @escaping MTLDrawablePresentedHandler) {}
}

private final class HardeningMetalLayer: CAMetalLayer {
    var textureWidth: Int = 100
    var textureHeight: Int = 100
    var lastDrawable: HardeningMetalDrawable?

    override init() {
        super.init()
        presentsWithTransaction = true
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override func nextDrawable() -> (any CAMetalDrawable)? {
        guard let device, textureWidth > 0, textureHeight > 0 else { return nil }
        let desc = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm,
            width: textureWidth,
            height: textureHeight,
            mipmapped: false
        )
        desc.usage = [.renderTarget, .shaderRead]
        desc.storageMode = .shared
        guard let texture = device.makeTexture(descriptor: desc) else { return nil }
        let drawable = HardeningMetalDrawable(texture: texture, layer: self)
        lastDrawable = drawable
        return drawable
    }
}

@MainActor
private final class MockImageSource {
    struct Entry {
        var serial: UInt64
        var width: UInt32
        var height: UInt32
        var pixels: [UInt8]
    }

    var images: [UInt32: Entry] = [:]

    func setSolid(_ id: UInt32, serial: UInt64, width: Int, height: Int, rgba: (UInt8, UInt8, UInt8, UInt8)) {
        var pixels = [UInt8](repeating: 0, count: width * height * 4)
        for i in stride(from: 0, to: pixels.count, by: 4) {
            pixels[i] = rgba.0
            pixels[i + 1] = rgba.1
            pixels[i + 2] = rgba.2
            pixels[i + 3] = rgba.3
        }
        images[id] = Entry(serial: serial, width: UInt32(width), height: UInt32(height), pixels: pixels)
    }

    var provider: ImageProvider {
        ImageProvider(
            serial: { [self] _, id in
                images[id]?.serial
            },
            withPixels: { [self] _, id, body in
                guard let entry = images[id] else { return .missing }
                return entry.pixels.withUnsafeBufferPointer { buf in
                    body(entry.width, entry.height, buf.baseAddress)
                }
            }
        )
    }
}

@MainActor
final class SharedRendererHardeningTests: XCTestCase {
    private func requireMetal() throws -> MetalContext {
        try XCTSkipIf(MTLCreateSystemDefaultDevice() == nil, "no Metal device")
        return try XCTUnwrap(MetalContext.shared, "Metal pipeline initialization failed")
    }

    private func makeShaper(device: MTLDevice) throws -> FontShaper {
        let config = AppConfig()
        return try XCTUnwrap(FontShaper(config: config, fontSize: 14, scale: 2, device: device))
    }

    private func makePlacement(image: UInt32, cols: UInt32 = 2, rows: UInt32 = 2, z: Int32 = 0) -> thurm_image_placement {
        var p = thurm_image_placement()
        p.image = image
        p.placement = 1
        p.row = 0
        p.col = 0
        p.cols = cols
        p.rows = rows
        p.z = z
        return p
    }

    private func makeParams(shaper: FontShaper, viewportWidth: Int = 200, viewportHeight: Int = 200,
                            padY: Int = 0, scrollY: Float = 0, dim: Float = 0, flash: Float = 0) -> RenderParams {
        RenderParams(
            pane: .local(1),
            shaper: shaper,
            padX: 0,
            padY: padY,
            viewportWidth: viewportWidth,
            viewportHeight: viewportHeight,
            focused: true,
            cursorOn: false,
            cursorThickness: 1,
            dim: dim,
            dimFill: 0.3,
            flash: flash,
            opacity: 1,
            themeBackground: 0x1E1E2E,
            themeForeground: 0xCDD6F4,
            hoverLink: 0,
            hoverSpan: nil,
            scrollY: scrollY
        )
    }

    // MARK: - 1. Kitty image GPU budget & downscaleTarget

    func testBudgetConstantsAndDownscaleTarget() {
        #if os(iOS)
        XCTAssertEqual(TerminalRenderer.imageTextureBudget, 128 * 1024 * 1024)
        XCTAssertEqual(TerminalRenderer.maxImageTextureDim, 4096)
        #else
        XCTAssertEqual(TerminalRenderer.imageTextureBudget, 256 * 1024 * 1024)
        XCTAssertEqual(TerminalRenderer.maxImageTextureDim, 16384)
        #endif
        XCTAssertEqual(TerminalRenderer.maxSingleImageTextureBytes, TerminalRenderer.imageTextureBudget / 2)

        // macOS limits: 16384 max dim, 128 MiB max single image
        let macMaxBytes = 128 * 1024 * 1024
        XCTAssertNil(TerminalRenderer.downscaleTarget(width: 4096, height: 4096, maxDim: 16384, maxBytes: macMaxBytes))
        XCTAssertNil(TerminalRenderer.downscaleTarget(width: 16384, height: 1024, maxDim: 16384, maxBytes: macMaxBytes))
        XCTAssertNil(TerminalRenderer.downscaleTarget(width: 16384, height: 2048, maxDim: 16384, maxBytes: macMaxBytes))

        let macLarge = TerminalRenderer.downscaleTarget(width: 16384, height: 16384, maxDim: 16384, maxBytes: macMaxBytes)
        XCTAssertNotNil(macLarge)
        if let macLarge {
            XCTAssertLessThanOrEqual(macLarge.width, 16384)
            XCTAssertLessThanOrEqual(macLarge.height, 16384)
            XCTAssertLessThanOrEqual(macLarge.width * macLarge.height * 4, macMaxBytes)
            XCTAssertEqual(macLarge.width, 5792)
            XCTAssertEqual(macLarge.height, 5792)
        }

        let macStrip = TerminalRenderer.downscaleTarget(width: 16384, height: 2049, maxDim: 16384, maxBytes: macMaxBytes)
        XCTAssertNotNil(macStrip)
        if let macStrip {
            XCTAssertLessThanOrEqual(macStrip.width, 16384)
            XCTAssertLessThanOrEqual(macStrip.height, 16384)
            XCTAssertLessThanOrEqual(macStrip.width * macStrip.height * 4, macMaxBytes)
        }

        // iOS limits: 4096 max dim, 64 MiB max single image
        let iosMaxBytes = 64 * 1024 * 1024
        XCTAssertNil(TerminalRenderer.downscaleTarget(width: 4096, height: 4096, maxDim: 4096, maxBytes: iosMaxBytes))

        let iosOversizedDim = TerminalRenderer.downscaleTarget(width: 16384, height: 1024, maxDim: 4096, maxBytes: iosMaxBytes)
        XCTAssertEqual(iosOversizedDim?.width, 4096)
        XCTAssertEqual(iosOversizedDim?.height, 256)

        let iosMax = TerminalRenderer.downscaleTarget(width: 16384, height: 16384, maxDim: 4096, maxBytes: iosMaxBytes)
        XCTAssertEqual(iosMax?.width, 4096)
        XCTAssertEqual(iosMax?.height, 4096)

        // Extreme aspect ratio where one dimension clamps up to 1: bytes must still fit maxBytes.
        let extremeWide = TerminalRenderer.downscaleTarget(width: 16384, height: 3, maxDim: 16384, maxBytes: 1024)
        XCTAssertNotNil(extremeWide)
        if let extremeWide {
            XCTAssertGreaterThanOrEqual(extremeWide.width, 1)
            XCTAssertEqual(extremeWide.height, 1)
            XCTAssertLessThanOrEqual(extremeWide.width * extremeWide.height * 4, 1024)
        }
        let extremeTall = TerminalRenderer.downscaleTarget(width: 3, height: 16384, maxDim: 16384, maxBytes: 1024)
        XCTAssertNotNil(extremeTall)
        if let extremeTall {
            XCTAssertEqual(extremeTall.width, 1)
            XCTAssertGreaterThanOrEqual(extremeTall.height, 1)
            XCTAssertLessThanOrEqual(extremeTall.width * extremeTall.height * 4, 1024)
        }
    }

    func testDirectUploadBudgetAndLRUEviction() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let cache = ImageTextureCache(cap: 3072) // 3 × (16×16 RGBA = 1024 bytes)
        let source = MockImageSource()
        var now: CFTimeInterval = 10.0
        let renderer = TerminalRenderer(
            imageCache: cache,
            imageProvider: source.provider,
            maxImageDim: 64,
            maxSingleImageBytes: 2048,
            downsampleBudget: 10_000,
            now: { now }
        )
        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        let params = makeParams(shaper: shaper)

        source.setSolid(1, serial: 1, width: 16, height: 16, rgba: (255, 0, 0, 255))
        source.setSolid(2, serial: 1, width: 16, height: 16, rgba: (0, 255, 0, 255))
        source.setSolid(3, serial: 1, width: 16, height: 16, rgba: (0, 0, 255, 255))
        source.setSolid(4, serial: 1, width: 16, height: 16, rgba: (255, 255, 0, 255))

        // Draw images 1, 2, 3 at t=10, 10.2, 10.4 (within grace=2s).
        for (idx, t) in [(UInt32(1), 10.0), (2, 10.2), (3, 10.4)] {
            now = t
            renderer.snapshot.show(lines: [" "], cols: 10)
            renderer.snapshot.setImages([makePlacement(image: idx)])
            XCTAssertTrue(renderer.draw(layer: layer, params: params))
            XCTAssertNil(renderer.retryAt)
        }
        XCTAssertEqual(cache.residentBytes, 3072)

        // The three preceding draws can occupy every in-flight buffer.
        // Finish them before testing eviction on the fourth upload.
        ctx.waitForGPU()
        // At t=10.6 draw image 4 alone: evicts least-recently-used image 1 (t=10.0).
        now = 10.6
        renderer.snapshot.setImages([makePlacement(image: 4)])
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertNil(renderer.retryAt)
        XCTAssertEqual(cache.residentBytes, 3072)
        let owner = ObjectIdentifier(renderer)
        XCTAssertFalse(cache.hasImage(owner: owner, image: 1))
        XCTAssertTrue(cache.hasImage(owner: owner, image: 2))
        XCTAssertTrue(cache.hasImage(owner: owner, image: 3))
        XCTAssertTrue(cache.hasImage(owner: owner, image: 4))
    }

    func testDirectUploadDenialReturnsRetryLaterAndPreservesEarlierVersion() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let cache = ImageTextureCache(cap: 2048)
        let source = MockImageSource()
        var now: CFTimeInterval = 1.0
        let renderer = TerminalRenderer(
            imageCache: cache,
            imageProvider: source.provider,
            maxImageDim: 64,
            maxSingleImageBytes: 2048,
            downsampleBudget: 10_000,
            now: { now }
        )
        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        let params = makeParams(shaper: shaper)

        // Fill cap with image 1 (1024B) + image 2 (1024B) in the same frame.
        source.setSolid(1, serial: 1, width: 16, height: 16, rgba: (200, 10, 10, 255))
        source.setSolid(2, serial: 1, width: 16, height: 16, rgba: (10, 200, 10, 255))
        renderer.snapshot.show(lines: [" "], cols: 10)
        renderer.snapshot.setImages([makePlacement(image: 1), makePlacement(image: 2)])
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertEqual(cache.residentBytes, 2048)
        XCTAssertNil(renderer.retryAt)

        // Replace image 1 with a 2048B version while image 2 is still shown in the same frame.
        // 1024 (image 2, spared) + 2048 (new image 1) > 2048 -> denied, earlier serial 1 preserved.
        now = 1.5
        source.setSolid(1, serial: 2, width: 16, height: 32, rgba: (10, 10, 250, 255))
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertNotNil(renderer.retryAt)
        XCTAssertFalse(renderer.wantsAnotherFrame)
        XCTAssertEqual(cache.residentBytes, 2048)

        let lookup = renderer.imageEntry(for: 1, pane: .local(1), device: ctx.device, now: now)
        guard case .retryLater(let earlier) = lookup else {
            return XCTFail("expected .retryLater with earlier fallback, got \(lookup)")
        }
        XCTAssertEqual(earlier?.serial, 1)
        XCTAssertEqual(earlier?.texture.width, 16)
        XCTAssertEqual(earlier?.texture.height, 16)

        // Once image 2 leaves the frame at t=2.0, retrying image 1 evicts image 2 and succeeds.
        now = 2.0
        renderer.snapshot.setImages([makePlacement(image: 1)])
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertNil(renderer.retryAt)
        XCTAssertEqual(cache.residentBytes, 2048)
        let owner = ObjectIdentifier(renderer)
        XCTAssertTrue(cache.hasImage(owner: owner, image: 1))
        XCTAssertFalse(cache.hasImage(owner: owner, image: 2))
    }

    func testDirectUploadReplacementWhenBudgetIsFullDoesNotRejectAgainstItself() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let cache = ImageTextureCache(cap: 2048)
        let source = MockImageSource()
        var now: CFTimeInterval = 5.0
        let renderer = TerminalRenderer(
            imageCache: cache,
            imageProvider: source.provider,
            maxImageDim: 64,
            maxSingleImageBytes: 2048,
            downsampleBudget: 10_000,
            now: { now }
        )
        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        let params = makeParams(shaper: shaper)

        source.setSolid(7, serial: 1, width: 16, height: 32, rgba: (255, 0, 0, 255))
        renderer.snapshot.show(lines: [" "], cols: 10)
        renderer.snapshot.setImages([makePlacement(image: 7)])
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertEqual(cache.residentBytes, 2048)

        // Replace full-budget image 7 under same id: must succeed without rejecting against itself.
        now = 5.5
        source.setSolid(7, serial: 2, width: 16, height: 32, rgba: (0, 255, 0, 255))
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertNil(renderer.retryAt)
        XCTAssertEqual(cache.residentBytes, 2048)
        let ready = renderer.imageEntry(for: 7, pane: .local(1), device: ctx.device, now: now)
        guard case .ready(let cached) = ready else {
            return XCTFail("expected .ready after full-budget replacement, got \(ready)")
        }
        XCTAssertEqual(cached.serial, 2)
    }

    func testGracePeriodPruningAndMultiRendererSharedBudget() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let cache = ImageTextureCache(cap: 2048)
        let source = MockImageSource()
        var now: CFTimeInterval = 1.0
        let rendererA = TerminalRenderer(
            imageCache: cache,
            imageProvider: source.provider,
            maxImageDim: 64,
            maxSingleImageBytes: 2048,
            downsampleBudget: 10_000,
            now: { now }
        )
        let rendererB = TerminalRenderer(
            imageCache: cache,
            imageProvider: source.provider,
            maxImageDim: 64,
            maxSingleImageBytes: 2048,
            downsampleBudget: 10_000,
            now: { now }
        )
        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        let params = makeParams(shaper: shaper)

        source.setSolid(1, serial: 1, width: 16, height: 16, rgba: (255, 0, 0, 255))
        source.setSolid(2, serial: 1, width: 16, height: 16, rgba: (0, 255, 0, 255))
        source.setSolid(3, serial: 1, width: 16, height: 16, rgba: (0, 0, 255, 255))

        rendererA.snapshot.show(lines: [" "], cols: 10)
        rendererA.snapshot.setImages([makePlacement(image: 1)])
        XCTAssertTrue(rendererA.draw(layer: layer, params: params))

        now = 1.5
        rendererB.snapshot.show(lines: [" "], cols: 10)
        rendererB.snapshot.setImages([makePlacement(image: 2)])
        XCTAssertTrue(rendererB.draw(layer: layer, params: params))
        XCTAssertEqual(cache.residentBytes, 2048)

        // Renderer A redraws without images at t=3.2: prunes ONLY A's image (3.2 - 1.0 >= 2.0),
        // leaving idle B's image intact even though 3.2 - 1.5 = 1.7 (and later >= 2.0 too).
        now = 4.0
        rendererA.snapshot.setImages([])
        XCTAssertTrue(rendererA.draw(layer: layer, params: params))
        XCTAssertEqual(cache.residentBytes, 1024)
        XCTAssertFalse(cache.hasImage(owner: ObjectIdentifier(rendererA), image: 1))
        XCTAssertTrue(cache.hasImage(owner: ObjectIdentifier(rendererB), image: 2))

        // Add image 1 back on A at t=4.1 (1024 + 1024 = 2048), then C (a third renderer) draws
        // image 3 at t=4.2: shared cap evicts oldest across renderers (B's image 2 from t=1.5).
        now = 4.1
        rendererA.snapshot.setImages([makePlacement(image: 1)])
        XCTAssertTrue(rendererA.draw(layer: layer, params: params))
        XCTAssertEqual(cache.residentBytes, 2048)

        var rendererC: TerminalRenderer? = TerminalRenderer(
            imageCache: cache,
            imageProvider: source.provider,
            maxImageDim: 64,
            maxSingleImageBytes: 2048,
            downsampleBudget: 10_000,
            now: { now }
        )
        now = 4.2
        rendererC?.snapshot.show(lines: [" "], cols: 10)
        rendererC?.snapshot.setImages([makePlacement(image: 3)])
        XCTAssertTrue(rendererC!.draw(layer: layer, params: params))
        XCTAssertEqual(cache.residentBytes, 2048)
        XCTAssertFalse(cache.hasImage(owner: ObjectIdentifier(rendererB), image: 2))
        XCTAssertTrue(cache.hasImage(owner: ObjectIdentifier(rendererA), image: 1))
        XCTAssertTrue(cache.hasImage(owner: ObjectIdentifier(rendererC!), image: 3))

        // Deinit releases C's bytes immediately without touching A's.
        rendererC = nil
        XCTAssertEqual(cache.residentBytes, 1024)

        // resetImages(), purgeImageTextures(), reset() release A's bytes accurately.
        rendererA.resetImages()
        XCTAssertEqual(cache.residentBytes, 0)

        now = 4.3
        XCTAssertTrue(rendererA.draw(layer: layer, params: params))
        XCTAssertEqual(cache.residentBytes, 1024)
        rendererA.purgeImageTextures()
        XCTAssertEqual(cache.residentBytes, 0)

        now = 4.4
        XCTAssertTrue(rendererA.draw(layer: layer, params: params))
        XCTAssertEqual(cache.residentBytes, 1024)
        rendererA.reset()
        XCTAssertEqual(cache.residentBytes, 0)
    }

    func testImageTextureCacheConcurrentAccessMaintainsExactBytes() throws {
        let ctx = try requireMetal()
        let cache = ImageTextureCache(cap: 4096)

        final class OwnerBox: @unchecked Sendable {}
        let owners = (0..<4).map { _ in OwnerBox() }

        DispatchQueue.concurrentPerform(iterations: 64) { i in
            let desc = MTLTextureDescriptor.texture2DDescriptor(
                pixelFormat: .rgba8Unorm, width: 16, height: 16, mipmapped: false
            )
            desc.usage = [.shaderRead]
            let owner = ObjectIdentifier(owners[i % owners.count])
            let image = UInt32((i / 4) % 6 + 1)
            let now = Double(i) * 0.1
            if i % 7 == 0 {
                cache.prune(owner: owner, now: now, grace: 0.5)
            } else if i % 11 == 0 {
                cache.removeAll(owner: owner)
            } else if let admission = cache.admit(owner: owner, bytes: 1024, replacing: i % 2 == 0 ? image : nil, now: now) {
                if let tex = ctx.device.makeTexture(descriptor: desc) {
                    let entry = ImageTextureCache.CachedImage(
                        serial: UInt64(i + 1), texture: tex, origWidth: 16, origHeight: 16, lastUsed: now
                    )
                    cache.commitImage(entry, for: image, admission: admission)
                } else {
                    cache.cancelAdmission(admission)
                }
            }
            XCTAssertLessThanOrEqual(cache.residentBytes, cache.cap)
            XCTAssertGreaterThanOrEqual(cache.residentBytes, 0)
        }

        for o in owners {
            cache.removeAll(owner: ObjectIdentifier(o), retire: true)
        }
        XCTAssertEqual(cache.residentBytes, 0)
        XCTAssertEqual(cache.imageCount, 0)
        XCTAssertEqual(cache.pendingDownscaleCount, 0)
    }

    // MARK: - 2. Torn / mixed downscale scheduling fix

    func testTornMixedDownscaleReturnsStaleSchedulesReplacementAndRecoversCleanly() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let cache = ImageTextureCache(cap: 4096)
        let source = MockImageSource()
        var now: CFTimeInterval = 1.0
        // 32x32 -> 16x16 requires 1024 source pixel reads; budget=400 splits it across 3 draws.
        let renderer = TerminalRenderer(
            imageCache: cache,
            imageProvider: source.provider,
            maxImageDim: 16,
            maxSingleImageBytes: 2048,
            downsampleBudget: 400,
            now: { now }
        )
        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        let params = makeParams(shaper: shaper)

        renderer.snapshot.show(lines: [" "], cols: 10)
        renderer.snapshot.setImages([makePlacement(image: 1)])

        // Frame 1: serial 1 (red) starts downscaling and finishes partial rows.
        source.setSolid(1, serial: 1, width: 32, height: 32, rgba: (255, 0, 0, 255))
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertTrue(renderer.wantsAnotherFrame)
        XCTAssertEqual(cache.pendingDownscaleCount, 1)
        XCTAssertEqual(cache.imageCount, 0)
        XCTAssertEqual(cache.residentBytes, 16 * 16 * 4)

        // Frame 2: image replaced with serial 2 (green) mid-downscale -> marked mixed, still partial.
        now = 1.1
        source.setSolid(1, serial: 2, width: 32, height: 32, rgba: (0, 255, 0, 255))
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertTrue(renderer.wantsAnotherFrame)
        XCTAssertEqual(cache.pendingDownscaleCount, 1)

        // Frame 3: final band finishes while mixed == true -> MUST return .stale and keep
        // wantsAnotherFrame == true so replacement serial 2 schedules immediately!
        now = 1.2
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertTrue(renderer.wantsAnotherFrame, "finishing a mixed downscale must schedule the follow-up frame")
        XCTAssertEqual(cache.pendingDownscaleCount, 0)
        XCTAssertEqual(cache.imageCount, 1)
        XCTAssertEqual(cache.residentBytes, 16 * 16 * 4)

        // Finish the three in-flight frames before testing the replacement bands.
        // A saturated ring defers the next attempt without consuming a band.
        ctx.waitForGPU()
        // Next frames cleanly downscale serial 2 until .ready (wantsAnotherFrame == false).
        var steps = 0
        while renderer.wantsAnotherFrame && steps < 10 {
            now += 0.1
            XCTAssertTrue(renderer.draw(layer: layer, params: params))
            steps += 1
        }
        XCTAssertFalse(renderer.wantsAnotherFrame, "clean replacement downscale should settle without requesting more frames")
        XCTAssertEqual(cache.pendingDownscaleCount, 0)
        XCTAssertEqual(cache.imageCount, 1)
        XCTAssertEqual(cache.residentBytes, 16 * 16 * 4)

        // Verify the settled texture is pure green (serial 2), not torn with red pixels from serial 1.
        let lookup = renderer.imageEntry(for: 1, pane: .local(1), device: ctx.device, now: now)
        guard case .ready(let entry) = lookup else {
            return XCTFail("expected .ready for serial 2, got \(lookup)")
        }
        XCTAssertEqual(entry.serial, 2)
        var bytes = [UInt8](repeating: 0, count: 16 * 16 * 4)
        entry.texture.getBytes(&bytes, bytesPerRow: 16 * 4, from: MTLRegionMake2D(0, 0, 16, 16), mipmapLevel: 0)
        for i in stride(from: 0, to: bytes.count, by: 4) {
            XCTAssertEqual(Array(bytes[i..<(i + 4)]), [0, 255, 0, 255], "pixel \(i / 4) should be pure green")
        }
    }

    func testDirectUploadDropsMootPendingDownscaleBeforeAdmission() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        // Cap = 1024 bytes: exact size of one 16x16 texture (either pending downscale OR direct).
        let cache = ImageTextureCache(cap: 1024)
        let source = MockImageSource()
        var now: CFTimeInterval = 1.0
        let renderer = TerminalRenderer(
            imageCache: cache,
            imageProvider: source.provider,
            maxImageDim: 16,
            maxSingleImageBytes: 1024,
            downsampleBudget: 400,
            now: { now }
        )
        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        let params = makeParams(shaper: shaper)

        renderer.snapshot.show(lines: [" "], cols: 10)
        renderer.snapshot.setImages([makePlacement(image: 1)])

        // Frame 1: start oversized 32x32 downscale -> 16x16 pending downscale holds 1024 bytes.
        source.setSolid(1, serial: 1, width: 32, height: 32, rgba: (255, 0, 0, 255))
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertEqual(cache.pendingDownscaleCount, 1)
        XCTAssertEqual(cache.residentBytes, 1024)

        // Frame 2: image replaced with normal 16x16 (1024 bytes) direct-upload image.
        // Moot pending downscale must be dropped BEFORE admission so 1024 fits under cap=1024!
        now = 1.1
        source.setSolid(1, serial: 2, width: 16, height: 16, rgba: (0, 0, 255, 255))
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertNil(renderer.retryAt)
        XCTAssertFalse(renderer.wantsAnotherFrame)
        XCTAssertEqual(cache.pendingDownscaleCount, 0)
        XCTAssertEqual(cache.imageCount, 1)
        XCTAssertEqual(cache.residentBytes, 1024)
    }

    // MARK: - 3. MTLScissorRect clamping & live-resize Metal draw

    func testScissorRectsClampAllOversizedAndDegenerateCases() {
        let cases: [(vw: Int, vh: Int, dw: Int, dh: Int, padY: Int, scrollY: Float, gridH: Int)] = [
            (200, 200, 200, 200, 10, 0, 180),
            (500, 400, 200, 150, 10, 4, 300),      // viewport > drawable
            (200, 150, 500, 400, 10, 4, 200),      // viewport < drawable
            (200, 200, 100, 80, -20, 4, 120),      // negative padY + oversized viewport
            (200, 200, 100, 80, 120, 4, 100),      // padY >= maxH -> zero-height clip
            (200, 200, 100, 80, 10, 4, -50),       // negative gridHeight -> zero-height clip
            (200, 200, 100, 80, 10, 4, 0),         // zero gridHeight
            (0, 0, 100, 80, 10, 4, 50),            // zero viewport
            (-10, -20, 100, 80, 10, 4, 50),        // negative viewport
            (100, 80, 0, 0, 10, 4, 50),            // zero drawable
            (100, 80, 100, 80, 10, 4, Int.max),    // overflow check
            (100, 80, 100, 80, Int.max, 4, 100),   // overflow check
        ]

        for c in cases {
            let (full, clip) = TerminalRenderer.scissorRects(
                viewportWidth: c.vw,
                viewportHeight: c.vh,
                drawableWidth: c.dw,
                drawableHeight: c.dh,
                padY: c.padY,
                scrollY: c.scrollY,
                gridHeight: c.gridH
            )
            let dw = max(0, c.dw)
            let dh = max(0, c.dh)
            for rect in [full, clip] {
                XCTAssertGreaterThanOrEqual(rect.x, 0, "case \(c)")
                XCTAssertGreaterThanOrEqual(rect.y, 0, "case \(c)")
                XCTAssertLessThanOrEqual(rect.x + rect.width, dw, "case \(c)")
                XCTAssertLessThanOrEqual(rect.y + rect.height, dh, "case \(c)")
            }
        }

        // Verify exact expectations for negative padY and padY >= maxH.
        let negPad = TerminalRenderer.scissorRects(
            viewportWidth: 200, viewportHeight: 200, drawableWidth: 100, drawableHeight: 80,
            padY: -20, scrollY: 4, gridHeight: 70
        )
        XCTAssertEqual(negPad.full.width, 100)
        XCTAssertEqual(negPad.full.height, 80)
        XCTAssertEqual(negPad.clip.x, 0)
        XCTAssertEqual(negPad.clip.y, 0)
        XCTAssertEqual(negPad.clip.width, 100)
        XCTAssertEqual(negPad.clip.height, 50)

        let hugePad = TerminalRenderer.scissorRects(
            viewportWidth: 200, viewportHeight: 200, drawableWidth: 100, drawableHeight: 80,
            padY: 120, scrollY: 4, gridHeight: 100
        )
        XCTAssertEqual(hugePad.clip.y, 80)
        XCTAssertEqual(hugePad.clip.height, 0)
    }

    func testDrawWithOversizedViewportAndScrollYSucceedsInMetal() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        renderer.snapshot.show(lines: ["hello world", "second row", "third row"], cols: 20)

        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        layer.textureWidth = 100
        layer.textureHeight = 80

        // Oversized viewport > drawable texture size with scrollY > 0 and overlay covers.
        let oversized = makeParams(shaper: shaper, viewportWidth: 320, viewportHeight: 240,
                                   padY: 12, scrollY: 6, dim: 0.3, flash: 0.5)
        XCTAssertTrue(renderer.draw(layer: layer, params: oversized))

        // Zero-area clip (padY >= drawableHeight) with non-zero overlay still succeeds cleanly.
        let zeroClip = makeParams(shaper: shaper, viewportWidth: 320, viewportHeight: 240,
                                  padY: 200, scrollY: 6, dim: 0.3, flash: 0)
        XCTAssertTrue(renderer.draw(layer: layer, params: zeroClip))

        // Negative padY with scrollY > 0 succeeds cleanly.
        let negPad = makeParams(shaper: shaper, viewportWidth: 320, viewportHeight: 240,
                                padY: -10, scrollY: 6, dim: 0, flash: 0)
        XCTAssertTrue(renderer.draw(layer: layer, params: negPad))

        ctx.waitForGPU()
        if let last = ctx.lastCommitted {
            XCTAssertNotEqual(last.status, .error)
        }

        // Zero-sized drawable returns false cleanly.
        layer.textureWidth = 0
        layer.textureHeight = 80
        XCTAssertFalse(renderer.draw(layer: layer, params: oversized))
    }

    func testBandScissorRectClampsSafelyAcrossOverflowNegativePaddingAndEmptyBands() {
        let normal = TerminalRenderer.bandScissorRect(
            viewportWidth: 400, viewportHeight: 300,
            drawableWidth: 400, drawableHeight: 300,
            padX: 10, padY: 12,
            cellWidth: 8, cellHeight: 16,
            leftCol: 2, rightCol: 12,
            topRow: 1, bottomRow: 5
        )
        XCTAssertEqual(normal.x, 26)
        XCTAssertEqual(normal.y, 28)
        XCTAssertEqual(normal.width, 80)
        XCTAssertEqual(normal.height, 64)

        let cases: [(vw: Int, vh: Int, dw: Int, dh: Int, padX: Int, padY: Int, cw: Int, ch: Int, l: Int, r: Int, t: Int, b: Int)] = [
            (400, 300, 120, 90, -20, -16, 10, 20, 0, 40, 0, 10),
            (400, 300, 120, 90, 10, 10, 10, 20, 0, Int.max / 2, 0, Int.max / 2),
            (400, 300, 120, 90, Int.max - 1, Int.max - 1, 10, 20, 1, 5, 1, 5),
            (400, 300, 120, 90, 10, 10, 10, 20, 5, 5, 1, 4), // empty col band
            (400, 300, 120, 90, 10, 10, 10, 20, 0, 5, 4, 4), // empty row band
            (400, 300, 120, 90, 10, 10, 0, 20, 0, 5, 0, 4),  // zero cellWidth
            (0, 0, 120, 90, 10, 10, 10, 20, 0, 5, 0, 4),     // zero viewport
        ]
        for c in cases {
            let rect = TerminalRenderer.bandScissorRect(
                viewportWidth: c.vw, viewportHeight: c.vh,
                drawableWidth: c.dw, drawableHeight: c.dh,
                padX: c.padX, padY: c.padY,
                cellWidth: c.cw, cellHeight: c.ch,
                leftCol: c.l, rightCol: c.r,
                topRow: c.t, bottomRow: c.b
            )
            let maxW = max(0, min(c.vw, c.dw))
            let maxH = max(0, min(c.vh, c.dh))
            XCTAssertGreaterThanOrEqual(rect.x, 0, "case \(c)")
            XCTAssertGreaterThanOrEqual(rect.y, 0, "case \(c)")
            XCTAssertLessThanOrEqual(rect.x + rect.width, maxW, "case \(c)")
            XCTAssertLessThanOrEqual(rect.y + rect.height, maxH, "case \(c)")
        }

        let empty = TerminalRenderer.bandScissorRect(
            viewportWidth: 200, viewportHeight: 200,
            drawableWidth: 200, drawableHeight: 200,
            padX: 10, padY: 10,
            cellWidth: 8, cellHeight: 16,
            leftCol: 4, rightCol: 4,
            topRow: 1, bottomRow: 5
        )
        XCTAssertEqual(empty.width, 0)
        XCTAssertEqual(empty.height, 0)
    }

    func testBandScrollDrawShiftsInsideBandAndPreservesPixelsOutsideBand() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let lines = [
            "HEADER ROW 00000",
            "BAND ROW AAAAAAA",
            "BAND ROW BBBBBBB",
            "BAND ROW CCCCCCC",
            "FOOTER ROW 99999",
        ]
        renderer.snapshot.show(lines: lines, cols: 16, fg: 0xFFFFFF, bg: 0x101010)

        let padY = 8
        let ch = shaper.cellHeight
        let texW = 16 * shaper.cellWidth
        let texH = padY * 2 + lines.count * ch

        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        layer.textureWidth = texW
        layer.textureHeight = texH

        func readPixels(_ texture: MTLTexture) -> [UInt8] {
            var bytes = [UInt8](repeating: 0, count: texture.width * texture.height * 4)
            texture.getBytes(&bytes, bytesPerRow: texture.width * 4,
                             from: MTLRegionMake2D(0, 0, texture.width, texture.height), mipmapLevel: 0)
            return bytes
        }

        let baselineParams = makeParams(shaper: shaper, viewportWidth: texW, viewportHeight: texH,
                                        padY: padY)
        XCTAssertTrue(renderer.draw(layer: layer, params: baselineParams))
        ctx.waitForGPU()
        let baselineTex = try XCTUnwrap(layer.lastDrawable?.texture)
        let baselinePixels = readPixels(baselineTex)

        var bandParams = baselineParams
        bandParams.bandScroll = BandScrollParams(
            topRow: 1, bottomRow: 4, leftCol: 0, rightCol: 16,
            offsetY: Float(max(4, ch / 2))
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: bandParams))
        ctx.waitForGPU()
        let shiftedTex = try XCTUnwrap(layer.lastDrawable?.texture)
        let shiftedPixels = readPixels(shiftedTex)

        let rowStride = texW * 4
        let bandStartY = padY + 1 * ch
        let bandEndY = padY + 4 * ch

        // Pixels outside the band (header row 0 and footer row 4) must match byte-for-byte.
        XCTAssertEqual(
            Array(baselinePixels[0..<(bandStartY * rowStride)]),
            Array(shiftedPixels[0..<(bandStartY * rowStride)]),
            "Pixels above bandScroll.topRow must stay identical to unshifted render"
        )
        XCTAssertEqual(
            Array(baselinePixels[(bandEndY * rowStride)..<(texH * rowStride)]),
            Array(shiftedPixels[(bandEndY * rowStride)..<(texH * rowStride)]),
            "Pixels below bandScroll.bottomRow must stay identical to unshifted render"
        )
        // Pixels inside the band must differ because the band rows shifted vertically.
        XCTAssertNotEqual(
            Array(baselinePixels[(bandStartY * rowStride)..<(bandEndY * rowStride)]),
            Array(shiftedPixels[(bandStartY * rowStride)..<(bandEndY * rowStride)]),
            "Pixels inside the band must reflect the vertical bandScroll offset"
        )
    }

    // MARK: - 4. GlyphAtlas & GlyphCache transient failure handling

    func testGlyphCacheDoesNotCacheEmptyOnTransientReserveFailure() throws {
        let ctx = try requireMetal()
        let font = CTFontCreateWithName("Menlo-Regular" as CFString, 24, nil)
        var allowAlloc = true
        var gpuInFlight = true
        let atlas = try XCTUnwrap(GlyphAtlas(
            device: ctx.device,
            pixelFormat: .r8Unorm,
            bytesPerPixel: 1,
            size: 64,
            textureFactory: { dev, fmt, w, h in
                guard allowAlloc else { return nil }
                let desc = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: fmt, width: w, height: h, mipmapped: false)
                desc.usage = [.shaderRead]
                return dev.makeTexture(descriptor: desc)
            },
            gpuInFlightCheck: { gpuInFlight }
        ))
        allowAlloc = false

        let cache = GlyphCache(
            device: ctx.device,
            thicken: nil,
            gray: atlas,
            colorAtlasFactory: { _ in nil }
        )

        var chars: [UniChar] = [0x4D, 0x2E] // "M", "."
        var glyphs: [CGGlyph] = [0, 0]
        XCTAssertTrue(CTFontGetGlyphsForCharacters(font, &chars, &glyphs, 2))
        let bigKey = GlyphKey(font: 0, glyph: glyphs[0], span: 0)
        let smallKey = GlyphKey(font: 0, glyph: glyphs[1], span: 0)

        // Fill shelf space partially with small slots until only a tiny remainder is left.
        var lastOrigin: (x: Int, y: Int)?
        while let o = atlas.reserve(width: 24, height: 28) {
            lastOrigin = o
        }
        XCTAssertNotNil(lastOrigin)

        // Now reserve for bigKey fails because grow & wipe fail while GPU work is in flight.
        XCTAssertNil(cache.lookup(for: bigKey, font: font, isColor: false))
        XCTAssertEqual(atlas.epoch, 0, "failed wipe must not bump epoch")

        // Verify shelf cursors were NOT corrupted when bigKey failed: a tiny glyph still fits if
        // shelf space remained, or once GPU goes idle the bigKey retry succeeds (was NOT cached as .empty!).
        _ = smallKey
        let spaceLeft = atlas.reserve(width: 4, height: 4)
        if spaceLeft == nil {
            // Confirm cursors stay consistent by verifying wipe succeeds once GPU becomes idle.
        }
        gpuInFlight = false
        let retried = cache.lookup(for: bigKey, font: font, isColor: false)
        XCTAssertNotNil(retried, "previously failed glyph must retry and succeed instead of caching .empty")
        XCTAssertFalse(retried?.isEmpty ?? true)
        XCTAssertEqual(atlas.epoch, 1)
    }

    func testGlyphAtlasReservePreservesRemainingShelfSpaceOnWipeFailure() throws {
        let ctx = try requireMetal()
        var allowAlloc = true
        let gpuInFlight = true
        let atlas = try XCTUnwrap(GlyphAtlas(
            device: ctx.device,
            pixelFormat: .r8Unorm,
            bytesPerPixel: 1,
            size: 64,
            textureFactory: { dev, fmt, w, h in
                guard allowAlloc else { return nil }
                let desc = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: fmt, width: w, height: h, mipmapped: false)
                desc.usage = [.shaderRead]
                return dev.makeTexture(descriptor: desc)
            },
            gpuInFlightCheck: { gpuInFlight }
        ))
        allowAlloc = false

        // Row 1 (y=1): reserve 30x30 (cursorX=32, cursorY=1, shelfHeight=30).
        XCTAssertNotNil(atlas.reserve(width: 30, height: 30))
        // Row 2: 35x35 won't fit on row 1 (32 + 35 + 1 = 68 > 64) and wraps to y=32 (32+35+1=68>64),
        // triggering grow (fails) -> wipe (fails because gpuInFlight == true).
        XCTAssertNil(atlas.reserve(width: 35, height: 35))
        XCTAssertEqual(atlas.epoch, 0)

        // Because cursors were NOT mutated before grow/wipe failed, 20x20 STILL fits on row 1 (32+20+1=53<=64)!
        let small = atlas.reserve(width: 20, height: 20)
        XCTAssertEqual(small?.x, 32)
        XCTAssertEqual(small?.y, 1)
    }

    func testGlyphCacheDoesNotCacheEmptyOnTransientColorAtlasFailure() throws {
        let ctx = try requireMetal()
        let gray = try XCTUnwrap(GlyphAtlas(device: ctx.device, pixelFormat: .r8Unorm, bytesPerPixel: 1, size: 64))
        var allowColorAtlas = false
        let cache = GlyphCache(
            device: ctx.device,
            thicken: nil,
            gray: gray,
            colorAtlasFactory: { dev in
                guard allowColorAtlas else { return nil }
                return GlyphAtlas(device: dev, pixelFormat: .bgra8Unorm, bytesPerPixel: 4, size: 64)
            }
        )

        let font = CTFontCreateWithName("Menlo-Regular" as CFString, 16, nil)
        var ch: [UniChar] = [0x41]
        var glyph: [CGGlyph] = [0]
        XCTAssertTrue(CTFontGetGlyphsForCharacters(font, &ch, &glyph, 1))
        let key = GlyphKey(font: 0, glyph: glyph[0], span: 0)

        XCTAssertNil(cache.lookup(for: key, font: font, isColor: true))
        XCTAssertNil(cache.color)

        allowColorAtlas = true
        let second = cache.lookup(for: key, font: font, isColor: true)
        XCTAssertNotNil(second)
        XCTAssertFalse(second?.isEmpty ?? true)
        XCTAssertNotNil(cache.color)
    }

    func testGlyphCacheDoesNotCacheEmptyOnTransientCGContextFailure() throws {
        let ctx = try requireMetal()
        let atlas = try XCTUnwrap(GlyphAtlas(device: ctx.device, pixelFormat: .r8Unorm, bytesPerPixel: 1, size: 128))
        var contextCalls = 0
        var failNextContext = true
        let cache = GlyphCache(
            device: ctx.device,
            thicken: nil,
            gray: atlas,
            colorAtlasFactory: { _ in nil },
            contextFactory: { data, w, h, bpr, space, info in
                contextCalls += 1
                if failNextContext {
                    failNextContext = false
                    return nil
                }
                return CGContext(data: data, width: w, height: h, bitsPerComponent: 8,
                                 bytesPerRow: bpr, space: space, bitmapInfo: info)
            }
        )

        let font = CTFontCreateWithName("Menlo-Regular" as CFString, 16, nil)
        var ch: [UniChar] = [0x41] // "A"
        var glyph: [CGGlyph] = [0]
        XCTAssertTrue(CTFontGetGlyphsForCharacters(font, &ch, &glyph, 1))
        let key = GlyphKey(font: 0, glyph: glyph[0], span: 0)

        XCTAssertNil(cache.lookup(for: key, font: font, isColor: false))
        XCTAssertEqual(contextCalls, 1)

        // Subsequent lookup must retry (not return cached .empty) and succeed.
        let second = cache.lookup(for: key, font: font, isColor: false)
        XCTAssertNotNil(second)
        XCTAssertFalse(second?.isEmpty ?? true)
        XCTAssertEqual(contextCalls, 2)
    }

    func testGlyphCacheGenuineEmptyAndUnfittableGlyphsAreCached() throws {
        let ctx = try requireMetal()
        let atlas = try XCTUnwrap(GlyphAtlas(device: ctx.device, pixelFormat: .r8Unorm, bytesPerPixel: 1, size: 16))
        var contextCalls = 0
        let cache = GlyphCache(
            device: ctx.device,
            thicken: nil,
            gray: atlas,
            colorAtlasFactory: { _ in nil },
            contextFactory: { data, w, h, bpr, space, info in
                contextCalls += 1
                return CGContext(data: data, width: w, height: h, bitsPerComponent: 8,
                                 bytesPerRow: bpr, space: space, bitmapInfo: info)
            }
        )

        let font = CTFontCreateWithName("Menlo-Regular" as CFString, 24, nil)
        var chars: [UniChar] = [0x20, 0x57] // " ", "W" (too wide for 16px atlas)
        var glyphs: [CGGlyph] = [0, 0]
        XCTAssertTrue(CTFontGetGlyphsForCharacters(font, &chars, &glyphs, 2))

        let spaceKey = GlyphKey(font: 0, glyph: glyphs[0], span: 0)
        let firstSpace = cache.lookup(for: spaceKey, font: font, isColor: false)
        XCTAssertNotNil(firstSpace)
        XCTAssertTrue(firstSpace?.isEmpty ?? false)
        // Cached: second lookup still returns .empty without rasterizing.
        let secondSpace = cache.lookup(for: spaceKey, font: font, isColor: false)
        XCTAssertTrue(secondSpace?.isEmpty ?? false)
        XCTAssertEqual(contextCalls, 0)

        let wideKey = GlyphKey(font: 0, glyph: glyphs[1], span: 0)
        let wideEntry = cache.lookup(for: wideKey, font: font, isColor: false)
        XCTAssertNotNil(wideEntry)
        XCTAssertTrue(wideEntry?.isEmpty ?? false)
        XCTAssertEqual(contextCalls, 0)
    }

    func testGlyphAtlasWipeWithRealInFlightGPUWorkDoesNotBlock() throws {
        let ctx = try requireMetal()
        ctx.waitForGPU()
        XCTAssertFalse(ctx.hasInFlightWork)

        var allowAlloc = true
        let atlas = try XCTUnwrap(GlyphAtlas(
            device: ctx.device,
            pixelFormat: .r8Unorm,
            bytesPerPixel: 1,
            size: 64,
            textureFactory: { dev, fmt, w, h in
                guard allowAlloc else { return nil }
                let desc = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: fmt, width: w, height: h, mipmapped: false)
                desc.usage = [.shaderRead]
                return dev.makeTexture(descriptor: desc)
            },
            gpuInFlightCheck: { ctx.hasInFlightWork }
        ))
        allowAlloc = false
        XCTAssertNotNil(atlas.reserve(width: 60, height: 60))

        let sharedEvent = try XCTUnwrap(ctx.device.makeSharedEvent())
        let blockedCB = try XCTUnwrap(ctx.queue.makeCommandBuffer())
        blockedCB.encodeWaitForEvent(sharedEvent, value: 1)
        ctx.commit(blockedCB, countsAsFrame: false)

        let inFlightBeforeWipe = ctx.hasInFlightWork
        let blockedReserve = atlas.reserve(width: 60, height: 60)
        let epochWhileBusy = atlas.epoch

        // Unblock immediately from the CPU via MTLSharedEvent so the queue completes cleanly in <1ms.
        sharedEvent.signaledValue = 1
        ctx.waitForGPU()

        XCTAssertTrue(inFlightBeforeWipe)
        XCTAssertEqual(blockedCB.status, .completed)
        XCTAssertNil(blockedReserve, "wipe must fail fast instead of stalling on waitForGPU while GPU work is in flight")
        XCTAssertEqual(epochWhileBusy, 0)
        XCTAssertFalse(ctx.hasInFlightWork)

        // Now that GPU is idle, wipe reuses the existing texture in place without blocking.
        let idleReserve = atlas.reserve(width: 60, height: 60)
        XCTAssertNotNil(idleReserve)
        XCTAssertEqual(atlas.epoch, 1)
    }

    func testRendererDoesNotScheduleRetryForGenuineEmptySpaceGlyphs() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        renderer.snapshot.show(lines: ["        ", "        "], cols: 8)
        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        let params = makeParams(shaper: shaper)
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertNil(renderer.retryAt)
        XCTAssertFalse(renderer.wantsAnotherFrame)
    }

    // MARK: - 5. Models.swift clamping integer conversions

    func testPaneInfoGitCountsClampExtremeValues() {
        let cases: [(added: Any?, removed: Any?, expectedAdded: UInt32, expectedRemoved: UInt32)] = [
            (-5, -1, 0, 0),
            (Int.min, Int.min, 0, 0),
            (Int(UInt32.max) + 1, Int(UInt32.max) + 100, UInt32.max, UInt32.max),
            (Int.max, Int.max, UInt32.max, UInt32.max),
            (12, 34, 12, 34),
            (nil, nil, 0, 0),
        ]
        for c in cases {
            var gitDict: [String: Any] = ["root": "/repo", "branch": "main"]
            if let a = c.added { gitDict["added"] = a }
            if let r = c.removed { gitDict["removed"] = r }
            let info = PaneInfo(json: ["id": 1, "title": "zsh", "git": gitDict])
            XCTAssertNotNil(info)
            XCTAssertEqual(info?.git?.added, c.expectedAdded)
            XCTAssertEqual(info?.git?.removed, c.expectedRemoved)
        }
    }

    func testGlyphCacheStrokeWidthCalculationClampsAndScalesMonotonically() {
        XCTAssertEqual(GlyphCache.strokeWidthFraction(forThicken: -1), 0.008, accuracy: 1e-6)
        XCTAssertEqual(GlyphCache.strokeWidthFraction(forThicken: 0), 0.008, accuracy: 1e-6)
        XCTAssertEqual(GlyphCache.strokeWidthFraction(forThicken: 0.5), 0.018, accuracy: 1e-6)
        XCTAssertEqual(GlyphCache.strokeWidthFraction(forThicken: 1), 0.028, accuracy: 1e-6)
        XCTAssertEqual(GlyphCache.strokeWidthFraction(forThicken: 5), 0.028, accuracy: 1e-6)
        XCTAssertEqual(GlyphCache.strokeWidthFraction(forThicken: .nan), 0.008, accuracy: 1e-6)
        XCTAssertEqual(GlyphCache.strokeWidthFraction(forThicken: .infinity), 0.028, accuracy: 1e-6)
        XCTAssertEqual(GlyphCache.strokeWidthFraction(forThicken: -.infinity), 0.008, accuracy: 1e-6)

        let font24 = CTFontCreateWithName("Menlo-Regular" as CFString, 24, nil)
        let font36 = CTFontCreateWithName("Menlo-Regular" as CFString, 36, nil)
        XCTAssertEqual(GlyphCache.strokeWidthPixels(for: font36, thicken: nil), 0)
        XCTAssertEqual(GlyphCache.strokeWidthPixels(for: font36, thicken: .nan), 0)
        XCTAssertEqual(GlyphCache.strokeWidthPixels(for: font36, thicken: 0.5), 36 * 0.018, accuracy: 1e-6)
        XCTAssertGreaterThan(
            GlyphCache.strokeWidthPixels(for: font36, thicken: 0.5),
            GlyphCache.strokeWidthPixels(for: font24, thicken: 0.5)
        )
    }

    // MARK: - 6. Predictive local echo overlay

    private func readTexturePixels(_ texture: MTLTexture) -> [UInt8] {
        var bytes = [UInt8](repeating: 0, count: texture.width * texture.height * 4)
        texture.getBytes(
            &bytes,
            bytesPerRow: texture.width * 4,
            from: MTLRegionMake2D(0, 0, texture.width, texture.height),
            mipmapLevel: 0
        )
        return bytes
    }

    private func applyEchoTestFrame(
        to renderer: TerminalRenderer,
        lines: [String],
        cols: Int,
        cursorRow: Int = 0,
        cursorCol: Int = 0,
        modes: UInt32 = TermMode.showCursor,
        displayOffset: UInt32 = 0,
        fg: UInt32 = 0xFFFFFF,
        bg: UInt32 = 0x101010,
        cursorColor: UInt32 = 0x00D040
    ) {
        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(lines.count)
        info.cursor_row = UInt16(cursorRow)
        info.cursor_col = UInt16(cursorCol)
        info.cursor_shape = CursorShapeCode.block
        info.cursor_color = cursorColor
        info.cursor_text_color = bg
        info.modes = modes
        info.display_offset = displayOffset
        info.foreground = fg
        info.background = bg
        info.dirty_rows = UInt64.max

        let cells: [thurm_cell] = lines.flatMap { line in
            let scalars = Array(line.unicodeScalars.prefix(cols))
            return (0..<cols).map { c in
                var cell = thurm_cell()
                cell.ch = c < scalars.count ? scalars[c].value : 0x20
                cell.fg = fg
                cell.bg = bg
                cell.ul = kNoColor
                cell.flags = CellFlag.defaultBackground
                return cell
            }
        }
        renderer.snapshot.applyTestFrame(info: info, cells: cells)
    }

    private func cellPixels(
        _ pixels: [UInt8],
        texWidth: Int,
        col: Int,
        row: Int,
        cw: Int,
        ch: Int,
        yRange: Range<Int>? = nil
    ) -> [(b: UInt8, g: UInt8, r: UInt8, a: UInt8)] {
        let ys = yRange ?? (0..<ch)
        var out: [(UInt8, UInt8, UInt8, UInt8)] = []
        out.reserveCapacity(cw * ys.count)
        let x0 = col * cw
        let y0 = row * ch
        for dy in ys {
            let py = y0 + dy
            for dx in 0..<cw {
                let idx = (py * texWidth + (x0 + dx)) * 4
                out.append((pixels[idx], pixels[idx + 1], pixels[idx + 2], pixels[idx + 3]))
            }
        }
        return out
    }

    func testLocalEchoRendersGlyphUnderlineAndShiftsBlockCursor() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let cols = 8
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let texW = cols * cw
        let texH = ch

        applyEchoTestFrame(to: renderer, lines: [">       "], cols: cols, cursorRow: 0, cursorCol: 2)

        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        layer.textureWidth = texW
        layer.textureHeight = texH

        var params = makeParams(shaper: shaper, viewportWidth: texW, viewportHeight: texH)
        params.cursorOn = true
        params.focused = true

        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        ctx.waitForGPU()
        let basePixels = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))

        // Baseline: col 2 has the green block cursor fill; col 3 is pure dark background.
        let baseCol2 = cellPixels(basePixels, texWidth: texW, col: 2, row: 0, cw: cw, ch: ch)
        XCTAssertTrue(baseCol2.contains { $0.g > 180 && $0.r < 40 }, "baseline cursor should fill col 2")
        let baseCol3 = cellPixels(basePixels, texWidth: texW, col: 3, row: 0, cw: cw, ch: ch)
        XCTAssertTrue(baseCol3.allSatisfy { $0.r == 0x10 && $0.g == 0x10 && $0.b == 0x10 },
                      "baseline col 3 should be untouched background")

        // Apply predicted 'M' with underline at col 2 and shift cursor to col 3.
        params.localEcho = LocalEchoOverlay(
            row: 0,
            cells: [LocalEchoCell(col: 2, scalar: UInt32(UnicodeScalar("M").value), underlined: true)],
            cursorCol: 3
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        ctx.waitForGPU()
        let echoPixels = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))

        let echoCol2Glyph = cellPixels(
            echoPixels, texWidth: texW, col: 2, row: 0, cw: cw, ch: ch, yRange: 0..<shaper.baseline
        )
        XCTAssertTrue(
            echoCol2Glyph.contains { $0.r > 120 && $0.g > 120 && $0.b > 120 },
            "predicted 'M' should render bright foreground glyph pixels at col 2"
        )
        let echoCol2Full = cellPixels(echoPixels, texWidth: texW, col: 2, row: 0, cw: cw, ch: ch)
        XCTAssertFalse(
            echoCol2Full.contains { $0.g > 180 && $0.r < 40 },
            "old cursor col 2 must no longer have block cursor fill"
        )

        let ulThickness = max(1, shaper.lineThickness)
        let ulY = min(shaper.baseline + shaper.underlineOffset, ch - ulThickness)
        let echoCol2Underline = cellPixels(
            echoPixels, texWidth: texW, col: 2, row: 0, cw: cw, ch: ch, yRange: ulY..<(ulY + ulThickness)
        )
        XCTAssertTrue(
            echoCol2Underline.allSatisfy { $0.r > 60 && $0.r < 180 && $0.g > 60 && $0.g < 180 && $0.b > 60 && $0.b < 180 },
            "underlined predicted cell should render a subtle semi-transparent underline below baseline"
        )

        let echoCol3 = cellPixels(echoPixels, texWidth: texW, col: 3, row: 0, cw: cw, ch: ch)
        XCTAssertTrue(
            echoCol3.contains { $0.g > 180 && $0.r < 40 },
            "block cursor should shift to speculative cursorCol 3"
        )
        XCTAssertEqual(renderer.snapshot.cell(col: 2, row: 0)?.ch, 0x20,
                       "localEcho must not mutate committed snapshot cells")
    }

    func testLocalEchoSpeculativeEraseClearsVisibleGlyphPixels() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let cols = 8
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let texW = cols * cw
        let texH = ch

        applyEchoTestFrame(to: renderer, lines: ["> ABC   "], cols: cols, cursorRow: 0, cursorCol: 5)

        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        layer.textureWidth = texW
        layer.textureHeight = texH

        var params = makeParams(shaper: shaper, viewportWidth: texW, viewportHeight: texH)
        params.cursorOn = true
        params.focused = true

        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        ctx.waitForGPU()
        let basePixels = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))
        let baseCol3 = cellPixels(basePixels, texWidth: texW, col: 3, row: 0, cw: cw, ch: ch)
        XCTAssertTrue(baseCol3.contains { $0.r > 120 && $0.g > 120 && $0.b > 120 },
                      "baseline col 3 ('B') should have visible glyph pixels")

        // Speculative erase (scalar: 0) at col 3 should blank the cell without drawing an underline.
        params.localEcho = LocalEchoOverlay(
            row: 0,
            cells: [LocalEchoCell(col: 3, scalar: 0, underlined: true)],
            cursorCol: 5
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        ctx.waitForGPU()
        let erasedPixels = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))

        let erasedCol3 = cellPixels(erasedPixels, texWidth: texW, col: 3, row: 0, cw: cw, ch: ch)
        XCTAssertTrue(
            erasedCol3.allSatisfy { $0.r == 0x10 && $0.g == 0x10 && $0.b == 0x10 },
            "speculative erase (scalar: 0) must clear all visible glyph and underline pixels at col 3"
        )
        let intactCol4 = cellPixels(erasedPixels, texWidth: texW, col: 4, row: 0, cw: cw, ch: ch)
        XCTAssertTrue(intactCol4.contains { $0.r > 120 && $0.g > 120 && $0.b > 120 },
                      "neighboring col 4 ('C') must remain intact")
    }

    func testClearingLocalEchoInvalidatesCacheAndRestoresOriginalPixels() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let cols = 8
        let rows = 2
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let texW = cols * cw
        let texH = rows * ch

        applyEchoTestFrame(to: renderer, lines: ["> hi    ", "row two "], cols: cols, cursorRow: 0, cursorCol: 4)

        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        layer.textureWidth = texW
        layer.textureHeight = texH

        var params = makeParams(shaper: shaper, viewportWidth: texW, viewportHeight: texH)
        params.cursorOn = true
        params.focused = true

        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        ctx.waitForGPU()
        let baselinePixels = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))

        // Keep cursorCol fixed at the committed cursor column so invalidation is driven solely by appliedLocalEcho.
        params.localEcho = LocalEchoOverlay(
            row: 0,
            cells: [
                LocalEchoCell(col: 5, scalar: UInt32(UnicodeScalar("X").value), underlined: true),
            ],
            cursorCol: 4
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        ctx.waitForGPU()
        XCTAssertEqual(renderer.lastRebuiltRowCount, 1)
        let echoPixels = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertNotEqual(echoPixels, baselinePixels)

        // Identical overlay on the next frame reuses the cached row without rebuilding.
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertEqual(renderer.lastRebuiltRowCount, 0)

        // Editing the overlay rebuilds only row 0 (leaving row 1 cached).
        params.localEcho = LocalEchoOverlay(
            row: 0,
            cells: [
                LocalEchoCell(col: 5, scalar: UInt32(UnicodeScalar("Y").value), underlined: true),
            ],
            cursorCol: 4
        )
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        XCTAssertEqual(renderer.lastRebuiltRowCount, 1)

        // Clearing localEcho back to nil invalidates only row 0 and restores exact baseline pixels.
        params.localEcho = nil
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        ctx.waitForGPU()
        XCTAssertEqual(renderer.lastRebuiltRowCount, 1)
        let restoredPixels = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))
        XCTAssertEqual(restoredPixels, baselinePixels,
                       "clearing localEcho must restore exact baseline pixels with no leftover text or underline")
    }

    func testLocalEchoIgnoredInAltScreenScrollbackAndSmoothScroll() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let cols = 8
        let rows = 2
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let texW = cols * cw
        let texH = rows * ch

        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        layer.textureWidth = texW
        layer.textureHeight = texH

        let overlay = LocalEchoOverlay(
            row: 0,
            cells: [LocalEchoCell(col: 2, scalar: UInt32(UnicodeScalar("Z").value), underlined: true)],
            cursorCol: 3
        )

        func renderPair(
            modes: UInt32,
            displayOffset: UInt32,
            scrollY: Float,
            bandScroll: BandScrollParams? = nil
        ) throws -> (base: [UInt8], withEcho: [UInt8]) {
            applyEchoTestFrame(
                to: renderer,
                lines: [">       ", "second  "],
                cols: cols,
                cursorRow: 0,
                cursorCol: 2,
                modes: modes,
                displayOffset: displayOffset
            )
            var params = makeParams(shaper: shaper, viewportWidth: texW, viewportHeight: texH, scrollY: scrollY)
            params.cursorOn = true
            params.focused = true
            params.bandScroll = bandScroll

            XCTAssertTrue(renderer.draw(layer: layer, params: params))
            ctx.waitForGPU()
            let base = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))

            params.localEcho = overlay
            XCTAssertTrue(renderer.draw(layer: layer, params: params))
            ctx.waitForGPU()
            let withEcho = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))
            return (base, withEcho)
        }

        // Control: primary screen at displayOffset == 0 and scrollY == 0 applies localEcho.
        let active = try renderPair(modes: TermMode.showCursor, displayOffset: 0, scrollY: 0)
        XCTAssertNotEqual(active.withEcho, active.base)

        // Alt-screen ignores localEcho.
        let alt = try renderPair(modes: TermMode.showCursor | TermMode.altScreen, displayOffset: 0, scrollY: 0)
        XCTAssertEqual(alt.withEcho, alt.base, "localEcho must be ignored when TermMode.altScreen is set")

        // Scrolled-back history (display_offset > 0) ignores localEcho.
        let scrollback = try renderPair(modes: TermMode.showCursor, displayOffset: 3, scrollY: 0)
        XCTAssertEqual(scrollback.withEcho, scrollback.base, "localEcho must be ignored when display_offset > 0")

        // Non-zero smooth scroll (both integer and fractional scrollY) ignores localEcho.
        let intScroll = try renderPair(modes: TermMode.showCursor, displayOffset: 0, scrollY: 4)
        XCTAssertEqual(intScroll.withEcho, intScroll.base, "localEcho must be ignored when integer scrollY != 0")

        let fracScroll = try renderPair(modes: TermMode.showCursor, displayOffset: 0, scrollY: 3.5)
        XCTAssertEqual(fracScroll.withEcho, fracScroll.base, "localEcho must be ignored when fractional scrollY != 0")

        // Active band scroll on the primary screen (scrollY == 0, nonzero band offset) ignores localEcho.
        let band = BandScrollParams(
            topRow: 0,
            bottomRow: rows,
            leftCol: 0,
            rightCol: cols,
            offsetY: 6,
            edgeRows: []
        )
        let banded = try renderPair(modes: TermMode.showCursor, displayOffset: 0, scrollY: 0, bandScroll: band)
        XCTAssertEqual(banded.withEcho, banded.base, "localEcho must be ignored during active band scrolling")
    }

    func testLocalEchoRemainsVisibleBelowCommittedCursorInBottomAnchorMode() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let cols = 8
        let rows = 4
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let texW = cols * cw
        let texH = rows * ch

        // Only row 0 has committed content and cursor; rows 1..3 are blank.
        applyEchoTestFrame(
            to: renderer,
            lines: [">       ", "        ", "        ", "        "],
            cols: cols,
            cursorRow: 0,
            cursorCol: 2
        )

        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        layer.textureWidth = texW
        layer.textureHeight = texH

        var params = makeParams(shaper: shaper, viewportWidth: texW, viewportHeight: texH)
        params.cursorOn = true
        params.focused = true
        params.terminalAnchorBottom = true
        params.localEcho = LocalEchoOverlay(
            row: 1,
            cells: [LocalEchoCell(col: 0, scalar: UInt32(UnicodeScalar("M").value), underlined: true)],
            cursorCol: 1
        )

        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        ctx.waitForGPU()
        let pixels = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))

        // With bottom anchoring reserving rows 0...1, row 1 maps to the bottom viewport slot (rows - 1 = 3).
        let predictedSlot = cellPixels(
            pixels, texWidth: texW, col: 0, row: rows - 1, cw: cw, ch: ch, yRange: 0..<shaper.baseline
        )
        XCTAssertTrue(
            predictedSlot.contains { $0.r > 120 && $0.g > 120 && $0.b > 120 },
            "bottom-anchored prediction one row below committed cursor must remain visible inside the drawable"
        )
        let cursorSlot = cellPixels(pixels, texWidth: texW, col: 1, row: rows - 1, cw: cw, ch: ch)
        XCTAssertTrue(
            cursorSlot.contains { $0.g > 180 && $0.r < 40 },
            "bottom-anchored speculative cursor one row below committed cursor must remain visible"
        )
    }

    func testLocalEchoCursorOnlyMoveOntoWidePairUsesDoubleWidthAndNormalizesSpacer() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let cols = 8
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let texW = cols * cw
        let texH = ch

        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = 1
        info.cursor_row = 0
        info.cursor_col = 0
        info.cursor_shape = CursorShapeCode.block
        info.cursor_color = 0x00D040
        info.cursor_text_color = 0x101010
        info.modes = TermMode.showCursor
        info.foreground = 0xFFFFFF
        info.background = 0x101010
        info.dirty_rows = UInt64.max

        var cells = (0..<cols).map { _ -> thurm_cell in
            var c = thurm_cell()
            c.ch = 0x20
            c.fg = 0xFFFFFF
            c.bg = 0x101010
            c.ul = kNoColor
            c.flags = CellFlag.defaultBackground
            return c
        }
        // Intact wide pair occupying cols 2 and 3.
        cells[2].ch = 0x4E2D // 中
        cells[2].flags = CellFlag.defaultBackground | CellFlag.wide
        cells[3].ch = 0
        cells[3].flags = CellFlag.defaultBackground | CellFlag.wideSpacer
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        layer.textureWidth = texW
        layer.textureHeight = texH

        var params = makeParams(shaper: shaper, viewportWidth: texW, viewportHeight: texH)
        params.cursorOn = true
        params.focused = true

        // Cursor-only prediction targeting the spacer (col 3) should normalize to lead col 2 and fill cols 2..3.
        params.localEcho = LocalEchoOverlay(row: 0, cells: [], cursorCol: 3)
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        ctx.waitForGPU()
        let spacerTargetPixels = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))

        let col2 = cellPixels(spacerTargetPixels, texWidth: texW, col: 2, row: 0, cw: cw, ch: ch)
        let col3 = cellPixels(spacerTargetPixels, texWidth: texW, col: 3, row: 0, cw: cw, ch: ch)
        let col4 = cellPixels(spacerTargetPixels, texWidth: texW, col: 4, row: 0, cw: cw, ch: ch)
        XCTAssertTrue(col2.contains { $0.g > 180 && $0.r < 40 }, "lead col 2 must carry the wide block cursor")
        XCTAssertTrue(col3.contains { $0.g > 180 && $0.r < 40 }, "spacer col 3 must carry the second half of the wide block cursor")
        XCTAssertFalse(col4.contains { $0.g > 180 && $0.r < 40 }, "col 4 must not carry cursor fill")
    }

    func testLocalEchoPreservesSelectionStylingOnOverwrittenSingleSelectedCell() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let cols = 8
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let texW = cols * cw
        let texH = ch

        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = 1
        info.cursor_row = 0
        info.cursor_col = 0
        info.cursor_shape = CursorShapeCode.block
        info.cursor_color = 0x00D040
        info.cursor_text_color = 0x101010
        // Set selection_bg == foreground (as in gruvbox-dark) so a foreground-colored underline would vanish.
        info.selection_bg = 0xEBDBB2
        info.selection_fg = 0x202020
        info.modes = TermMode.showCursor
        info.foreground = 0xEBDBB2
        info.background = 0x101010
        info.dirty_rows = UInt64.max

        var cells = (0..<cols).map { _ -> thurm_cell in
            var c = thurm_cell()
            c.ch = 0x20
            c.fg = 0xEBDBB2
            c.bg = 0x101010
            c.ul = kNoColor
            c.flags = CellFlag.defaultBackground
            return c
        }
        // Single selected cell at col 3.
        cells[3].ch = UInt32(UnicodeScalar("A").value)
        cells[3].flags = CellFlag.defaultBackground | CellFlag.selected
        renderer.snapshot.applyTestFrame(info: info, cells: cells)

        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        layer.textureWidth = texW
        layer.textureHeight = texH

        var params = makeParams(shaper: shaper, viewportWidth: texW, viewportHeight: texH)
        params.cursorOn = true
        params.focused = true
        params.localEcho = LocalEchoOverlay(
            row: 0,
            cells: [LocalEchoCell(col: 3, scalar: UInt32(UnicodeScalar("M").value), underlined: true)],
            cursorCol: 4
        )

        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        ctx.waitForGPU()
        let pixels = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))
        let selCell = cellPixels(pixels, texWidth: texW, col: 3, row: 0, cw: cw, ch: ch)

        XCTAssertTrue(
            selCell.contains { $0.r > 210 && $0.g > 195 && $0.b > 155 },
            "selection background highlight must remain rendered when localEcho overwrites the only selected cell"
        )
        XCTAssertTrue(
            selCell.contains { $0.r < 70 && $0.g < 70 && $0.b < 70 },
            "predicted glyph over a selected cell must use selection_fg"
        )
        let ulThickness = max(1, shaper.lineThickness)
        let ulY = min(shaper.baseline + shaper.underlineOffset, ch - ulThickness)
        let ulPixels = cellPixels(
            pixels, texWidth: texW, col: 3, row: 0, cw: cw, ch: ch, yRange: ulY..<(ulY + ulThickness)
        )
        // Blending dark selection_fg (0x20) at alpha 0.42 over 0xEBDBB2 visibly darkens the underline band (~150).
        XCTAssertTrue(
            ulPixels.allSatisfy { $0.r < 195 && $0.g < 185 && $0.b < 155 },
            "prediction underline on a selected cell with selection_bg == foreground must use selection_fg so it stays visible"
        )
    }

    func testLocalEchoUnderlineRemainsVisibleUnderMatchingForegroundBlockCursor() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let renderer = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let cols = 8
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let texW = cols * cw
        let texH = ch

        // Equal foreground and cursor color (like tokyo-night) with dark cursor_text_color.
        applyEchoTestFrame(
            to: renderer,
            lines: [">       "],
            cols: cols,
            cursorRow: 0,
            cursorCol: 2,
            fg: 0xE0E0E0,
            bg: 0x101010,
            cursorColor: 0xE0E0E0
        )

        let layer = HardeningMetalLayer()
        layer.device = ctx.device
        layer.textureWidth = texW
        layer.textureHeight = texH

        var params = makeParams(shaper: shaper, viewportWidth: texW, viewportHeight: texH)
        params.cursorOn = true
        params.focused = true
        params.localEcho = LocalEchoOverlay(
            row: 0,
            cells: [LocalEchoCell(col: 2, scalar: UInt32(UnicodeScalar("a").value), underlined: true)],
            cursorCol: 2
        )

        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        ctx.waitForGPU()
        let pixels = readTexturePixels(try XCTUnwrap(layer.lastDrawable?.texture))

        let ulThickness = max(1, shaper.lineThickness)
        let ulY = min(shaper.baseline + shaper.underlineOffset, ch - ulThickness)
        let ulPixels = cellPixels(
            pixels, texWidth: texW, col: 2, row: 0, cw: cw, ch: ch, yRange: ulY..<(ulY + ulThickness)
        )
        // Blending dark cursor_text_color (0x10) at alpha 0.42 over light cursor fill (0xE0) darkens it noticeably (~137).
        XCTAssertTrue(
            ulPixels.allSatisfy { $0.r < 190 && $0.g < 190 && $0.b < 190 },
            "prediction underline under a block cursor with cursorColor == foreground must blend cursor_text_color so it stays visible"
        )
    }

    func testSmoothResizePreviousFrameDoesNotCapturePriorLocalEcho() throws {
        let ctx = try requireMetal()
        let shaper = try makeShaper(device: ctx.device)
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight

        let rendererWithEcho = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))
        let rendererControl = TerminalRenderer(imageCache: ImageTextureCache(cap: 4096))

        let oldCols = 8
        let newCols = 10
        let rows = 2
        let oldW = oldCols * cw
        let newW = newCols * cw
        let texH = rows * ch

        applyEchoTestFrame(to: rendererWithEcho, lines: ["> hi    ", "second  "], cols: oldCols, cursorRow: 0, cursorCol: 4)
        applyEchoTestFrame(to: rendererControl, lines: ["> hi    ", "second  "], cols: oldCols, cursorRow: 0, cursorCol: 4)

        let layerEcho = HardeningMetalLayer()
        layerEcho.device = ctx.device
        layerEcho.textureWidth = oldW
        layerEcho.textureHeight = texH

        let layerCtrl = HardeningMetalLayer()
        layerCtrl.device = ctx.device
        layerCtrl.textureWidth = oldW
        layerCtrl.textureHeight = texH

        var echoParams = makeParams(shaper: shaper, viewportWidth: oldW, viewportHeight: texH)
        echoParams.cursorOn = true
        echoParams.focused = true
        echoParams.localEcho = LocalEchoOverlay(
            row: 0,
            cells: [
                LocalEchoCell(col: 4, scalar: UInt32(UnicodeScalar("X").value), underlined: true),
                LocalEchoCell(col: 5, scalar: UInt32(UnicodeScalar("Y").value), underlined: true),
            ],
            cursorCol: 6
        )

        var ctrlParams = makeParams(shaper: shaper, viewportWidth: oldW, viewportHeight: texH)
        ctrlParams.cursorOn = true
        ctrlParams.focused = true

        XCTAssertTrue(rendererWithEcho.draw(layer: layerEcho, params: echoParams))
        XCTAssertTrue(rendererControl.draw(layer: layerCtrl, params: ctrlParams))
        ctx.waitForGPU()

        // Resize both snapshots with localEcho cleared and render smooth resize at progress 0.
        applyEchoTestFrame(to: rendererWithEcho, lines: ["> hi      ", "second    "], cols: newCols, cursorRow: 0, cursorCol: 4)
        applyEchoTestFrame(to: rendererControl, lines: ["> hi      ", "second    "], cols: newCols, cursorRow: 0, cursorCol: 4)

        layerEcho.textureWidth = newW
        layerCtrl.textureWidth = newW

        var resizeParams = makeParams(shaper: shaper, viewportWidth: newW, viewportHeight: texH)
        resizeParams.cursorOn = true
        resizeParams.focused = true
        resizeParams.localEcho = nil
        resizeParams.smoothResizeProgress = 0.0

        XCTAssertTrue(rendererWithEcho.draw(layer: layerEcho, params: resizeParams))
        XCTAssertTrue(rendererControl.draw(layer: layerCtrl, params: resizeParams))
        ctx.waitForGPU()

        XCTAssertTrue(rendererWithEcho.isResizeTransitionActive, "expected resize transition texture path to be active")
        XCTAssertTrue(rendererControl.isResizeTransitionActive, "expected control resize transition texture path to be active")

        let echoResizePixels = readTexturePixels(try XCTUnwrap(layerEcho.lastDrawable?.texture))
        let ctrlResizePixels = readTexturePixels(try XCTUnwrap(layerCtrl.lastDrawable?.texture))
        XCTAssertEqual(
            echoResizePixels,
            ctrlResizePixels,
            "smooth-resize previous-frame texture must not retain transient localEcho from the pre-resize draw"
        )
    }
}
