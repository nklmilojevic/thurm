import Foundation
import Metal
import QuartzCore
import CThurm

final class RustFrameRing {
    fileprivate let handle = thurm_ring_new()
    deinit { thurm_ring_free(handle) }

    func begin(on layer: CAMetalLayer, context: MetalContext) -> Bool {
        !(layer.presentsWithTransaction && context.hasUnscheduledWork) && thurm_ring_begin(handle)
    }

    func finish(_ commands: MTLCommandBuffer?) {
        thurm_ring_finish(handle, commands.map { UnsafeRawPointer(Unmanaged.passUnretained($0).toOpaque()) })
    }
}

// MARK: - GPU instance format

/// One instanced quad. Must match `struct Quad` in the shader (64 bytes).
struct QuadInstance: Sendable {
    /// x, y, width, height in pixels (origin top-left).
    var rect: SIMD4<Float>
    /// Texture rectangle in texels (u0, v0, u1, v1), or kind specific parameters.
    var uv: SIMD4<Float>
    /// Straight (non premultiplied) RGBA.
    var color: SIMD4<Float>
    var kind: UInt32
    var pad0: UInt32 = 0
    var pad1: UInt32 = 0
    var pad2: UInt32 = 0

    init(rect: SIMD4<Float>, uv: SIMD4<Float> = SIMD4<Float>(0, 0, 0, 0),
         color: SIMD4<Float>, kind: UInt32, pad0: UInt32 = 0, pad1: UInt32 = 0) {
        self.rect = rect
        self.uv = uv
        self.color = color
        self.kind = kind
        self.pad0 = pad0
        self.pad1 = pad1
    }
}

enum QuadKind {
    static let solid: UInt32 = 0
    static let grayGlyph: UInt32 = 1
    static let colorGlyph: UInt32 = 2
    static let undercurl: UInt32 = 3
    static let image: UInt32 = 4
    static let dotted: UInt32 = 5
    static let dashed: UInt32 = 6
    static let arc: UInt32 = 7
    static let roundedRect: UInt32 = 8
    static let concaveCorner: UInt32 = 9
}

enum QuadFlag {
    /// Bit 8 (`0x100`, above `SelectionEdgeMask` bits 0..7): fragment adopts
    /// `u.cursorTextColor` when covered by `u.cursorRect`.
    static let cursorInvertible: UInt32 = 1 << 8
}

/// How edge cells' background colors extend into the surrounding padding.
enum PaddingExtendMode: String, Sendable {
    case off, automatic, always
}

/// Strategy used to pick padding colors when `PaddingExtendMode` is active.
enum PaddingExtendStyle: Sendable {
    /// Extend each edge cell's background outward into the adjacent margin.
    case edgeCells
    /// Fill outer padding uniformly with the grid's strict-majority (>50%) background color
    /// when it differs from the terminal's default background. Avoids extruding partial-row
    /// highlights (such as cursorline) or multi-segment statuslines across large chrome/safe-area
    /// insets.
    case dominantBackground
}

/// Vertical anchor for primary-screen terminal output (`[terminal] terminal_anchor`).
enum TerminalAnchorMode: String, Sendable {
    case top, bottom
}

/// Pure vertical row/pixel offset calculation for `terminal_anchor = "bottom"`.
enum TerminalAnchorLayout {
    static func isActive(
        anchorBottom: Bool,
        modes: UInt32,
        displayOffset: UInt32,
        scrollY: Float
    ) -> Bool {
        anchorBottom
            && (modes & TermMode.altScreen) == 0
            && displayOffset == 0
            && scrollY == 0
    }

    static func lastNonEmptyRow(
        cells: [thurm_cell],
        rowClusters: [[Int: String]],
        cols: Int,
        rows: Int,
        images: [thurm_image_placement] = [],
        cellHeight: Int = 0
    ) -> Int {
        guard cols > 0, rows > 0, cells.count >= cols * rows else { return -1 }
        var maxRow = -1
        for placement in images {
            let startRow = Int(placement.row)
            guard startRow < rows else { continue }
            let spanRows: Int
            if placement.rows > 0 {
                spanRows = Int(placement.rows)
            } else if placement.dst_h > 0, cellHeight > 0 {
                spanRows = max(1, Int(ceil(Float(placement.dst_h) / Float(cellHeight))))
            } else {
                spanRows = 1
            }
            let endRow = startRow + max(1, spanRows) - 1
            guard endRow >= 0 else { continue }
            maxRow = max(maxRow, min(rows - 1, endRow))
        }
        let lowerBound = max(0, maxRow + 1)
        for r in stride(from: rows - 1, through: lowerBound, by: -1) {
            let base = r * cols
            let clusters = r < rowClusters.count ? rowClusters[r] : [:]
            if !clusters.isEmpty { return r }
            for c in 0..<cols {
                let cell = cells[base + c]
                if (cell.flags & CellFlag.wideSpacer) != 0 { continue }
                let hidden = (cell.flags & CellFlag.hidden) != 0
                let hasChar = !hidden && cell.ch > 32
                let hasCustomBg = (cell.flags & CellFlag.defaultBackground) == 0
                let isSelected = (cell.flags & CellFlag.selected) != 0
                if hasChar || hasCustomBg || isSelected {
                    return r
                }
            }
        }
        return maxRow
    }

    static func emptyTopRows(
        anchorBottom: Bool,
        modes: UInt32,
        displayOffset: UInt32,
        scrollY: Float,
        cols: Int,
        rows: Int,
        cursorRow: Int,
        cells: [thurm_cell],
        rowClusters: [[Int: String]],
        images: [thurm_image_placement] = [],
        cellHeight: Int = 0
    ) -> Int {
        guard rows > 0, isActive(anchorBottom: anchorBottom, modes: modes, displayOffset: displayOffset, scrollY: scrollY) else {
            return 0
        }
        let lastRow = lastNonEmptyRow(
            cells: cells,
            rowClusters: rowClusters,
            cols: cols,
            rows: rows,
            images: images,
            cellHeight: cellHeight
        )
        let cursorBound = max(0, min(rows, cursorRow + 1))
        let contentBound = max(0, min(rows, lastRow + 1))
        let usedRows = max(1, max(cursorBound, contentBound))
        return max(0, rows - usedRows)
    }

    static func pixelOffsetY(
        anchorBottom: Bool,
        modes: UInt32,
        displayOffset: UInt32,
        scrollY: Float,
        cols: Int,
        rows: Int,
        cursorRow: Int,
        cellHeight: Int,
        cells: [thurm_cell],
        rowClusters: [[Int: String]],
        images: [thurm_image_placement] = []
    ) -> Int {
        guard cellHeight > 0 else { return 0 }
        let empty = emptyTopRows(
            anchorBottom: anchorBottom,
            modes: modes,
            displayOffset: displayOffset,
            scrollY: scrollY,
            cols: cols,
            rows: rows,
            cursorRow: cursorRow,
            cells: cells,
            rowClusters: rowClusters,
            images: images,
            cellHeight: cellHeight
        )
        return empty * cellHeight
    }
}

/// Uniforms shared by vertex and fragment stages (80 bytes, 16-byte aligned).
struct ShaderUniforms {
    var viewport: SIMD2<Float> = .zero
    var cellSize: SIMD2<Float> = .zero
    var cursorRect: SIMD4<Float> = .zero
    var cursorTextColor: SIMD4<Float> = .zero
    var pulseBounds: SIMD4<Float> = .zero
    var pulseProgress: Float = -1
    var pulseIntensity: Float = 0
    var displayP3: UInt32 = 0
    var linearBlending: UInt32 = 0
}

/// One instanced horizontal row strip for animated row-reflow smooth resize (16 bytes).
struct RowStripInstance: Sendable {
    var sourceTop: Float
    var destTop: Float
    var height: Float
    var opacity: Float
}

/// Uniforms shared by row-strip reflow and frozen-frame transition passes (48 bytes).
struct ResizeUniforms: Sendable {
    var viewport: SIMD2<Float> = .zero
    var prevSize: SIMD2<Float> = .zero
    var prevOffset: SIMD2<Float> = .zero
    var prevAlpha: Float = 0
    var _pad: Float = 0
    var fallbackClear: SIMD4<Float> = .zero
}

/// Lightweight content signature for matching rows across resize reflows.
struct RowSignature: Equatable, Sendable {
    let isBlank: Bool
    let fullHash: UInt64
    let prefixHash: UInt64
    let prefixLen: Int
}

/// Planned horizontal strip produced by `RowReflowPlanner`.
struct RowReflowStrip: Equatable, Sendable {
    var sourceTop: Float
    var destTop: Float
    var height: Float
    var opacity: Float
    var isMatched: Bool
}

/// Deterministic planner that matches rows across previous and new snapshots
/// and computes sliding/fading horizontal strips for smooth resize transitions.
enum RowReflowPlanner {
    static func shouldAnimate(oldModes: UInt32,
                              newModes: UInt32,
                              smoothResize: Bool,
                              reduceMotion: Bool,
                              duration: TimeInterval,
                              scrollY: Float = 0) -> Bool {
        guard smoothResize, !reduceMotion, duration > 0, scrollY == 0 else { return false }
        guard (oldModes & TermMode.altScreen) == 0,
              (newModes & TermMode.altScreen) == 0 else { return false }
        return true
    }

    static func signatures(cells: [thurm_cell],
                           rowClusters: [[Int: String]],
                           cols: Int,
                           rows: Int) -> [RowSignature] {
        guard cols > 0, rows > 0, cells.count >= cols * rows else { return [] }
        var result: [RowSignature] = []
        result.reserveCapacity(rows)
        for r in 0..<rows {
            let base = r * cols
            let clusters = r < rowClusters.count ? rowClusters[r] : [:]
            var lastActive = -1
            for c in stride(from: cols - 1, through: 0, by: -1) {
                let cell = cells[base + c]
                if (cell.flags & CellFlag.wideSpacer) != 0 { continue }
                let hidden = (cell.flags & CellFlag.hidden) != 0
                let hasChar = !hidden && (cell.ch > 32 || clusters[c] != nil)
                let hasCustomBg = (cell.flags & CellFlag.defaultBackground) == 0
                if hasChar || hasCustomBg {
                    lastActive = c
                    break
                }
            }
            if lastActive < 0 {
                result.append(RowSignature(isBlank: true, fullHash: 0, prefixHash: 0, prefixLen: 0))
                continue
            }
            var full: UInt64 = 14_695_981_039_346_656_037
            var prefix: UInt64 = 14_695_981_039_346_656_037
            var nonSpaceCount = 0
            @inline(__always)
            func mixByte(_ h: inout UInt64, _ b: UInt8) {
                h ^= UInt64(b)
                h &*= 1_099_511_628_211
            }
            @inline(__always)
            func mixUInt32(_ h: inout UInt64, _ v: UInt32) {
                mixByte(&h, UInt8(truncatingIfNeeded: v))
                mixByte(&h, UInt8(truncatingIfNeeded: v >> 8))
                mixByte(&h, UInt8(truncatingIfNeeded: v >> 16))
                mixByte(&h, UInt8(truncatingIfNeeded: v >> 24))
            }
            for c in 0...lastActive {
                let cell = cells[base + c]
                if (cell.flags & CellFlag.wideSpacer) != 0 { continue }
                let hidden = (cell.flags & CellFlag.hidden) != 0
                if !hidden, let cluster = clusters[c] {
                    for b in cluster.utf8 {
                        mixByte(&full, b)
                        if nonSpaceCount < 16 { mixByte(&prefix, b) }
                    }
                    nonSpaceCount += 1
                } else {
                    let ch: UInt32 = hidden ? 32 : (cell.ch == 0 ? 32 : cell.ch)
                    mixUInt32(&full, ch)
                    if ch > 32 && nonSpaceCount < 16 {
                        mixUInt32(&prefix, ch)
                        nonSpaceCount += 1
                    }
                }
                if (cell.flags & CellFlag.defaultBackground) == 0 {
                    mixUInt32(&full, cell.bg)
                }
            }
            result.append(RowSignature(isBlank: false,
                                       fullHash: full,
                                       prefixHash: nonSpaceCount >= 8 ? prefix : 0,
                                       prefixLen: nonSpaceCount))
        }
        return result
    }

    static func matchRows(old: [RowSignature],
                          new: [RowSignature],
                          oldCols: Int,
                          newCols: Int) -> [Int?] {
        let m = old.count
        let n = new.count
        guard m > 0, n > 0 else { return Array(repeating: nil, count: n) }
        func signature(_ row: RowSignature) -> thurm_reflow_signature {
            thurm_reflow_signature(full_hash: row.fullHash, prefix_hash: row.prefixHash,
                                   blank: row.isBlank ? 1 : 0, prefix_valid: row.prefixLen >= 8 ? 1 : 0)
        }
        var indices = [Int](repeating: -1, count: n)
        if thurm_reflow_match(old.map(signature), m, new.map(signature), n, oldCols != newCols, &indices, n) {
            return indices.map { $0 < 0 ? nil : $0 }
        }
        return Array(repeating: nil, count: n)
    }

    static func plan(oldRows: [RowSignature],
                     newRows: [RowSignature],
                     oldCols: Int,
                     newCols: Int,
                     oldCellHeight: Float,
                     newCellHeight: Float,
                     oldPadY: Float,
                     newPadY: Float,
                     viewportHeight: Float,
                     progress: Float) -> [RowReflowStrip] {
        let matched = matchRows(old: oldRows, new: newRows, oldCols: oldCols, newCols: newCols)
        return plan(oldRows: oldRows,
                    newRows: newRows,
                    matched: matched,
                    oldCellHeight: oldCellHeight,
                    newCellHeight: newCellHeight,
                    oldPadY: oldPadY,
                    newPadY: newPadY,
                    viewportHeight: viewportHeight,
                    progress: progress)
    }

    static func plan(oldRows: [RowSignature],
                     newRows: [RowSignature],
                     matched: [Int?],
                     oldCellHeight: Float,
                     newCellHeight: Float,
                     oldPadY: Float,
                     newPadY: Float,
                     viewportHeight: Float,
                     progress: Float) -> [RowReflowStrip] {
        guard !newRows.isEmpty, newCellHeight > 0, viewportHeight > 0 else { return [] }
        let layout = thurm_reflow_layout(old_height: oldCellHeight, new_height: newCellHeight,
                                         old_pad: oldPadY, new_pad: newPadY,
                                         viewport: viewportHeight, progress: progress)
        let indices = newRows.indices.map { $0 < matched.count ? (matched[$0] ?? -1) : -1 }
        let capacity = newRows.count + 2
        var strips = [thurm_reflow_strip](repeating: thurm_reflow_strip(), count: capacity)
        let count = thurm_reflow_plan(indices, indices.count, layout, &strips, capacity)
        if count >= 0 {
            return strips.prefix(count).map {
                RowReflowStrip(sourceTop: $0.source_top, destTop: $0.dest_top, height: $0.height,
                               opacity: $0.opacity, isMatched: $0.matched != 0)
            }
        }
        return []
    }
}

/// Converts 0xRRGGBB to a float color.
@inline(__always)
func rgba(_ rgb: UInt32, _ alpha: Float = 1) -> SIMD4<Float> {
    SIMD4<Float>(Float((rgb >> 16) & 0xFF) / 255, Float((rgb >> 8) & 0xFF) / 255, Float(rgb & 0xFF) / 255, alpha)
}

// MARK: - Shader (compiled at runtime; SwiftPM cannot build .metal files)

private let shaderSource = """
#include <metal_stdlib>
using namespace metal;

constant bool selection_pulse_enabled [[function_constant(0)]];

struct Quad {
    float4 rect;
    float4 uv;
    float4 color;
    uint kind;
    uint pad0;
    uint pad1;
    uint pad2;
};

struct Uniforms {
    float2 viewport;
    float2 cellSize;
    float4 cursorRect;
    float4 cursorTextColor;
    float4 pulseBounds;
    float pulseProgress;
    float pulseIntensity;
    uint displayP3;
    uint linearBlending;
};

struct VOut {
    float4 position [[position]];
    float2 uv;
    float2 local;
    float2 size;
    float4 color;
    float4 params;
    uint kind [[flat]];
    uint flags [[flat]];
    uint rimRadii [[flat]];
};

vertex VOut vs_main(uint vid [[vertex_id]],
                    uint iid [[instance_id]],
                    const device Quad *quads [[buffer(0)]],
                    constant Uniforms &u [[buffer(1)]]) {
    Quad q = quads[iid];
    float2 corner = float2(float(vid & 1u), float(vid >> 1u));
    float2 pos = q.rect.xy + corner * q.rect.zw;
    VOut o;
    o.position = float4(pos.x / u.viewport.x * 2.0 - 1.0, 1.0 - pos.y / u.viewport.y * 2.0, 0.0, 1.0);
    o.uv = mix(q.uv.xy, q.uv.zw, corner);
    o.local = corner * q.rect.zw;
    o.size = q.rect.zw;
    o.color = q.color;
    o.params = q.uv;
    o.kind = q.kind;
    o.flags = q.pad0;
    o.rimRadii = q.pad1;
    return o;
}

// sRGB-encoded color to Display P3-encoded, for pixels drawn into a P3 layer (both use the
// sRGB transfer function).
float3 srgb_to_p3(float3 c) {
    float3 lin = select(pow((c + 0.055) / 1.055, 2.4), c / 12.92, c <= 0.04045);
    float3 p3 = float3(dot(lin, float3(0.8224621, 0.1775380, 0.0)),
                       dot(lin, float3(0.0331941, 0.9668058, 0.0)),
                       dot(lin, float3(0.0170827, 0.0723974, 0.9105199)));
    return select(1.055 * pow(p3, 1.0 / 2.4) - 0.055, p3 * 12.92, p3 <= 0.0031308);
}

float linear_to_srgb_scalar(float x) {
    x = clamp(x, 0.0, 1.0);
    return (x <= 0.0031308) ? (x * 12.92) : (1.055 * pow(x, 1.0 / 2.4) - 0.055);
}

float wcag_luminance(float3 c, bool p3) {
    float3 lin = select(pow(max(c + 0.055, 0.0) / 1.055, 2.4), c / 12.92, c <= 0.04045);
    float3 weights = p3 ? float3(0.2290, 0.6917, 0.0793) : float3(0.2126, 0.7152, 0.0722);
    return clamp(dot(lin, weights), 0.0, 1.0);
}

float4 apply_selection_pulse(float4 c, float2 pos, float rimDist, constant Uniforms &u) {
    float2 bMin = u.pulseBounds.xy;
    float2 bSize = max(u.pulseBounds.zw - bMin, float2(1.0));
    float2 norm = clamp((pos - bMin) / bSize, 0.0, 1.0);
    float slant = 0.28;
    float coord = (norm.x + norm.y * slant) / (1.0 + slant);
    float t = clamp(u.pulseProgress, 0.0, 1.0);
    float center = mix(-0.25, 1.25, t);
    float dist = coord - center;
    float core = exp(-(dist * dist) / (2.0 * 0.085 * 0.085));
    float bloom = exp(-(dist * dist) / (2.0 * 0.24 * 0.24));
    float env = smoothstep(0.0, 0.18, t) * (1.0 - smoothstep(0.45, 1.0, t)) * u.pulseIntensity;
    float fillLum = wcag_luminance(c.rgb, u.displayP3 != 0u);
    float lightFactor = smoothstep(0.35, 0.75, fillLum);
    float flank = clamp(bloom - core * 0.85, 0.0, 1.0);
    c.rgb = mix(c.rgb, c.rgb * (1.0 - 0.30 * lightFactor * env), flank);
    float spec = (core * 0.62 + bloom * 0.18) * env;
    c.rgb = mix(c.rgb, float3(1.0), clamp(spec * mix(1.0, 0.85, lightFactor), 0.0, 0.95));
    float rim = (1.0 - smoothstep(0.0, 2.0, rimDist)) * step(0.0, rimDist + 0.5);
    float rimBoost = rim * (0.28 + 0.55 * bloom) * env;
    c.rgb = mix(c.rgb, float3(1.0), clamp(rimBoost, 0.0, 0.85));
    return c;
}

fragment float4 fs_main(VOut in [[stage_in]],
                        texture2d<float> grayAtlas [[texture(0)]],
                        texture2d<float> colorAtlas [[texture(1)]],
                        texture2d<float> image [[texture(2)]],
                        constant Uniforms &u [[buffer(0)]]) {
    constexpr sampler nearestPx(coord::pixel, filter::nearest, address::clamp_to_edge);
    constexpr sampler linearPx(coord::pixel, filter::linear, address::clamp_to_edge);
    float4 c = in.color;
    if ((in.kind == 1u || (in.flags & 256u) != 0u) &&
        u.cursorRect.z > 0.0 && u.cursorRect.w > 0.0 &&
        in.position.x >= u.cursorRect.x && in.position.x < u.cursorRect.x + u.cursorRect.z &&
        in.position.y >= u.cursorRect.y && in.position.y < u.cursorRect.y + u.cursorRect.w) {
        c.rgb = u.cursorTextColor.rgb;
    }
    switch (in.kind) {
    case 0u: {
        return float4(c.rgb * c.a, c.a);
    }
    case 1u: {
        float cov = grayAtlas.sample(nearestPx, in.uv).r;
        if (u.linearBlending != 0u) {
            float lum = wcag_luminance(c.rgb, u.displayP3 != 0u);
            cov = mix(1.0 - linear_to_srgb_scalar(1.0 - cov), linear_to_srgb_scalar(cov), lum);
        }
        float a = cov * c.a;
        return float4(c.rgb * a, a);
    }
    case 2u: {
        float4 s = colorAtlas.sample(nearestPx, in.uv);
        // Emoji and images are sRGB pixels, whatever the layer's color space.
        if (u.displayP3 != 0u && s.a > 0.0) s.rgb = srgb_to_p3(s.rgb / s.a) * s.a;
        return s * c.a;
    }
    case 3u: {
        // Undercurl: params.x = thickness, params.y = wavelength, params.z = phase (quad x).
        float t = max(in.params.x, 1.0);
        float period = max(in.params.y, 2.0);
        float amp = max((in.size.y - t) * 0.5, 0.0);
        float k = 6.2831853 / period;
        float x = in.local.x + in.params.z;
        float y = in.size.y * 0.5 + amp * sin(x * k);
        float slope = amp * k * cos(x * k);
        float d = abs(in.local.y - y) / sqrt(1.0 + slope * slope);
        float a = clamp(t * 0.5 - d + 0.5, 0.0, 1.0) * c.a;
        return float4(c.rgb * a, a);
    }
    case 4u: {
        float4 s = image.sample(linearPx, in.uv);
        if (u.displayP3 != 0u) s.rgb = srgb_to_p3(s.rgb);
        float a = s.a * c.a;
        return float4(s.rgb * a, a);
    }
    case 5u: {
        // Dotted: params.x = dot size, params.z = phase.
        float t = max(in.params.x, 1.0);
        float x = in.local.x + in.params.z;
        float a = (fmod(x, 2.0 * t) < t) ? c.a : 0.0;
        return float4(c.rgb * a, a);
    }
    case 6u: {
        // Dashed: params.y = dash length, params.z = phase.
        float dash = max(in.params.y, 2.0);
        float x = in.local.x + in.params.z;
        float a = (fmod(x, 2.0 * dash) < dash) ? c.a : 0.0;
        return float4(c.rgb * a, a);
    }
    case 7u: {
        // Quarter-circle stroke: params = (radius, thickness, center x, center y) in the quad.
        float d = abs(length(in.local - in.params.zw) - in.params.x);
        float a = clamp(in.params.y * 0.5 - d + 0.5, 0.0, 1.0) * c.a;
        return float4(c.rgb * a, a);
    }
    case 8u: {
        // Rounded selection rectangle: params = (rTL, rTR, rBR, rBL) in pixels; flags = outer edge bitmask.
        float maxR = min(u.cellSize.x, u.cellSize.y) * 0.5;
        float4 radii = clamp(in.params, 0.0, maxR);
        float a = c.a;
        bool inCorner = false;
        float cornerR = 0.0;
        float cornerLen = 0.0;
        if (radii.x >= 0.5 && in.local.x < radii.x && in.local.y < radii.x) {
            inCorner = true; cornerR = radii.x;
            cornerLen = length(float2(radii.x - in.local.x, radii.x - in.local.y));
        } else if (radii.y >= 0.5 && in.local.x > in.size.x - radii.y && in.local.y < radii.y) {
            inCorner = true; cornerR = radii.y;
            cornerLen = length(float2(in.local.x - (in.size.x - radii.y), radii.y - in.local.y));
        } else if (radii.z >= 0.5 && in.local.x > in.size.x - radii.z && in.local.y > in.size.y - radii.z) {
            inCorner = true; cornerR = radii.z;
            cornerLen = length(float2(in.local.x - (in.size.x - radii.z), in.local.y - (in.size.y - radii.z)));
        } else if (radii.w >= 0.5 && in.local.x < radii.w && in.local.y > in.size.y - radii.w) {
            inCorner = true; cornerR = radii.w;
            cornerLen = length(float2(radii.w - in.local.x, in.local.y - (in.size.y - radii.w)));
        }
        if (inCorner) {
            a = clamp(0.5 - (cornerLen - cornerR), 0.0, 1.0) * c.a;
        }
        if (selection_pulse_enabled && u.pulseIntensity > 0.0 && u.pulseProgress >= 0.0) {
            float rimDist = 1e6;
            if (inCorner) {
                rimDist = cornerR - cornerLen;
            } else {
                uint mask = in.flags;
                float fTL = float(in.rimRadii & 0xFFu) * 0.25;
                float fTR = float((in.rimRadii >> 8) & 0xFFu) * 0.25;
                float fBR = float((in.rimRadii >> 16) & 0xFFu) * 0.25;
                float fBL = float((in.rimRadii >> 24) & 0xFFu) * 0.25;
                if ((mask & 1u) != 0u) {
                    bool inF = ((mask & 16u) != 0u && in.local.y < fTL) || ((mask & 128u) != 0u && in.local.y > in.size.y - fBL);
                    if (!inF) rimDist = min(rimDist, in.local.x);
                }
                if ((mask & 2u) != 0u) {
                    bool inF = ((mask & 32u) != 0u && in.local.y < fTR) || ((mask & 64u) != 0u && in.local.y > in.size.y - fBR);
                    if (!inF) rimDist = min(rimDist, in.size.x - in.local.x);
                }
                if ((mask & 4u) != 0u) rimDist = min(rimDist, in.local.y);
                if ((mask & 8u) != 0u) rimDist = min(rimDist, in.size.y - in.local.y);
            }
            c = apply_selection_pulse(c, in.position.xy, rimDist, u);
        }
        return float4(c.rgb * a, a);
    }
    case 9u: {
        // Concave inner selection fillet: params = (radius, center x, center y, 0).
        float maxR = min(u.cellSize.x, u.cellSize.y) * 0.5;
        float r = min(in.params.x, maxR);
        if (r <= 0.0) return float4(0.0);
        float d = r - length(in.local - in.params.yz);
        float a = clamp(0.5 - d, 0.0, 1.0) * c.a;
        if (selection_pulse_enabled && u.pulseIntensity > 0.0 && u.pulseProgress >= 0.0) {
            c = apply_selection_pulse(c, in.position.xy, -d, u);
        }
        return float4(c.rgb * a, a);
    }
    default:
        return float4(0.0);
    }
}

struct RowStrip {
    float sourceTop;
    float destTop;
    float height;
    float opacity;
};

struct ResizeUniforms {
    float2 viewport;
    float2 prevSize;
    float2 prevOffset;
    float prevAlpha;
    float _pad;
    float4 fallbackClear;
};

struct RowStripVOut {
    float4 position [[position]];
    float2 texCoord;
    float2 sourceBounds [[flat]];
    float opacity [[flat]];
};

struct ResizeVOut {
    float4 position [[position]];
    float2 prevCoord;
};

vertex RowStripVOut row_strip_vertex(uint vid [[vertex_id]],
                                     uint iid [[instance_id]],
                                     const device RowStrip *strips [[buffer(0)]],
                                     constant ResizeUniforms &u [[buffer(1)]]) {
    RowStrip s = strips[iid];
    float2 corner = float2(float(vid & 1u), float(vid >> 1u));
    float vw = max(u.viewport.x, 1.0);
    float vh = max(u.viewport.y, 1.0);
    float x = corner.x * vw;
    float y = s.destTop + corner.y * s.height;
    float srcY = s.sourceTop + corner.y * s.height;
    float minSrcY = s.sourceTop + 0.5;
    float maxSrcY = max(minSrcY, s.sourceTop + s.height - 0.5);
    RowStripVOut o;
    o.position = float4(x / vw * 2.0 - 1.0, 1.0 - y / vh * 2.0, 0.0, 1.0);
    o.texCoord = float2(x, srcY);
    o.sourceBounds = float2(minSrcY, maxSrcY);
    o.opacity = clamp(s.opacity, 0.0, 1.0);
    return o;
}

fragment float4 row_strip_fragment(RowStripVOut in [[stage_in]],
                                   texture2d<float> sceneTex [[texture(0)]],
                                   constant ResizeUniforms &u [[buffer(0)]]) {
    constexpr sampler linearPx(coord::pixel, filter::linear, address::clamp_to_edge);
    float2 uv = float2(in.texCoord.x, clamp(in.texCoord.y, in.sourceBounds.x, in.sourceBounds.y));
    float4 c = sceneTex.sample(linearPx, uv);
    float4 base = float4(u.fallbackClear.rgb * u.fallbackClear.a, u.fallbackClear.a);
    return mix(base, c, in.opacity);
}

vertex ResizeVOut resize_transition_vertex(uint vid [[vertex_id]],
                                           constant ResizeUniforms &u [[buffer(0)]]) {
    float2 corner = float2(float(vid & 1u), float(vid >> 1u));
    float vw = max(u.viewport.x, 1.0);
    float vh = max(u.viewport.y, 1.0);
    float2 pos = corner * float2(vw, vh);
    ResizeVOut o;
    o.position = float4(corner.x * 2.0 - 1.0, 1.0 - corner.y * 2.0, 0.0, 1.0);
    o.prevCoord = pos - u.prevOffset;
    return o;
}

fragment float4 resize_transition_fragment(ResizeVOut in [[stage_in]],
                                           texture2d<float> prevTex [[texture(0)]],
                                           constant ResizeUniforms &u [[buffer(0)]]) {
    constexpr sampler linearPx(coord::pixel, filter::linear, address::clamp_to_edge);
    float alpha = clamp(u.prevAlpha, 0.0, 1.0);
    if (in.prevCoord.x < 0.0 || in.prevCoord.y < 0.0 ||
        in.prevCoord.x >= u.prevSize.x || in.prevCoord.y >= u.prevSize.y) {
        return float4(u.fallbackClear.rgb * u.fallbackClear.a, u.fallbackClear.a) * alpha;
    }
    float4 c = prevTex.sample(linearPx, in.prevCoord);
    return c * alpha;
}
"""

