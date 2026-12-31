import Darwin
import Foundation
import Metal
import os
import simd
#if THURM_RUST_RENDERER
import CThurm
#endif

/// Built-in Shadertoy-compatible cursor trail presets (`[cursor] shader`).
enum CursorShaderPreset: String, CaseIterable, Sendable {
    case none
    case warp
    case sweep
    case comet
    case blaze
    case blazeTapered = "blaze_tapered"
    case blazeNoTrail = "blaze_no_trail"
    case rainbow
    case gradient
    case frozen

    var fragmentFunctionName: String? {
        switch self {
        case .none: return nil
        case .warp: return "cursor_preset_warp"
        case .sweep: return "cursor_preset_sweep"
        case .comet: return "cursor_preset_comet"
        case .blaze: return "cursor_preset_blaze"
        case .blazeTapered: return "cursor_preset_blaze_tapered"
        case .blazeNoTrail: return "cursor_preset_blaze_no_trail"
        case .rainbow: return "cursor_preset_rainbow"
        case .gradient: return "cursor_preset_gradient"
        case .frozen: return "cursor_preset_frozen"
        }
    }
}

/// Active cursor shader configuration resolved from `AppConfig`.
enum CursorShaderSource: Equatable, Sendable {
    case none
    case preset(CursorShaderPreset)
    case custom(path: String)

    static func resolve(preset: CursorShaderPreset, customPath: String) -> CursorShaderSource {
        let trimmed = customPath.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty {
            return .custom(path: trimmed)
        }
        return preset == .none ? .none : .preset(preset)
    }
}

/// Uniform block shared with Metal cursor trail shaders (128 bytes, 16-byte aligned).
struct CursorShaderUniforms: Equatable, Sendable {
    var iResolution: SIMD3<Float> = .zero
    var iCurrentCursor: SIMD4<Float> = .zero
    var iPreviousCursor: SIMD4<Float> = .zero
    var iCurrentCursorColor: SIMD4<Float> = .zero
    var iPreviousCursorColor: SIMD4<Float> = .zero
    var iTime: Float = 0
    var iTimeDelta: Float = 0
    var iTimeCursorChange: Float = 0
    var duration: Float = 0.45
    var iFrame: Int32 = 0
    var displayP3: UInt32 = 0
    var _pad0: UInt32 = 0
    var _pad1: UInt32 = 0
    var iVisibleCursor: SIMD4<Float> = .zero
}

enum CursorShaderError: Error, Equatable, Sendable {
    case emptyPath
    case invalidPath
    case openFailed(Int32)
    case notRegularFile
    case fileTooLarge
    case invalidUTF8
    case emptySource
    case unsupportedDirective(String)
    case missingMainImage
    case compileFailed(String)
}

struct CursorGridPosition: Equatable, Sendable {
    let col: Int
    let row: Int
}

/// Tracks cursor position jumps across panes within the active tab and expires cleanly to 0% idle GPU.
struct CursorEffectTimeline: Sendable {
    static let defaultDuration: CFTimeInterval = 0.45
    static let defaultMinHorizontalDistance = 2
    static let maxMinHorizontalDistance = 1000

    private struct TrackedCursor: Sendable {
        var tabID: ObjectIdentifier?
        var pane: PaneKey
        var rect: SIMD4<Float>
        var color: SIMD4<Float>
        var gridPosition: CursorGridPosition
    }

    private struct ActiveTrail: Sendable {
        var startRect: SIMD4<Float>
        var endRect: SIMD4<Float>
        var startColor: SIMD4<Float>
        var endColor: SIMD4<Float>
        var endPane: PaneKey
        var endGridPosition: CursorGridPosition
        var changeTime: CFTimeInterval
        var duration: CFTimeInterval
    }

    private var tracked: TrackedCursor?
    private var activeTrail: ActiveTrail?
    private var timeOrigin: CFTimeInterval = 0
    private var lastFrameTime: CFTimeInterval = 0
    private var frameCounter: Int32 = 0

    mutating func reset() {
        tracked = nil
        activeTrail = nil
        timeOrigin = 0
        lastFrameTime = 0
        frameCounter = 0
    }

    /// Records the focused cursor rectangle (top-left pixel coordinates in the overlay) and color.
    /// Returns `true` when an animated cursor trail should begin or continue.
    @discardableResult
    mutating func recordCursor(pane: PaneKey,
                               tabID: ObjectIdentifier?,
                               rect: SIMD4<Float>,
                               color: SIMD4<Float>,
                               now: CFTimeInterval,
                               duration: CFTimeInterval,
                               gridPosition: CursorGridPosition,
                               minHorizontalDistance: Int = CursorEffectTimeline.defaultMinHorizontalDistance) -> Bool {
        guard rect.z > 0, rect.w > 0, duration > 0 else {
            reset()
            return false
        }
        guard let prev = tracked, prev.tabID == tabID else {
            tracked = TrackedCursor(tabID: tabID,
                                    pane: pane,
                                    rect: rect,
                                    color: color,
                                    gridPosition: gridPosition)
            activeTrail = nil
            timeOrigin = now
            lastFrameTime = now
            frameCounter = 0
            return false
        }
        let prevCenter = SIMD2<Float>(prev.rect.x + prev.rect.z * 0.5,
                                      prev.rect.y + prev.rect.w * 0.5)
        let nextCenter = SIMD2<Float>(rect.x + rect.z * 0.5,
                                      rect.y + rect.w * 0.5)
        let delta = nextCenter - prevCenter
        let distSq = delta.x * delta.x + delta.y * delta.y
        let sizeChanged = abs(rect.z - prev.rect.z) >= 1.0 || abs(rect.w - prev.rect.w) >= 1.0
        let minDistSq: Float = pane == prev.pane ? 1.0 : 0.25
        if distSq < minDistSq && !sizeChanged {
            tracked = TrackedCursor(tabID: tabID,
                                    pane: pane,
                                    rect: prev.rect,
                                    color: color,
                                    gridPosition: gridPosition)
            let active = isActive(at: now)
            if active, var trail = activeTrail,
               trail.endPane == prev.pane,
               trail.endGridPosition == prev.gridPosition,
               trail.endRect == prev.rect {
                trail.endColor = color
                activeTrail = trail
            }
            return active
        }
        if minHorizontalDistance > 0 && pane == prev.pane
            && gridPosition.row == prev.gridPosition.row
            && abs(gridPosition.col - prev.gridPosition.col) < minHorizontalDistance {
            tracked = TrackedCursor(tabID: tabID,
                                    pane: pane,
                                    rect: rect,
                                    color: color,
                                    gridPosition: gridPosition)
            return isActive(at: now)
        }
        if !isActive(at: now) {
            timeOrigin = now
            lastFrameTime = now
            frameCounter = 0
        }
        activeTrail = ActiveTrail(startRect: prev.rect,
                                  endRect: rect,
                                  startColor: prev.color,
                                  endColor: color,
                                  endPane: pane,
                                  endGridPosition: gridPosition,
                                  changeTime: now,
                                  duration: duration)
        tracked = TrackedCursor(tabID: tabID,
                                pane: pane,
                                rect: rect,
                                color: color,
                                gridPosition: gridPosition)
        return true
    }

