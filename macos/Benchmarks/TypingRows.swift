import AppKit
import CoreText
import CThurm
import CryptoKit
import Metal
import QuartzCore
import XCTest
@testable import Thurm

private struct BenchmarkFont: FontSettings {
    let fontFamily = "JetBrains Mono"
    let fontFallback: [String] = []
    let fontFamilyBold: String? = nil
    let fontFamilyItalic: String? = nil
    let fontFamilyBoldItalic: String? = nil
    let lineHeight: CGFloat = 1
    let letterSpacing: CGFloat = 0
    let fontThicken = false
    let thickenStrength: CGFloat = 0.5
    let nerdFontSymbols = false
    let fontFeatures: [String] = []
}

// Transactional presentation keeps the offscreen drawable out of Metal's
// presentation queue. Wait for each command to finish before reusing its image.
private final class OffscreenDrawable: NSObject, CAMetalDrawable {
    let texture: MTLTexture
    unowned let layer: CAMetalLayer
    let drawableID = 0
    let presentedTime: CFTimeInterval = 0

    init(_ texture: MTLTexture, layer: CAMetalLayer) {
        self.texture = texture
        self.layer = layer
    }

    func present() {}
    func present(at presentationTime: CFTimeInterval) {}
    func present(afterMinimumDuration duration: CFTimeInterval) {}
    func addPresentedHandler(_ block: @escaping MTLDrawablePresentedHandler) {}
}

private final class OffscreenLayer: CAMetalLayer {
    var target: MTLTexture?

    override func nextDrawable() -> (any CAMetalDrawable)? {
        target.map { OffscreenDrawable($0, layer: self) }
    }
}

@MainActor
final class TypingRows: XCTestCase {
    private func digest(_ texture: MTLTexture) -> String {
        let stride = texture.width * 4
        var bytes = Data(count: stride * texture.height)
        bytes.withUnsafeMutableBytes {
            texture.getBytes($0.baseAddress!, bytesPerRow: stride,
                             from: MTLRegionMake2D(0, 0, texture.width, texture.height), mipmapLevel: 0)
        }
        return SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
    }

    func testTyping() throws {
        let env = ProcessInfo.processInfo.environment
        guard let order = env["THURM_ROW_ORDER"] else { throw XCTSkip("Run with compare.py") }
        let count = try XCTUnwrap(Int(env["THURM_ROW_COUNT"] ?? ""))
        let device = try XCTUnwrap(MetalContext.shared?.device)
        let fonts = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent().appendingPathComponent("Resources/fonts")
        for style in ["Regular", "Bold", "Italic", "BoldItalic"] {
            let url = fonts.appendingPathComponent("JetBrainsMono-\(style).ttf")
            CTFontManagerRegisterFontsForURL(url as CFURL, .process, nil)
        }
        for key in order {
            try measureRows(key, count: count, device: device)
        }
    }

    private func measureRows(_ key: Character, count: Int, device: MTLDevice) throws {
        let cols = key == "0" ? 120 : 160
        let rows = key == "0" ? 36 : 52
        var info = thurm_grid_info()
        info.cols = UInt16(cols)
        info.rows = UInt16(rows)
        info.modes = TermMode.showCursor
        info.cursor_row = UInt16(rows - 1)
        info.cursor_color = 0xF5E0DC
        info.cursor_text_color = 0x1E1E2E
        info.foreground = 0xCDD6F4
        info.background = 0x1E1E2E
        var blank = thurm_cell()
        blank.ch = 32
        blank.fg = info.foreground
        blank.bg = info.background
        blank.ul = kNoColor
        blank.flags = CellFlag.defaultBackground
        var cells = Array(repeating: blank, count: cols * rows)
        let line = (rows - 1) * cols
        for i in 0..<line where i % 9 != 0 {
            cells[i].ch = UInt32(97 + i % 26)
        }
        let prompt = key == "0" ? "" : (key == "1" ? "dev main$ " : "dev main❯ ")
        for (i, code) in prompt.unicodeScalars.enumerated() {
            cells[line + i].ch = code.value
            if i < 8 {
                cells[line + i].flags |= i < 4 ? CellFlag.bold : CellFlag.italic
                cells[line + i].fg = i < 4 ? 0xA6E3A1 : 0x89B4FA
            } else if i == 8 && key == "2" {
                cells[line + i].flags |= CellFlag.bold | CellFlag.italic
            }
        }

        let origin = prompt.count
        var samples: [(Double, Double)] = []
        samples.reserveCapacity(count)
        var first = ""
        var setupMS = 0.0
        let opening = CACurrentMediaTime()
        let font = try XCTUnwrap(FontShaper(config: BenchmarkFont(), fontSize: 14, scale: 2, device: device))
        let w = cols * font.cellWidth + 8
        let h = rows * font.cellHeight + 8
        let layer = OffscreenLayer()
        layer.device = device
        layer.presentsWithTransaction = true
        layer.drawableSize = CGSize(width: w, height: h)
        let desc = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .bgra8Unorm, width: w,
                                                            height: h, mipmapped: false)
        desc.storageMode = .shared
        desc.usage = [.renderTarget, .shaderRead]
        let image = try XCTUnwrap(device.makeTexture(descriptor: desc))
        layer.target = image
        let renderer = TerminalRenderer()
        var params = RenderParams(pane: .local(1), shaper: font, padX: 4, padY: 4,
                                  viewportWidth: w, viewportHeight: h, focused: true, cursorOn: true,
                                  cursorThickness: 2, dim: 0, dimFill: 0, flash: 0, opacity: 1,
                                  themeBackground: 0x1E1E2E, themeForeground: 0xCDD6F4,
                                  hoverLink: 0, hoverSpan: nil)
        for i in 0..<count {
            try autoreleasepool {
                if i % 100 == 0 {
                    for c in origin..<cols { cells[line + c] = blank }
                }
                let column = origin + i % 100
                cells[line + column].ch = UInt32(97 + i % 26)
                info.generation = UInt64(i + 1)
                info.cursor_col = UInt16(column + 1)
                info.dirty_rows = i == 0 ? .max : 1 << (rows - 1)
                var submitted: MTLCommandBuffer?
                params.onSubmit = { commands, _ in submitted = commands }
                let start = CACurrentMediaTime()
                renderer.snapshot.applyTestFrame(info: info, cells: cells)
                let drawn = renderer.draw(layer: layer, params: params)
                let returned = CACurrentMediaTime()
                guard drawn, let commands = submitted else { throw Failure.submission }
                commands.waitUntilCompleted()
                let end = CACurrentMediaTime()
                guard commands.status == .completed else { throw Failure.completion }
                guard renderer.lastRebuiltRowCount == (i == 0 ? rows : 1) else { throw Failure.rows }
                samples.append(((returned - start) * 1000, (end - start) * 1000))
                if i == 0 {
                    setupMS = (start - opening) * 1000
                    first = digest(image)
                }
            }
        }
        for face in font.styleFonts {
            XCTAssertEqual(CTFontCopyFamilyName(face) as String, "JetBrains Mono")
        }
        let last = digest(image)
        XCTAssertNotEqual(first, last)
        print("THURM_CASE", key, "\(cols)x\(rows)", "\(w)x\(h)", "\(first)-\(last)", setupMS)
        for (i, sample) in samples.enumerated() {
            print("THURM_MS", key, i, sample.0, sample.1)
        }
    }

    private enum Failure: Error { case submission, completion, rows }
}