// MARK: - Shared Metal state

enum ThurmMetalCompiler {
    static func library(device: MTLDevice, source: String) throws -> MTLLibrary {
        var failure: UnsafeMutableRawPointer?
        guard let library = thurm_metal_library(device, source, &failure) else {
            throw error(failure, "Could not compile Metal library")
        }
        return library
    }

    private static func error(_ failure: UnsafeMutableRawPointer?, _ message: String) -> NSError {
        if let failure { return Unmanaged<NSError>.fromOpaque(failure).takeRetainedValue() }
        return NSError(domain: "ThurmMetal", code: 1, userInfo: [NSLocalizedDescriptionKey: message])
    }

    static func pipeline(device: MTLDevice, library: MTLLibrary, kind: UInt32,
                         label: String, cursorFragment: String? = nil) throws -> MTLRenderPipelineState {
        var failure: UnsafeMutableRawPointer?
        guard let pipeline = thurm_metal_pipeline(device, library, kind, label, cursorFragment, &failure) else {
            throw error(failure, "Could not build \(label)")
        }
        return pipeline
    }
}

final class MetalContext: @unchecked Sendable {
    static let shared: MetalContext? = MetalContext()

    let device: MTLDevice
    let queue: MTLCommandQueue
    private let library: MTLLibrary
    let pipeline: MTLRenderPipelineState
    /// For the dim and flash covers: shades the color under them in proportion to its alpha
    /// and keeps that alpha, so a translucent pane stays as translucent as its gutters.
    let coverPipeline: MTLRenderPipelineState
    let rowStripPipeline: MTLRenderPipelineState
    let resizeTransitionPipeline: MTLRenderPipelineState
    /// 1×1 transparent texture bound when a slot has nothing to show.
    let emptyTexture: MTLTexture

    private let pulseLock = NSLock()
    private var _pulsePipeline: MTLRenderPipelineState?
    private var pulseCompileFailed = false

    var isPulsePipelineCompiled: Bool {
        pulseLock.lock()
        defer { pulseLock.unlock() }
        return _pulsePipeline != nil
    }

    /// Lazily compiles the `selection_pulse_enabled = true` fragment pipeline on first copy.
    func selectionPulsePipeline() -> MTLRenderPipelineState? {
        pulseLock.lock()
        if let existing = _pulsePipeline {
            pulseLock.unlock()
            return existing
        }
        if pulseCompileFailed {
            pulseLock.unlock()
            return nil
        }
        pulseLock.unlock()

        let built: MTLRenderPipelineState?
        do {
            built = try Self.makeQuadPipeline(device: device, library: library,
                                              label: "Thurm quads (copy pulse)",
                                              pulseEnabled: true, cover: false)
        } catch {
            tlog("could not build the copy-pulse Metal pipeline: \(error)")
            built = nil
        }

        pulseLock.lock()
        if _pulsePipeline == nil {
            if let built {
                _pulsePipeline = built
            } else {
                pulseCompileFailed = true
            }
        }
        let result = _pulsePipeline
        pulseLock.unlock()
        return result
    }

    private static func makeQuadPipeline(device: MTLDevice, library: MTLLibrary,
                                         label: String, pulseEnabled: Bool,
                                         cover: Bool) throws -> MTLRenderPipelineState {
        let kind = cover ? THURM_PIPELINE_COVER : (pulseEnabled ? THURM_PIPELINE_PULSE : THURM_PIPELINE_QUAD)
        return try ThurmMetalCompiler.pipeline(device: device, library: library, kind: kind, label: label)
    }

    private static func makeResizePipeline(device: MTLDevice, library: MTLLibrary,
                                           crossFadeDestination: Bool,
                                           label: String) throws -> MTLRenderPipelineState {
        let kind = crossFadeDestination ? THURM_PIPELINE_TRANSITION : THURM_PIPELINE_STRIP
        return try ThurmMetalCompiler.pipeline(device: device, library: library, kind: kind, label: label)
    }

    private let commitLock = NSLock()
    /// The most recently committed in-flight frame (all panes share this serial queue). Released
    /// automatically when the GPU completes it so idle views do not retain command buffers.
    private var _lastCommitted: MTLCommandBuffer?
    private var _commitCount: UInt64 = 0

    var lastCommitted: MTLCommandBuffer? {
        commitLock.lock()
        defer { commitLock.unlock() }
        return _lastCommitted
    }

    /// All panes use one serial queue. Waiting for a transaction-backed frame to be
    /// scheduled would also wait for any unscheduled submission ahead of it.
    var hasUnscheduledWork: Bool {
        guard let status = lastCommitted?.status else { return false }
        return status == .committed || status == .enqueued
    }

    /// Monotonically incremented on every committed frame (used by tests to verify presentation).
    var commitCount: UInt64 {
        commitLock.lock()
        defer { commitLock.unlock() }
        return _commitCount
    }

    /// True when the most recently committed command buffer has not yet completed or errored.
    var hasInFlightWork: Bool {
        commitLock.lock()
        let cb = _lastCommitted
        commitLock.unlock()
        guard let cb else { return false }
        return cb.status != .completed && cb.status != .error
    }

    /// Enqueues and commits `commands` under `commitLock` so Metal queue submission order strictly
    /// matches `_lastCommitted` order (ensuring non-frame helper blits such as glyph atlas growth
    /// always execute ahead of subsequent render passes). Pass `countsAsFrame: false` for
    /// non-presenting helper command buffers so `commitCount` reflects presented frames.
    func commit(_ commands: MTLCommandBuffer, countsAsFrame: Bool = true) {
        commands.addCompletedHandler { [weak self] completed in
            guard let self else { return }
            self.commitLock.lock()
            if (self._lastCommitted as AnyObject?) === (completed as AnyObject) {
                self._lastCommitted = nil
            }
            self.commitLock.unlock()
        }
        commitLock.lock()
        thurm_commit(commands)
        if countsAsFrame {
            _commitCount &+= 1
        }
        _lastCommitted = commands
        commitLock.unlock()
    }

    func presentAndCommit(_ commands: MTLCommandBuffer, drawable: any CAMetalDrawable,
                          layer: CAMetalLayer, countsAsFrame: Bool) {
        let transaction = layer.presentsWithTransaction
        if transaction { commit(commands, countsAsFrame: countsAsFrame) }
        thurm_present(commands, drawable, transaction)
        if !transaction { commit(commands, countsAsFrame: countsAsFrame) }
    }

    /// Blocks until the GPU finished every committed frame, before the CPU rewrites a texture
    /// region those frames may still sample (a wiped glyph atlas that got no new texture) or
    /// before iOS suspends the process into the background.
    func waitForGPU() {
        commitLock.lock()
        let cb = _lastCommitted
        commitLock.unlock()
        if let cb, cb.status != .completed, cb.status != .error {
            cb.waitUntilCompleted()
        }
    }

    private init?() {
        guard let device = MTLCreateSystemDefaultDevice(), let queue = device.makeCommandQueue() else {
            tlog("Metal is not available")
            return nil
        }
        self.device = device
        self.queue = queue
        do {
            let library = try ThurmMetalCompiler.library(device: device, source: shaderSource)
            self.library = library
            pipeline = try Self.makeQuadPipeline(device: device, library: library,
                                                 label: "Thurm quads",
                                                 pulseEnabled: false, cover: false)
            coverPipeline = try Self.makeQuadPipeline(device: device, library: library,
                                                      label: "Thurm covers",
                                                      pulseEnabled: false, cover: true)
            rowStripPipeline = try Self.makeResizePipeline(device: device, library: library,
                                                             crossFadeDestination: false,
                                                             label: "Thurm row-strip reflow")
            resizeTransitionPipeline = try Self.makeResizePipeline(device: device, library: library,
                                                                     crossFadeDestination: true,
                                                                     label: "Thurm resize transition")
        } catch {
            tlog("could not build the Metal pipeline: \(error)")
            return nil
        }
        let texDesc = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba8Unorm, width: 1, height: 1,
                                                               mipmapped: false)
        texDesc.usage = [.shaderRead]
        guard let empty = device.makeTexture(descriptor: texDesc) else { return nil }
        var zero: [UInt8] = [0, 0, 0, 0]
        empty.replace(region: MTLRegionMake2D(0, 0, 1, 1), mipmapLevel: 0, withBytes: &zero, bytesPerRow: 4)
        emptyTexture = empty
    }
}

/// Snapshot copy saved right before a grid dimension change for smooth-resize reflow.
struct ResizeGridSnapshotData {
    var info: thurm_grid_info
    var cells: [thurm_cell]
    var rowClusters: [[Int: String]]
    var links: [String]
    var images: [thurm_image_placement]
}

// MARK: - Grid snapshot

/// A copy of a pane's grid, taken under `thurm_grid_lock` and released immediately.
final class GridSnapshot: MacOSMainActor {
    private(set) var info = thurm_grid_info()
    private(set) var cells: [thurm_cell] = []
    /// Grapheme clusters per row: column → full cluster text.
    private(set) var rowClusters: [[Int: String]] = []
    private(set) var links: [String] = []
    private(set) var images: [thurm_image_placement] = []
    private(set) var valid = false
    /// History line above the viewport (smooth scrolling), empty when there is none.
    private(set) var peekCells: [thurm_cell] = []
    private(set) var peekClusters: [Int: String] = [:]
    /// Monotonically incremented whenever the snapshot changes (including test helpers).
    private(set) var revision: UInt64 = 0
    private var pendingFullRebuild = true
    private var pendingShift = 0
    private var pendingDirtyRows: UInt64 = UInt64.max
    private var pendingPreviousGrid: ResizeGridSnapshotData?
    /// Set across reconnects so a new FFI connection whose generation restarts at 1 never
    /// collides with the previous connection's last generation while keeping old cells visible.
    private var forceNextUpdate = false

    var cols: Int { Int(info.cols) }
    var rows: Int { Int(info.rows) }

    fileprivate func consumePendingRowChanges() -> (fullRebuild: Bool, shift: Int, dirtyRows: UInt64) {
        let out = (pendingFullRebuild, pendingShift, pendingDirtyRows)
        pendingFullRebuild = false
        pendingShift = 0
        pendingDirtyRows = 0
        return out
    }

    /// Accumulate cache invalidations until draw and return this snapshot's cluster mask.
    @discardableResult
    private func recordPendingRowChanges(sizeChanged: Bool, shift: Int, dirtyRows: UInt64, rows: Int) -> UInt64 {
        let changes = thurm_accumulate_rows(pendingDirtyRows, pendingShift, pendingFullRebuild,
                                            sizeChanged, shift, dirtyRows, rows)
        pendingDirtyRows = changes.dirty_rows
        pendingShift = changes.shift
        pendingFullRebuild = changes.full_rebuild
        return changes.cluster_dirty
    }

    /// Pulls the latest grid. Returns true when anything changed.
    func update(pane key: PaneKey) -> Bool {
        guard let client = Core.shared.client(for: key.host) else { return false }
        let pane = key.id
        var newInfo = thurm_grid_info()
        var ptr: UnsafePointer<thurm_cell>? = nil
        let lastGeneration: UInt64 = (valid && !forceNextUpdate) ? info.generation : 0
        guard thurm_grid_lock_for(client, pane, lastGeneration, &newInfo, &ptr) else { return false }
        defer { thurm_grid_unlock(client, pane) }
        if valid && !forceNextUpdate && newInfo.generation == info.generation && newInfo.cols == info.cols && newInfo.rows == info.rows {
            return false
        }
        let cols = Int(newInfo.cols)
        let rows = Int(newInfo.rows)
        let count = cols * rows
        let sizeChanged = !valid || forceNextUpdate || newInfo.cols != info.cols || newInfo.rows != info.rows
        if pendingPreviousGrid == nil && valid && !forceNextUpdate && (newInfo.cols != info.cols || newInfo.rows != info.rows) {
            pendingPreviousGrid = ResizeGridSnapshotData(
                info: info,
                cells: cells,
                rowClusters: rowClusters,
                links: links,
                images: images
            )
        }

        if cells.count != count {
            cells = [thurm_cell](repeating: thurm_cell(), count: count)
        }
        if let src = ptr, count > 0 {
            // Only rows that changed since the last lock; a scroll or resize moves everything.
            let mask: UInt64 = sizeChanged || newInfo.shift != 0 ? UInt64.max : newInfo.dirty_rows
            cells.withUnsafeMutableBufferPointer { dst in
                guard let base = dst.baseAddress else { return }
                if mask == UInt64.max {
                    base.update(from: src, count: count)
                    return
                }
                for r in 0..<rows where mask & (UInt64(1) << UInt64(min(r, 63))) != 0 {
                    (base + r * cols).update(from: src + r * cols, count: cols)
                }
            }
        }

        // Clusters: only re-query dirty rows.
        if sizeChanged || rowClusters.count != rows {
            rowClusters = [[Int: String]](repeating: [:], count: rows)
        } else if newInfo.shift != 0 {
            // Scrollback moved: keep the clusters of rows that only changed position.
            let shift = Int(newInfo.shift)
            let old = rowClusters
            rowClusters = (0..<rows).map { r in
                let src = r - shift
                return src >= 0 && src < rows ? old[src] : [:]
            }
        }
        let dirty = recordPendingRowChanges(sizeChanged: sizeChanged, shift: Int(newInfo.shift),
                                            dirtyRows: newInfo.dirty_rows, rows: rows)
        func isDirty(_ r: Int) -> Bool { dirty & (UInt64(1) << UInt64(min(r, 63))) != 0 }
        if dirty != 0 {
            for r in 0..<rows where isDirty(r) { rowClusters[r] = [:] }
            // All clusters in one call; keep the ones of dirty rows (clusters are rare).
            let total = thurm_grid_clusters(client, pane, nil, 0)
            if total > 0 {
                var list = [thurm_cluster](repeating: thurm_cluster(), count: total)
                let n = list.withUnsafeMutableBufferPointer { thurm_grid_clusters(client, pane, $0.baseAddress, total) }
                for item in list.prefix(min(n, total)) {
                    let r = Int(item.row)
                    guard r < rows, isDirty(r), let text = item.text else { continue }
                    rowClusters[r][Int(item.col)] = String(cString: text)
                }
            }
        }

        peekCells.removeAll(keepingCapacity: true)
        peekClusters = [:]
        if newInfo.has_peek {
            var peekPtr: UnsafePointer<thurm_cell>? = nil
            let n = thurm_grid_peek(client, pane, &peekPtr)
            if let peekPtr, n == cols {
                peekCells.append(contentsOf: UnsafeBufferPointer(start: peekPtr, count: n))
                for c in 0..<n where peekCells[c].ch > 32 {
                    if let s = thurm_grid_peek_cluster(client, pane, UInt16(c)) {
                        peekClusters[c] = String(cString: s)
                    }
                }
            }
        }

        // Hyperlinks.
        links.removeAll(keepingCapacity: true)
        if newInfo.link_count > 0 {
            for i in 0..<newInfo.link_count {
                if let s = thurm_grid_link(client, pane, UInt16(clamping: i)) {
                    links.append(String(cString: s))
                } else {
                    links.append("")
                }
            }
        }

        // Kitty image placements.
        if newInfo.image_count > 0 {
            var placements = [thurm_image_placement](repeating: thurm_image_placement(),
                                                     count: newInfo.image_count)
            let n = placements.withUnsafeMutableBufferPointer { buf -> Int in
                thurm_grid_images(client, pane, buf.baseAddress, buf.count)
            }
            if n < placements.count { placements.removeLast(placements.count - n) }
            images = placements
        } else {
            images.removeAll()
        }

        info = newInfo
        valid = true
        forceNextUpdate = false
        revision &+= 1
        return true
    }

    /// Forces the next `update(pane:)` to copy a full grid even when a fresh connection's
    /// generation matches the previous connection's last generation, while keeping the
    /// existing cells on screen until the new grid arrives.
    func invalidateGeneration() {
        forceNextUpdate = true
    }

    internal var isGenerationInvalidatedForTesting: Bool { forceNextUpdate }

    fileprivate func consumePendingPreviousGrid() -> ResizeGridSnapshotData? {
        let out = pendingPreviousGrid
        pendingPreviousGrid = nil
        return out
    }

    fileprivate func markFullRebuildForResize() {
        pendingFullRebuild = true
        pendingShift = 0
        pendingDirtyRows = UInt64.max
    }

    fileprivate func swapResizeData(_ other: inout ResizeGridSnapshotData) {
        swap(&info, &other.info)
        swap(&cells, &other.cells)
        swap(&rowClusters, &other.rowClusters)
        swap(&links, &other.links)
        swap(&images, &other.images)
    }

    /// Applies a full synthetic frame with explicit `dirty_rows` / `shift` metadata (tests).
    internal func applyTestFrame(info newInfo: thurm_grid_info,
                                 cells newCells: [thurm_cell],
                                 rowClusters newClusters: [[Int: String]]? = nil,
                                 peekCells newPeek: [thurm_cell] = [],
                                 peekClusters newPeekClusters: [Int: String] = [:]) {
        let rows = Int(newInfo.rows)
        let sizeChanged = !valid || newInfo.cols != info.cols || newInfo.rows != info.rows
        if pendingPreviousGrid == nil && valid && (newInfo.cols != info.cols || newInfo.rows != info.rows) {
            pendingPreviousGrid = ResizeGridSnapshotData(
                info: info,
                cells: cells,
                rowClusters: rowClusters,
                links: links,
                images: images
            )
        }
        cells = newCells
        if let newClusters {
            rowClusters = newClusters
        } else if sizeChanged || rowClusters.count != rows {
            rowClusters = Array(repeating: [:], count: rows)
        }
        peekCells = newPeek
        peekClusters = newPeekClusters
        recordPendingRowChanges(sizeChanged: sizeChanged, shift: Int(newInfo.shift),
                                dirtyRows: newInfo.dirty_rows, rows: rows)
        info = newInfo
        valid = true
        revision &+= 1
    }

    /// Clears the cached grid so the next `update` fetches a full snapshot.
    func reset() {
        info = thurm_grid_info()
        cells.removeAll(keepingCapacity: true)
        rowClusters.removeAll(keepingCapacity: true)
        links.removeAll(keepingCapacity: true)
        images.removeAll(keepingCapacity: true)
        peekCells.removeAll(keepingCapacity: true)
        peekClusters.removeAll(keepingCapacity: true)
        valid = false
        forceNextUpdate = false
        revision &+= 1
        pendingFullRebuild = true
        pendingShift = 0
        pendingDirtyRows = UInt64.max
        pendingPreviousGrid = nil
    }

    /// Shows plain text rows, `cols` cells wide, in place of a daemon's grid (tests).
    func show(lines: [String], cols: Int, fg: UInt32 = 0, bg: UInt32 = 0) {
        var newInfo = thurm_grid_info()
        newInfo.cols = UInt16(cols)
        newInfo.rows = UInt16(lines.count)
        newInfo.foreground = fg
        newInfo.background = bg
        if pendingPreviousGrid == nil && valid && (newInfo.cols != info.cols || newInfo.rows != info.rows) {
            pendingPreviousGrid = ResizeGridSnapshotData(
                info: info,
                cells: cells,
                rowClusters: rowClusters,
                links: links,
                images: images
            )
        }
        cells = lines.flatMap { line in
            let scalars = Array(line.unicodeScalars.prefix(cols))
            return (0..<cols).map { c in
                var cell = thurm_cell()
                cell.ch = c < scalars.count ? scalars[c].value : 32
                cell.fg = fg
                cell.bg = bg
                cell.ul = kNoColor
                if bg == newInfo.background { cell.flags |= CellFlag.defaultBackground }
                return cell
            }
        }
        rowClusters = Array(repeating: [:], count: lines.count)
        links = []
        info = newInfo
        valid = true
        revision &+= 1
        pendingFullRebuild = true
        pendingShift = 0
        pendingDirtyRows = UInt64.max
    }

    /// Sets Kitty image placements on a test snapshot (tests).
    func setImages(_ placements: [thurm_image_placement]) {
        images = placements
        revision &+= 1
    }

    func cell(col: Int, row: Int) -> thurm_cell? {
        guard valid, col >= 0, row >= 0, col < cols, row < rows else { return nil }
        return cells[row * cols + col]
    }

    /// Row text (spacers skipped) plus the column of every UTF-16 unit.
    func rowText(_ row: Int) -> (String, [Int]) {
        guard valid, row >= 0, row < rows else { return ("", []) }
        var units: [UniChar] = []
        var map: [Int] = []
        let clusters = row < rowClusters.count ? rowClusters[row] : [:]
        for c in 0..<cols {
            let cell = cells[row * cols + c]
            if (cell.flags & CellFlag.wideSpacer) != 0 { continue }
            var text = " "
            if (cell.flags & CellFlag.hidden) == 0 {
                if let cl = clusters[c] {
                    text = cl
                } else if cell.ch > 32, let us = Unicode.Scalar(cell.ch) {
                    text = String(Character(us))
                }
            }
            for u in text.utf16 {
                units.append(u)
                map.append(c)
            }
        }
        return (String(utf16CodeUnits: units, count: units.count), map)
    }
}