    func isActive(at now: CFTimeInterval) -> Bool {
        guard let trail = activeTrail else { return false }
        return trail.duration > 0 && now >= trail.changeTime && (now - trail.changeTime) < trail.duration
    }

    mutating func uniforms(at now: CFTimeInterval,
                           viewportSize: SIMD2<Float>,
                           displayP3: Bool,
                           visibleCursorRect: SIMD4<Float>? = nil) -> CursorShaderUniforms? {
        guard let trail = activeTrail, isActive(at: now), viewportSize.x > 0, viewportSize.y > 0 else {
            return nil
        }
        let dt = max(0, now - lastFrameTime)
        lastFrameTime = now
        frameCounter &+= 1
        let vh = viewportSize.y
        // Convert top-left Metal pixel coordinates to bottom-up Shadertoy cursor coordinates
        // (xy = top-left corner in bottom-left origin, zw = width, height).
        let glCur = SIMD4<Float>(trail.endRect.x, vh - trail.endRect.y, trail.endRect.z, trail.endRect.w)
        let glPrev = SIMD4<Float>(trail.startRect.x, vh - trail.startRect.y, trail.startRect.z, trail.startRect.w)
        let glVisible: SIMD4<Float>
        if let r = visibleCursorRect,
           r.x.isFinite, r.y.isFinite, r.z.isFinite, r.w.isFinite,
           r.z > 0, r.w > 0 {
            glVisible = SIMD4<Float>(r.x, vh - r.y, r.z, r.w)
        } else {
            glVisible = .zero
        }
        return CursorShaderUniforms(
            iResolution: SIMD3<Float>(viewportSize.x, viewportSize.y, 1.0),
            iCurrentCursor: glCur,
            iPreviousCursor: glPrev,
            iCurrentCursorColor: trail.endColor,
            iPreviousCursorColor: trail.startColor,
            iTime: Float(now - timeOrigin),
            iTimeDelta: Float(dt),
            iTimeCursorChange: Float(trail.changeTime - timeOrigin),
            duration: Float(max(trail.duration, 1e-4)),
            iFrame: frameCounter,
            displayP3: displayP3 ? 1 : 0,
            iVisibleCursor: glVisible
        )
    }
}

struct CustomShaderCacheKey: Hashable, Sendable {
    let resolvedPath: String
    let dev: UInt64
    let ino: UInt64
    let mtimeSec: Int
    let mtimeNsec: Int
    let size: Int64
}

/// Safely reads custom `.glsl` shader files (supporting Nix/Home Manager symlinks while blocking
/// FIFOs, directories, devices, and oversized files) bounded to 64 KiB.
enum CursorShaderFileLoader {
    static let maxBytes = 65_536

    static func expandPath(_ rawPath: String) -> String? {
        let trimmed = rawPath.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !trimmed.utf8.contains(0) else { return nil }
        if trimmed == "~" {
            return NSHomeDirectory()
        }
        if trimmed.hasPrefix("~/") {
            let home = NSHomeDirectory()
            return home + String(trimmed.dropFirst(1))
        }
        return trimmed
    }

    static func cacheKey(for rawPath: String) -> CustomShaderCacheKey? {
        guard let expanded = expandPath(rawPath) else { return nil }
        let fd = expanded.withCString { cPath in
            Darwin.open(cPath, O_RDONLY | O_NONBLOCK | O_CLOEXEC)
        }
        guard fd >= 0 else { return nil }
        defer { Darwin.close(fd) }
        var st = stat()
        guard Darwin.fstat(fd, &st) == 0 else { return nil }
        return makeCacheKey(resolvedPath: expanded, statInfo: st)
    }

    private static func makeCacheKey(resolvedPath: String, statInfo st: stat) -> CustomShaderCacheKey {
        CustomShaderCacheKey(
            resolvedPath: resolvedPath,
            dev: UInt64(bitPattern: Int64(st.st_dev)),
            ino: UInt64(st.st_ino),
            mtimeSec: st.st_mtimespec.tv_sec,
            mtimeNsec: st.st_mtimespec.tv_nsec,
            size: Int64(st.st_size)
        )
    }

    static func readCustomShader(at rawPath: String,
                                 maxBytes: Int = CursorShaderFileLoader.maxBytes) -> Result<(source: String, key: CustomShaderCacheKey), CursorShaderError> {
        guard let expanded = expandPath(rawPath) else {
            return .failure(rawPath.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? .emptyPath : .invalidPath)
        }
        // Allow regular files reached through symlinks (e.g. Nix / Home Manager / Stow),
        // while `O_NONBLOCK` + post-open `fstat` (`S_IFREG`) blocks FIFOs, devices, and dirs.
        let fd = expanded.withCString { cPath in
            Darwin.open(cPath, O_RDONLY | O_NONBLOCK | O_CLOEXEC)
        }
        guard fd >= 0 else {
            return .failure(.openFailed(errno))
        }
        defer { Darwin.close(fd) }

        var st = stat()
        guard Darwin.fstat(fd, &st) == 0 else {
            return .failure(.openFailed(errno))
        }
        guard (st.st_mode & S_IFMT) == S_IFREG else {
            return .failure(.notRegularFile)
        }
        guard st.st_size > 0 && st.st_size <= off_t(maxBytes) else {
            return .failure(st.st_size == 0 ? .emptySource : .fileTooLarge)
        }

        var data = Data()
        data.reserveCapacity(Int(st.st_size))
        var buf = [UInt8](repeating: 0, count: 4096)
        while true {
            let n = buf.withUnsafeMutableBytes { ptr -> ssize_t in
                Darwin.read(fd, ptr.baseAddress, ptr.count)
            }
            if n < 0 {
                if errno == EINTR { continue }
                return .failure(.openFailed(errno))
            }
            if n == 0 { break }
            if data.count + n > maxBytes {
                return .failure(.fileTooLarge)
            }
            data.append(contentsOf: buf.prefix(n))
        }
        guard !data.isEmpty else { return .failure(.emptySource) }
        guard let text = String(data: data, encoding: .utf8) else {
            return .failure(.invalidUTF8)
        }
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return .failure(.emptySource)
        }
        return .success((text, makeCacheKey(resolvedPath: expanded, statInfo: st)))
    }
}

/// Pure-Swift GLSL-to-Metal Shadertoy fragment transpiler for cursor trail shaders.
enum CursorShaderTranspiler {
    private static let uniformNames: [String: String] = [
        "iResolution": "u.iResolution",
        "iCurrentCursor": "u.iCurrentCursor",
        "iPreviousCursor": "u.iPreviousCursor",
        "iCurrentCursorColor": "u.iCurrentCursorColor",
        "iPreviousCursorColor": "u.iPreviousCursorColor",
        "iTime": "u.iTime",
        "iTimeDelta": "u.iTimeDelta",
        "iTimeCursorChange": "u.iTimeCursorChange",
        "iFrame": "u.iFrame",
        "iMouse": "float4(0.0)",
        "iChannel0": "0",
    ]

