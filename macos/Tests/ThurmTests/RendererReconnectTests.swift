#if os(macOS) || targetEnvironment(simulator)
import CryptoKit
import CThurm
import Darwin
import Metal
import QuartzCore
import XCTest
@testable import Thurm

final class RendererReconnectTests: XCTestCase {
    private struct Frame {
        let info: thurm_grid_info
        let cells: [thurm_cell]
        let clusters: [[Int: String]]
    }

    /// A separate harness supplies a disposable daemon and a populated pane.
    /// A nil executable path prevents spawning a daemon when it disappears.
    func testLivePane() async throws {
        let env = ProcessInfo.processInfo.environment
        guard let path = env["THURM_RENDER_TEST_SOCKET"],
              let id = env["THURM_RENDER_TEST_PANE"] else {
            throw XCTSkip("Requires an explicit test socket and pane")
        }
        let pane = try XCTUnwrap(UInt64(id))
        let socket = URL(fileURLWithPath: path).resolvingSymlinksInPath()
        let dir = socket.deletingLastPathComponent()
        #if targetEnvironment(simulator)
        // The host launches the disposable daemon. Its socket path must fit sun_path.
        let tmp = URL(fileURLWithPath: "/private/tmp", isDirectory: true).resolvingSymlinksInPath()
        #else
        let tmp = FileManager.default.temporaryDirectory.resolvingSymlinksInPath()
        #endif
        var parent = stat()
        var file = stat()
        guard path.hasPrefix("/"),
              dir.path.hasPrefix(tmp.path + "/"),
              lstat(dir.path, &parent) == 0, parent.st_uid == getuid(), parent.st_mode & 0o077 == 0,
              lstat(socket.path, &file) == 0, file.st_uid == getuid(), file.st_mode & S_IFMT == S_IFSOCK else {
            return XCTFail("Expected a socket in a private temporary directory")
        }
        let client = try XCTUnwrap(thurm_connect_socket(socket.path, nil, "renderer-test",
                                                        nil, nil, nil, nil))
        defer { thurm_disconnect_and_wait(client, 1000) }
        thurm_subscribe(client, pane)
        let deadline = CACurrentMediaTime() + 5
        while CACurrentMediaTime() < deadline {
            if let frame = copyFrame(client, pane: pane) {
                let ascii = frame.cells.map { cell -> UInt8 in
                    guard cell.flags & CellFlag.hidden == 0, cell.ch < 128 else { return 32 }
                    return UInt8(cell.ch)
                }
                if String(decoding: ascii, as: UTF8.self).contains("THURM_LIVE_RENDER") {
                    try await Self.render(frame, pane: pane)
                    return
                }
            }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
        XCTFail("Timed out waiting for THURM_LIVE_RENDER in the subscribed pane")
    }

    private func copyFrame(_ client: OpaquePointer, pane: UInt64) -> Frame? {
        var info = thurm_grid_info()
        var ptr: UnsafePointer<thurm_cell>?
        guard thurm_grid_lock(client, pane, &info, &ptr) else { return nil }
        defer { thurm_grid_unlock(client, pane) }
        let rows = Int(info.rows), cols = Int(info.cols)
        guard let ptr, rows > 0, cols > 0, rows * cols <= 262_144 else { return nil }
        let cells = Array(UnsafeBufferPointer(start: ptr, count: rows * cols))
        var clusters = Array(repeating: [Int: String](), count: rows)
        let count = thurm_grid_clusters(client, pane, nil, 0)
        if count > 0 && count <= cells.count {
            var entries = [thurm_cluster](repeating: thurm_cluster(), count: count)
            let n = thurm_grid_clusters(client, pane, &entries, count)
            for entry in entries.prefix(min(count, n)) {
                let row = Int(entry.row), col = Int(entry.col)
                guard row < rows, col < cols, cells[row * cols + col].flags & CellFlag.hidden == 0,
                      let text = entry.text else { continue }
                clusters[row][col] = String(cString: text)
            }
        }
        return Frame(info: info, cells: cells, clusters: clusters)
    }

    @MainActor
    private static func render(_ frame: Frame, pane: UInt64) throws {
        let device = try XCTUnwrap(MetalContext.shared?.device)
        let shaper = try XCTUnwrap(FontShaper(config: ReferenceFont(), fontSize: 14, scale: 1, device: device))
        let info = frame.info
        let width = Int(info.cols) * shaper.cellWidth + 8
        let height = Int(info.rows) * shaper.cellHeight + 8
        guard width <= 8192, height <= 8192, width * height <= 16_777_216 else {
            return XCTFail("Test viewport exceeds capture limits")
        }
        #if os(macOS)
        let layer = SchedulingTestMetalLayer()
        #else
        let layer = SmoothReflowAndRendererPolishTests.OffscreenMetalLayer()
        #endif
        layer.device = device
        layer.presentsWithTransaction = true
        layer.drawableSize = CGSize(width: width, height: height)
        let renderer = TerminalRenderer()
        renderer.snapshot.applyTestFrame(info: info, cells: frame.cells, rowClusters: frame.clusters)
        var params = RenderParams(pane: .local(pane), shaper: shaper, padX: 4, padY: 4,
            viewportWidth: width, viewportHeight: height, focused: true, cursorOn: true,
            cursorThickness: 2, dim: 0, dimFill: 0, flash: 0, opacity: 1,
            themeBackground: info.background, themeForeground: info.foreground,
            hoverLink: 0, hoverSpan: nil)
        var submitted: MTLCommandBuffer?
        params.onSubmit = { commands, _ in submitted = commands }
        XCTAssertTrue(renderer.draw(layer: layer, params: params))
        let commands = try XCTUnwrap(submitted)
        commands.waitUntilCompleted()
        guard commands.status == .completed else { return XCTFail("Live frame did not complete") }
        let texture = try XCTUnwrap(layer.lastDrawable?.texture)
        var pixels = Data(count: texture.width * texture.height * 4)
        pixels.withUnsafeMutableBytes {
            texture.getBytes($0.baseAddress!, bytesPerRow: texture.width * 4,
                             from: MTLRegionMake2D(0, 0, texture.width, texture.height), mipmapLevel: 0)
        }
        print("FRAME", "rust", "live", SHA256.hash(data: pixels))
    }
}
#endif