// MARK: - Color adjustments

/// How cell colors are adjusted before drawing (`[colors]`: improve_contrast, theme_palette,
/// blend_backgrounds, display_p3).
struct ColorAdjustments: Equatable, Sendable {
    /// WCAG contrast ratio text is raised to against its background; 1 = off.
    var minimumContrast: Double = 1
    /// The theme's 16 colors.
    var palette: [UInt32] = []
    /// Text colors that aren't the theme's map to the nearest `palette` color.
    var mapText = false
    /// Backgrounds programs paint, other than the theme's colors, are tinted with the theme
    /// background: screened over it in a dark theme, multiplied in a light one.
    var blendBackgrounds = false
    /// Colors are Display P3 values (the layer's color space), not sRGB.
    var displayP3 = false

    var isIdentity: Bool { minimumContrast <= 1 && !mapText && !blendBackgrounds }
}

/// Applies `ColorAdjustments`, caching results: a screen has few distinct color pairs.
final class ColorAdjuster: MacOSMainActor {
    private(set) var adjustments = ColorAdjustments()
    private var paletteLab: [SIMD3<Double>] = []
    private var themeColors: Set<UInt32> = []
    private var nearest: [UInt32: UInt32] = [:]
    private var contrasted: [UInt64: UInt32] = [:]
    private var blended: [UInt64: UInt32] = [:]

    func set(_ a: ColorAdjustments) {
        guard a != adjustments else { return }
        adjustments = a
        paletteLab = a.mapText ? a.palette.map { Self.oklab($0, p3: a.displayP3) } : []
        themeColors = Set(a.palette)
        nearest.removeAll()
        contrasted.removeAll()
        blended.removeAll()
    }

    /// The background to draw for a program's `bg` in a pane whose default is `themeBackground`.
    func background(_ bg: UInt32, themeBackground: UInt32) -> UInt32 {
        guard adjustments.blendBackgrounds, bg != themeBackground, !themeColors.contains(bg) else { return bg }
        let key = UInt64(bg) << 32 | UInt64(themeBackground)
        if let hit = blended[key] { return hit }
        if blended.count > 4096 { blended.removeAll() }
        let dark = Self.luminance(themeBackground, p3: adjustments.displayP3) < 0.5
        let (r, g, b) = Self.channels(bg)
        let (tr, tg, tb) = Self.channels(themeBackground)
        func mix(_ a: Int, _ t: Int) -> UInt32 { UInt32(dark ? a + t - a * t / 255 : a * t / 255) }
        let out = mix(r, tr) << 16 | mix(g, tg) << 8 | mix(b, tb)
        blended[key] = out
        return out
    }

    /// The color to draw text `fg` in over `bg`. `themed`: `fg` is the default foreground or a
    /// theme color already, so only contrast applies.
    func text(_ fg: UInt32, over bg: UInt32, themed: Bool) -> UInt32 {
        var c = fg
        if !themed && !paletteLab.isEmpty { c = nearestThemeColor(c) }
        if adjustments.minimumContrast > 1 {
            let key = UInt64(c) << 32 | UInt64(bg)
            if let hit = contrasted[key] { return hit }
            if contrasted.count > 4096 { contrasted.removeAll() }
            let out = Self.contrasted(c, over: bg, minimum: adjustments.minimumContrast, p3: adjustments.displayP3)
            contrasted[key] = out
            c = out
        }
        return c
    }

    private func nearestThemeColor(_ c: UInt32) -> UInt32 {
        if let hit = nearest[c] { return hit }
        if nearest.count > 4096 { nearest.removeAll() }
        let lab = Self.oklab(c, p3: adjustments.displayP3)
        var best = c
        var bestDistance = Double.infinity
        for (i, p) in paletteLab.enumerated() {
            let d = p - lab
            let distance = (d * d).sum()
            if distance < bestDistance {
                bestDistance = distance
                best = adjustments.palette[i]
            }
        }
        nearest[c] = best
        return best
    }

    // MARK: Color math (as Rex does it)

    nonisolated private static let linear: [Double] = (0..<256).map {
        let v = Double($0) / 255
        return v <= 0.04045 ? v / 12.92 : pow((v + 0.055) / 1.055, 2.4)
    }

    nonisolated private static func channels(_ c: UInt32) -> (Int, Int, Int) {
        (Int((c >> 16) & 0xFF), Int((c >> 8) & 0xFF), Int(c & 0xFF))
    }

    /// Relative luminance, with the weights of the color space's primaries.
    nonisolated static func luminance(_ c: UInt32, p3: Bool) -> Double {
        let (r, g, b) = channels(c)
        return p3 ? 0.2290 * linear[r] + 0.6917 * linear[g] + 0.0793 * linear[b]
            : 0.2126 * linear[r] + 0.7152 * linear[g] + 0.0722 * linear[b]
    }

    nonisolated private static func ratio(_ a: Double, _ b: Double) -> Double {
        (max(a, b) + 0.05) / (min(a, b) + 0.05)
    }

    /// `fg`, or the color nearest it (moved toward black or white) with at least `minimum`
    /// contrast over `bg`; black or white when neither direction gets there.
    nonisolated static func contrasted(_ fg: UInt32, over bg: UInt32, minimum: Double, p3: Bool) -> UInt32 {
        guard minimum > 1 else { return fg }
        let lb = luminance(bg, p3: p3)
        if ratio(luminance(fg, p3: p3), lb) >= minimum { return fg }
        let darkest = ratio(0, lb)
        let lightest = ratio(1, lb)
        if minimum > darkest && minimum > lightest { return darkest < lightest ? 0xFFFFFF : 0 }
        let (r, g, b) = channels(fg)
        // The smallest move toward `target` that reaches the contrast, by bisection.
        func toward(_ target: Int) -> UInt32 {
            var found = UInt32(target << 16 | target << 8 | target)
            var lo = 0.0, hi = 1.0
            for _ in 0..<12 {
                let t = (lo + hi) / 2
                func mix(_ v: Int) -> UInt32 { UInt32((Double(v) + Double(target - v) * t).rounded()) }
                let c = mix(r) << 16 | mix(g) << 8 | mix(b)
                if ratio(luminance(c, p3: p3), lb) < minimum {
                    lo = t
                } else {
                    found = c
                    hi = t
                }
            }
            return found
        }
        func distance(_ c: UInt32) -> Int {
            let (cr, cg, cb) = channels(c)
            return (cr - r) * (cr - r) + (cg - g) * (cg - g) + (cb - b) * (cb - b)
        }
        let dark = minimum <= darkest ? toward(0) : nil
        let light = minimum <= lightest ? toward(255) : nil
        switch (dark, light) {
        case let (d?, l?): return distance(l) < distance(d) ? l : d
        case let (d?, nil): return d
        case let (nil, l?): return l
        default: return fg
        }
    }

    /// Oklab of a color; Display P3 colors are taken to linear sRGB first.
    nonisolated static func oklab(_ c: UInt32, p3: Bool) -> SIMD3<Double> {
        let (ri, gi, bi) = channels(c)
        var (r, g, b) = (linear[ri], linear[gi], linear[bi])
        if p3 {
            (r, g, b) = (1.224940176 * r - 0.224940176 * g,
                         -0.042056955 * r + 1.042056955 * g,
                         -0.019637555 * r - 0.078636046 * g + 1.0982736 * b)
        }
        let l = cbrt(0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b)
        let m = cbrt(0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b)
        let s = cbrt(0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b)
        return SIMD3(0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
                     1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
                     0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s)
    }
}

// MARK: - Renderer

/// One vacated row captured from the previous snapshot to fill the exposed top/bottom edge
/// while a TUI scroll band eases back to zero.
struct BandScrollEdgeRow: Sendable {
    /// Grid row index where this vacated row sits before applying `offsetY`
    /// (`< topRow` when easing downward, `>= bottomRow` when easing upward).
    var row: Int
    var cells: [thurm_cell]
    var clusters: [Int: String]
}

/// Clipped sub-region vertical pixel offset for smooth-easing TUI scrolls (used on iOS;
/// `nil` on macOS so desktop rendering takes the unchanged single-pass path).
struct BandScrollParams: Sendable {
    /// Row range `[topRow, bottomRow)` shifted vertically by `offsetY` inside its clip rect.
    var topRow: Int
    var bottomRow: Int
    /// Column range `[leftCol, rightCol)` shifted vertically (`0..<cols` for full width).
    var leftCol: Int
    var rightCol: Int
    /// Vertical pixel offset applied to the band (`> 0` shifts downward, `< 0` upward).
    var offsetY: Float
    /// Vacated rows from the previous snapshot drawn into the exposed edge inside the clip rect.
    var edgeRows: [BandScrollEdgeRow] = []
}

struct CopyPulseSpan: Equatable, Sendable {
    let row: Int
    let startCol: Int
    let endCol: Int
}

/// One predicted cell rendered transiently on top of the committed grid before remote echo arrives.
struct LocalEchoCell: Equatable, Sendable {
    var col: Int
    /// Unicode scalar to draw, or `0` to blank the cell for speculative backspace/erase.
    var scalar: UInt32
    /// Draw a subtle Mosh-style underline until confirmed by the remote host.
    var underlined: Bool
}

/// Optional single-row predictive local echo overlay (used on iOS; `nil` on macOS).
struct LocalEchoOverlay: Equatable, Sendable {
    var row: Int
    var cells: [LocalEchoCell]
    /// Speculative cursor column on `row`, clamped to `0..<cols`.
    var cursorCol: Int
}

/// Everything besides the grid that affects a frame.
struct RenderParams: MacOSMainActor {
    var pane: PaneKey
    var shaper: FontShaper
    var padX: Int
    var padY: Int
    var viewportWidth: Int
    var viewportHeight: Int
    /// View is first responder of the key window (solid cursor); hollow otherwise.
    var focused: Bool
    /// Blink phase.
    var cursorOn: Bool
    var cursorThickness: Int
    /// Unfocused split dimming (0...1).
    var dim: Float
    /// The dim's fill: the default background scaled by this (`ChromePalette.dimFill`).
    var dimFill: Float
    /// Visual bell flash (0...1).
    var flash: Float
    var opacity: Float
    var themeBackground: UInt32
    var themeForeground: UInt32
    /// Hyperlink id (cell.link) hovered with Cmd, 0 = none.
    var hoverLink: UInt16
    /// Plain URL hovered with Cmd: row and column range (inclusive).
    var hoverSpan: (row: Int, start: Int, end: Int)?
    /// Smooth scrolling: content moved down by this many pixels (0 ..< cell height), with the
    /// peek row drawn above row 0.
    var scrollY: Float = 0
    var colors = ColorAdjustments()
    /// Edge-cell background extension into window padding (`off`, `automatic` in alt-screen, `always`).
    var paddingExtend: PaddingExtendMode = .automatic
    /// Strategy used when `paddingExtend` is active.
    var paddingExtendStyle: PaddingExtendStyle = .edgeCells
    /// Linear-space perceptual glyph coverage gamma correction.
    var linearBlending: Bool = false
    /// Selection highlight corner radius in pixels (0 = square; clamped in shader).
    var selectionCornerRadius: Float = 6.0
    /// Normalized copy pulse sweep progress (`0..<1` while animating, `< 0` when idle).
    var copyPulseProgress: Float = -1
    /// Copy pulse intensity (`1` when active, `0` when disabled or Reduce Motion is on).
    var copyPulseIntensity: Float = 0
    /// Transient cell spans kept highlighted while a Copy Mode yank pulse animates.
    var transientPulseSpans: [CopyPulseSpan] = []
    /// Normalized smooth-resize reflow progress (`0..<1` while transitioning, `< 0` when idle).
    var smoothResizeProgress: Float = -1
    /// The macOS layer supplies the base background, including outside a resizing drawable.
    /// Leave the Metal clear transparent there; iOS keeps drawing its background in Metal.
    var backgroundInLayer = false
    /// Optional cursor shape override (`CursorShapeCode.*`); nil uses the terminal's own shape.
    var cursorShapeOverride: UInt8? = nil
    /// Optional clipped sub-region vertical scroll easing for TUI apps (iOS).
    var bandScroll: BandScrollParams? = nil
    /// Anchor primary-screen output to the bottom of the viewport when fewer rows are used.
    var terminalAnchorBottom: Bool = false
    #if os(macOS)
    var onSubmit: (@MainActor (_ commands: MTLCommandBuffer, _ drawable: any CAMetalDrawable) -> Void)? = nil
    #else
    var onSubmit: ((_ commands: MTLCommandBuffer, _ drawable: any CAMetalDrawable) -> Void)? = nil
    #endif
    /// Semantic command blocks (OSC 133/633) for gutter rails, duration badges, and fold summaries.
    var commandBlocks: [CommandBlockInfo] = []
    /// Command block currently hovered in the gutter/summary row, if any.
    var hoveredBlockId: UInt64? = nil
    /// When command block left gutter rails render (`quiet`, `always`, or `off`).
    var commandBlocksGutter: CommandBlockGutterMode = .quiet
    /// Whether right-aligned duration & exit-code badges render on finished prompt rows.
    var commandBlocksBadges: Bool = true
    /// Optional single-row predictive local echo overlay (iOS).
    var localEcho: LocalEchoOverlay? = nil
    /// Optional pixel-space `(x, y, w, h)` override for smooth cursor glide.
    var cursorRectOverride: SIMD4<Float>? = nil
    /// Optional Metal render pipeline for an in-pass cursor trail shader.
    var cursorTrailPipeline: MTLRenderPipelineState? = nil
    /// Optional uniforms paired with `cursorTrailPipeline`.
    var cursorTrailUniforms: CursorShaderUniforms? = nil
}

private extension thurm_command_shape {
    nonisolated var rect: SIMD4<Float> { SIMD4(x, y, w, h) }
}

/// Pure, platform-agnostic geometry & layout helpers for non-invasive command block rendering.
/// Grid cell origins (`padX + col * fcw`) are never altered; gutter rails live inside left padding
/// (or the leftmost 2-2.5px edge when `padX` is narrow) and right-aligned duration/exit pills
/// never overlap prompt or RPROMPT text.
enum CommandBlockRenderLayout {
    struct GutterGeometry: Equatable, Sendable {
        let railX: Float
        let railWidth: Float
    }

    struct PillPlacement: Equatable, Sendable {
        let rect: SIMD4<Float>
        let textX: Float
        let cornerRadius: Float
    }

    struct FoldSummaryLayout: Equatable, Sendable {
        let stripRect: SIMD4<Float>
        let stripRadius: Float
        let pillRect: SIMD4<Float>?
        let textX: Float
        let pillRadius: Float
        let label: String
    }

    nonisolated static func gutterGeometry(padX: Int, cellWidth: Float, viewportWidth: Int) -> GutterGeometry {
        let gutter = thurm_command_gutter_layout(Float(padX), Float(viewportWidth))
        return GutterGeometry(railX: gutter.x, railWidth: gutter.width)
    }

    nonisolated static func railPlacement(
        gutter: GutterGeometry, rows: ClosedRange<Int>, top: Float, bottom: Float,
        scrollY: Float, cellHeight: Float
    ) -> (rect: SIMD4<Float>, radius: Float)? {
        let bounds = thurm_command_gutter(x: gutter.railX, width: gutter.railWidth)
        let rail = thurm_command_rail(bounds, top, bottom, scrollY, cellHeight, rows.lowerBound, rows.upperBound)
        return rail.h > 0 ? (rail.rect, rail.radius) : nil
    }

    nonisolated static func shouldShowGutter(
        block: CommandBlockInfo,
        hoveredBlockId: UInt64?,
        mode: CommandBlockGutterMode = .quiet
    ) -> Bool {
        switch mode {
        case .off:
            return false
        case .quiet:
            if hoveredBlockId == block.id { return true }
            if block.folded && block.hiddenOutputLines > 0 { return true }
            if let code = block.exitCode, code != 0 { return true }
            return false
        case .always:
            if hoveredBlockId == block.id { return true }
            if block.folded && block.hiddenOutputLines > 0 { return true }
            if block.phase == .running { return true }
            if let code = block.exitCode, code != 0 { return true }
            if (block.durationMs ?? 0) >= CommandBlockDurationFormatter.minimumDisplayMilliseconds { return true }
            return block.totalOutputLines >= 2
        }
    }

    nonisolated static func visibleRowRange(block: CommandBlockInfo, rows: Int, hasPeek: Bool) -> ClosedRange<Int>? {
        guard rows > 0 else { return nil }
        guard block.viewportPromptRow != nil || block.viewportEndRow != nil else { return nil }
        let minRow = hasPeek ? -1 : 0
        if let s = block.viewportPromptRow, s >= rows { return nil }
        if let e = block.viewportEndRow, e < minRow { return nil }
        let visStart = max(minRow, block.viewportPromptRow ?? minRow)
        let visEnd = min(rows - 1, block.viewportEndRow ?? (rows - 1))
        guard visStart <= visEnd else { return nil }
        return visStart...visEnd
    }

    /// Exclusive end column (`0...cols`) of visible text or custom-background cells on `row`.
    /// Uses `snapshot.rowText(row)` so SGR 8 `CellFlag.hidden` cells are blanked before measuring.
    #if os(macOS)
    @MainActor
    #endif
    static func occupiedEndColumn(snapshot: GridSnapshot, row: Int) -> Int {
        guard snapshot.valid, row >= 0, row < snapshot.rows, snapshot.cols > 0 else {
            return snapshot.cols
        }
        let cols = snapshot.cols
        let (text, colMap) = snapshot.rowText(row)
        let utf16 = Array(text.utf16)
        let count = min(utf16.count, colMap.count)
        var lastCol = -1
        for i in stride(from: count - 1, through: 0, by: -1) {
            let u = utf16[i]
            if u != 32 && u != 9 && u != 0 {
                lastCol = colMap[i]
                break
            }
        }
        var occupiedEnd = 0
        if lastCol >= 0 {
            let cell = snapshot.cell(col: lastCol, row: row)
            let isWide = (cell.map { ($0.flags & CellFlag.wide) != 0 }) ?? false
            occupiedEnd = min(cols, lastCol + (isWide ? 2 : 1))
        }
        for c in stride(from: cols - 1, through: occupiedEnd, by: -1) {
            if let cell = snapshot.cell(col: c, row: row),
               (cell.flags & CellFlag.defaultBackground) == 0 {
                occupiedEnd = max(occupiedEnd, c + 1)
                break
            }
        }
        for placement in snapshot.images {
            let startRow = Int(placement.row)
            let spanRows = max(1, Int(placement.rows))
            if row >= startRow && row < startRow + spanRows {
                let endCol = min(cols, Int(placement.col) + max(1, Int(placement.cols)))
                occupiedEnd = max(occupiedEnd, endCol)
            }
        }
        return occupiedEnd
    }

    nonisolated static func rightBadgePlacement(
        promptRow: Int,
        labelScalarCount: Int,
        occupiedEndCol: Int,
        cols: Int,
        rows: Int,
        padX: Float,
        padY: Float,
        cellWidth: Float,
        cellHeight: Float,
        scrollY: Float,
        anchorY: Float,
        viewportWidth: Float
    ) -> PillPlacement? {
        guard promptRow >= 0, promptRow < rows, cols > 0, labelScalarCount > 0,
              cellWidth > 0, cellHeight > 0, viewportWidth > 0 else {
            return nil
        }
        let grid = thurm_command_grid(pad_x: padX, pad_y: padY, cell_w: cellWidth, cell_h: cellHeight,
                                      scroll_y: scrollY, anchor_y: anchorY, width: viewportWidth, cols: cols)
        let badge = thurm_command_badge(grid, promptRow, labelScalarCount, occupiedEndCol)
        guard badge.w > 0 else { return nil }
        return PillPlacement(rect: badge.rect, textX: badge.text_x, cornerRadius: badge.radius)
    }

    nonisolated static func foldSummaryLabel(hiddenLines: UInt32, maxCols: Int) -> String {
        let full = "▸ \(hiddenLines) \(hiddenLines == 1 ? "line" : "lines") folded"
        if maxCols >= full.unicodeScalars.count {
            return full
        }
        let medium = "▸ \(hiddenLines) folded"
        if maxCols >= medium.unicodeScalars.count {
            return medium
        }
        let compact = "▸ \(hiddenLines)L"
        if maxCols >= compact.unicodeScalars.count {
            return compact
        }
        return String(compact.unicodeScalars.prefix(max(0, maxCols)).map(Character.init))
    }

    nonisolated static func foldSummaryLayout(
        summaryRow: Int,
        hiddenLines: UInt32,
        cols: Int,
        rows: Int,
        hasPeek: Bool,
        padX: Float,
        padY: Float,
        cellWidth: Float,
        cellHeight: Float,
        scrollY: Float,
        anchorY: Float,
        viewportWidth: Float
    ) -> FoldSummaryLayout? {
        let minRow = hasPeek ? -1 : 0
        guard summaryRow >= minRow, summaryRow < rows, cols > 0, hiddenLines > 0,
              cellWidth > 0, cellHeight > 0, viewportWidth > 0 else {
            return nil
        }
        let grid = thurm_command_grid(pad_x: padX, pad_y: padY, cell_w: cellWidth, cell_h: cellHeight,
                                      scroll_y: scrollY, anchor_y: anchorY, width: viewportWidth, cols: cols)
        let fold = thurm_command_strip(grid, summaryRow)
        guard fold.strip.w > 0 else { return nil }
        let label = fold.max_cols >= 4 ? foldSummaryLabel(hiddenLines: hiddenLines, maxCols: fold.max_cols) : ""
        let pill = label.isEmpty ? nil : thurm_command_pill(grid, summaryRow, label.unicodeScalars.count)
        return FoldSummaryLayout(stripRect: fold.strip.rect, stripRadius: fold.strip.radius,
                                 pillRect: pill?.rect, textX: pill?.text_x ?? fold.strip.x,
                                 pillRadius: pill?.radius ?? 0, label: label)
    }
}

/// Process-shared Kitty image texture budget and cache shared across all `TerminalRenderer`s.
///
/// Entries are keyed by `(owner: ObjectIdentifier, image: UInt32)` so multiple panes share one
/// memory cap while grace-period pruning only expires idle entries belonging to the drawing
/// renderer. Metal texture allocations, pixel uploads, and texture deallocations always happen
/// outside the cache lock.
final class ImageTextureCache: @unchecked Sendable {
    static let shared = ImageTextureCache(cap: TerminalRenderer.imageTextureBudget)

    struct Key: Hashable, Sendable {
        let owner: ObjectIdentifier
        let image: UInt32
    }

    struct CachedImage {
        var serial: UInt64
        var texture: MTLTexture
        var origWidth: UInt32
        var origHeight: UInt32
        var lastUsed: CFTimeInterval
        let bytes: Int

        init(serial: UInt64, texture: MTLTexture, origWidth: UInt32, origHeight: UInt32,
             lastUsed: CFTimeInterval) {
            self.serial = serial
            self.texture = texture
            self.origWidth = origWidth
            self.origHeight = origHeight
            self.lastUsed = lastUsed
            self.bytes = texture.width * texture.height * 4
        }
    }

    /// An oversized image's texture, filled `nextRow` rows so far, from a `srcWidth`×`srcHeight`
    /// source first seen at serial `startSerial`. A replacement of the same size carries on in
    /// the same texture (`mixed`): rows done are kept, so a stream of replacements can't keep
    /// restarting it and nothing ever shows.
    struct PendingDownscale {
        var startSerial: UInt64
        var mixed: Bool
        var srcWidth: UInt32
        var srcHeight: UInt32
        var texture: MTLTexture
        var nextRow: Int
        var lastUsed: CFTimeInterval
        let bytes: Int

        init(startSerial: UInt64, mixed: Bool, srcWidth: UInt32, srcHeight: UInt32,
             texture: MTLTexture, nextRow: Int, lastUsed: CFTimeInterval) {
            self.startSerial = startSerial
            self.mixed = mixed
            self.srcWidth = srcWidth
            self.srcHeight = srcHeight
            self.texture = texture
            self.nextRow = nextRow
            self.lastUsed = lastUsed
            self.bytes = texture.width * texture.height * 4
        }
    }

    struct Admission: Sendable {
        let owner: ObjectIdentifier
        let replacing: UInt32?
        let reservedDelta: Int
        let epoch: UInt64
    }

    let cap: Int
    private let lock = NSLock()
    private var images: [Key: CachedImage] = [:]
    private var pendingDownscales: [Key: PendingDownscale] = [:]
    private var pinnedImages: [Key: Int] = [:]
    private var pinnedPending: [Key: Int] = [:]
    private var ownerEpochs: [ObjectIdentifier: UInt64] = [:]
    private var _residentBytes = 0
    private var reservedBytes = 0

    init(cap: Int) {
        self.cap = max(0, cap)
    }

    var residentBytes: Int {
        lock.lock()
        defer { lock.unlock() }
        return _residentBytes
    }