    private static let typeMap: [String: String] = [
        "vec2": "float2",
        "vec3": "float3",
        "vec4": "float4",
        "ivec2": "int2",
        "ivec3": "int3",
        "ivec4": "int4",
        "uvec2": "uint2",
        "uvec3": "uint3",
        "uvec4": "uint4",
        "bvec2": "bool2",
        "bvec3": "bool3",
        "bvec4": "bool4",
        "mat2": "float2x2",
        "mat3": "float3x3",
        "mat4": "float4x4",
    ]

    private static let intrinsicMap: [String: String] = [
        "smoothstep": "thurm_smoothstep",
        "pow": "thurm_pow",
        "mod": "thurm_mod",
        "atan": "thurm_atan",
        "inversesqrt": "thurm_inversesqrt",
        "normalize": "thurm_normalize",
        "dFdx": "dfdx",
        "dFdy": "dfdy",
        "texture": "thurm_texture",
        "texture2D": "thurm_texture",
        "texelFetch": "thurm_texelFetch",
        "discard": "discard_fragment()",
    ]

    private static let forbiddenDirectives: Set<String> = [
        "include", "include_next", "import", "embed", "line", "error", "warning",
    ]

    private static let strippedDirectives: Set<String> = [
        "version", "extension", "pragma",
    ]

    static func transpile(glsl: String) -> Result<String, CursorShaderError> {
        let joined = joinLineContinuations(glsl)
        let stripped = stripComments(joined)
        guard !stripped.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return .failure(.emptySource)
        }

        // Process preprocessor lines in place (never hoisting conditionals out of scope),
        // rejecting any file-inclusion/line/error/warning directives.
        var processedLines: [String] = []
        for rawLine in stripped.split(separator: "\n", omittingEmptySubsequences: false) {
            let line = String(rawLine)
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed.hasPrefix("#") {
                switch processDirectiveLine(trimmed) {
                case .failure(let err):
                    return .failure(err)
                case .success(let output):
                    if let output { processedLines.append(output) }
                }
            } else {
                processedLines.append(line)
            }
        }

        var body = processedLines.joined(separator: "\n")
        body = stripTopLevelDeclarations(body)
        body = rewriteParameterQualifiers(body)
        body = rewriteNonPreprocessorLines(body)

        guard hasMainImage(body) else {
            return .failure(.missingMainImage)
        }

        let runnerBody = rewriteTopLevelConstants(body)