    var imageCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return images.count
    }

    var pendingDownscaleCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return pendingDownscales.count
    }

    func hasImage(owner: ObjectIdentifier, image: UInt32) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        return images[Key(owner: owner, image: image)] != nil
    }

    func hasPendingDownscale(owner: ObjectIdentifier, image: UInt32) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        return pendingDownscales[Key(owner: owner, image: image)] != nil
    }

    func touch(owner: ObjectIdentifier, images ids: [UInt32], now: CFTimeInterval) {
        guard !ids.isEmpty else { return }
        lock.lock()
        for id in ids {
            let key = Key(owner: owner, image: id)
            images[key]?.lastUsed = now
            pendingDownscales[key]?.lastUsed = now
        }
        lock.unlock()
    }

    func touchAndGetImage(owner: ObjectIdentifier, image: UInt32, now: CFTimeInterval) -> CachedImage? {
        let key = Key(owner: owner, image: image)
        lock.lock()
        images[key]?.lastUsed = now
        let entry = images[key]
        lock.unlock()
        return entry
    }

    func dropPendingDownscale(owner: ObjectIdentifier, image: UInt32) {
        let key = Key(owner: owner, image: image)
        var released: [MTLTexture] = []
        lock.lock()
        if pinnedPending[key, default: 0] == 0, let removed = pendingDownscales.removeValue(forKey: key) {
            _residentBytes -= removed.bytes
            released.append(removed.texture)
        }
        lock.unlock()
        withExtendedLifetime(released) {}
    }

    /// Makes room for a new texture of `bytes` under `cap`, evicting least recently used
    /// entries across all owners with `lastUsed < now` (never entries with `lastUsed >= now`).
    /// When `replacing` is provided, an existing `images[(owner, replacing)]` entry is excluded
    /// from the eviction candidate total so replacing a visible texture when the budget is full
    /// succeeds, while preserving that texture until `commitImage` replaces it.
    func admit(owner: ObjectIdentifier, bytes: Int, replacing: UInt32?, now: CFTimeInterval) -> Admission? {
        guard bytes >= 0, bytes <= cap else { return nil }
        let replaceKey = replacing.map { Key(owner: owner, image: $0) }
        var released: [MTLTexture] = []
        lock.lock()

        let count = images.count + pendingDownscales.count
        guard count <= Int(THURM_IMAGE_EVICTION_LIMIT) else {
            lock.unlock()
            return nil
        }
        var keys: [Key] = []
        var entries: [thurm_texture_entry] = []
        keys.reserveCapacity(count)
        entries.reserveCapacity(count)
        for (key, entry) in images {
            keys.append(key)
            entries.append(thurm_texture_entry(bytes: entry.bytes, last_used: entry.lastUsed,
                                               pending: false, pinned: pinnedImages[key, default: 0] > 0,
                                               matches: key == replaceKey))
        }
        for (key, entry) in pendingDownscales {
            keys.append(key)
            entries.append(thurm_texture_entry(bytes: entry.bytes, last_used: entry.lastUsed,
                                               pending: true, pinned: pinnedPending[key, default: 0] > 0,
                                               matches: key == replaceKey))
        }
        var indices = [Int](repeating: 0, count: count)
        let plan = thurm_render_image_reserve(bytes, reservedBytes, entries, count, cap, now, &indices)
        guard plan.count >= 0, plan.count <= count else {
            lock.unlock()
            return nil
        }
        for index in indices.prefix(plan.count) {
            let key = keys[index]
            if entries[index].pending {
                if let removed = pendingDownscales.removeValue(forKey: key) {
                    _residentBytes -= removed.bytes
                    released.append(removed.texture)
                }
            } else if let removed = images.removeValue(forKey: key) {
                _residentBytes -= removed.bytes
                released.append(removed.texture)
            }
        }
        reservedBytes += plan.delta
        if plan.pin_replacement, let replaceKey {
            pinnedImages[replaceKey, default: 0] += 1
        }
        let epoch = ownerEpochs[owner, default: 0]
        lock.unlock()
        withExtendedLifetime(released) {}
        return Admission(owner: owner, replacing: plan.pin_replacement ? replacing : nil,
                         reservedDelta: plan.delta, epoch: epoch)
    }

    func cancelAdmission(_ admission: Admission) {
        lock.lock()
        reservedBytes -= admission.reservedDelta
        if let replacing = admission.replacing {
            let key = Key(owner: admission.owner, image: replacing)
            let count = pinnedImages[key, default: 0] - 1
            if count > 0 { pinnedImages[key] = count } else { pinnedImages.removeValue(forKey: key) }
        }
        lock.unlock()
    }

    func commitImage(_ entry: CachedImage, for image: UInt32, admission: Admission) {
        let key = Key(owner: admission.owner, image: image)
        var released: [MTLTexture] = []
        lock.lock()
        reservedBytes -= admission.reservedDelta
        if let replacing = admission.replacing {
            let rKey = Key(owner: admission.owner, image: replacing)
            let count = pinnedImages[rKey, default: 0] - 1
            if count > 0 { pinnedImages[rKey] = count } else { pinnedImages.removeValue(forKey: rKey) }
        }
        if ownerEpochs[admission.owner, default: 0] == admission.epoch {
            if let old = images.updateValue(entry, forKey: key) {
                _residentBytes -= old.bytes
                released.append(old.texture)
            }
            _residentBytes += entry.bytes
        } else {
            released.append(entry.texture)
        }
        lock.unlock()
        withExtendedLifetime(released) {}
    }

    func commitPendingDownscale(_ pending: PendingDownscale, for image: UInt32, admission: Admission) {
        let key = Key(owner: admission.owner, image: image)
        var released: [MTLTexture] = []
        lock.lock()
        reservedBytes -= admission.reservedDelta
        if let replacing = admission.replacing {
            let rKey = Key(owner: admission.owner, image: replacing)
            let count = pinnedImages[rKey, default: 0] - 1
            if count > 0 { pinnedImages[rKey] = count } else { pinnedImages.removeValue(forKey: rKey) }
        }
        if ownerEpochs[admission.owner, default: 0] == admission.epoch {
            if let old = pendingDownscales.updateValue(pending, forKey: key) {
                _residentBytes -= old.bytes
                if old.texture !== pending.texture {
                    released.append(old.texture)
                }
            }
            _residentBytes += pending.bytes
        } else {
            released.append(pending.texture)
        }
        lock.unlock()
        withExtendedLifetime(released) {}
    }

    func checkoutPendingDownscale(owner: ObjectIdentifier, image: UInt32,
                                  srcWidth: UInt32, srcHeight: UInt32,
                                  dstWidth: Int, dstHeight: Int,
                                  now: CFTimeInterval) -> (pending: PendingDownscale, epoch: UInt64)? {
        let key = Key(owner: owner, image: image)
        var released: [MTLTexture] = []
        lock.lock()
        guard var existing = pendingDownscales[key] else {
            lock.unlock()
            return nil
        }
        if existing.srcWidth == srcWidth && existing.srcHeight == srcHeight
            && existing.texture.width == dstWidth && existing.texture.height == dstHeight {
            existing.lastUsed = now
            pendingDownscales[key] = existing
            pinnedPending[key, default: 0] += 1
            let epoch = ownerEpochs[owner, default: 0]
            lock.unlock()
            return (existing, epoch)
        }
        if pinnedPending[key, default: 0] == 0, let removed = pendingDownscales.removeValue(forKey: key) {
            _residentBytes -= removed.bytes
            released.append(removed.texture)
        }
        lock.unlock()
        withExtendedLifetime(released) {}
        return nil
    }

    func savePendingDownscale(_ pending: PendingDownscale, for image: UInt32,
                              owner: ObjectIdentifier, epoch: UInt64) {
        let key = Key(owner: owner, image: image)
        var released: [MTLTexture] = []
        lock.lock()
        let pinCount = pinnedPending[key, default: 0] - 1
        if pinCount > 0 { pinnedPending[key] = pinCount } else { pinnedPending.removeValue(forKey: key) }
        if ownerEpochs[owner, default: 0] == epoch {
            if let old = pendingDownscales.updateValue(pending, forKey: key) {
                _residentBytes -= old.bytes
                if old.texture !== pending.texture {
                    released.append(old.texture)
                }
            }
            _residentBytes += pending.bytes
        } else {
            released.append(pending.texture)
        }
        lock.unlock()
        withExtendedLifetime(released) {}
    }

    func promotePendingDownscale(_ entry: CachedImage, for image: UInt32,
                                 owner: ObjectIdentifier, epoch: UInt64) {
        let key = Key(owner: owner, image: image)
        var released: [MTLTexture] = []
        lock.lock()
        let pinCount = pinnedPending[key, default: 0] - 1
        if pinCount > 0 { pinnedPending[key] = pinCount } else { pinnedPending.removeValue(forKey: key) }
        if let pending = pendingDownscales.removeValue(forKey: key) {
            _residentBytes -= pending.bytes
            if pending.texture !== entry.texture {
                released.append(pending.texture)
            }
        }
        if ownerEpochs[owner, default: 0] == epoch {
            if let old = images.updateValue(entry, forKey: key) {
                _residentBytes -= old.bytes
                released.append(old.texture)
            }
            _residentBytes += entry.bytes
        } else {
            released.append(entry.texture)
        }
        lock.unlock()
        withExtendedLifetime(released) {}
    }

    /// Expires entries of `owner` only whose `now - lastUsed >= grace`. Other renderers' entries
    /// stay cached until their own grace check or LRU eviction when the shared cap is reached.
    func prune(owner: ObjectIdentifier, now: CFTimeInterval, grace: CFTimeInterval) {
        var released: [MTLTexture] = []
        lock.lock()
        let expiredImages = images.compactMap { (key, entry) -> Key? in
            guard key.owner == owner, pinnedImages[key, default: 0] == 0,
                  now - entry.lastUsed >= grace else { return nil }
            return key
        }
        for key in expiredImages {
            if let removed = images.removeValue(forKey: key) {
                _residentBytes -= removed.bytes
                released.append(removed.texture)
            }
        }
        let expiredPending = pendingDownscales.compactMap { (key, entry) -> Key? in
            guard key.owner == owner, pinnedPending[key, default: 0] == 0,
                  now - entry.lastUsed >= grace else { return nil }
            return key
        }
        for key in expiredPending {
            if let removed = pendingDownscales.removeValue(forKey: key) {
                _residentBytes -= removed.bytes
                released.append(removed.texture)
            }
        }
        lock.unlock()
        withExtendedLifetime(released) {}
    }

    /// Removes every entry owned by `owner`. Pass `retire: true` from `TerminalRenderer.deinit`.
    func removeAll(owner: ObjectIdentifier, retire: Bool = false) {
        var released: [MTLTexture] = []
        lock.lock()
        if retire {
            ownerEpochs.removeValue(forKey: owner)
        } else {
            ownerEpochs[owner, default: 0] &+= 1
        }
        let imageKeys = images.keys.filter { $0.owner == owner }
        for key in imageKeys {
            if let removed = images.removeValue(forKey: key) {
                _residentBytes -= removed.bytes
                released.append(removed.texture)
            }
        }
        let pendingKeys = pendingDownscales.keys.filter { $0.owner == owner }
        for key in pendingKeys {
            if let removed = pendingDownscales.removeValue(forKey: key) {
                _residentBytes -= removed.bytes
                released.append(removed.texture)
            }
        }
        lock.unlock()
        withExtendedLifetime(released) {}
    }
}

enum ImageLookup {
    case ready(ImageTextureCache.CachedImage)
    /// An earlier version, shown while the current one is still being prepared.
    case stale(ImageTextureCache.CachedImage)
    case missing
    /// A texture couldn't be had (allocation failed, or over the memory cap): retried after a
    /// backoff, showing the earlier version meanwhile if there is one.
    case retryLater(ImageTextureCache.CachedImage?)
    case invalid
}

struct ImageProvider: MacOSMainActor {
    #if os(macOS)
    typealias SerialLookup = @MainActor (_ pane: PaneKey, _ image: UInt32) -> UInt64?
    typealias PixelReader = @MainActor (_ pane: PaneKey, _ image: UInt32,
                                        _ body: (UInt32, UInt32, UnsafePointer<UInt8>?) -> ImageLookup) -> ImageLookup?
    #else
    typealias SerialLookup = (_ pane: PaneKey, _ image: UInt32) -> UInt64?
    typealias PixelReader = (_ pane: PaneKey, _ image: UInt32,
                             _ body: (UInt32, UInt32, UnsafePointer<UInt8>?) -> ImageLookup) -> ImageLookup?
    #endif
    var serial: SerialLookup
    var withPixels: PixelReader

    static var live: ImageProvider {
        ImageProvider(
            serial: { key, image in
                guard let client = Core.shared.client(for: key.host) else { return nil }
                return thurm_image_serial(client, key.id, image)
            },
            withPixels: { key, image, body in
                guard let client = Core.shared.client(for: key.host) else { return nil }
                var width: UInt32 = 0
                var height: UInt32 = 0
                var pixels: UnsafePointer<UInt8>? = nil
                guard thurm_image_lock(client, key.id, image, &width, &height, &pixels) else { return nil }
                defer { thurm_image_unlock(client, key.id, image) }
                return body(width, height, pixels)
            }
        )
    }
}

final class TerminalRenderer: MacOSMainActor {
    let snapshot = GridSnapshot()
    private let colors = ColorAdjuster()
    private let imageCache: ImageTextureCache
    private let imageProvider: ImageProvider
    private let maxImageDim: Int
    private let maxSingleImageBytes: Int
    private let downsamplePixelsPerDraw: Int
    private let nowProvider: () -> CFTimeInterval
    private var ownerID: ObjectIdentifier { ObjectIdentifier(self) }

    convenience init(imageCache: ImageTextureCache = .shared) {
        self.init(imageCache: imageCache, imageProvider: .live)
    }

    internal init(imageCache: ImageTextureCache,
                  imageProvider: ImageProvider,
                  maxImageDim: Int = TerminalRenderer.maxImageTextureDim,
                  maxSingleImageBytes: Int = TerminalRenderer.maxSingleImageTextureBytes,
                  downsampleBudget: Int = TerminalRenderer.downsampleBudget,
                  now: @escaping () -> CFTimeInterval = { CACurrentMediaTime() }) {
        self.imageCache = imageCache
        self.imageProvider = imageProvider
        self.maxImageDim = maxImageDim
        self.maxSingleImageBytes = maxSingleImageBytes
        self.downsamplePixelsPerDraw = downsampleBudget
        self.nowProvider = now
    }

    deinit {
        imageCache.removeAll(owner: ObjectIdentifier(self), retire: true)
    }

    private var paddingBackgrounds: [QuadInstance] = []
    var paddingBackgroundRectsForTesting: [SIMD4<Float>] { paddingBackgrounds.map(\.rect) }
    private var backgrounds: [QuadInstance] = []
    private var selectionQuads: [QuadInstance] = []
    private var cursorUnder: [QuadInstance] = []
    private var glyphQuads: [QuadInstance] = []
    private var decorations: [QuadInstance] = []
    private var cursorOver: [QuadInstance] = []
    private var bandBackgrounds: [QuadInstance] = []
    private var bandSelectionQuads: [QuadInstance] = []
    private var bandCursorUnder: [QuadInstance] = []
    private var bandGlyphQuads: [QuadInstance] = []
    private var bandDecorations: [QuadInstance] = []
    private var bandCursorOver: [QuadInstance] = []
    private var blockBackgrounds: [QuadInstance] = []
    private var blockGlyphs: [QuadInstance] = []
    private var overlay: [QuadInstance] = []
    var commandBlockBackgroundQuadsForTesting: [QuadInstance] { blockBackgrounds }
    var commandBlockGlyphQuadsForTesting: [QuadInstance] { blockGlyphs }
    private var activeNonBandCursorRect: SIMD4<Float> = .zero
    private var activeBandCursorRect: SIMD4<Float> = .zero
    private var activeCursorTextColor: SIMD4<Float> = .zero
    private var activeSelectionBounds: SIMD4<Float> = .zero

    private struct RowHoverSpan: Equatable {
        var start: Int
        var end: Int
    }

    /// Taking a successful build moves its quad storage out of the mutable Rust
    /// scratch cache. Shifting cached rows copies only this immutable owner.
    private final class NativeBatch {
        let handle: OpaquePointer
        let result: thurm_row_result

        init(_ handle: OpaquePointer, _ result: thurm_row_result) {
            self.handle = handle
            self.result = result
        }

        deinit { thurm_batch_free(handle) }
    }

    private struct BuiltRow {
        let hasLink: Bool
        let hasSelection: Bool
        let hadRetryFailure: Bool
        var batch: NativeBatch?
    }

    private struct CachedRowQuads {
        var valid = false
        var hasLink = false
        var hasSelection = false
        var appliedHoverLink: UInt16 = 0
        var appliedBlockCursorCol: Int?
        var appliedHoverSpan: RowHoverSpan?
        var appliedLocalEcho: LocalEchoOverlay?
        var backgrounds: [QuadInstance] = []
        var glyphs: [QuadInstance] = []
        var decorations: [QuadInstance] = []
        var batch: NativeBatch?

        /// Bands and mixed frames can reuse rows built for direct packing.
        func append(at y: Float, backgrounds bg: inout [QuadInstance],
                    glyphs text: inout [QuadInstance], decorations lines: inout [QuadInstance]) {
            if let batch {
                withExtendedLifetime(batch) {
                    TerminalRenderer.appendRustQuads(batch.result.backgrounds, to: &bg, y: y)
                    TerminalRenderer.appendRustQuads(batch.result.glyphs, to: &text, y: y)
                    TerminalRenderer.appendRustQuads(batch.result.decorations, to: &lines, y: y)
                }
                return
            }
            for var q in backgrounds {
                q.rect.y += y
                bg.append(q)
            }
            for var q in glyphs {
                q.rect.y += y
                text.append(q)
            }
            for var q in decorations {
                q.rect.y += y
                lines.append(q)
            }
        }

        mutating func clear() {
            batch = nil
            valid = false
            hasLink = false
            hasSelection = false
            appliedHoverLink = 0
            appliedBlockCursorCol = nil
            appliedHoverSpan = nil
            appliedLocalEcho = nil
            backgrounds.removeAll(keepingCapacity: true)
            glyphs.removeAll(keepingCapacity: true)
            decorations.removeAll(keepingCapacity: true)
        }
    }

    private struct DirectLayers {
        var placements: [thurm_placed_row] = []
        var backgrounds = 0
        var glyphs = 0
        var decorations = 0

        mutating func append(_ batch: NativeBatch, y: Float) {
            placements.append(thurm_placed_row(batch: batch.handle, y: y))
            backgrounds += batch.result.backgrounds.count
            glyphs += batch.result.glyphs.count
            decorations += batch.result.decorations.count
        }
    }

    private struct LayerStarts {
        var backgrounds = 0
        var glyphs = 0
        var decorations = 0
    }

    /// Placements borrow these two arrays of owners. Cached rows hold local
    /// coordinates. Peek, fractional and exposed edge rows are already built
    /// at their final y so pixel rounding happens before packing.
    private struct DirectGrid {
        let cached: [CachedRowQuads]
        let transient: [CachedRowQuads]
        var grid = DirectLayers()
        var band = DirectLayers()

        init?(rows: [CachedRowQuads], transient: [CachedRowQuads], clip: BandScrollParams?,
              partialWidth: Bool, padY: Float, height: Float, scrollY: Float, anchorY: Float) {
            cached = rows
            self.transient = transient
            grid.placements.reserveCapacity(rows.count + (clip == nil ? transient.count : 0))
            if let clip {
                let params = thurm_scroll_band(top: clip.topRow, bottom: clip.bottomRow,
                                               partial_width: partialWidth, pad_y: padY,
                                               cell_height: height, anchor_y: anchorY, offset_y: clip.offsetY)
                var plan = Array(repeating: thurm_scroll_placement(), count: rows.count)
                guard thurm_scroll_plan(params, &plan, rows.count) else { return nil }
                band.placements.reserveCapacity(clip.bottomRow - clip.topRow + transient.count)
                for (r, row) in rows.enumerated() {
                    guard row.valid, let batch = row.batch else { return nil }
                    if plan[r].grid { grid.append(batch, y: plan[r].grid_y) }
                    if plan[r].band { band.append(batch, y: plan[r].band_y) }
                }
                // Exposed edge rows paint after the shifted grid rows.
                for row in transient {
                    guard let batch = row.batch else { return nil }
                    band.append(batch, y: 0)
                }
            } else {
                // The peek row precedes either fractional rows or cached rows.
                for row in transient {
                    guard let batch = row.batch else { return nil }
                    grid.append(batch, y: 0)
                }
                for (r, row) in rows.enumerated() {
                    guard row.valid, let batch = row.batch else { return nil }
                    grid.append(batch, y: padY + Float(r) * height + scrollY + anchorY)
                }
            }
        }

        /// Validate both clips before writing any quads. Each pass has three
        /// reserved ranges. Swift supplies their intervening gaps in paint order.
        func write(to dest: UnsafeMutableRawPointer, capacity: Int, swift: [QuadInstance],
                   gridStarts: LayerStarts, bandStarts: LayerStarts) -> Int? {
            let stride = MemoryLayout<QuadInstance>.stride
            guard stride == 64, capacity >= 0, capacity <= Int.max / stride else { return nil }
            let ranges = [
                (gridStarts.backgrounds, grid.backgrounds), (gridStarts.glyphs, grid.glyphs),
                (gridStarts.decorations, grid.decorations), (bandStarts.backgrounds, band.backgrounds),
                (bandStarts.glyphs, band.glyphs), (bandStarts.decorations, band.decorations)
            ]
            var cursor = 0
            var count = 0
            for (start, length) in ranges {
                guard start >= cursor, start <= capacity, length >= 0, length <= capacity - start else { return nil }
                cursor = start + length
                count += length
            }
            guard swift.count == capacity - count else { return nil }

            func pack(_ layers: DirectLayers, _ starts: LayerStarts) -> Bool {
                layers.placements.isEmpty || thurm_pack_rows(layers.placements, layers.placements.count,
                    dest, starts.decorations + layers.decorations, starts.backgrounds, starts.glyphs, starts.decorations)
            }
            let packed = withExtendedLifetime((cached, transient)) {
                pack(grid, gridStarts) && pack(band, bandStarts)
            }
            guard packed else { return nil }
            swift.withUnsafeBytes { raw in
                guard let base = raw.baseAddress else { return }
                var source = 0
                var cursor = 0
                func copyGap(until end: Int) {
                    let bytes = (end - cursor) * stride
                    if bytes > 0 {
                        dest.advanced(by: cursor * stride).copyMemory(from: base.advanced(by: source), byteCount: bytes)
                        source += bytes
                    }
                }
                for (start, length) in ranges {
                    copyGap(until: start)
                    cursor = start + length
                }
                copyGap(until: capacity)
                assert(source == raw.count)
            }
            return count
        }
    }

    private var directGrid: DirectGrid?
    private(set) var lastDirectQuadCount = 0
    #if DEBUG
    var disableDirectPackingForTesting = false {
        didSet { if oldValue != disableDirectPackingForTesting { cachedConfig = nil } }
    }
    #endif
    private var directPackingEnabled: Bool {
        #if DEBUG
        if disableDirectPackingForTesting { return false }
        #endif
        return true
    }

    private struct RowCacheConfig: Equatable {
        let cols: Int
        let rows: Int
        let shaperID: ObjectIdentifier
        let grayEpoch: Int
        let colorEpoch: Int
        let padX: Int
        let colors: ColorAdjustments
        let fg: UInt32
        let bg: UInt32
        let selFg: UInt32
        let selBg: UInt32
        let cursorText: UInt32
    }

    private var cachedRows: [CachedRowQuads] = []
    private var dirtyRowFlags: [Bool] = []
    private var rowMetadata: [thurm_cached_row] = []
    private var rowUpdates: [thurm_row_update] = []

    private func applyRowPlan(_ changes: thurm_row_changes, rows: Int, echo: LocalEchoOverlay?) -> Bool {
        if rowMetadata.count != rows {
            rowMetadata = Array(repeating: thurm_cached_row(), count: rows)
            rowUpdates = Array(repeating: thurm_row_update(), count: rows)
        }
        if !changes.reset && !changes.fractional {
            for r in 0..<rows {
                let row = cachedRows[r]
                rowMetadata[r] = thurm_cached_row(
                    cursor_col: row.appliedBlockCursorCol ?? -1,
                    span_start: row.appliedHoverSpan?.start ?? 0, span_end: row.appliedHoverSpan?.end ?? 0,
                    hover_link: row.appliedHoverLink, valid: row.valid, has_link: row.hasLink,
                    has_span: row.appliedHoverSpan != nil, has_echo: row.appliedLocalEcho != nil,
                    echo_matches: row.appliedLocalEcho == echo)
            }
        }
        guard thurm_plan_rows(changes, rowMetadata, &rowUpdates, rows) else { return false }
        if cachedRows.count != rows {
            cachedRows = Array(repeating: CachedRowQuads(), count: rows)
        }
        // Visit the far end first so each source is still in its original slot.
        // Swapping moves discarded storage into newly exposed rows for reuse.
        for i in 0..<rows {
            let dest = changes.shift > 0 ? rows - 1 - i : i
            let update = rowUpdates[dest]
            let source = Int(update.source)
            if source < 0 {
                cachedRows[dest].clear()
            } else if source != dest {
                cachedRows.swapAt(dest, source)
            }
            dirtyRowFlags[dest] = update.dirty
        }
        return true
    }
    private var cachedConfig: RowCacheConfig?
    internal private(set) var lastRebuiltRowCount = 0
    /// Source pixels this draw may still box-filter.
    private var downsampleBudgetLeft = 0
    nonisolated private static let imageGrace: CFTimeInterval = 2
    private let rustRing = RustFrameRing()
    private var allQuads: [QuadInstance] = []
    private typealias FrameSchedule = thurm_frame_schedule
    nonisolated static let minRetryDelay: CFTimeInterval = 0.25
    nonisolated static let maxRetryDelay: CFTimeInterval = 4
    private static func initialSchedule() -> FrameSchedule {
        thurm_frame_reset()
    }

    private var schedule = TerminalRenderer.initialSchedule()