        let metal = """
        #include <metal_stdlib>
        using namespace metal;

        struct CursorUniforms {
            float3 iResolution;
            float4 iCurrentCursor;
            float4 iPreviousCursor;
            float4 iCurrentCursorColor;
            float4 iPreviousCursorColor;
            float iTime;
            float iTimeDelta;
            float iTimeCursorChange;
            float duration;
            int iFrame;
            uint displayP3;
            uint _pad0;
            uint _pad1;
            float4 iVisibleCursor;
        };

        struct CursorOverlayVOut {
            float4 position [[position]];
        };

        template<typename T>
        inline T thurm_smoothstep(T e0, T e1, T x) {
            T d = e1 - e0;
            T safe_d = select(d, T(1.0), abs(d) < T(1e-6));
            T t = clamp((x - e0) / safe_d, T(0.0), T(1.0));
            return select(t * t * (T(3.0) - T(2.0) * t), step(e0, x), abs(d) < T(1e-6));
        }

        template<typename T>
        inline T thurm_smoothstep(float e0, float e1, T x) {
            return thurm_smoothstep(T(e0), T(e1), x);
        }

        inline float thurm_smoothstep(float e0, float e1, float x) {
            float d = e1 - e0;
            if (abs(d) < 1e-6) return step(e0, x);
            float t = clamp((x - e0) / d, 0.0, 1.0);
            return t * t * (3.0 - 2.0 * t);
        }

        template<typename T>
        inline T thurm_pow(T x, T y) {
            auto bad = (x <= T(0.0)) && (y <= T(0.0));
            T safe_x = select(max(x, T(0.0)), T(1.0), bad);
            return select(pow(safe_x, y), T(0.0), bad);
        }

        template<typename T>
        inline T thurm_pow(T x, float y) {
            return thurm_pow(x, T(y));
        }

        inline float thurm_pow(float x, float y) {
            if (x <= 0.0 && y <= 0.0) return 0.0;
            return pow(max(x, 0.0), y);
        }

        template<typename T>
        inline T thurm_mod(T x, T y) {
            T safe_y = select(y, T(1.0), y == T(0.0));
            return select(x - safe_y * floor(x / safe_y), T(0.0), y == T(0.0));
        }

        template<typename T>
        inline T thurm_mod(T x, float y) {
            return thurm_mod(x, T(y));
        }

        inline float thurm_mod(float x, float y) {
            if (y == 0.0) return 0.0;
            return x - y * floor(x / y);
        }

        template<typename T>
        inline T thurm_atan(T x) { return atan(x); }

        template<typename T>
        inline T thurm_atan(T y, T x) { return atan2(y, x); }

        template<typename T>
        inline T thurm_inversesqrt(T x) { return rsqrt(max(x, T(1e-12))); }

        template<typename T>
        inline T thurm_normalize(T v) {
            float d = dot(v, v);
            return d < 1e-12 ? T(0.0) : v * rsqrt(d);
        }

        inline float4 thurm_texture(int, float2) { return float4(0.0); }
        inline float4 thurm_texelFetch(int, int2, int) { return float4(0.0); }

        inline float3 thurm_srgb_to_p3(float3 c) {
            float3 safe_c = clamp(c, float3(0.0), float3(1.0));
            float3 lin = select(pow((safe_c + 0.055) / 1.055, 2.4), safe_c / 12.92, safe_c <= 0.04045);
            float3 p3 = float3(dot(lin, float3(0.8224621, 0.1775380, 0.0)),
                               dot(lin, float3(0.0331941, 0.9668058, 0.0)),
                               dot(lin, float3(0.0170827, 0.0723974, 0.9105199)));
            float3 safe_p3 = clamp(p3, float3(0.0), float3(1.0));
            return select(1.055 * pow(safe_p3, 1.0 / 2.4) - 0.055, safe_p3 * 12.92, safe_p3 <= 0.0031308);
        }

        struct ShadertoyRunner {
            CursorUniforms u;

        \(runnerBody)
        };

        vertex CursorOverlayVOut cursor_overlay_vertex(uint vid [[vertex_id]]) {
            float2 corner = float2(float(vid & 1u), float(vid >> 1u));
            CursorOverlayVOut o;
            o.position = float4(corner.x * 2.0 - 1.0, 1.0 - corner.y * 2.0, 0.0, 1.0);
            return o;
        }

        fragment float4 cursor_overlay_fragment(CursorOverlayVOut in [[stage_in]],
                                                constant CursorUniforms &u [[buffer(0)]]) {
            float4 fragColor = float4(0.0);
            float2 fragCoord = float2(in.position.x, u.iResolution.y - in.position.y);
            ShadertoyRunner runner{u};
            runner.mainImage(fragColor, fragCoord);
            fragColor = select(fragColor, float4(0.0), isnan(fragColor) || isinf(fragColor));
            fragColor.a = clamp(fragColor.a, 0.0, 1.0);
            fragColor.rgb = clamp(fragColor.rgb, float3(0.0), float3(fragColor.a));
            if (u.displayP3 != 0u && fragColor.a > 0.001) {
                float3 straight = clamp(fragColor.rgb / max(fragColor.a, 1e-4), 0.0, 1.0);
                fragColor.rgb = thurm_srgb_to_p3(straight) * fragColor.a;
            }
            return fragColor;
        }
        """
        return .success(metal)
    }

    static func joinLineContinuations(_ input: String) -> String {
        let normalized = input.replacingOccurrences(of: "\r\n", with: "\n")
            .replacingOccurrences(of: "\r", with: "\n")
        return normalized.replacingOccurrences(of: "\\\n", with: "")
    }

    private static func processDirectiveLine(_ trimmed: String) -> Result<String?, CursorShaderError> {
        let afterHash = trimmed.dropFirst().drop { $0 == " " || $0 == "\t" }
        let nameEnd = afterHash.firstIndex { $0 == " " || $0 == "\t" || $0 == "(" } ?? afterHash.endIndex
        let directive = String(afterHash[..<nameEnd]).lowercased()
        let rest = String(afterHash[nameEnd...])

        if forbiddenDirectives.contains(directive) {
            return .failure(.unsupportedDirective(directive))
        }
        if strippedDirectives.contains(directive) {
            return .success(nil)
        }
        if directive == "define" {
            let trimmedRest = rest.drop { $0 == " " || $0 == "\t" }
            guard !trimmedRest.isEmpty else { return .success("#define") }
            // Preserve macro name and optional parameter list verbatim; rewrite only replacement body.
            let identEnd = trimmedRest.firstIndex { ch in
                !(ch.isLetter || ch.isNumber || ch == "_")
            } ?? trimmedRest.endIndex
            let macroName = String(trimmedRest[..<identEnd])
            let afterName = trimmedRest[identEnd...]
            if afterName.hasPrefix("("), let closeParen = afterName.firstIndex(of: ")") {
                let afterParen = afterName.index(after: closeParen)
                let params = String(afterName[..<afterParen])
                let body = String(afterName[afterParen...])
                let rewrittenBody = rewriteIdentifiers(in: body, rewriteUniforms: true)
                return .success("#define \(macroName)\(params)\(rewrittenBody)")
            } else {
                let body = String(afterName)
                let rewrittenBody = rewriteIdentifiers(in: body, rewriteUniforms: true)
                return .success("#define \(macroName)\(rewrittenBody)")
            }
        }
        if directive == "if" || directive == "elif" {
            let rewrittenCond = rewriteIdentifiers(in: rest, rewriteUniforms: true)
            return .success("#\(directive)\(rewrittenCond)")
        }
        if directive == "ifdef" || directive == "ifndef" || directive == "else" || directive == "endif" || directive == "undef" {
            return .success("#\(directive)\(rest)")
        }
        return .failure(.unsupportedDirective(directive.isEmpty ? "#" : directive))
    }

    static func stripComments(_ input: String) -> String {
        var out = ""
        out.reserveCapacity(input.count)
        let scalars = Array(input.unicodeScalars)
        var i = 0
        let n = scalars.count
        while i < n {
            let c = scalars[i]
            if c == "/" && i + 1 < n {
                let next = scalars[i + 1]
                if next == "/" {
                    i += 2
                    while i < n && scalars[i] != "\n" {
                        i += 1
                    }
                    continue
                }
                if next == "*" {
                    i += 2
                    while i + 1 < n && !(scalars[i] == "*" && scalars[i + 1] == "/") {
                        if scalars[i] == "\n" {
                            out.unicodeScalars.append("\n")
                        }
                        i += 1
                    }
                    i = min(n, i + 2)
                    continue
                }
            }
            out.unicodeScalars.append(c)
            i += 1
        }
        return out
    }

    private static func stripTopLevelDeclarations(_ source: String) -> String {
        var outLines: [String] = []
        var braceDepth = 0
        for rawLine in source.split(separator: "\n", omittingEmptySubsequences: false) {
            let line = String(rawLine)
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed.hasPrefix("#") {
                outLines.append(line)
                continue
            }
            if braceDepth == 0 {
                let isDecl = (trimmed.hasPrefix("precision ")
                    || trimmed.hasPrefix("uniform ")
                    || trimmed.hasPrefix("in ")
                    || trimmed.hasPrefix("out ")
                    || trimmed.hasPrefix("layout(")) && trimmed.hasSuffix(";")
                if isDecl {
                    continue
                }
            }
            for ch in line {
                if ch == "{" { braceDepth += 1 }
                else if ch == "}" { braceDepth = max(0, braceDepth - 1) }
            }
            outLines.append(line)
        }
        return outLines.joined(separator: "\n")
    }

    private static func rewriteParameterQualifiers(_ source: String) -> String {
        var lines: [String] = []
        let patterns: [(NSRegularExpression, String)] = [
            (#"\binout\s+([A-Za-z_][A-Za-z0-9_]*)\s+([A-Za-z_][A-Za-z0-9_]*)"#, "thread $1 &$2"),
            (#"\bout\s+([A-Za-z_][A-Za-z0-9_]*)\s+([A-Za-z_][A-Za-z0-9_]*)"#, "thread $1 &$2"),
            (#"\bin\s+([A-Za-z_][A-Za-z0-9_]*)\s+([A-Za-z_][A-Za-z0-9_]*)"#, "$1 $2"),
        ].compactMap { pat, rep in
            (try? NSRegularExpression(pattern: pat)).map { ($0, rep) }
        }
        for rawLine in source.split(separator: "\n", omittingEmptySubsequences: false) {
            var line = String(rawLine)
            if !line.trimmingCharacters(in: .whitespaces).hasPrefix("#") {
                for (regex, template) in patterns {
                    let ns = line as NSString
                    line = regex.stringByReplacingMatches(
                        in: line,
                        range: NSRange(location: 0, length: ns.length),
                        withTemplate: template
                    )
                }
            }
            lines.append(line)
        }
        return lines.joined(separator: "\n")
    }

    private static func rewriteNonPreprocessorLines(_ source: String) -> String {
        source.split(separator: "\n", omittingEmptySubsequences: false)
            .map { rawLine -> String in
                let line = String(rawLine)
                if line.trimmingCharacters(in: .whitespaces).hasPrefix("#") {
                    return line
                }
                return rewriteIdentifiers(in: line, rewriteUniforms: true)
            }
            .joined(separator: "\n")
    }

    private static func rewriteIdentifiers(in source: String, rewriteUniforms: Bool) -> String {
        var out = ""
        out.reserveCapacity(source.count + 64)
        let scalars = Array(source.unicodeScalars)
        var i = 0
        let n = scalars.count
        func isIdentStart(_ u: UnicodeScalar) -> Bool {
            (u >= "a" && u <= "z") || (u >= "A" && u <= "Z") || u == "_"
        }
        func isIdentCont(_ u: UnicodeScalar) -> Bool {
            isIdentStart(u) || (u >= "0" && u <= "9")
        }
        while i < n {
            let u = scalars[i]
            if isIdentStart(u) {
                let prevIsDot = i > 0 && scalars[i - 1] == "."
                let start = i
                i += 1
                while i < n && isIdentCont(scalars[i]) {
                    i += 1
                }
                let ident = String(String.UnicodeScalarView(scalars[start..<i]))
                if prevIsDot {
                    out += ident
                } else if let mapped = typeMap[ident] {
                    out += mapped
                } else if let mapped = intrinsicMap[ident] {
                    out += mapped
                } else if rewriteUniforms, let mapped = uniformNames[ident] {
                    out += mapped
                } else {
                    out += ident
                }
            } else {
                out.unicodeScalars.append(u)
                i += 1
            }
        }
        return out
    }

    private static func hasMainImage(_ source: String) -> Bool {
        guard let regex = try? NSRegularExpression(pattern: #"\bvoid\s+mainImage\s*\("#) else {
            return false
        }
        let ns = source as NSString
        return regex.firstMatch(in: source, range: NSRange(location: 0, length: ns.length)) != nil
    }

    private static func rewriteTopLevelConstants(_ source: String) -> String {
        var bodyLines: [String] = []
        var braceDepth = 0
        for rawLine in source.split(separator: "\n", omittingEmptySubsequences: false) {
            let line = String(rawLine)
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed.hasPrefix("#") {
                bodyLines.append(line)
                continue
            }
            if braceDepth == 0 && trimmed.hasPrefix("const ") && trimmed.hasSuffix(";") {
                let withoutConst = String(trimmed.dropFirst("const ".count))
                if trimmed.contains("u.") {
                    if let eq = withoutConst.firstIndex(of: "="),
                       let semi = withoutConst.lastIndex(of: ";") {
                        let lhs = withoutConst[..<eq].trimmingCharacters(in: .whitespaces)
                        let rhs = withoutConst[withoutConst.index(after: eq)..<semi].trimmingCharacters(in: .whitespaces)
                        if let name = lhs.split(whereSeparator: { $0.isWhitespace }).last {
                            bodyLines.append("#define \(name) (\(rhs))")
                            continue
                        }
                    }
                } else {
                    bodyLines.append("static constant constexpr \(withoutConst)")
                    continue
                }
            }
            for ch in line {
                if ch == "{" { braceDepth += 1 }
                else if ch == "}" { braceDepth = max(0, braceDepth - 1) }
            }
            bodyLines.append(line)
        }
        return bodyLines.joined(separator: "\n")
    }
}

/// Built-in Metal shaders for all 9 cursor trail presets (zero MSL UB).
enum CursorPresetShaders {
    static let metalSource = """
    #include <metal_stdlib>
    using namespace metal;

    struct CursorUniforms {
        float3 iResolution;
        float4 iCurrentCursor;
        float4 iPreviousCursor;
        float4 iCurrentCursorColor;
        float4 iPreviousCursorColor;
        float iTime;
        float iTimeDelta;
        float iTimeCursorChange;
        float duration;
        int iFrame;
        uint displayP3;
        uint _pad0;
        uint _pad1;
        float4 iVisibleCursor;
    };

    struct CursorOverlayVOut {
        float4 position [[position]];
    };

    inline float3 cursor_srgb_to_p3(float3 c) {
        float3 safe_c = clamp(c, float3(0.0), float3(1.0));
        float3 lin = select(pow((safe_c + 0.055) / 1.055, 2.4), safe_c / 12.92, safe_c <= 0.04045);
        float3 p3 = float3(dot(lin, float3(0.8224621, 0.1775380, 0.0)),
                           dot(lin, float3(0.0331941, 0.9668058, 0.0)),
                           dot(lin, float3(0.0170827, 0.0723974, 0.9105199)));
        float3 safe_p3 = clamp(p3, float3(0.0), float3(1.0));
        return select(1.055 * pow(safe_p3, 1.0 / 2.4) - 0.055, safe_p3 * 12.92, safe_p3 <= 0.0031308);
    }

    // Outputs premultiplied color without converting `rgb` (cursor colors already match the
    // layer's color space; presets with hardcoded sRGB palettes convert those literals first).
    inline float4 cursor_output(float3 rgb, float alpha) {
        float a = clamp(alpha, 0.0, 1.0);
        float3 c = clamp(rgb, 0.0, 1.0);
        return float4(c * a, a);
    }

    inline float sd_box(float2 p, float2 center, float2 halfSize) {
        float2 d = abs(p - center) - max(halfSize, float2(0.5));
        return length(max(d, 0.0)) + min(max(d.x, d.y), 0.0);
    }

    // Distance to a convex polygon connecting two cursor boxes (prev -> cur) along travel axis.
    inline float sd_trail_capsule(float2 p, float2 prevCenter, float2 prevHalf,
                                  float2 curCenter, float2 curHalf,
                                  thread float &alongOut) {
        float2 ab = curCenter - prevCenter;
        float lenSq = dot(ab, ab);
        if (lenSq < 1e-6) {
            alongOut = 1.0;
            return sd_box(p, curCenter, curHalf);
        }
        float t = clamp(dot(p - prevCenter, ab) / lenSq, 0.0, 1.0);
        alongOut = t;
        float2 mid = mix(prevCenter, curCenter, t);
        float2 halfS = mix(prevHalf, curHalf, t);
        return sd_box(p, mid, halfS);
    }

    inline float3 hsv_to_rgb(float3 c) {
        float4 K = float4(1.0, 2.0 / 3.0, 1.0 / 3.0, 3.0);
        float3 p = abs(fract(c.xxx + K.xyz) * 6.0 - K.www);
        return c.z * mix(K.xxx, clamp(p - K.xxx, 0.0, 1.0), c.y);
    }

    struct TrailCtx {
        float2 p;
        float progress;
        float2 curCenter;
        float2 curHalf;
        float2 prevCenter;
        float2 prevHalf;
        float travel;
        float3 curColor;
        float3 prevColor;
    };

    inline bool make_trail_ctx(float2 pos, constant CursorUniforms &u, thread TrailCtx &ctx) {
        float dur = max(u.duration, 1e-4);
        float elapsed = max(u.iTime - u.iTimeCursorChange, 0.0);
        ctx.progress = clamp(elapsed / dur, 0.0, 1.0);
        if (ctx.progress >= 1.0) return false;
        ctx.p = float2(pos.x, u.iResolution.y - pos.y);
        ctx.curHalf = max(u.iCurrentCursor.zw * 0.5, float2(0.5));
        ctx.prevHalf = max(u.iPreviousCursor.zw * 0.5, float2(0.5));
        ctx.curCenter = float2(u.iCurrentCursor.x + ctx.curHalf.x, u.iCurrentCursor.y - ctx.curHalf.y);
        ctx.prevCenter = float2(u.iPreviousCursor.x + ctx.prevHalf.x, u.iPreviousCursor.y - ctx.prevHalf.y);
        ctx.travel = length(ctx.curCenter - ctx.prevCenter);
        ctx.curColor = u.iCurrentCursorColor.rgb;
        ctx.prevColor = u.iPreviousCursorColor.rgb;
        return ctx.travel >= 0.5;
    }

    vertex CursorOverlayVOut cursor_overlay_vertex(uint vid [[vertex_id]]) {
        float2 corner = float2(float(vid & 1u), float(vid >> 1u));
        CursorOverlayVOut o;
        o.position = float4(corner.x * 2.0 - 1.0, 1.0 - corner.y * 2.0, 0.0, 1.0);
        return o;
    }

    fragment float4 cursor_preset_warp(CursorOverlayVOut in [[stage_in]],
                                       constant CursorUniforms &u [[buffer(0)]]) {
        TrailCtx ctx;
        if (!make_trail_ctx(in.position.xy, u, ctx)) return float4(0.0);
        float lead = 1.0 - pow(max(1.0 - ctx.progress, 0.0), 4.0);
        float tail = 1.0 - pow(max(1.0 - ctx.progress, 0.0), 1.5);
        float2 tailCenter = mix(ctx.prevCenter, ctx.curCenter, tail);
        float2 headCenter = mix(ctx.prevCenter, ctx.curCenter, lead);
        float2 tailHalf = mix(ctx.prevHalf, ctx.curHalf, tail);
        float2 headHalf = mix(ctx.prevHalf, ctx.curHalf, lead);
        float along = 0.0;
        float d = sd_trail_capsule(ctx.p, tailCenter, tailHalf, headCenter, headHalf, along);
        float edge = 1.0 - smoothstep(-1.5, 1.5, d);
        float fade = (1.0 - smoothstep(0.15, 1.0, ctx.progress)) * mix(0.35, 0.72, along);
        float3 col = mix(ctx.prevColor, ctx.curColor, along);
        return cursor_output(col, edge * fade);
    }

    fragment float4 cursor_preset_sweep(CursorOverlayVOut in [[stage_in]],
                                        constant CursorUniforms &u [[buffer(0)]]) {
        TrailCtx ctx;
        if (!make_trail_ctx(in.position.xy, u, ctx)) return float4(0.0);
        float wipe = smoothstep(0.0, 0.85, ctx.progress);
        float2 tailCenter = mix(ctx.prevCenter, ctx.curCenter, wipe);
        float2 tailHalf = mix(ctx.prevHalf, ctx.curHalf, wipe);
        float along = 0.0;
        float d = sd_trail_capsule(ctx.p, tailCenter, tailHalf, ctx.curCenter, ctx.curHalf, along);
        float edge = 1.0 - smoothstep(-1.25, 1.25, d);
        float fade = (1.0 - smoothstep(0.0, 1.0, ctx.progress)) * smoothstep(0.0, 0.55, along) * 0.65;
        float3 col = mix(ctx.prevColor, ctx.curColor, along);
        return cursor_output(col, edge * fade);
    }

    fragment float4 cursor_preset_comet(CursorOverlayVOut in [[stage_in]],
                                        constant CursorUniforms &u [[buffer(0)]]) {
        TrailCtx ctx;
        if (!make_trail_ctx(in.position.xy, u, ctx)) return float4(0.0);
        float tailT = 1.0 - pow(max(1.0 - ctx.progress, 0.0), 1.8);
        float headT = 1.0 - pow(max(1.0 - ctx.progress, 0.0), 3.6);
        float2 tailCenter = mix(ctx.prevCenter, ctx.curCenter, tailT);
        float2 headCenter = mix(ctx.prevCenter, ctx.curCenter, headT);
        float along = 0.0;
        float d = sd_trail_capsule(ctx.p, tailCenter, ctx.prevHalf * 0.3, headCenter, ctx.curHalf * 0.85, along);
        float core = 1.0 - smoothstep(-1.0, 1.5, d);
        float glow = exp(-max(d, 0.0) * 0.16) * 0.65;
        float headBloom = exp(-length(ctx.p - headCenter) / max(max(ctx.curHalf.x, ctx.curHalf.y) * 1.4, 4.0)) * 0.5;
        float intensity = clamp(core + glow + headBloom, 0.0, 1.0);
        float fade = (1.0 - smoothstep(0.2, 1.0, ctx.progress)) * mix(0.25, 1.0, along);
        float3 col = mix(ctx.curColor * 0.85, float3(1.0), core * 0.55);
        return cursor_output(col, intensity * fade * 0.8);
    }

    fragment float4 cursor_preset_blaze(CursorOverlayVOut in [[stage_in]],
                                        constant CursorUniforms &u [[buffer(0)]]) {
        TrailCtx ctx;
        if (!make_trail_ctx(in.position.xy, u, ctx)) return float4(0.0);
        float tailT = 1.0 - pow(max(1.0 - ctx.progress, 0.0), 1.7);
        float2 tailCenter = mix(ctx.prevCenter, ctx.curCenter, tailT);
        float2 tailHalf = mix(ctx.prevHalf, ctx.curHalf, tailT);
        float along = 0.0;
        float d = sd_trail_capsule(ctx.p, tailCenter, tailHalf, ctx.curCenter, ctx.curHalf, along);
        float core = 1.0 - smoothstep(-1.0, 1.2, d);
        float flameGlow = exp(-max(d, 0.0) * 0.14);
        float3 outerFlame = float3(1.0, 0.34, 0.04);
        float3 midFlame = float3(1.0, 0.72, 0.14);
        float3 hotCore = float3(1.0, 0.96, 0.82);
        float3 col = mix(outerFlame, midFlame, clamp(flameGlow, 0.0, 1.0));
        col = mix(col, hotCore, clamp(core * 0.85, 0.0, 1.0));
        if (u.displayP3 != 0u) col = cursor_srgb_to_p3(col);
        float alpha = clamp(core * 0.85 + flameGlow * 0.55, 0.0, 1.0) * (1.0 - smoothstep(0.1, 1.0, ctx.progress));
        return cursor_output(col, alpha);
    }

    fragment float4 cursor_preset_blaze_tapered(CursorOverlayVOut in [[stage_in]],
                                                constant CursorUniforms &u [[buffer(0)]]) {
        TrailCtx ctx;
        if (!make_trail_ctx(in.position.xy, u, ctx)) return float4(0.0);
        float tailT = 1.0 - pow(max(1.0 - ctx.progress, 0.0), 1.7);
        float2 tailCenter = mix(ctx.prevCenter, ctx.curCenter, tailT);
        float along = 0.0;
        float d = sd_trail_capsule(ctx.p, tailCenter, ctx.prevHalf * 0.2, ctx.curCenter, ctx.curHalf, along);
        float core = 1.0 - smoothstep(-1.0, 1.2, d);
        float flameGlow = exp(-max(d, 0.0) * 0.16);
        float3 outerFlame = float3(1.0, 0.30, 0.02);
        float3 hotCore = float3(1.0, 0.94, 0.72);
        float3 col = mix(outerFlame, hotCore, clamp(core * 0.8 + flameGlow * 0.3, 0.0, 1.0));
        if (u.displayP3 != 0u) col = cursor_srgb_to_p3(col);
        float alpha = clamp(core * 0.85 + flameGlow * 0.5, 0.0, 1.0)
            * (1.0 - smoothstep(0.1, 1.0, ctx.progress))
            * mix(0.25, 1.0, along);
        return cursor_output(col, alpha);
    }

    fragment float4 cursor_preset_blaze_no_trail(CursorOverlayVOut in [[stage_in]],
                                                 constant CursorUniforms &u [[buffer(0)]]) {
        TrailCtx ctx;
        if (!make_trail_ctx(in.position.xy, u, ctx)) return float4(0.0);
        float2 focusCenter = ctx.curCenter;
        float2 focusHalf = ctx.curHalf;
        if (u.iVisibleCursor.z > 0.0 && u.iVisibleCursor.w > 0.0) {
            focusHalf = max(u.iVisibleCursor.zw * 0.5, float2(0.5));
            focusCenter = float2(u.iVisibleCursor.x + focusHalf.x, u.iVisibleCursor.y - focusHalf.y);
        }
        float radius = max(max(focusHalf.x, focusHalf.y) * (1.2 + ctx.progress * 3.0), 4.0);
        float distCur = length(ctx.p - focusCenter);
        float ring = exp(-pow(max(abs(distCur - radius * 0.65), 0.0), 1.5) * 0.25);
        float bloom = exp(-distCur / max(radius * 0.55, 2.0)) * 0.65;
        float distPrev = length(ctx.p - ctx.prevCenter);
        float ember = exp(-distPrev / max(max(ctx.prevHalf.x, ctx.prevHalf.y) * 1.4, 3.0))
            * (1.0 - smoothstep(0.0, 0.45, ctx.progress)) * 0.55;
        float fade = 1.0 - smoothstep(0.0, 1.0, ctx.progress);
        float3 col = mix(float3(1.0, 0.38, 0.05), float3(1.0, 0.92, 0.65), clamp(ring * 0.7 + bloom * 0.4, 0.0, 1.0));
        if (u.displayP3 != 0u) col = cursor_srgb_to_p3(col);
        float alpha = clamp((ring * 0.75 + bloom + ember) * fade, 0.0, 0.9);
        return cursor_output(col, alpha);
    }

    fragment float4 cursor_preset_rainbow(CursorOverlayVOut in [[stage_in]],
                                          constant CursorUniforms &u [[buffer(0)]]) {
        TrailCtx ctx;
        if (!make_trail_ctx(in.position.xy, u, ctx)) return float4(0.0);
        float tailT = 1.0 - pow(max(1.0 - ctx.progress, 0.0), 1.6);
        float2 tailCenter = mix(ctx.prevCenter, ctx.curCenter, tailT);
        float2 tailHalf = mix(ctx.prevHalf, ctx.curHalf, tailT);
        float along = 0.0;
        float d = sd_trail_capsule(ctx.p, tailCenter, tailHalf, ctx.curCenter, ctx.curHalf, along);
        float edge = 1.0 - smoothstep(-1.5, 1.5, d);
        float glow = exp(-max(d, 0.0) * 0.18) * 0.4;
        float hue = fract(along * 0.85 - u.iTime * 1.5);
        float3 col = hsv_to_rgb(float3(hue, 0.85, 1.0));
        if (u.displayP3 != 0u) col = cursor_srgb_to_p3(col);
        float alpha = clamp(edge * 0.7 + glow, 0.0, 1.0) * (1.0 - smoothstep(0.15, 1.0, ctx.progress));
        return cursor_output(col, alpha);
    }

    fragment float4 cursor_preset_gradient(CursorOverlayVOut in [[stage_in]],
                                           constant CursorUniforms &u [[buffer(0)]]) {
        TrailCtx ctx;
        if (!make_trail_ctx(in.position.xy, u, ctx)) return float4(0.0);
        float tailT = 1.0 - pow(max(1.0 - ctx.progress, 0.0), 1.65);
        float2 tailCenter = mix(ctx.prevCenter, ctx.curCenter, tailT);
        float2 tailHalf = mix(ctx.prevHalf, ctx.curHalf, tailT);
        float along = 0.0;
        float d = sd_trail_capsule(ctx.p, tailCenter, tailHalf, ctx.curCenter, ctx.curHalf, along);
        float edge = 1.0 - smoothstep(-1.5, 1.5, d);
        float3 tailCol = ctx.prevColor * float3(0.75, 0.85, 1.0);
        float3 headCol = mix(ctx.curColor, float3(1.0), 0.25);
        float3 col = mix(tailCol, headCol, along);
        float fade = (1.0 - smoothstep(0.1, 1.0, ctx.progress)) * mix(0.2, 0.72, along);
        return cursor_output(col, edge * fade);
    }

    fragment float4 cursor_preset_frozen(CursorOverlayVOut in [[stage_in]],
                                         constant CursorUniforms &u [[buffer(0)]]) {
        TrailCtx ctx;
        if (!make_trail_ctx(in.position.xy, u, ctx)) return float4(0.0);
        float along = 0.0;
        float d = sd_trail_capsule(ctx.p, ctx.prevCenter, ctx.prevHalf * 0.85, ctx.curCenter, ctx.curHalf, along);
        float body = 1.0 - smoothstep(-1.2, 1.2, d);
        float rim = 1.0 - smoothstep(0.0, 2.5, abs(d));
        float shimmer = 0.82 + 0.18 * sin(ctx.p.x * 0.18 + ctx.p.y * 0.18 - u.iTime * 14.0);
        float3 iceBlue = float3(0.42, 0.82, 1.0);
        float3 frostWhite = float3(0.92, 0.98, 1.0);
        float3 col = mix(iceBlue, frostWhite, clamp(rim * 0.85 + along * 0.25, 0.0, 1.0)) * shimmer;
        if (u.displayP3 != 0u) col = cursor_srgb_to_p3(col);
        float fade = 1.0 - smoothstep(0.15, 1.0, ctx.progress);
        float alpha = clamp(body * 0.45 + rim * 0.55, 0.0, 0.85) * fade;
        return cursor_output(col, alpha);
    }
    """
}

/// Thread-safe, process-shared cache of compiled Metal cursor shader pipelines with off-main-thread
/// file reading, GLSL transpilation, and Metal library compilation.
final class CursorShaderPipelineCache: @unchecked Sendable {
    static let shared: CursorShaderPipelineCache? = MetalContext.shared.map { CursorShaderPipelineCache(device: $0.device) }
    private static let maxCustomCacheEntries = 32

    private struct CustomCacheEntry {
        let pipeline: MTLRenderPipelineState?
        var lastUsed: UInt64
    }

    private let device: MTLDevice
    private let lock = NSLock()
    private let compileQueue = DispatchQueue(label: "wtf.thurm.cursor-shader-compile", qos: .userInitiated)
    private var presetLibrary: MTLLibrary?
    private var presetPipelines: [CursorShaderPreset: MTLRenderPipelineState] = [:]
    private var customCache: [CustomShaderCacheKey: CustomCacheEntry] = [:]
    private var lruCounter: UInt64 = 0

    init(device: MTLDevice) {
        self.device = device
    }

    /// Purely in-memory fast path (zero disk I/O); custom shaders always resolve on `compileQueue`.
    func cachedPipeline(for source: CursorShaderSource) -> (hit: Bool, pipeline: MTLRenderPipelineState?) {
        switch source {
        case .none:
            return (true, nil)
        case .preset(let preset):
            guard preset != .none else { return (true, nil) }
            lock.lock()
            let cached = presetPipelines[preset]
            lock.unlock()
            return cached.map { (true, $0) } ?? (false, nil)
        case .custom:
            return (false, nil)
        }
    }

    func loadPipelineAsync(for source: CursorShaderSource,
                           completion: @escaping @Sendable (MTLRenderPipelineState?) -> Void) {
        let fast = cachedPipeline(for: source)
        if fast.hit {
            completion(fast.pipeline)
            return
        }
        compileQueue.async { [self] in
            let built = self.pipeline(for: source)
            completion(built)
        }
    }

    func pipeline(for source: CursorShaderSource) -> MTLRenderPipelineState? {
        switch source {
        case .none:
            return nil
        case .preset(let preset):
            return presetPipeline(preset)
        case .custom(let path):
            return customPipeline(at: path)
        }
    }

    private func presetPipeline(_ preset: CursorShaderPreset) -> MTLRenderPipelineState? {
        guard let fnName = preset.fragmentFunctionName else { return nil }
        lock.lock()
        if let cached = presetPipelines[preset] {
            lock.unlock()
            return cached
        }
        let existingLib = presetLibrary
        lock.unlock()

        let lib: MTLLibrary
        if let existingLib {
            lib = existingLib
        } else {
            guard let built = try? ThurmMetalCompiler.library(device: device, source: CursorPresetShaders.metalSource) else {
                return nil
            }
            lock.lock()
            if presetLibrary == nil { presetLibrary = built }
            lib = presetLibrary ?? built
            lock.unlock()
        }

        guard let pipe = try? Self.makePipeline(device: device, library: lib,
                                                fragmentName: fnName,
                                                label: "Thurm cursor preset (\(preset.rawValue))") else {
            return nil
        }

        lock.lock()
        if presetPipelines[preset] == nil {
            presetPipelines[preset] = pipe
        }
        let result = presetPipelines[preset]
        lock.unlock()
        return result
    }

    private static let logger = Logger(
        subsystem: Bundle.main.bundleIdentifier ?? "dev.thurm.app",
        category: "CursorShader"
    )

    private func customPipeline(at path: String) -> MTLRenderPipelineState? {
        if let key = CursorShaderFileLoader.cacheKey(for: path) {
            lock.lock()
            if var existing = customCache[key] {
                lruCounter &+= 1
                existing.lastUsed = lruCounter
                customCache[key] = existing
                let pipe = existing.pipeline
                lock.unlock()
                return pipe
            }
            lock.unlock()
        }

        let loaded: (source: String, key: CustomShaderCacheKey)
        switch CursorShaderFileLoader.readCustomShader(at: path) {
        case .failure(let error):
            Self.logger.error("Failed to load custom cursor shader at \(path): \(String(describing: error))")
            if let key = CursorShaderFileLoader.cacheKey(for: path) {
                storeCustomEntry(key: key, pipeline: nil)
            }
            return nil
        case .success(let ok):
            loaded = ok
        }

        lock.lock()
        if var existing = customCache[loaded.key] {
            lruCounter &+= 1
            existing.lastUsed = lruCounter
            customCache[loaded.key] = existing
            let pipe = existing.pipeline
            lock.unlock()
            return pipe
        }
        lock.unlock()

        let built: MTLRenderPipelineState?
        switch CursorShaderTranspiler.transpile(glsl: loaded.source) {
        case .failure(let error):
            Self.logger.error("Failed to transpile custom cursor shader at \(path): \(String(describing: error))")
            built = nil
        case .success(let metalSource):
            do {
                let lib = try ThurmMetalCompiler.library(device: device, source: metalSource)
                built = try Self.makePipeline(
                    device: device,
                    library: lib,
                    fragmentName: "cursor_overlay_fragment",
                    label: "Thurm custom cursor shader"
                )
            } catch {
                Self.logger.error("Failed to compile custom cursor shader at \(path): \(error.localizedDescription)")
                built = nil
            }
        }
        storeCustomEntry(key: loaded.key, pipeline: built)
        return built
    }

    private func storeCustomEntry(key: CustomShaderCacheKey, pipeline: MTLRenderPipelineState?) {
        lock.lock()
        defer { lock.unlock() }
        lruCounter &+= 1
        customCache[key] = CustomCacheEntry(pipeline: pipeline, lastUsed: lruCounter)
        while customCache.count > Self.maxCustomCacheEntries {
            if let oldest = customCache.min(by: { $0.value.lastUsed < $1.value.lastUsed })?.key {
                customCache.removeValue(forKey: oldest)
            } else {
                break
            }
        }
    }

    func invalidateCustomCache() {
        lock.lock()
        customCache.removeAll()
        lock.unlock()
    }

    static func makePipeline(device: MTLDevice,
                             library: MTLLibrary,
                             fragmentName: String,
                             label: String) throws -> MTLRenderPipelineState {
        #if THURM_RUST_RENDERER
        if RustRenderer.enabled {
            return try ThurmMetalCompiler.pipeline(device: device, library: library,
                                                   kind: THURM_PIPELINE_CURSOR, label: label,
                                                   cursorFragment: fragmentName)
        }
        #endif
        guard let vfn = library.makeFunction(name: "cursor_overlay_vertex") else {
            throw CursorShaderError.compileFailed("cursor_overlay_vertex missing")
        }
        guard let ffn = library.makeFunction(name: fragmentName) else {
            throw CursorShaderError.compileFailed("\(fragmentName) missing")
        }
        let desc = MTLRenderPipelineDescriptor()
        desc.label = label
        desc.vertexFunction = vfn
        desc.fragmentFunction = ffn
        let att: MTLRenderPipelineColorAttachmentDescriptor = desc.colorAttachments[0]
        att.pixelFormat = .bgra8Unorm
        att.isBlendingEnabled = true
        att.rgbBlendOperation = .add
        att.alphaBlendOperation = .add
        att.sourceRGBBlendFactor = .one
        att.sourceAlphaBlendFactor = .one
        att.destinationRGBBlendFactor = .oneMinusSourceAlpha
        att.destinationAlphaBlendFactor = .oneMinusSourceAlpha
        return try device.makeRenderPipelineState(descriptor: desc)
    }
}