    /// Clearing a discarded atlas pass cancels only its allocation retry.
    private(set) var retryAt: CFTimeInterval? {
        get { schedule.pending ? schedule.deadline : nil }
        set {
            schedule.deadline = newValue ?? 0
            schedule.pending = newValue != nil
        }
    }

    /// The view can sleep until retryAt unless a downscale or busy ring needs another frame.
    var wantsAnotherFrame: Bool {
        let now = schedule.pending && !schedule.immediate ? nowProvider() : 0
        return thurm_frame_wants(schedule, now)
    }

    private func beginFrame() {
        schedule = thurm_frame_begin(schedule)
    }

    private func finishFrame() {
        schedule = thurm_frame_finish(schedule)
    }

    private func retryLater(_ now: CFTimeInterval) {
        schedule = thurm_frame_retry(schedule, now)
    }

    internal func setRetryAtForTesting(_ at: CFTimeInterval?) {
        retryAt = at
    }

    private struct ResizeTransitionState {
        var oldSignatures: [RowSignature]
        var oldCols: Int
        var oldCellHeight: Float
        var oldPadX: Int
        var oldPadY: Int
        var oldAnchorOffsetY: Float
        var prevWidth: Int
        var prevHeight: Int
        var cachedNewRevision: UInt64 = 0
        var cachedNewSignatures: [RowSignature] = []
        var cachedMatchedRows: [Int?] = []
    }

    nonisolated static let maxResizeTextureBytes = 64 * 1024 * 1024

    private var sceneTexture: MTLTexture?
    private var previousTexture: MTLTexture?
    private var resizeState: ResizeTransitionState?
    private var lastDrawParams: RenderParams?

    var isResizeTransitionActive: Bool { resizeState != nil }

    var hasActiveResizeTexturesForTesting: Bool {
        sceneTexture != nil || previousTexture != nil
    }

    func clearResizeTransition() {
        sceneTexture = nil
        previousTexture = nil
        resizeState = nil
    }

    private let searchMatchBg: UInt32 = 0xD7BA5A
    private let searchFocusBg: UInt32 = 0xF0883E
    private let searchFg: UInt32 = 0x1B1B1B

    /// Resets per-pane state (snapshot, cached image textures, scratch quad arrays) so the
    /// renderer can show another pane without reallocating its `MTLBuffer`s.
    func reset() {
        snapshot.reset()
        imageCache.removeAll(owner: ownerID)
        schedule = Self.initialSchedule()
        paddingBackgrounds.removeAll(keepingCapacity: true)
        backgrounds.removeAll(keepingCapacity: true)
        selectionQuads.removeAll(keepingCapacity: true)
        cursorUnder.removeAll(keepingCapacity: true)
        glyphQuads.removeAll(keepingCapacity: true)
        decorations.removeAll(keepingCapacity: true)
        cursorOver.removeAll(keepingCapacity: true)
        bandBackgrounds.removeAll(keepingCapacity: true)
        bandSelectionQuads.removeAll(keepingCapacity: true)
        bandCursorUnder.removeAll(keepingCapacity: true)
        bandGlyphQuads.removeAll(keepingCapacity: true)
        bandDecorations.removeAll(keepingCapacity: true)
        bandCursorOver.removeAll(keepingCapacity: true)
        blockBackgrounds.removeAll(keepingCapacity: true)
        blockGlyphs.removeAll(keepingCapacity: true)
        overlay.removeAll(keepingCapacity: true)
        activeNonBandCursorRect = .zero
        activeBandCursorRect = .zero
        activeCursorTextColor = .zero
        activeSelectionBounds = .zero
        allQuads.removeAll(keepingCapacity: true)
        directGrid = nil
        lastDirectQuadCount = 0
        cachedRows.removeAll(keepingCapacity: true)
        dirtyRowFlags.removeAll(keepingCapacity: true)
        cachedConfig = nil
        cachedDominantBg = nil
        lastRebuiltRowCount = 0
        lastDrawParams = nil
        clearResizeTransition()
    }

    /// Drops all uploaded Kitty image textures and transient resize textures immediately.
    func purgeImageTextures() {
        imageCache.removeAll(owner: ownerID)
        clearResizeTransition()
    }

    /// The base surface after the same dim and bell covers used by `buildQuads`.
    func surfaceColor(params p: RenderParams) -> SIMD4<Float> {
        let background = snapshot.valid ? snapshot.info.background : p.themeBackground
        return adjustedSurfaceColor(background, params: p)
    }

    /// The top-edge program background (with dim, flash, and opacity = 1) when padding
    /// extension is active and the top visible row's dominant background differs from the pane's
    /// default background.
    func topEdgeBackgroundColor(params p: RenderParams) -> (rgb: UInt32, color: SIMD4<Float>)? {
        guard Self.shouldExtendPadding(mode: p.paddingExtend, modes: snapshot.info.modes, valid: snapshot.valid),
              snapshot.cols > 0, snapshot.rows > 0, snapshot.cells.count >= snapshot.cols else {
            return nil
        }
        let info = snapshot.info
        let cols = snapshot.cols
        colors.set(p.colors)
        var counts: [UInt32: Int] = [:]
        var dominantRGB = info.background
        var dominantCount = 0
        let usePeek = p.scrollY > 0 && snapshot.peekCells.count == cols
        let topCells = usePeek ? snapshot.peekCells : snapshot.cells
        for c in 0..<cols {
            let bg = resolvedCellBackground(in: topCells, offset: 0, col: c, info: info) ?? info.background
            let count = (counts[bg] ?? 0) + 1
            counts[bg] = count
            if count > dominantCount {
                dominantCount = count
                dominantRGB = bg
            }
        }
        guard dominantRGB != info.background else { return nil }
        return (dominantRGB, adjustedPaddingColor(dominantRGB, defaultBg: info.background,
                                                   foreground: info.foreground, params: p))
    }

    private struct DominantBgCacheKey: Equatable {
        let revision: UInt64
        let colLower: Int
        let colUpper: Int
        let rowLower: Int
        let rowUpper: Int
        let includePeek: Bool
        let background: UInt32
        let foreground: UInt32
        let colors: ColorAdjustments
    }

    private var cachedDominantBg: (key: DominantBgCacheKey, result: UInt32?)?
    #if DEBUG
    private(set) var dominantBgComputeCountForTesting = 0
    #endif

    private func dominantGridBackground(info: thurm_grid_info,
                                        cols: Int,
                                        colRange: Range<Int>,
                                        rowRange: Range<Int>,
                                        includePeek: Bool,
                                        colorAdjustments: ColorAdjustments) -> UInt32? {
        let visibleCols = colRange.count
        let visibleRowCount = rowRange.count
        let peekCount = includePeek ? visibleCols : 0
        let totalCells = visibleCols * visibleRowCount + peekCount
        guard totalCells > 0,
              visibleCols > 0,
              colRange.upperBound <= cols,
              rowRange.upperBound * cols <= snapshot.cells.count,
              !includePeek || snapshot.peekCells.count >= cols else {
            return nil
        }
        let cacheKey = DominantBgCacheKey(
            revision: snapshot.revision,
            colLower: colRange.lowerBound,
            colUpper: colRange.upperBound,
            rowLower: rowRange.lowerBound,
            rowUpper: rowRange.upperBound,
            includePeek: includePeek,
            background: info.background,
            foreground: info.foreground,
            colors: colorAdjustments
        )
        if let cached = cachedDominantBg, cached.key == cacheKey {
            return cached.result
        }
        #if DEBUG
        dominantBgComputeCountForTesting += 1
        #endif

        var candidate: UInt32 = info.background
        var balance = 0
        @inline(__always)
        func vote(_ bg: UInt32) {
            if balance == 0 {
                candidate = bg
                balance = 1
            } else if bg == candidate {
                balance += 1
            } else {
                balance -= 1
            }
        }
        if includePeek {
            for c in colRange {
                vote(resolvedCellBackground(in: snapshot.peekCells, offset: 0, col: c, info: info) ?? info.background)
            }
        }
        for r in rowRange {
            let base = r * cols
            for c in colRange {
                vote(resolvedCellBackground(in: snapshot.cells, offset: base, col: c, info: info) ?? info.background)
            }
        }
        let result: UInt32?
        if balance > 0, candidate != info.background {
            var count = 0
            if includePeek {
                for c in colRange {
                    if (resolvedCellBackground(in: snapshot.peekCells, offset: 0, col: c, info: info) ?? info.background) == candidate {
                        count += 1
                    }
                }
            }
            for r in rowRange {
                let base = r * cols
                for c in colRange {
                    if (resolvedCellBackground(in: snapshot.cells, offset: base, col: c, info: info) ?? info.background) == candidate {
                        count += 1
                    }
                }
            }
            result = count * 2 > totalCells ? candidate : nil
        } else {
            result = nil
        }
        cachedDominantBg = (key: cacheKey, result: result)
        return result
    }

    private func resolvedCellBackground(in cells: [thurm_cell],
                                        offset: Int, col: Int, info: thurm_grid_info) -> UInt32? {
        var cell = cells[offset + col]
        if (cell.flags & CellFlag.wideSpacer) != 0 && col > 0 {
            cell = cells[offset + col - 1]
        }
        return contentBackgroundColor(cell, info)
    }

    private func adjustedPaddingColor(_ rgb: UInt32, defaultBg: UInt32, foreground: UInt32,
                                      params p: RenderParams) -> SIMD4<Float> {
        // Explicit padding fills and row background quads are always opaque (alpha = 1), and
        // `coverPipeline` dims/flashes them toward `defaultBg * dimFill` and `foreground`.
        var color = rgba(rgb, 1)
        if p.dim > 0.001 {
            let dimTarget = rgba(defaultBg)
            let d = p.dim
            let k = p.dimFill * d
            color.x = color.x * (1 - d) + dimTarget.x * k
            color.y = color.y * (1 - d) + dimTarget.y * k
            color.z = color.z * (1 - d) + dimTarget.z * k
        }
        if p.flash > 0.001 {
            let fg = rgba(foreground)
            let amount = 0.22 * p.flash
            color.x = color.x * (1 - amount) + fg.x * amount
            color.y = color.y * (1 - amount) + fg.y * amount
            color.z = color.z * (1 - amount) + fg.z * amount
        }
        return color
    }

    private func adjustedSurfaceColor(_ rgb: UInt32, params p: RenderParams) -> SIMD4<Float> {
        var color = rgba(rgb, p.opacity)
        if p.dim > 0.001 {
            let scale = 1 - p.dim * (1 - p.dimFill)
            color.x *= scale
            color.y *= scale
            color.z *= scale
        }
        if p.flash > 0.001 {
            let foreground = rgba(snapshot.valid ? snapshot.info.foreground : p.themeForeground)
            let amount = 0.22 * p.flash
            color.x = color.x * (1 - amount) + foreground.x * amount
            color.y = color.y * (1 - amount) + foreground.y * amount
            color.z = color.z * (1 - amount) + foreground.z * amount
        }
        return color
    }

    #if DEBUG
    // Reference geometry for regression tests. Production uses frame.h.
    nonisolated static func clampCursorRect(_ rect: SIMD4<Float>, to scissor: MTLScissorRect) -> SIMD4<Float> {
        guard rect.z > 0, rect.w > 0, scissor.width > 0, scissor.height > 0 else { return .zero }
        let sx0 = Float(scissor.x)
        let sy0 = Float(scissor.y)
        let sx1 = Float(scissor.x + scissor.width)
        let sy1 = Float(scissor.y + scissor.height)
        let x0 = max(rect.x, sx0)
        let y0 = max(rect.y, sy0)
        let x1 = min(rect.x + rect.z, sx1)
        let y1 = min(rect.y + rect.w, sy1)
        guard x1 > x0, y1 > y0 else { return .zero }
        return SIMD4<Float>(x0, y0, x1 - x0, y1 - y0)
    }

    /// Splits `rect` into its intersection with the scroll-band pixel rectangle (`inside`) and up
    /// to four non-overlapping strips outside it (`outside`).
    nonisolated static func splitRectAgainstBand(_ rect: SIMD4<Float>,
                                                 bandX0: Float, bandY0: Float,
                                                 bandX1: Float, bandY1: Float) -> (inside: SIMD4<Float>?, outside: [SIMD4<Float>]) {
        let rx0 = rect.x
        let ry0 = rect.y
        let rx1 = rect.x + rect.z
        let ry1 = rect.y + rect.w
        guard rx1 > rx0, ry1 > ry0 else { return (nil, []) }

        let ix0 = max(rx0, bandX0)
        let iy0 = max(ry0, bandY0)
        let ix1 = min(rx1, bandX1)
        let iy1 = min(ry1, bandY1)
        guard ix1 > ix0, iy1 > iy0 else {
            return (nil, [rect])
        }

        let inside = SIMD4<Float>(ix0, iy0, ix1 - ix0, iy1 - iy0)
        var outside: [SIMD4<Float>] = []
        outside.reserveCapacity(4)
        if ry0 < iy0 {
            outside.append(SIMD4<Float>(rx0, ry0, rx1 - rx0, iy0 - ry0))
        }
        if iy1 < ry1 {
            outside.append(SIMD4<Float>(rx0, iy1, rx1 - rx0, ry1 - iy1))
        }
        if rx0 < ix0 {
            outside.append(SIMD4<Float>(rx0, iy0, ix0 - rx0, iy1 - iy0))
        }
        if ix1 < rx1 {
            outside.append(SIMD4<Float>(ix1, iy0, rx1 - ix1, iy1 - iy0))
        }
        return (inside, outside)
    }

    /// Clamps `full` and smooth-scroll `clip` scissor rects strictly inside
    /// `(0...drawableWidth, 0...drawableHeight)` so Metal validation never aborts during live
    /// resize, scale changes, or negative/oversized padding.
    nonisolated static func scissorRects(viewportWidth: Int, viewportHeight: Int,
                                         drawableWidth: Int, drawableHeight: Int,
                                         padY: Int, scrollY: Float, gridHeight: Int) -> (full: MTLScissorRect, clip: MTLScissorRect) {
        let dw = max(0, drawableWidth)
        let dh = max(0, drawableHeight)
        let maxW = min(max(0, viewportWidth), dw)
        let maxH = min(max(0, viewportHeight), dh)
        let full = MTLScissorRect(x: 0, y: 0, width: maxW, height: maxH)
        guard scrollY > 0 else { return (full, full) }
        let top = max(0, min(padY, maxH))
        let positiveGrid = max(0, gridHeight)
        let sum = padY.addingReportingOverflow(positiveGrid)
        let rawBottom = sum.overflow ? (padY >= 0 ? maxH : 0) : sum.partialValue
        let bottom = max(top, min(rawBottom, maxH))
        let clip = MTLScissorRect(x: 0, y: top, width: maxW, height: bottom - top)
        return (full, clip)
    }

    /// Clamps a clipped TUI scroll-band scissor rect strictly inside
    /// `(0...drawableWidth, 0...drawableHeight)` using overflow-safe arithmetic.
    nonisolated static func bandScissorRect(viewportWidth: Int, viewportHeight: Int,
                                            drawableWidth: Int, drawableHeight: Int,
                                            padX: Int, padY: Int,
                                            cellWidth: Int, cellHeight: Int,
                                            leftCol: Int, rightCol: Int,
                                            topRow: Int, bottomRow: Int) -> MTLScissorRect {
        let dw = max(0, drawableWidth)
        let dh = max(0, drawableHeight)
        let maxW = min(max(0, viewportWidth), dw)
        let maxH = min(max(0, viewportHeight), dh)
        guard cellWidth > 0, cellHeight > 0, leftCol < rightCol, topRow < bottomRow else {
            return MTLScissorRect(x: 0, y: 0, width: 0, height: 0)
        }
        func clampCoord(_ base: Int, _ idx: Int, _ step: Int, _ limit: Int) -> Int {
            let prod = idx.multipliedReportingOverflow(by: step)
            if prod.overflow { return idx >= 0 ? limit : 0 }
            let sum = base.addingReportingOverflow(prod.partialValue)
            if sum.overflow { return prod.partialValue >= 0 ? limit : 0 }
            return max(0, min(sum.partialValue, limit))
        }
        let x0 = clampCoord(padX, leftCol, cellWidth, maxW)
        let x1 = max(x0, clampCoord(padX, rightCol, cellWidth, maxW))
        let y0 = clampCoord(padY, topRow, cellHeight, maxH)
        let y1 = max(y0, clampCoord(padY, bottomRow, cellHeight, maxH))
        return MTLScissorRect(x: x0, y: y0, width: x1 - x0, height: y1 - y0)
    }

    #endif

    private func resolvedBandScroll(_ p: RenderParams) -> BandScrollParams? {
        guard snapshot.valid, p.scrollY == 0, var band = p.bandScroll else { return nil }
        let rounded = band.offsetY.rounded()
        guard rounded != 0 else { return nil }
        let cols = snapshot.cols
        let rows = snapshot.rows
        band.topRow = max(0, min(rows, band.topRow))
        band.bottomRow = max(band.topRow, min(rows, band.bottomRow))
        band.leftCol = max(0, min(cols, band.leftCol))
        band.rightCol = max(band.leftCol, min(cols, band.rightCol))
        guard band.topRow < band.bottomRow, band.leftCol < band.rightCol else { return nil }
        band.offsetY = rounded
        return band
    }

    private func reuseOrMakeRenderTarget(_ existing: inout MTLTexture?,
                                         device: MTLDevice,
                                         width: Int,
                                         height: Int,
                                         label: String) -> MTLTexture? {
        guard width > 0, height > 0, width <= maxImageDim, height <= maxImageDim,
              !Self.textureBytesExceed(width, height, maxBytes: Self.maxResizeTextureBytes) else {
            existing = nil
            return nil
        }
        if let tex = existing, tex.width == width, tex.height == height {
            return tex
        }
        let desc = MTLTextureDescriptor.texture2DDescriptor(
            pixelFormat: .bgra8Unorm, width: width, height: height, mipmapped: false
        )
        desc.usage = [.renderTarget, .shaderRead]
        desc.storageMode = .private
        guard let tex = device.makeTexture(descriptor: desc) else {
            existing = nil
            return nil
        }
        tex.label = label
        existing = tex
        return tex
    }

    private func buildQuadsWithAtlasRetry(_ p: RenderParams, device: MTLDevice) {
        let epochs = (p.shaper.glyphs.grayTextureEpoch, p.shaper.glyphs.colorTextureEpoch)
        buildQuads(p, device: device)
        if epochs != (p.shaper.glyphs.grayTextureEpoch, p.shaper.glyphs.colorTextureEpoch) {
            retryAt = nil
            buildQuads(p, device: device)
        }
    }

    private func encodeQuadsPass(into targetTexture: MTLTexture,
                                 targetWidth: Int,
                                 targetHeight: Int,
                                 params p: RenderParams,
                                 clear: SIMD4<Float>,
                                 commands: MTLCommandBuffer,
                                 ctx: MetalContext,
                                 useRingBuffer: Bool) -> Bool {
        // Assemble all quads into one buffer, in paint order.
        allQuads.removeAll(keepingCapacity: true)
        let activeBand = resolvedBandScroll(p)
        let imgs = imageQuads(p, device: ctx.device, activeBand: activeBand)
        let direct = directGrid
        func counts(_ backgrounds: Int, _ glyphs: Int, _ decorations: Int, _ native: DirectLayers?,
                    _ selection: Int, _ under: Int, _ over: Int, _ below: Int, _ above: Int) -> thurm_frame_counts {
            thurm_frame_counts(
                host: thurm_frame_layers(backgrounds: backgrounds, glyphs: glyphs, decorations: decorations),
                direct: thurm_frame_layers(backgrounds: native?.backgrounds ?? 0, glyphs: native?.glyphs ?? 0,
                                           decorations: native?.decorations ?? 0),
                selection: selection, cursor_under: under, cursor_over: over, below: below, above: above)
        }
        func rect(_ v: SIMD4<Float>) -> thurm_overlay_rect {
            thurm_overlay_rect(x: v.x, y: v.y, w: v.z, h: v.w)
        }
        let grid = counts(backgrounds.count, glyphQuads.count, decorations.count, direct?.grid,
                          selectionQuads.count, cursorUnder.count, cursorOver.count, imgs.below.count, imgs.above.count)
        let bandCounts = counts(bandBackgrounds.count, bandGlyphQuads.count, bandDecorations.count, direct?.band,
                                bandSelectionQuads.count, bandCursorUnder.count, bandCursorOver.count,
                                imgs.bandBelow.count, imgs.bandAbove.count)
        let plan = thurm_plan_frame(thurm_frame_input(
            padding: paddingBackgrounds.count, block_backgrounds: blockBackgrounds.count,
            block_glyphs: blockGlyphs.count, overlay: overlay.count, grid: grid, band: bandCounts,
            viewport_w: p.viewportWidth, viewport_h: p.viewportHeight, target_w: targetWidth, target_h: targetHeight,
            pad_x: p.padX, pad_y: p.padY, cell_w: p.shaper.cellWidth, cell_h: p.shaper.cellHeight,
            rows: snapshot.valid ? snapshot.rows : 0, left: activeBand?.leftCol ?? 0,
            right: activeBand?.rightCol ?? 0, top: activeBand?.topRow ?? 0, bottom: activeBand?.bottomRow ?? 0,
            anchor_y: activeBand == nil ? 0 : Int(anchorOffsetY(p).rounded()),
            scroll_y: snapshot.valid ? p.scrollY : 0, pulse_progress: p.copyPulseProgress,
            pulse_intensity: p.copyPulseIntensity, cursor: rect(activeNonBandCursorRect),
            band_cursor: rect(activeBandCursorRect)))
        guard plan.valid else { return false }
        let quadCount = plan.quads
        func starts(_ v: thurm_frame_layers) -> LayerStarts {
            LayerStarts(backgrounds: v.backgrounds, glyphs: v.glyphs, decorations: v.decorations)
        }
        let gridStarts = starts(plan.grid_starts)
        let bandStarts = starts(plan.band_starts)
        let nonBandCursorRect = SIMD4(plan.cursor.x, plan.cursor.y, plan.cursor.w, plan.cursor.h)
        let bandCursorRect = SIMD4(plan.band_cursor.x, plan.band_cursor.y, plan.band_cursor.w, plan.band_cursor.h)
        let pulseActive = plan.pulse
        func ptr(_ obj: AnyObject?) -> UnsafeRawPointer? {
            obj.map { UnsafeRawPointer(Unmanaged.passUnretained($0).toOpaque()) }
        }
        var draws = [thurm_pass_segment]()
        draws.reserveCapacity(plan.segments)
        // Direct ranges are filled by the row packer. All other sources stay
        // in Swift storage until their bytes or texture handles are consumed.
        let assembled = withUnsafeBytes(of: plan.runs) { bytes -> Bool in
            let runs = bytes.bindMemory(to: thurm_frame_run.self)
            for run in runs.prefix(plan.run_count) {
                let band = run.clip == 2
                switch run.source {
                case THURM_PADDING: allQuads.append(contentsOf: paddingBackgrounds)
                case THURM_BACKGROUNDS: allQuads.append(contentsOf: band ? bandBackgrounds : backgrounds)
                case THURM_DIRECT: break
                case THURM_SELECTION: allQuads.append(contentsOf: band ? bandSelectionQuads : selectionQuads)
                case THURM_CURSOR_UNDER: allQuads.append(contentsOf: band ? bandCursorUnder : cursorUnder)
                case THURM_GLYPHS: allQuads.append(contentsOf: band ? bandGlyphQuads : glyphQuads)
                case THURM_DECORATIONS: allQuads.append(contentsOf: band ? bandDecorations : decorations)
                case THURM_CURSOR_OVER: allQuads.append(contentsOf: band ? bandCursorOver : cursorOver)
                case THURM_IMAGES_BELOW, THURM_IMAGES_ABOVE:
                    let below = run.source == THURM_IMAGES_BELOW
                    let images = band ? (below ? imgs.bandBelow : imgs.bandAbove) : (below ? imgs.below : imgs.above)
                    for (i, image) in images.enumerated() {
                        allQuads.append(image.0)
                        draws.append(thurm_pass_segment(start: run.start + i, count: 1, texture: ptr(image.1),
                                                        clip: run.clip, kind: run.kind))
                    }
                    continue
                case THURM_BLOCK_BACKGROUNDS: allQuads.append(contentsOf: blockBackgrounds)
                case THURM_BLOCK_GLYPHS: allQuads.append(contentsOf: blockGlyphs)
                case THURM_OVERLAY: allQuads.append(contentsOf: overlay)
                default: return false
                }
                draws.append(thurm_pass_segment(start: run.start, count: run.count, texture: nil,
                                                clip: run.clip, kind: run.kind))
            }
            return draws.count == plan.segments
        }
        guard assembled, allQuads.count <= quadCount else { return false }
        let selectionPipeline: MTLRenderPipelineState = pulseActive
            ? (ctx.selectionPulsePipeline() ?? ctx.pipeline)
            : ctx.pipeline
        var uniforms = ShaderUniforms(
            viewport: SIMD2<Float>(Float(targetWidth), Float(targetHeight)),
            cellSize: SIMD2<Float>(Float(p.shaper.cellWidth), Float(p.shaper.cellHeight)),
            cursorRect: nonBandCursorRect,
            cursorTextColor: activeCursorTextColor,
            pulseBounds: activeSelectionBounds,
            pulseProgress: pulseActive ? p.copyPulseProgress : -1,
            pulseIntensity: pulseActive ? p.copyPulseIntensity : 0,
            displayP3: p.colors.displayP3 ? 1 : 0,
            linearBlending: p.linearBlending ? 1 : 0
        )
        let stride = MemoryLayout<QuadInstance>.stride
        guard quadCount <= Int.max / stride else { return false }
        let quadBuffer: MTLBuffer?
        if quadCount > 0 {
            let length = quadCount * stride
            if useRingBuffer {
                quadBuffer = reservedQuadBuffer(device: ctx.device, length: length)
            } else {
                guard length <= ctx.device.maxBufferLength else { return false }
                quadBuffer = ctx.device.makeBuffer(length: length, options: [.storageModeShared])
            }
            if let quadBuffer {
                let dest = quadBuffer.contents()
                if let direct, quadCount > allQuads.count {
                    guard quadBuffer.length >= quadCount * stride,
                          let count = direct.write(to: dest, capacity: quadCount, swift: allQuads,
                                                   gridStarts: gridStarts, bandStarts: bandStarts) else {
                        retryLater(nowProvider())
                        return false
                    }
                    lastDirectQuadCount = count
                }
                if quadCount == allQuads.count {
                    allQuads.withUnsafeBytes { raw in
                        if let base = raw.baseAddress { dest.copyMemory(from: base, byteCount: raw.count) }
                    }
                }
            }
        } else {
            quadBuffer = nil
        }

        guard quadCount == 0 || quadBuffer != nil,
              stride == 64, MemoryLayout<ShaderUniforms>.stride == 80,
              MemoryLayout<CursorShaderUniforms>.stride == 128 else { return false }
        let gray = p.shaper.glyphs.grayTexture
        let color = p.shaper.glyphs.colorTexture ?? ctx.emptyTexture
        let trail = useRingBuffer && p.cursorTrailUniforms != nil ? p.cursorTrailPipeline : nil
        var input = thurm_pass_input(
            commands: ptr(commands), target: ptr(targetTexture), buffer: ptr(quadBuffer),
            gray: ptr(gray), color: ptr(color), empty: ptr(ctx.emptyTexture),
            normal: ptr(ctx.pipeline), selection: ptr(selectionPipeline),
            cover: ptr(ctx.coverPipeline), trail: ptr(trail),
            r: clear.x, g: clear.y, b: clear.z, a: clear.w,
            full: plan.full, grid: plan.grid, band: plan.band)
        var band = uniforms
        band.cursorRect = bandCursorRect
        var cursor = p.cursorTrailUniforms ?? CursorShaderUniforms()
        return withExtendedLifetime((commands, targetTexture, quadBuffer, gray, color, ctx,
                                     selectionPipeline, trail, imgs)) {
            thurm_encode_pass(&input, draws, draws.count, &uniforms, &band, &cursor)
        }
    }

    private func encodeCompositeResizePass(into targetTexture: MTLTexture,
                                           drawableWidth: Int,
                                           drawableHeight: Int,
                                           sceneTex: MTLTexture,
                                           prevTex: MTLTexture,
                                           strips: [RowReflowStrip],
                                           prevOffset: SIMD2<Float>,
                                           progress: Float,
                                           fallbackClear: SIMD4<Float>,
                                           commands: MTLCommandBuffer,
                                           ctx: MetalContext) -> Bool {
        let rows = strips.map {
            thurm_metal_strip(source_top: $0.sourceTop, dest_top: $0.destTop,
                              height: $0.height, opacity: $0.opacity)
        }
        return rows.withUnsafeBufferPointer { batch in
            thurm_metal_resize(commands, targetTexture, sceneTex, prevTex,
                               ctx.rowStripPipeline, ctx.resizeTransitionPipeline,
                               batch.baseAddress, batch.count, prevOffset.x, prevOffset.y, progress,
                               fallbackClear.x, fallbackClear.y, fallbackClear.z, fallbackClear.w)
        }
    }

    func anchorOffsetPixels(anchorBottom: Bool, scrollY: Float, cellHeight: Int) -> Int {
        guard snapshot.valid else { return 0 }
        return TerminalAnchorLayout.pixelOffsetY(
            anchorBottom: anchorBottom,
            modes: snapshot.info.modes,
            displayOffset: snapshot.info.display_offset,
            scrollY: scrollY,
            cols: snapshot.cols,
            rows: snapshot.rows,
            cursorRow: Int(snapshot.info.cursor_row),
            cellHeight: cellHeight,
            cells: snapshot.cells,
            rowClusters: snapshot.rowClusters,
            images: snapshot.images
        )
    }

    private func resolvedLocalEcho(_ p: RenderParams, activeBand: BandScrollParams?) -> LocalEchoOverlay? {
        guard snapshot.valid,
              activeBand == nil,
              let echo = p.localEcho,
              snapshot.info.display_offset == 0,
              (snapshot.info.modes & TermMode.altScreen) == 0,
              p.scrollY == 0,
              echo.row >= 0 && echo.row < snapshot.rows,
              (!echo.cells.isEmpty
                  || echo.row != Int(snapshot.info.cursor_row)
                  || echo.cursorCol != Int(snapshot.info.cursor_col)) else {
            return nil
        }
        return echo
    }

    private func anchorOffsetY(_ p: RenderParams) -> Float {
        guard snapshot.valid else { return 0 }
        let activeBand = resolvedBandScroll(p)
        let effectiveCursorRow: Int
        if let echo = resolvedLocalEcho(p, activeBand: activeBand) {
            effectiveCursorRow = max(Int(snapshot.info.cursor_row), echo.row)
        } else {
            effectiveCursorRow = Int(snapshot.info.cursor_row)
        }
        return Float(TerminalAnchorLayout.pixelOffsetY(
            anchorBottom: p.terminalAnchorBottom,
            modes: snapshot.info.modes,
            displayOffset: snapshot.info.display_offset,
            scrollY: p.scrollY,
            cols: snapshot.cols,
            rows: snapshot.rows,
            cursorRow: effectiveCursorRow,
            cellHeight: p.shaper.cellHeight,
            cells: snapshot.cells,
            rowClusters: snapshot.rowClusters,
            images: snapshot.images
        ))
    }

    @discardableResult
    func draw(layer: CAMetalLayer, params p: RenderParams) -> Bool {
        lastDirectQuadCount = 0
        guard let ctx = MetalContext.shared else { return false }
        guard p.viewportWidth > 0, p.viewportHeight > 0 else { return false }
        beginFrame()
        defer { finishFrame() }
        // Defer before consuming the resize snapshot or requesting a drawable. A
        // different pane can stall transaction presentation even with a free slot.
        guard rustRing.begin(on: layer, context: ctx) else {
            schedule.immediate = true
            return false
        }
        var submitted = false
        defer {
            if !submitted { rustRing.finish(nil) }
        }

        // Shared by both `buildQuads` passes below: the bound is per draw.
        downsampleBudgetLeft = downsamplePixelsPerDraw

        let plan = thurm_plan_draw(thurm_draw_input(
            progress: p.smoothResizeProgress, scroll_y: p.scrollY, valid: snapshot.valid,
            alternate: snapshot.info.modes & TermMode.altScreen != 0,
            previous_width: lastDrawParams?.viewportWidth ?? 0,
            previous_height: lastDrawParams?.viewportHeight ?? 0,
            revision: snapshot.revision, cached_revision: resizeState?.cachedNewRevision ?? 0,
            has_signatures: resizeState?.cachedNewSignatures.isEmpty == false))
        let transitionRequested = plan.resize
        let capturePrevious = plan.capture_previous
        var refreshMatches = plan.refresh_matches

        // Build ordinary frames before waiting for a drawable. A resize keeps
        // its pending snapshot until both the drawable and commands exist.
        if !transitionRequested {
            _ = snapshot.consumePendingPreviousGrid()
            clearResizeTransition()
            buildQuadsWithAtlasRetry(p, device: ctx.device)
        }
        guard let drawable = layer.nextDrawable() else { return false }
        let drawableWidth = drawable.texture.width
        let drawableHeight = drawable.texture.height
        guard drawableWidth > 0, drawableHeight > 0,
              let commands = ctx.queue.makeCommandBuffer() else { return false }

        var composite: (previous: MTLTexture, scene: MTLTexture)?
        if transitionRequested {
            let pendingPrev = snapshot.consumePendingPreviousGrid()

            if capturePrevious, var prevGrid = pendingPrev,
               (prevGrid.info.modes & TermMode.altScreen) == 0,
               var prevParams = lastDrawParams,
               let prevTex = reuseOrMakeRenderTarget(&previousTexture, device: ctx.device,
                                                     width: prevParams.viewportWidth,
                                                     height: prevParams.viewportHeight,
                                                     label: "Thurm resize previous frame") {
                let oldBg = prevGrid.info.background
                let oldCols = Int(prevGrid.info.cols)
                let oldRows = Int(prevGrid.info.rows)
                prevParams.viewportWidth = prevTex.width
                prevParams.viewportHeight = prevTex.height
                let oldSigs = RowReflowPlanner.signatures(cells: prevGrid.cells,
                                                          rowClusters: prevGrid.rowClusters,
                                                          cols: oldCols,
                                                          rows: oldRows)
                let oldAnchorOffsetY = Float(TerminalAnchorLayout.pixelOffsetY(
                    anchorBottom: prevParams.terminalAnchorBottom,
                    modes: prevGrid.info.modes,
                    displayOffset: prevGrid.info.display_offset,
                    scrollY: prevParams.scrollY,
                    cols: oldCols,
                    rows: oldRows,
                    cursorRow: Int(prevGrid.info.cursor_row),
                    cellHeight: prevParams.shaper.cellHeight,
                    cells: prevGrid.cells,
                    rowClusters: prevGrid.rowClusters,
                    images: prevGrid.images
                ))
                snapshot.swapResizeData(&prevGrid)
                cachedConfig = nil
                snapshot.markFullRebuildForResize()
                buildQuadsWithAtlasRetry(prevParams, device: ctx.device)
                let prevClear = prevParams.backgroundInLayer
                    ? SIMD4<Float>.zero
                    : rgba(oldBg, prevParams.opacity)
                let okPrev = encodeQuadsPass(into: prevTex, targetWidth: prevTex.width, targetHeight: prevTex.height,
                                             params: prevParams, clear: prevClear, commands: commands,
                                             ctx: ctx, useRingBuffer: false)
                snapshot.swapResizeData(&prevGrid)
                cachedConfig = nil
                snapshot.markFullRebuildForResize()
                if okPrev {
                    refreshMatches = true
                    resizeState = ResizeTransitionState(
                        oldSignatures: oldSigs,
                        oldCols: oldCols,
                        oldCellHeight: Float(prevParams.shaper.cellHeight),
                        oldPadX: prevParams.padX,
                        oldPadY: prevParams.padY,
                        oldAnchorOffsetY: oldAnchorOffsetY,
                        prevWidth: prevTex.width,
                        prevHeight: prevTex.height
                    )
                } else {
                    clearResizeTransition()
                }
            }

            if resizeState != nil, let previous = previousTexture,
               let scene = reuseOrMakeRenderTarget(&sceneTexture, device: ctx.device,
                                                   width: drawableWidth, height: drawableHeight,
                                                   label: "Thurm resize scene frame") {
                composite = (previous, scene)
            } else {
                clearResizeTransition()
            }
            buildQuadsWithAtlasRetry(p, device: ctx.device)
        }

        // Direct, resize and fallback paths share one live pass and submission.
        let target = composite?.scene ?? drawable.texture
        let bgColor = snapshot.valid ? snapshot.info.background : p.themeBackground
        let clear = p.backgroundInLayer ? SIMD4<Float>.zero : rgba(bgColor, p.opacity)
        guard encodeQuadsPass(into: target, targetWidth: target.width, targetHeight: target.height,
                              params: p, clear: clear, commands: commands, ctx: ctx,
                              useRingBuffer: true) else {
            return false
        }
        if let composite {
            guard var state = resizeState else { return false }
            let sceneTex = composite.scene
            let prevTex = composite.previous
            if refreshMatches {
                let newSigs = RowReflowPlanner.signatures(
                    cells: snapshot.cells,
                    rowClusters: snapshot.rowClusters,
                    cols: snapshot.cols,
                    rows: snapshot.rows
                )
                state.cachedNewSignatures = newSigs
                state.cachedMatchedRows = RowReflowPlanner.matchRows(
                    old: state.oldSignatures,
                    new: newSigs,
                    oldCols: state.oldCols,
                    newCols: snapshot.cols
                )
                state.cachedNewRevision = snapshot.revision
                resizeState = state
            }

            let newAnchorOffsetY = anchorOffsetY(p)
            let strips = RowReflowPlanner.plan(
                oldRows: state.oldSignatures,
                newRows: state.cachedNewSignatures,
                matched: state.cachedMatchedRows,
                oldCellHeight: state.oldCellHeight,
                newCellHeight: Float(p.shaper.cellHeight),
                oldPadY: Float(state.oldPadY) + state.oldAnchorOffsetY,
                newPadY: Float(p.padY) + newAnchorOffsetY,
                viewportHeight: Float(drawableHeight),
                progress: p.smoothResizeProgress
            )
            let prevOffset = SIMD2<Float>(Float(p.padX - state.oldPadX), Float(p.padY - state.oldPadY))
            guard encodeCompositeResizePass(into: drawable.texture,
                                            drawableWidth: drawableWidth,
                                            drawableHeight: drawableHeight,
                                            sceneTex: sceneTex,
                                            prevTex: prevTex,
                                            strips: strips,
                                            prevOffset: prevOffset,
                                            progress: p.smoothResizeProgress,
                                            fallbackClear: clear,
                                            commands: commands,
                                            ctx: ctx) else {
                return false
            }
        }
        rustRing.finish(commands)
        submitted = true
        p.onSubmit?(commands, drawable)
        ctx.presentAndCommit(commands, drawable: drawable, layer: layer, countsAsFrame: true)
        saveLastDrawParams(p)
        return true
    }

    private func saveLastDrawParams(_ p: RenderParams) {
        var saved = p
        saved.onSubmit = nil
        saved.bandScroll = nil
        saved.localEcho = nil
        saved.cursorRectOverride = nil
        saved.cursorTrailPipeline = nil
        saved.cursorTrailUniforms = nil
        saved.smoothResizeProgress = -1
        lastDrawParams = saved
    }

    private func reservedQuadBuffer(device: MTLDevice, length: Int) -> MTLBuffer? {
        guard let raw = thurm_ring_buffer(rustRing.handle, Unmanaged.passUnretained(device).toOpaque(), length),
              let buffer = Unmanaged<AnyObject>.fromOpaque(raw).takeUnretainedValue() as? MTLBuffer else {
            retryLater(nowProvider())
            return nil
        }
        return buffer
    }

    // MARK: Quad building

    private func buildQuads(_ p: RenderParams, device: MTLDevice) {
        directGrid = nil
        lastDirectQuadCount = 0
        paddingBackgrounds.removeAll(keepingCapacity: true)
        backgrounds.removeAll(keepingCapacity: true)
        selectionQuads.removeAll(keepingCapacity: true)
        cursorUnder.removeAll(keepingCapacity: true)
        glyphQuads.removeAll(keepingCapacity: true)
        decorations.removeAll(keepingCapacity: true)
        cursorOver.removeAll(keepingCapacity: true)
        bandBackgrounds.removeAll(keepingCapacity: true)
        bandSelectionQuads.removeAll(keepingCapacity: true)
        bandCursorUnder.removeAll(keepingCapacity: true)
        bandGlyphQuads.removeAll(keepingCapacity: true)
        bandDecorations.removeAll(keepingCapacity: true)
        bandCursorOver.removeAll(keepingCapacity: true)
        blockBackgrounds.removeAll(keepingCapacity: true)
        blockGlyphs.removeAll(keepingCapacity: true)
        overlay.removeAll(keepingCapacity: true)
        activeNonBandCursorRect = .zero
        activeBandCursorRect = .zero
        activeCursorTextColor = .zero
        activeSelectionBounds = .zero

        let vw = Float(p.viewportWidth)
        let vh = Float(p.viewportHeight)
        let defaultBg = snapshot.valid ? snapshot.info.background : p.themeBackground

        colors.set(p.colors)
        if snapshot.valid {
            buildGrid(p)
            // Emitted outside `cachedRows`'s dirty-row skip path so completion, duration updates,
            // hover highlights, and fold changes render even when VT cells did not dirty.
            buildCommandBlockQuads(p)
        }

        // Unfocused split dimming and bell flash.
        let fg = snapshot.valid ? snapshot.info.foreground : p.themeForeground
        let batch = thurm_screen_overlays(vw, vh, defaultBg, fg, p.dim, p.dimFill, p.flash)
        func appendFill(_ color: thurm_overlay_color) {
            guard color.a > 0 else { return }
            let r = batch.rect
            overlay.append(QuadInstance(rect: SIMD4(r.x, r.y, r.w, r.h),
                                        color: SIMD4(color.r, color.g, color.b, color.a),
                                        kind: QuadKind.solid))
        }
        appendFill(batch.dim)
        appendFill(batch.flash)
    }

    private func contentBackgroundColor(_ cell: thurm_cell, _ info: thurm_grid_info) -> UInt32? {
        if cell.flags & CellFlag.defaultBackground != 0 { return nil }
        // Inverse text has the default foreground behind it.
        if cell.bg == info.foreground { return cell.bg }
        return colors.background(cell.bg, themeBackground: info.background)
    }

    private func backgroundColor(_ cell: thurm_cell, _ info: thurm_grid_info) -> UInt32? {
        let f = cell.flags
        if f & CellFlag.searchFocus != 0 { return searchFocusBg }
        if f & CellFlag.searchMatch != 0 { return searchMatchBg }
        if f & CellFlag.selected != 0 { return info.selection_bg }
        return contentBackgroundColor(cell, info)
    }

    nonisolated private static func isCellSelected(_ cell: thurm_cell) -> Bool {
        (cell.flags & CellFlag.selected) != 0
            && (cell.flags & (CellFlag.searchFocus | CellFlag.searchMatch)) == 0
    }

    private func foregroundColor(_ cell: thurm_cell, _ info: thurm_grid_info) -> UInt32 {
        let f = cell.flags
        if f & (CellFlag.searchFocus | CellFlag.searchMatch) != 0 { return searchFg }
        if f & CellFlag.selected != 0 { return info.selection_fg }
        if colors.adjustments.isIdentity { return cell.fg }
        // Box drawing, blocks and powerline separators join the backgrounds next to them, so
        // they take the backgrounds' tint instead of text adjustments.
        if Self.isShape(cell.ch) {
            return cell.fg == info.foreground ? cell.fg : colors.background(cell.fg, themeBackground: info.background)
        }
        // Faint text is dimmed already, and default colors (inverse swaps them) are the theme's.
        let themed = f & CellFlag.dim != 0 || cell.fg == info.foreground || cell.fg == info.background
        return colors.text(cell.fg, over: backgroundColor(cell, info) ?? info.background, themed: themed)
    }

    /// Box drawing, block elements, legacy computing symbols and powerline separators.
    nonisolated private static func isShape(_ ch: UInt32) -> Bool {
        (0x2500...0x259F).contains(ch) || (0x1FB00...0x1FBFF).contains(ch) || (0xE0B0...0xE0D7).contains(ch)
    }

    nonisolated static func appendRustQuads(_ slice: thurm_quad_slice,
                                                    to output: inout [QuadInstance], y: Float = 0) {
        guard slice.count > 0, let data = slice.data else { return }
        precondition(MemoryLayout<QuadInstance>.stride == 64)
        let bytes = UnsafeRawBufferPointer(start: data, count: slice.count * 64)
        let quads = bytes.bindMemory(to: QuadInstance.self)
        if y == 0 {
            output.append(contentsOf: quads)
        } else {
            for var q in quads {
                q.rect.y += y
                output.append(q)
            }
        }
    }

    #if DEBUG
    var prepareRowForTesting: ((Int) -> Bool)?
    #endif

    private func buildRowQuads(row r: Int,
                               rowCells: UnsafeBufferPointer<thurm_cell>,
                               clusters: [Int: String],
                               cols: Int,
                               info: thurm_grid_info,
                               shaper: FontShaper,
                               padX: Float,
                               y: Float,
                               blockCursor: Bool,
                               cursorRow: Int,
                               cursorCol: Int,
                               hoverLink: UInt16,
                               hoverSpan: (row: Int, start: Int, end: Int)?,
                               into rowBackgrounds: inout [QuadInstance],
                               into rowGlyphs: inout [QuadInstance],
                               into rowDecorations: inout [QuadInstance],
                               cacheable: Bool = false) -> BuiltRow {
        #if DEBUG
        if prepareRowForTesting?(r) == false {
            retryLater(nowProvider())
            return BuiltRow(hasLink: false, hasSelection: false, hadRetryFailure: true)
        }
        #endif
        if let rows = shaper.glyphs.rustRows, cols == rowCells.count {
            let a = colors.adjustments
            let hover = hoverSpan.flatMap { $0.row == r ? $0 : nil }
            var params = thurm_row_params(
                width: UInt16(clamping: shaper.cellWidth), height: UInt16(clamping: shaper.cellHeight),
                baseline: UInt16(clamping: shaper.baseline), thickness: UInt16(clamping: shaper.lineThickness),
                underline: Int32(clamping: shaper.underlineOffset), strike: Int32(clamping: shaper.strikeOffset),
                x: padX, y: y, cursor: Int32(clamping: blockCursor && cursorRow == r ? cursorCol : -1),
                hover_start: Int32(clamping: hover?.start ?? -1), hover_end: Int32(clamping: hover?.end ?? -1),
                hover_link: hoverLink, foreground: info.foreground, background: info.background,
                selected_fg: info.selection_fg, cursor_text: info.cursor_text_color,
                contrast: a.minimumContrast, blend: a.blendBackgrounds, map_text: a.mapText, p3: a.displayP3)
            var bytes: [UInt8] = []
            var spans: [thurm_row_cluster] = []
            for (col, text) in clusters where rowCells.indices.contains(col)
                && rowCells[col].flags & CellFlag.hidden == 0 {
                guard text.utf8.count <= 1_048_576 - bytes.count else {
                    // The input cannot shrink on retry. Use base scalars for the
                    // whole row so dictionary iteration order cannot affect output.
                    bytes.removeAll()
                    spans.removeAll()
                    break
                }
                spans.append(thurm_row_cluster(col: UInt32(clamping: col), offset: UInt32(bytes.count),
                                               length: UInt32(text.utf8.count)))
                bytes.append(contentsOf: text.utf8)
            }
            var result = thurm_row_result()
            if thurm_rows_build(rows.handle, &params, rowCells.baseAddress, cols,
                                               spans, spans.count, bytes, bytes.count,
                                               a.palette, min(a.palette.count, 256), &result) {
                var built = BuiltRow(hasLink: result.has_link, hasSelection: result.has_selection,
                                     hadRetryFailure: result.retry)
                if cacheable, directPackingEnabled, !result.retry, let handle = thurm_rows_take(rows.handle) {
                    built.batch = NativeBatch(handle, result)
                    return built
                }
                Self.appendRustQuads(result.backgrounds, to: &rowBackgrounds)
                Self.appendRustQuads(result.glyphs, to: &rowGlyphs)
                Self.appendRustQuads(result.decorations, to: &rowDecorations)
                if result.retry { retryLater(nowProvider()) }
                return built
            }
        }
        retryLater(nowProvider())
        return BuiltRow(hasLink: false, hasSelection: false, hadRetryFailure: true)
    }

    private func buildGrid(_ p: RenderParams) {
        let info = snapshot.info
        let cols = snapshot.cols
        let rows = snapshot.rows
        guard cols > 0, rows > 0, snapshot.cells.count >= cols * rows else { return }
        let shaper = p.shaper
        let cw = shaper.cellWidth
        let ch = shaper.cellHeight
        let fcw = Float(cw)
        let fch = Float(ch)
        let padX = Float(p.padX)
        let padY = Float(p.padY)
        let anchorY = anchorOffsetY(p)

        let activeBand = resolvedBandScroll(p)
        let activeEcho = resolvedLocalEcho(p, activeBand: activeBand)
        var activeEchoByCol: [Int: LocalEchoCell] = [:]
        if let echo = activeEcho, !echo.cells.isEmpty {
            activeEchoByCol.reserveCapacity(min(echo.cells.count, cols))
            for entry in echo.cells where entry.col >= 0 && entry.col < cols {
                activeEchoByCol[entry.col] = entry
            }
        }

        // Cursor geometry.
        var cursorRow = Int(info.cursor_row)
        var cursorCol = Int(info.cursor_col)
        var cursorWide = info.cursor_wide
        if let echo = activeEcho {
            var resolvedCol = max(0, min(cols - 1, echo.cursorCol))
            let row = echo.row
            var resolvedWide = false
            if activeEchoByCol[resolvedCol] == nil, let dest = snapshot.cell(col: resolvedCol, row: row) {
                if (dest.flags & CellFlag.wideSpacer) != 0,
                   resolvedCol > 0,
                   activeEchoByCol[resolvedCol - 1] == nil,
                   let lead = snapshot.cell(col: resolvedCol - 1, row: row),
                   (lead.flags & CellFlag.wide) != 0 {
                    resolvedCol -= 1
                    resolvedWide = true
                } else if (dest.flags & CellFlag.wide) != 0,
                          resolvedCol + 1 < cols,
                          activeEchoByCol[resolvedCol + 1] == nil,
                          let trail = snapshot.cell(col: resolvedCol + 1, row: row),
                          (trail.flags & CellFlag.wideSpacer) != 0 {
                    resolvedWide = true
                }
            }
            cursorRow = row
            cursorCol = resolvedCol
            cursorWide = resolvedWide
        }
        // The core reports Hidden for a hidden cursor and for one outside the viewport (with
        // its row clamped): the user's shape setting restyles a shown cursor, never shows one.
        var shape = info.cursor_shape == CursorShapeCode.hidden
            ? CursorShapeCode.hidden
            : (p.cursorShapeOverride ?? info.cursor_shape)
        let cursorShown = (info.modes & TermMode.showCursor) != 0
            && shape != CursorShapeCode.hidden
            && info.display_offset == 0
            && cursorRow < rows && cursorCol < cols
            && (p.cursorOn || !p.focused)
        if !p.focused { shape = CursorShapeCode.hollowBlock }
        let blockCursor = cursorShown && shape == CursorShapeCode.block
        let overrideRect: SIMD4<Float>? = {
            guard let rect = p.cursorRectOverride,
                  rect.x.isFinite, rect.y.isFinite, rect.z.isFinite, rect.w.isFinite,
                  rect.z > 0, rect.w > 0 else { return nil }
            return rect
        }()
        // When `cursorRectOverride` animates the cursor away from its destination cell, leave
        // procedural glyphs/decorations in normal `fg` so `fs_main` recolors only pixels covered
        // by the animated cursor rect (and `CachedRowQuads` invalidates on override enter/exit).
        let bakedBlockCursor = blockCursor && overrideRect == nil

        let (fullRebuild, shift, dirtyRows) = snapshot.consumePendingRowChanges()
        let currentConfig = RowCacheConfig(
            cols: cols,
            rows: rows,
            shaperID: ObjectIdentifier(shaper),
            grayEpoch: shaper.glyphs.grayTextureEpoch,
            colorEpoch: shaper.glyphs.colorTextureEpoch,
            padX: p.padX,
            colors: p.colors,
            fg: info.foreground,
            bg: info.background,
            selFg: info.selection_fg,
            selBg: info.selection_bg,
            cursorText: info.cursor_text_color
        )

        let scrollY = p.scrollY
        let fractionalScrollY = scrollY != scrollY.rounded()

        if dirtyRowFlags.count != rows {
            dirtyRowFlags = [Bool](repeating: false, count: rows)
        }
        let resetRows = fullRebuild || cachedConfig != currentConfig || cachedRows.count != rows
        let planned = applyRowPlan(thurm_row_changes(
            dirty_rows: dirtyRows, shift: shift,
            cursor_row: bakedBlockCursor ? cursorRow : -1, cursor_col: cursorCol,
            span_row: p.hoverSpan?.row ?? -1, span_start: p.hoverSpan?.start ?? 0, span_end: p.hoverSpan?.end ?? 0,
            echo_row: activeEcho?.row ?? -1, hover_link: p.hoverLink,
            reset: resetRows, fractional: fractionalScrollY
        ), rows: rows, echo: activeEcho)
        guard planned else {
            retryLater(nowProvider())
            return
        }
        cachedConfig = fractionalScrollY ? nil : currentConfig

        var rebuiltCount = 0
        var anySelected = false
        // A band and viewport scroll are mutually exclusive. Transient rows are
        // either the grid prefix (peek and fractional motion) or the band suffix.
        var transient: [CachedRowQuads] = []
        func buildTransient(_ build: (inout [QuadInstance], inout [QuadInstance],
                                      inout [QuadInstance]) -> BuiltRow) {
            let retain = directPackingEnabled
            if !retain && activeBand == nil {
                let built = build(&backgrounds, &glyphQuads, &decorations)
                if built.hasSelection { anySelected = true }
                return
            }
            var row = CachedRowQuads()
            let built = build(&row.backgrounds, &row.glyphs, &row.decorations)
            row.batch = built.batch
            if built.hasSelection { anySelected = true }
            transient.append(row)
        }
        snapshot.cells.withUnsafeBufferPointer { allCells in
            if scrollY > 0 && snapshot.peekCells.count == cols {
                snapshot.peekCells.withUnsafeBufferPointer { peekCells in
                    buildTransient { bg, glyphs, lines in
                        buildRowQuads(
                            row: -1,
                            rowCells: peekCells,
                            clusters: snapshot.peekClusters,
                            cols: cols,
                            info: info,
                            shaper: shaper,
                            padX: padX,
                            y: padY - fch + scrollY,
                            blockCursor: false,
                            cursorRow: cursorRow,
                            cursorCol: cursorCol,
                            hoverLink: p.hoverLink,
                            hoverSpan: p.hoverSpan,
                            into: &bg,
                            into: &glyphs,
                            into: &lines,
                            cacheable: true
                        )
                    }
                }
            }
            if fractionalScrollY {
                for r in 0..<rows {
                    rebuiltCount += 1
                    let rowCells = UnsafeBufferPointer(rebasing: allCells[(r * cols)..<((r + 1) * cols)])
                    let clusters = r < snapshot.rowClusters.count ? snapshot.rowClusters[r] : [:]
                    buildTransient { bg, glyphs, lines in
                        buildRowQuads(
                            row: r,
                            rowCells: rowCells,
                            clusters: clusters,
                            cols: cols,
                            info: info,
                            shaper: shaper,
                            padX: padX,
                            y: padY + Float(r) * fch + scrollY + anchorY,
                            blockCursor: bakedBlockCursor,
                            cursorRow: cursorRow,
                            cursorCol: cursorCol,
                            hoverLink: p.hoverLink,
                            hoverSpan: p.hoverSpan,
                            into: &bg,
                            into: &glyphs,
                            into: &lines,
                            cacheable: true
                        )
                    }
                }
            } else {
                for r in 0..<rows where dirtyRowFlags[r] {
                    rebuiltCount += 1
                    let rowCells = UnsafeBufferPointer(rebasing: allCells[(r * cols)..<((r + 1) * cols)])
                    let clusters = r < snapshot.rowClusters.count ? snapshot.rowClusters[r] : [:]
                    let wantLocalEcho: LocalEchoOverlay? = (activeEcho?.row == r) ? activeEcho : nil
                    var row = cachedRows[r]
                    cachedRows[r] = CachedRowQuads()
                    row.clear()
                    let result: BuiltRow
                    if wantLocalEcho != nil && !activeEchoByCol.isEmpty {
                        var localCells = Array(rowCells)
                        var localClusters = clusters
                        let sortedEntries = activeEchoByCol.values.sorted { $0.col < $1.col }
                        let edits = sortedEntries.map {
                            thurm_echo_edit(col: UInt32(clamping: $0.col), scalar: $0.scalar)
                        }
                        var clearCluster = [UInt8](repeating: 0, count: cols)
                        if thurm_apply_echo(&localCells, &clearCluster, cols, edits, edits.count,
                                            info.foreground, info.background), !localClusters.isEmpty {
                            for c in clearCluster.indices where clearCluster[c] != 0 {
                                localClusters.removeValue(forKey: c)
                            }
                        }
                        result = localCells.withUnsafeBufferPointer { localBuf in
                            buildRowQuads(
                                row: r,
                                rowCells: localBuf,
                                clusters: localClusters,
                                cols: cols,
                                info: info,
                                shaper: shaper,
                                padX: padX,
                                y: 0,
                                blockCursor: bakedBlockCursor,
                                cursorRow: cursorRow,
                                cursorCol: cursorCol,
                                hoverLink: p.hoverLink,
                                hoverSpan: p.hoverSpan,
                                into: &row.backgrounds,
                                into: &row.glyphs,
                                into: &row.decorations
                            )
                        }
                        let ulThickness = max(1, Float(shaper.lineThickness))
                        let ulY = min(Float(shaper.baseline + shaper.underlineOffset), fch - ulThickness)
                        let cursorTextRGB = (info.cursor_text_color & kNoColor) != 0
                            ? info.background
                            : info.cursor_text_color
                        for entry in sortedEntries where entry.underlined && entry.scalar != 0 {
                            let underBlockCursor = bakedBlockCursor
                                && r == cursorRow
                                && (entry.col == cursorCol || (cursorWide && entry.col == cursorCol + 1))
                            let ulRGB = underBlockCursor ? cursorTextRGB : foregroundColor(localCells[entry.col], info)
                            row.decorations.append(QuadInstance(
                                rect: SIMD4<Float>(padX + Float(entry.col) * fcw, ulY, fcw, ulThickness),
                                color: rgba(ulRGB, 0.42),
                                kind: QuadKind.solid,
                                pad0: QuadFlag.cursorInvertible
                            ))
                        }
                    } else {
                        result = buildRowQuads(
                            row: r,
                            rowCells: rowCells,
                            clusters: clusters,
                            cols: cols,
                            info: info,
                            shaper: shaper,
                            padX: padX,
                            y: 0,
                            blockCursor: bakedBlockCursor,
                            cursorRow: cursorRow,
                            cursorCol: cursorCol,
                            hoverLink: p.hoverLink,
                            hoverSpan: p.hoverSpan,
                            into: &row.backgrounds,
                            into: &row.glyphs,
                            into: &row.decorations,
                            cacheable: wantLocalEcho == nil
                        )
                    }
                    row.batch = result.batch
                    row.hasLink = result.hasLink
                    row.hasSelection = result.hasSelection
                    row.appliedHoverLink = p.hoverLink
                    row.appliedBlockCursorCol = (bakedBlockCursor && r == cursorRow) ? cursorCol : nil
                    row.appliedHoverSpan = (p.hoverSpan?.row == r)
                        ? RowHoverSpan(start: p.hoverSpan!.start, end: p.hoverSpan!.end)
                        : nil
                    row.appliedLocalEcho = wantLocalEcho
                    row.valid = !result.hadRetryFailure
                    cachedRows[r] = row
                }
                for r in 0..<rows where cachedRows[r].hasSelection {
                    anySelected = true
                    break
                }
            }
        }

        let partialWidth = activeBand.map { $0.leftCol > 0 || $0.rightCol < cols } ?? false
        if let band = activeBand {
            let bandOffsetY = band.offsetY
            if partialWidth {
                let bx = padX + Float(band.leftCol) * fcw
                let by = padY + Float(band.topRow) * fch + anchorY
                let bw = Float(band.rightCol - band.leftCol) * fcw
                let bh = Float(band.bottomRow - band.topRow) * fch
                bandBackgrounds.append(QuadInstance(
                    rect: SIMD4<Float>(bx, by, bw, bh),
                    color: rgba(info.background, p.opacity),
                    kind: QuadKind.solid
                ))
            }
            for edge in band.edgeRows where edge.cells.count == cols {
                let edgeY = padY + Float(edge.row) * fch + anchorY + bandOffsetY
                edge.cells.withUnsafeBufferPointer { edgeCells in
                    buildTransient { bg, glyphs, lines in
                        buildRowQuads(
                            row: edge.row,
                            rowCells: edgeCells,
                            clusters: edge.clusters,
                            cols: cols,
                            info: info,
                            shaper: shaper,
                            padX: padX,
                            y: edgeY,
                            blockCursor: false,
                            cursorRow: -1,
                            cursorCol: -1,
                            hoverLink: 0,
                            hoverSpan: nil,
                            into: &bg,
                            into: &glyphs,
                            into: &lines,
                            cacheable: true
                        )
                    }
                }
            }
        }

        if directPackingEnabled {
            directGrid = DirectGrid(rows: fractionalScrollY ? [] : cachedRows, transient: transient,
                                    clip: activeBand, partialWidth: partialWidth, padY: padY,
                                    height: fch, scrollY: scrollY, anchorY: anchorY)
        }
        let expandRows = directGrid == nil
        if expandRows {
            if activeBand == nil {
                for row in transient {
                    row.append(at: 0, backgrounds: &backgrounds, glyphs: &glyphQuads, decorations: &decorations)
                }
            }
            if !fractionalScrollY {
                for r in 0..<rows {
                    let row = cachedRows[r]
                    let inBand = activeBand.map { r >= $0.topRow && r < $0.bottomRow } ?? false
                    let rowY = padY + Float(r) * fch + scrollY + anchorY
                    if !inBand || partialWidth {
                        row.append(at: rowY, backgrounds: &backgrounds, glyphs: &glyphQuads, decorations: &decorations)
                    }
                    if let band = activeBand, inBand {
                        row.append(at: rowY + band.offsetY, backgrounds: &bandBackgrounds,
                                   glyphs: &bandGlyphQuads, decorations: &bandDecorations)
                    }
                    if !row.valid { cachedRows[r].clear() }
                }
            }
            if activeBand != nil {
                for row in transient {
                    row.append(at: 0, backgrounds: &bandBackgrounds, glyphs: &bandGlyphQuads,
                               decorations: &bandDecorations)
                }
            }
        }

        lastRebuiltRowCount = rebuiltCount

        if Self.shouldExtendPadding(mode: p.paddingExtend, modes: info.modes, valid: true) {
            buildPaddingQuads(p, info: info, cols: cols, rows: rows,
                              fcw: fcw, fch: fch, padX: padX, padY: padY, anchorY: anchorY)
        }

        let hasTransientPulse = p.copyPulseProgress >= 0 && p.copyPulseProgress < 1
            && p.copyPulseIntensity > 0 && !p.transientPulseSpans.isEmpty
        if anySelected || hasTransientPulse {
            buildSelectionQuads(p, info: info, cols: cols, rows: rows,
                                fcw: fcw, fch: fch, padX: padX, padY: padY + anchorY,
                                activeBand: activeBand)
        }

        // Cursor.
        if cursorShown {
            let cell = snapshot.cell(col: cursorCol, row: cursorRow)
            let echoOverwroteCursor = activeEcho?.row == cursorRow
                && (activeEchoByCol[cursorCol] != nil
                    || (((cell?.flags ?? 0) & CellFlag.wide) != 0 && activeEchoByCol[cursorCol + 1] != nil)
                    || (((cell?.flags ?? 0) & CellFlag.wideSpacer) != 0 && activeEchoByCol[cursorCol - 1] != nil))
            let fallback = echoOverwroteCursor ? info.foreground : (cell?.fg ?? info.foreground)
            let cursorRGB = (info.cursor_color & kNoColor) != 0 ? fallback : info.cursor_color
            let color = rgba(cursorRGB)
            if shape == CursorShapeCode.block {
                let cursorTextRGB = (info.cursor_text_color & kNoColor) != 0
                    ? info.background
                    : info.cursor_text_color
                activeCursorTextColor = rgba(cursorTextRGB)
            }
            let band = activeBand.map {
                thurm_cursor_band(left: Int32(clamping: $0.leftCol), top: Int32(clamping: $0.topRow),
                                  right: Int32(clamping: $0.rightCol), bottom: Int32(clamping: $0.bottomRow),
                                  offset_y: $0.offsetY)
            } ?? thurm_cursor_band()
            let rect = overrideRect ?? .zero
            let batch = thurm_cursor_overlays(thurm_cursor_input(
                cell_w: fcw, cell_h: fch, pad_x: padX, pad_y: padY, scroll_y: scrollY,
                anchor_y: anchorY, thickness: Float(p.cursorThickness),
                col: Int32(clamping: cursorCol), row: Int32(clamping: cursorRow), band: band,
                override_rect: thurm_overlay_rect(x: rect.x, y: rect.y, w: rect.z, h: rect.w),
                shape: shape, wide: cursorWide))
            func pixels(_ r: thurm_overlay_rect) -> SIMD4<Float> { SIMD4(r.x, r.y, r.w, r.h) }
            activeNonBandCursorRect = pixels(batch.active)
            activeBandCursorRect = pixels(batch.band_active)
            // The C array imports as a tuple of contiguous rectangles.
            withUnsafeBytes(of: batch.rects) { bytes in
                let rects = bytes.bindMemory(to: thurm_overlay_rect.self)
                for (i, r) in rects.prefix(Int(batch.count)).enumerated() {
                    let quad = QuadInstance(rect: pixels(r), color: color, kind: QuadKind.solid)
                    if batch.band_mask & (1 << i) != 0 {
                        if batch.under { bandCursorUnder.append(quad) } else { bandCursorOver.append(quad) }
                    } else {
                        if batch.under { cursorUnder.append(quad) } else { cursorOver.append(quad) }
                    }
                }
            }
        }
    }

    private func emitSyntheticPillText(_ text: String,
                                       atX startX: Float,
                                       baselineY: Float,
                                       color: SIMD4<Float>,
                                       shaper: FontShaper,
                                       into out: inout [QuadInstance]) {
        guard !text.isEmpty, let rows = shaper.glyphs.rustRows else { return }
        let style = thurm_label_style(
            x: startX, baseline_y: baselineY, r: color.x, g: color.y, b: color.z, a: color.w,
            width: UInt16(clamping: shaper.cellWidth), height: UInt16(clamping: shaper.cellHeight),
            baseline: UInt16(clamping: shaper.baseline))
        var label = text
        let result = label.withUTF8 { thurm_label_quads(rows.handle, $0.baseAddress, $0.count, style) }
        withExtendedLifetime(rows) {
            Self.appendRustQuads(result.quads, to: &out)
        }
        if result.retry { retryLater(nowProvider()) }
    }

    private func buildCommandBlockQuads(_ p: RenderParams) {
        guard snapshot.valid, !p.commandBlocks.isEmpty else { return }
        let info = snapshot.info
        guard (info.modes & TermMode.altScreen) == 0 else { return }
        let cols = snapshot.cols
        let rows = snapshot.rows
        guard cols > 0, rows > 0, p.viewportWidth > 0, p.viewportHeight > 0 else { return }

        let shaper = p.shaper
        let fcw = Float(shaper.cellWidth)
        let fch = Float(shaper.cellHeight)
        guard fcw > 0, fch > 0 else { return }

        let vw = Float(p.viewportWidth)
        let padX = Float(p.padX)
        let padY = Float(p.padY)
        let anchorY = anchorOffsetY(p)
        let hasPeek = p.scrollY > 0 && snapshot.peekCells.count == cols
        // Scale alpha with p.opacity when Metal owns the background alpha; when macOS draws
        // translucent backdrop in CALayer (`backgroundInLayer == true`), keep crisp straight alpha
        // so `coverPipeline` (`overlay`) dims/flashes consistently.
        let alphaScale: Float = p.backgroundInLayer ? 1.0 : min(1.0, max(0.0, p.opacity))
        guard alphaScale > 0 else { return }

        let isDark = ColorAdjuster.luminance(info.background, p3: p.colors.displayP3) < 0.5
        let failRGB: UInt32 = isDark ? 0xF87171 : 0xCF222E
        let runningRGB: UInt32 = isDark ? 0x58A6FF : 0x0969DA
        let foldRGB: UInt32 = isDark ? 0x7AA2F7 : 0x2563EB
        let neutralRGB: UInt32 = info.foreground

        let gridTopY = padY + anchorY
        let gridBottomY = padY + anchorY + Float(rows) * fch
        let gutter = CommandBlockRenderLayout.gutterGeometry(
            padX: p.padX,
            cellWidth: fcw,
            viewportWidth: p.viewportWidth
        )
        let cursorOnViewport = (info.modes & TermMode.showCursor) != 0
            && info.cursor_shape != CursorShapeCode.hidden
            && info.display_offset == 0

        for block in p.commandBlocks {
            let isHovered = p.hoveredBlockId == block.id
            let isFailed = (block.exitCode ?? 0) != 0
            let isRunning = block.phase == .running
            let isFolded = block.folded && block.hiddenOutputLines > 0

            let accentRGB: UInt32
            if isFailed {
                accentRGB = failRGB
            } else if isRunning {
                accentRGB = runningRGB
            } else if isFolded || isHovered {
                accentRGB = foldRGB
            } else {
                accentRGB = neutralRGB
            }

            // 1. Folded summary row strip + "▸ N lines folded" pill.
            if isFolded,
               let summaryRow = block.viewportEndRow ?? block.viewportPromptRow.map({
                   $0 + max(0, block.outputAbsRow - block.promptAbsRow)
               }),
               let foldLayout = CommandBlockRenderLayout.foldSummaryLayout(
                   summaryRow: summaryRow,
                   hiddenLines: block.hiddenOutputLines,
                   cols: cols,
                   rows: rows,
                   hasPeek: hasPeek,
                   padX: padX,
                   padY: padY,
                   cellWidth: fcw,
                   cellHeight: fch,
                   scrollY: p.scrollY,
                   anchorY: anchorY,
                   viewportWidth: vw
               ) {
                let sr = foldLayout.stripRadius
                let stripAlpha: Float = (isHovered ? 0.14 : 0.08) * alphaScale
                blockBackgrounds.append(QuadInstance(
                    rect: foldLayout.stripRect,
                    uv: SIMD4<Float>(sr, sr, sr, sr),
                    color: rgba(accentRGB, stripAlpha),
                    kind: QuadKind.roundedRect
                ))
                if let pillRect = foldLayout.pillRect, !foldLayout.label.isEmpty {
                    let pr = foldLayout.pillRadius
                    let pillAlpha: Float = (isHovered ? 0.28 : 0.18) * alphaScale
                    blockBackgrounds.append(QuadInstance(
                        rect: pillRect,
                        uv: SIMD4<Float>(pr, pr, pr, pr),
                        color: rgba(accentRGB, pillAlpha),
                        kind: QuadKind.roundedRect
                    ))
                    let textRGB = ColorAdjuster.contrasted(info.foreground, over: info.background, minimum: 4.5, p3: p.colors.displayP3)
                    let baselineY = padY + Float(summaryRow) * fch + p.scrollY + anchorY + Float(shaper.baseline)
                    emitSyntheticPillText(
                        foldLayout.label,
                        atX: foldLayout.textX,
                        baselineY: baselineY,
                        color: rgba(textRGB, 0.92 * alphaScale),
                        shaper: shaper,
                        into: &blockGlyphs
                    )
                }
            }

            // 2. Left gutter rail.
            if CommandBlockRenderLayout.shouldShowGutter(
                block: block,
                hoveredBlockId: p.hoveredBlockId,
                mode: p.commandBlocksGutter
            ),
               let visRange = CommandBlockRenderLayout.visibleRowRange(block: block, rows: rows, hasPeek: hasPeek),
               gutter.railWidth > 0,
               let rail = CommandBlockRenderLayout.railPlacement(
                   gutter: gutter, rows: visRange, top: gridTopY, bottom: gridBottomY,
                   scrollY: p.scrollY, cellHeight: fch
               ) {
                let rr = rail.radius
                let railAlpha: Float
                if isHovered {
                    railAlpha = 0.85 * alphaScale
                } else if isFailed || isRunning || isFolded {
                    railAlpha = 0.65 * alphaScale
                } else {
                    railAlpha = 0.24 * alphaScale
                }
                blockBackgrounds.append(QuadInstance(
                    rect: rail.rect,
                    uv: SIMD4<Float>(rr, rr, rr, rr),
                    color: rgba(accentRGB, railAlpha),
                    kind: QuadKind.roundedRect
                ))
            }

            // 3. Right-aligned duration & exit badge on finished prompt row (non-overlapping).
            if p.commandBlocksBadges,
               let badgeText = CommandBlockDurationFormatter.badgeText(for: block),
               let promptRow = block.viewportPromptRow,
               promptRow >= 0, promptRow < rows {
                var occupiedEnd = CommandBlockRenderLayout.occupiedEndColumn(snapshot: snapshot, row: promptRow)
                if cursorOnViewport && Int(info.cursor_row) == promptRow {
                    let cursorEnd = min(cols, Int(info.cursor_col) + (info.cursor_wide ? 2 : 1))
                    occupiedEnd = max(occupiedEnd, cursorEnd)
                }
                if let placement = CommandBlockRenderLayout.rightBadgePlacement(
                    promptRow: promptRow,
                    labelScalarCount: badgeText.unicodeScalars.count,
                    occupiedEndCol: occupiedEnd,
                    cols: cols,
                    rows: rows,
                    padX: padX,
                    padY: padY,
                    cellWidth: fcw,
                    cellHeight: fch,
                    scrollY: p.scrollY,
                    anchorY: anchorY,
                    viewportWidth: vw
                ) {
                    let pr = placement.cornerRadius
                    let bgAlpha: Float = (isFailed ? (isHovered ? 0.28 : 0.18) : (isHovered ? 0.22 : 0.13)) * alphaScale
                    blockBackgrounds.append(QuadInstance(
                        rect: placement.rect,
                        uv: SIMD4<Float>(pr, pr, pr, pr),
                        color: rgba(accentRGB, bgAlpha),
                        kind: QuadKind.roundedRect
                    ))
                    let rawTextRGB = isFailed ? failRGB : info.foreground
                    let textRGB = ColorAdjuster.contrasted(rawTextRGB, over: info.background, minimum: 4.5, p3: p.colors.displayP3)
                    let baselineY = padY + Float(promptRow) * fch + p.scrollY + anchorY + Float(shaper.baseline)
                    emitSyntheticPillText(
                        badgeText,
                        atX: placement.textX,
                        baselineY: baselineY,
                        color: rgba(textRGB, (isFailed ? 0.95 : 0.82) * alphaScale),
                        shaper: shaper,
                        into: &blockGlyphs
                    )
                }
            }
        }
    }

    private enum SelectionEdgeMask {
        static let left: UInt32 = 1 << 0
        static let right: UInt32 = 1 << 1
        static let top: UInt32 = 1 << 2
        static let bottom: UInt32 = 1 << 3
        static let filletTL: UInt32 = 1 << 4
        static let filletTR: UInt32 = 1 << 5
        static let filletBR: UInt32 = 1 << 6
        static let filletBL: UInt32 = 1 << 7
    }

    private func buildPaddingQuads(_ p: RenderParams, info: thurm_grid_info,
                                   cols: Int, rows: Int, fcw: Float, fch: Float,
                                   padX: Float, padY: Float, anchorY: Float = 0) {
        let vw = Float(p.viewportWidth)
        let vh = Float(p.viewportHeight)
        guard vw > 0, vh > 0, cols > 0, rows > 0 else { return }
        let gridX0 = padX
        let gridX1 = padX + Float(cols) * fcw
        let gridY0 = padY + anchorY
        let emptyTopRows = anchorY > 0 ? max(0, min(rows - 1, Int((anchorY / max(1, fch)).rounded()))) : 0
        let visibleRows = max(1, rows - emptyTopRows)
        let bottomEdgeY = padY + Float(rows) * fch
        let usePeek = p.scrollY > 0 && snapshot.peekCells.count == cols

        func nativePadding(fill: UInt32? = nil) {
            let a = colors.adjustments
            let params = thurm_padding(
                width: vw, height: vh, cell_w: fcw, cell_h: fch, pad_x: padX, pad_y: padY,
                anchor_y: anchorY, scroll_y: p.scrollY, foreground: info.foreground, background: info.background,
                fill: fill ?? 0, cols: info.cols, rows: info.rows, dominant: fill != nil,
                blend: a.blendBackgrounds, p3: a.displayP3)
            // Two edge runs per row/column, plus two peek strips and four corners.
            let limit = fill == nil ? 2 * (rows + cols) + 6 : 4
            withUnsafeTemporaryAllocation(of: QuadInstance.self, capacity: limit) { buffer in
                let count = thurm_padding_quads(params, snapshot.cells, snapshot.cells.count,
                                                snapshot.peekCells, usePeek ? cols : 0,
                                                a.palette, a.palette.count, buffer.baseAddress, limit)
                guard count >= 0, count <= limit else { return }
                paddingBackgrounds.append(contentsOf: buffer.prefix(count))
            }
        }
        if p.paddingExtendStyle == .dominantBackground {
            guard (anchorY <= 0 && gridY0 > 0) || bottomEdgeY < vh || gridX0 > 0 || gridX1 < vw else {
                return
            }
            guard fcw > 0, fch > 0 else { return }
            let colLower = max(0, min(cols, Int(floor((0 - gridX0) / fcw))))
            let colUpper = max(colLower, min(cols, Int(ceil((vw - gridX0) / fcw))))
            let clipY0 = max(0, gridY0)
            let clipY1 = min(vh, bottomEdgeY)
            guard clipY1 > clipY0 else { return }
            let rowLower = max(0, min(visibleRows, Int(floor((clipY0 - gridY0 - p.scrollY) / fch))))
            let rowUpper = max(rowLower, min(visibleRows, Int(ceil((clipY1 - gridY0 - p.scrollY) / fch))))
            let includePeek = usePeek
                && (gridY0 + p.scrollY > clipY0)
                && (gridY0 - fch + p.scrollY < clipY1)
            guard let bg = dominantGridBackground(
                info: info,
                cols: cols,
                colRange: colLower..<colUpper,
                rowRange: rowLower..<rowUpper,
                includePeek: includePeek,
                colorAdjustments: p.colors
            ) else {
                return
            }
            nativePadding(fill: bg)
            return
        }

        nativePadding()
    }

    private func buildSelectionQuads(_ p: RenderParams, info: thurm_grid_info,
                                     cols: Int, rows: Int, fcw: Float, fch: Float,
                                     padX: Float, padY: Float,
                                     activeBand: BandScrollParams?) {
        let radius = Self.clampedSelectionCornerRadius(p.selectionCornerRadius, cellWidth: fcw, cellHeight: fch)
        let color = rgba(info.selection_bg)

        let pulseExtra = p.copyPulseProgress >= 0 && p.copyPulseProgress < 1 && p.copyPulseIntensity > 0
            ? p.transientPulseSpans
            : []

        let hasPeek = p.scrollY > 0 && snapshot.peekCells.count == cols
        let grid = thurm_selection_grid(cols: cols, rows: rows, width: fcw, height: fch,
                                        pad_x: padX, pad_y: padY, scroll_y: p.scrollY, radius: radius)
        var band = thurm_selection_band()
        var edgeRows: [Int] = []
        var edgeCells: [thurm_cell] = []
        if let b = activeBand {
            band = thurm_selection_band(top: b.topRow, bottom: b.bottomRow, left: b.leftCol,
                                        right: b.rightCol, offset_y: b.offsetY)
            for edge in b.edgeRows where edge.cells.count == cols {
                edgeRows.append(edge.row)
                edgeCells.append(contentsOf: edge.cells)
            }
        }
        let pulse = pulseExtra.map { thurm_selection_pulse(row: $0.row, start: $0.startCol, end: $0.endCol) }
        var result = thurm_selection_result()
        var shifted = thurm_quad_slice()
        guard thurm_selection_from_grid(grid, snapshot.cells, snapshot.cells.count,
                                        snapshot.peekCells, hasPeek ? snapshot.peekCells.count : 0,
                                        band, edgeRows, edgeRows.count, edgeCells, edgeCells.count,
                                        pulse, pulse.count, [color.x, color.y, color.z, color.w],
                                        &result, &shifted) else { return }
        defer {
            thurm_selection_free(result.quads)
            thurm_selection_free(shifted)
        }
        Self.appendRustQuads(result.quads, to: &selectionQuads)
        Self.appendRustQuads(shifted, to: &bandSelectionQuads)
        if result.has_bounds {
            activeSelectionBounds = SIMD4(result.x0, result.y0, result.x1, result.y1)
        }
    }


    /// Whether edge-cell padding extension is active for `mode` and terminal `modes`.
    nonisolated static func shouldExtendPadding(mode: PaddingExtendMode, modes: UInt32, valid: Bool) -> Bool {
        guard valid else { return false }
        switch mode {
        case .off: return false
        case .automatic: return (modes & TermMode.altScreen) != 0
        case .always: return true
        }
    }

    /// Clamps selection corner radius to `[0, min(cellWidth, cellHeight) * 0.5]`.
    nonisolated static func clampedSelectionCornerRadius(_ radius: Float, cellWidth: Float, cellHeight: Float) -> Float {
        guard radius.isFinite, cellWidth > 0, cellHeight > 0 else { return 0 }
        return min(max(radius, 0), min(cellWidth, cellHeight) * 0.5)
    }

    /// Duration of the specular copy pulse animation in seconds.
    nonisolated static let copyPulseDuration: CFTimeInterval = 0.36

    /// Normalized copy pulse progress `0..<1` for `elapsed` seconds, or `nil` when finished/inactive.
    nonisolated static func copyPulseProgress(elapsed: CFTimeInterval,
                                              duration: CFTimeInterval = copyPulseDuration) -> Float? {
        guard elapsed >= 0, duration > 0, elapsed < duration else { return nil }
        return Float(elapsed / duration)
    }

    /// Smooth fade-in / fade-out envelope for the specular copy pulse at progress `t` in `0...1`.
    nonisolated static func copyPulseEnvelope(at t: Float) -> Float {
        let u = min(max(t, 0), 1)
        func smoothstep(_ edge0: Float, _ edge1: Float, _ x: Float) -> Float {
            let s = min(max((x - edge0) / (edge1 - edge0), 0), 1)
            return s * s * (3 - 2 * s)
        }
        return smoothstep(0, 0.18, u) * (1 - smoothstep(0.45, 1, u))
    }

    /// Builds selection highlight quads with per-corner convex rounding, concave inner fillets
    /// between adjacent rows of differing widths, and open outer-edge bitmasks (`pad0`) so
    /// interior joined seams never show horizontal rim stripes.
    nonisolated static func selectionQuads(spansPerRow: [[(x0: Float, x1: Float)]],
                                           rowY: (Int) -> Float,
                                           cellHeight: Float,
                                           radius: Float,
                                           color: SIMD4<Float>) -> (quads: [QuadInstance], bounds: SIMD4<Float>?) {
        var spans: [thurm_selection_span] = []
        for (row, items) in spansPerRow.enumerated() where !items.isEmpty {
            let y = rowY(row)
            for item in items {
                spans.append(thurm_selection_span(row: UInt32(clamping: row), x0: item.x0, x1: item.x1, y: y))
            }
        }
        var result = thurm_selection_result()
        guard thurm_selection_quads(spans, spans.count, cellHeight, radius,
                                    [color.x, color.y, color.z, color.w], &result) else { return ([], nil) }
        defer { thurm_selection_free(result.quads) }
        var output: [QuadInstance] = []
        appendRustQuads(result.quads, to: &output)
        return (output, result.has_bounds ? SIMD4(result.x0, result.y0, result.x1, result.y1) : nil)
    }

    // MARK: Images

    private struct ImageQuadBatches {
        var below: [(QuadInstance, MTLTexture)] = []
        var above: [(QuadInstance, MTLTexture)] = []
        var bandBelow: [(QuadInstance, MTLTexture)] = []
        var bandAbove: [(QuadInstance, MTLTexture)] = []
    }

    private func imageQuads(_ p: RenderParams, device: MTLDevice,
                            activeBand: BandScrollParams?) -> ImageQuadBatches {
        var batches = ImageQuadBatches()
        let now = nowProvider()
        defer {
            // Evict textures of images not shown for a while (only this renderer's).
            imageCache.prune(owner: ownerID, now: now, grace: Self.imageGrace)
        }
        guard snapshot.valid, !snapshot.images.isEmpty else { return batches }
        let cw = Float(p.shaper.cellWidth)
        let ch = Float(p.shaper.cellHeight)
        // Everything placed this draw is in use before any texture is admitted, so making room
        // for one never evicts another shown in the same frame.
        imageCache.touch(owner: ownerID, images: snapshot.images.map(\.image), now: now)
        let anchorY = anchorOffsetY(p)
        for placement in snapshot.images {
            let cached: ImageTextureCache.CachedImage
            switch imageEntry(for: placement.image, pane: p.pane, device: device, now: now) {
            case .ready(let entry):
                cached = entry
            case .stale(let entry):
                cached = entry
                schedule.immediate = true
            case .missing:
                schedule.immediate = true
                continue
            case .retryLater(let earlier):
                retryLater(now)
                guard let earlier else { continue }
                cached = earlier
            case .invalid:
                continue
            }
            let tex = cached.texture
            let origW = Float(max(1, cached.origWidth))
            let origH = Float(max(1, cached.origHeight))
            let scaleX = Float(tex.width) / origW
            let scaleY = Float(tex.height) / origH
            let srcW = placement.src_w > 0 ? Float(placement.src_w) : origW
            let srcH = placement.src_h > 0 ? Float(placement.src_h) : origH
            let dstW = placement.dst_w > 0 ? Float(placement.dst_w)
                : placement.cols > 0 ? Float(placement.cols) * cw : srcW
            let dstH = placement.dst_h > 0 ? Float(placement.dst_h)
                : placement.rows > 0 ? Float(placement.rows) * ch : srcH
            let inBand = activeBand.map { band in
                let row = Int(placement.row)
                let col = Int(placement.col)
                return row >= band.topRow && row < band.bottomRow
                    && col >= band.leftCol && col < band.rightCol
            } ?? false
            let x = Float(p.padX) + Float(placement.col) * cw + Float(placement.x_offset)
            let y = Float(p.padY) + Float(placement.row) * ch + Float(placement.y_offset)
                + p.scrollY + anchorY + (inBand ? (activeBand?.offsetY ?? 0) : 0)
            let u0 = Float(placement.src_x) * scaleX
            let v0 = Float(placement.src_y) * scaleY
            let quad = QuadInstance(rect: SIMD4<Float>(x, y, dstW, dstH),
                                    uv: SIMD4<Float>(u0, v0, u0 + srcW * scaleX, v0 + srcH * scaleY),
                                    color: SIMD4<Float>(1, 1, 1, 1), kind: QuadKind.image)
            if inBand {
                if placement.z < 0 {
                    batches.bandBelow.append((quad, tex))
                } else {
                    batches.bandAbove.append((quad, tex))
                }
            } else if placement.z < 0 {
                batches.below.append((quad, tex))
            } else {
                batches.above.append((quad, tex))
            }
        }
        return batches
    }

    internal func imageEntry(for image: UInt32, pane key: PaneKey, device: MTLDevice,
                             now: CFTimeInterval) -> ImageLookup {
        guard let serial = imageProvider.serial(key, image) else { return .missing }
        if let cached = imageCache.touchAndGetImage(owner: ownerID, image: image, now: now),
           cached.serial == serial {
            return .ready(cached)
        }
        return imageProvider.withPixels(key, image) { width, height, pixels in
            guard let src = pixels, width > 0, height > 0, width <= 16384, height <= 16384 else {
                return .invalid
            }

            let srcW = Int(width), srcH = Int(height)
            guard let (dstW, dstH) = imageTarget(width: srcW, height: srcH) else { return .invalid }
            guard dstW != srcW || dstH != srcH else {
                // Direct upload: drop any moot downscale of an earlier oversized version first.
                imageCache.dropPendingDownscale(owner: ownerID, image: image)
                let earlier = imageCache.touchAndGetImage(owner: ownerID, image: image, now: now)
                guard let (made, admission) = allocateImageTexture(device: device, width: srcW, height: srcH,
                                                                   replacing: image, pixels: src, now: now) else {
                    return .retryLater(earlier)
                }
                let entry = ImageTextureCache.CachedImage(serial: serial, texture: made,
                                                          origWidth: width, origHeight: height,
                                                          lastUsed: now)
                imageCache.commitImage(entry, for: image, admission: admission)
                return .ready(entry)
            }

            // Downscale oversized Kitty images to fit both dimension and byte caps. The box filter
            // reads every source pixel, so it runs a slice at a time: each draw spends at most
            // `downsampleBudget` source pixels over all images, and the image is skipped (another
            // frame requested) until its texture is complete. Rows go up in bands through one
            // small buffer, never a destination-sized scratch image.
            let stale = imageCache.touchAndGetImage(owner: ownerID, image: image, now: now)
            let waiting: ImageLookup = stale.map { .stale($0) } ?? .missing
            var job: ImageTextureCache.PendingDownscale
            var checkedOutEpoch: UInt64 = 0
            var newAdmission: ImageTextureCache.Admission? = nil
            if var existing = imageCache.checkoutPendingDownscale(
                owner: ownerID, image: image, srcWidth: width, srcHeight: height,
                dstWidth: dstW, dstHeight: dstH, now: now
            ) {
                if serial != existing.pending.startSerial { existing.pending.mixed = true }
                job = existing.pending
                checkedOutEpoch = existing.epoch
            } else {
                // No texture for a job this draw can't start on: the next draw makes it.
                guard downsampleBudgetLeft > 0 else { return waiting }
                // Over the texture memory cap even after evicting what this draw doesn't show:
                // tried again after a backoff (images shown less recently age out meanwhile).
                guard let (made, admission) = allocateImageTexture(device: device, width: dstW, height: dstH,
                                                                   replacing: nil, pixels: nil, now: now) else {
                    return .retryLater(stale)
                }
                job = ImageTextureCache.PendingDownscale(startSerial: serial, mixed: false,
                                                         srcWidth: width, srcHeight: height,
                                                         texture: made, nextRow: 0, lastUsed: now)
                newAdmission = admission
            }
            job.lastUsed = now
            guard advanceDownscale(&job, source: src) else {
                if let admission = newAdmission {
                    imageCache.cancelAdmission(admission)
                } else {
                    imageCache.savePendingDownscale(job, for: image, owner: ownerID, epoch: checkedOutEpoch)
                }
                return .retryLater(stale)
            }
            guard job.nextRow >= dstH else {
                if let admission = newAdmission {
                    imageCache.commitPendingDownscale(job, for: image, admission: admission)
                } else {
                    imageCache.savePendingDownscale(job, for: image, owner: ownerID, epoch: checkedOutEpoch)
                }
                return waiting
            }
            if job.mixed {
                // Rows from more than one version: shown now, filed under the version it started
                // from, and returned as `.stale` so the replacement frame schedules immediately.
                let entry = ImageTextureCache.CachedImage(serial: job.startSerial, texture: job.texture,
                                                          origWidth: width, origHeight: height, lastUsed: now)
                if let admission = newAdmission {
                    imageCache.commitImage(entry, for: image, admission: admission)
                } else {
                    imageCache.promotePendingDownscale(entry, for: image, owner: ownerID, epoch: checkedOutEpoch)
                }
                return .stale(entry)
            }
            let entry = ImageTextureCache.CachedImage(serial: serial, texture: job.texture,
                                                      origWidth: width, origHeight: height, lastUsed: now)
            if let admission = newAdmission {
                imageCache.commitImage(entry, for: image, admission: admission)
            } else {
                imageCache.promotePendingDownscale(entry, for: image, owner: ownerID, epoch: checkedOutEpoch)
            }
            return .ready(entry)
        } ?? .missing
    }

    private func imageTarget(width: Int, height: Int) -> (Int, Int)? {
        guard maxImageDim > 0, maxSingleImageBytes >= 4 else { return nil }
        let size = thurm_render_image_target(width, height, maxImageDim, maxSingleImageBytes)
        guard size.width > 0, size.height > 0 else { return nil }
        return (size.width, size.height)
    }

    /// Reserve the full texture before allocating. A nil source means
    /// a pending downscale, which must stay unpublished until the last band lands.
    private func allocateImageTexture(device: MTLDevice, width: Int, height: Int,
                                      replacing: UInt32?, pixels: UnsafePointer<UInt8>?,
                                      now: CFTimeInterval) -> (MTLTexture, ImageTextureCache.Admission)? {
        let bytes = width * height * 4
        guard let admission = admitImageTexture(bytes: bytes, replacing: replacing, now: now) else {
            return nil
        }
        let raw = withExtendedLifetime(device) {
            thurm_render_image_new(Unmanaged.passUnretained(device as AnyObject).toOpaque(),
                                   width, height, bytes, pixels)
        }
        guard let raw, let texture = Unmanaged<AnyObject>.fromOpaque(raw).takeRetainedValue() as? MTLTexture else {
            imageCache.cancelAdmission(admission)
            return nil
        }
        return (texture, admission)
    }

    private func advanceDownscale(_ job: inout ImageTextureCache.PendingDownscale,
                                  source src: UnsafePointer<UInt8>) -> Bool {
        let width = Int(job.srcWidth), height = Int(job.srcHeight)
        let texture = job.texture
        return withExtendedLifetime(texture) {
            thurm_render_image_downsample(Unmanaged.passUnretained(texture as AnyObject).toOpaque(),
                                          src, width * height * 4, width, height,
                                          &job.nextRow, &downsampleBudgetLeft)
        }
    }

    /// Forget cached image textures (e.g. after reconnecting).
    func resetImages() {
        imageCache.removeAll(owner: ownerID)
    }

    /// Makes room for a new image texture of `bytes` in the shared `imageCache`, evicting the
    /// least recently drawn textures this draw doesn't use. Nil when it can't fit.
    private func admitImageTexture(bytes: Int, replacing: UInt32?,
                                   now: CFTimeInterval) -> ImageTextureCache.Admission? {
        imageCache.admit(owner: ownerID, bytes: bytes, replacing: replacing, now: now)
    }

    /// The largest image texture side; bigger images are downscaled to fit.
    #if os(iOS)
    nonisolated static let maxImageTextureDim = 4096
    nonisolated static let imageTextureBudget = 128 * 1024 * 1024
    #else
    nonisolated static let maxImageTextureDim = 16384
    nonisolated static let imageTextureBudget = 256 * 1024 * 1024
    #endif
    nonisolated static let maxSingleImageTextureBytes = imageTextureBudget / 2

    nonisolated private static func textureBytesExceed(_ w: Int, _ h: Int, maxBytes: Int) -> Bool {
        let (px, ov1) = w.multipliedReportingOverflow(by: h)
        if ov1 { return true }
        let (bytes, ov2) = px.multipliedReportingOverflow(by: 4)
        return ov2 || bytes > maxBytes
    }

    /// The most source pixels one draw box-filters, over all images (a few ms on a phone); a
    /// larger image finishes over the next frames.
    nonisolated static let downsampleBudget = 2_000_000

    #if DEBUG
    /// Computes downscale target dimensions when an image exceeds `maxDim` on either side or
    /// `maxBytes` as uncompressed RGBA8, returning `nil` when direct upload fits both limits.
    nonisolated static func downscaleTarget(width: Int, height: Int,
                                            maxDim: Int, maxBytes: Int) -> (width: Int, height: Int)? {
        guard width > 0, height > 0, maxDim > 0, maxBytes > 0 else { return nil }
        if width <= maxDim && height <= maxDim && !textureBytesExceed(width, height, maxBytes: maxBytes) {
            return nil
        }
        var ratio = min(Double(maxDim) / Double(width), Double(maxDim) / Double(height))
        let rawBytes = Double(width) * Double(height) * 4
        if rawBytes > Double(maxBytes) {
            ratio = min(ratio, sqrt(Double(maxBytes) / rawBytes))
        }
        var dstW = max(1, min(maxDim, Int((Double(width) * ratio).rounded(.down))))
        var dstH = max(1, min(maxDim, Int((Double(height) * ratio).rounded(.down))))
        while textureBytesExceed(dstW, dstH, maxBytes: maxBytes) {
            if dstW == 1 && dstH == 1 { break }
            if dstH == 1 {
                dstW = max(1, min(dstW - 1, maxBytes / 4))
            } else if dstW == 1 {
                dstH = max(1, min(dstH - 1, maxBytes / 4))
            } else if dstW >= dstH {
                dstW -= 1
            } else {
                dstH -= 1
            }
        }
        return (dstW, dstH)
    }

    /// Which `resident` textures to evict so `bytes` more fit under `cap`: the least recently
    /// drawn first, never one drawn this draw (`lastUsed == now`). Nil when it can't fit.
    nonisolated static func evictions(adding bytes: Int, resident: [(key: Int, bytes: Int, lastUsed: Double)],
                                      cap: Int, now: Double) -> [Int]? {
        guard resident.count <= Int(THURM_IMAGE_EVICTION_LIMIT) else { return nil }
        let items = resident.map {
            thurm_image_resident(key: $0.key, bytes: $0.bytes, last_used: $0.lastUsed)
        }
        var keys = [Int](repeating: 0, count: items.count)
        let count = thurm_render_image_evictions(bytes, items, items.count, cap, now, &keys)
        guard count >= 0, count <= keys.count else { return nil }
        keys.removeLast(keys.count - count)
        return keys
    }

    /// Source pixels one destination row reads along x: each output pixel's footprint, edge
    /// pixels it shares with a neighbour counted for both (they are read twice).
    nonisolated static func horizontalVisits(srcWidth srcW: Int, dstWidth dstW: Int) -> Int {
        var n = 0
        for x in 0..<dstW {
            let sx0 = x * srcW / dstW
            let sx1 = min(srcW, ((x + 1) * srcW + dstW - 1) / dstW)
            n += sx1 - sx0
        }
        return n
    }

    /// How many destination rows from `y0` (at most `maxRows`) `downsample` can do within
    /// `budget` source-pixel reads, and what they cost: a row reads `horizontalVisits` times its
    /// footprint's source rows. Stops before a row would exceed the budget. A row costs at most
    /// (srcW + dstW) × (srcH / dstH + 2), well under `downsampleBudget` for any image up to
    /// 16384² downscaled to 4096², so a fresh draw always makes progress.
    nonisolated static func rowsWithin(budget: Int, from y0: Int, maxRows: Int, srcHeight srcH: Int,
                                       dstHeight dstH: Int, horizontalVisits: Int) -> (rows: Int, cost: Int) {
        var rows = 0, cost = 0
        while rows < maxRows {
            let y = y0 + rows
            let sy0 = y * srcH / dstH
            let sy1 = min(srcH, ((y + 1) * srcH + dstH - 1) / dstH)
            let row = horizontalVisits * (sy1 - sy0)
            if cost + row > budget { break }
            cost += row
            rows += 1
        }
        return (rows, cost)
    }

    /// The most scratch memory an oversized image's downscale holds at once.
    nonisolated static let downsampleBandBytes = 1 << 20
    /// Box-filters straight (non-premultiplied) RGBA `src` (`width`×`height`) down to
    /// `toWidth`×`toHeight`, writing destination `rows` tightly packed into `dst`. Each output
    /// pixel averages the source area it covers, partly covered edge pixels weighted by their
    /// overlap, and colour weighted by alpha so transparent pixels don't darken it. That keeps
    /// detail (fine stripes, thin lines) a point sample would drop, at any ratio, 3:2 included.
    nonisolated static func downsample(_ src: UnsafePointer<UInt8>, width srcW: Int, height srcH: Int,
                                       toWidth dstW: Int, height dstH: Int, rows: Range<Int>,
                                       into dst: UnsafeMutablePointer<UInt8>) {
        // Exact integer geometry: along x, source pixel `sx` spans [sx·dstW, (sx+1)·dstW) and
        // output pixel `x` spans [x·srcW, (x+1)·srcW); likewise along y. Overlaps are the weights,
        // and an output pixel's whole footprint is srcW·srcH.
        let area = UInt64(srcW) * UInt64(srcH)
        for (i, y) in rows.enumerated() {
            let fy0 = y * srcH, fy1 = (y + 1) * srcH
            let sy0 = fy0 / dstH, sy1 = min(srcH, (fy1 + dstH - 1) / dstH)
            let out = dst + i * dstW * 4
            for x in 0..<dstW {
                let fx0 = x * srcW, fx1 = (x + 1) * srcW
                let sx0 = fx0 / dstW, sx1 = min(srcW, (fx1 + dstW - 1) / dstW)
                var r: UInt64 = 0, g: UInt64 = 0, b: UInt64 = 0, a: UInt64 = 0
                for sy in sy0..<sy1 {
                    let wy = UInt64(min(fy1, (sy + 1) * dstH) - max(fy0, sy * dstH))
                    var s = src + (sy * srcW + sx0) * 4
                    for sx in sx0..<sx1 {
                        let wx = UInt64(min(fx1, (sx + 1) * dstW) - max(fx0, sx * dstW))
                        let wa = wx * wy * UInt64(s[3])
                        r += UInt64(s[0]) * wa
                        g += UInt64(s[1]) * wa
                        b += UInt64(s[2]) * wa
                        a += wa
                        s += 4
                    }
                }
                let d = out + x * 4
                if a == 0 {
                    d[0] = 0; d[1] = 0; d[2] = 0; d[3] = 0
                } else {
                    d[0] = UInt8((r + a / 2) / a)
                    d[1] = UInt8((g + a / 2) / a)
                    d[2] = UInt8((b + a / 2) / a)
                    d[3] = UInt8((a + area / 2) / area)
                }
            }
        }
    }
    #endif
}
