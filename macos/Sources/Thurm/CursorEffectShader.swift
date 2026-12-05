import Darwin
import Foundation
import Metal
import simd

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

/// Uniform block shared with Metal cursor trail shaders (112 bytes, 16-byte aligned).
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
}

enum CursorShaderError: Error, Equatable, Sendable {
    case emptyPath
    case invalidPath
    case openFailed(Int32)
    case notRegularFile
    case fileTooLarge
    case invalidUTF8
    case emptySource
    case missingMainImage
    case compileFailed(String)
}

/// Tracks cursor position jumps across panes within the active tab and expires cleanly to 0% idle GPU.
struct CursorEffectTimeline: Sendable {
    static let defaultDuration: CFTimeInterval = 0.45

    private var hasCursor = false
    private var activeTabID: ObjectIdentifier?
    private var activePane: PaneKey?
    private(set) var currentRect: SIMD4<Float> = .zero
    private(set) var previousRect: SIMD4<Float> = .zero
    private(set) var currentColor: SIMD4<Float> = SIMD4<Float>(1, 1, 1, 1)
    private(set) var previousColor: SIMD4<Float> = SIMD4<Float>(1, 1, 1, 1)
    private(set) var changeTime: CFTimeInterval = -1
    private var timeOrigin: CFTimeInterval = 0
    private var lastFrameTime: CFTimeInterval = 0
    private(set) var duration: CFTimeInterval = defaultDuration
    private var frameCounter: Int32 = 0

    mutating func reset() {
        hasCursor = false
        activeTabID = nil
        activePane = nil
        currentRect = .zero
        previousRect = .zero
        changeTime = -1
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
                               duration: CFTimeInterval) -> Bool {
        guard rect.z > 0, rect.w > 0, duration > 0 else {
            reset()
            return false
        }
        if !hasCursor || activeTabID != tabID {
            hasCursor = true
            activeTabID = tabID
            activePane = pane
            currentRect = rect
            previousRect = rect
            currentColor = color
            previousColor = color
            changeTime = -1
            timeOrigin = now
            lastFrameTime = now
            self.duration = duration
            frameCounter = 0
            return false
        }
        let prevCenter = SIMD2<Float>(currentRect.x + currentRect.z * 0.5,
                                      currentRect.y + currentRect.w * 0.5)
        let nextCenter = SIMD2<Float>(rect.x + rect.z * 0.5,
                                      rect.y + rect.w * 0.5)
        let delta = nextCenter - prevCenter
        let distSq = delta.x * delta.x + delta.y * delta.y
        let sizeChanged = abs(rect.z - currentRect.z) >= 1.0 || abs(rect.w - currentRect.w) >= 1.0
        if pane == activePane && distSq < 1.0 && !sizeChanged {
            currentColor = color
            return isActive(at: now)
        }
        if distSq < 1.0 && pane == activePane {
            currentRect = rect
            currentColor = color
            return isActive(at: now)
        }
        if !isActive(at: now) {
            timeOrigin = now
            lastFrameTime = now
            frameCounter = 0
        }
        previousRect = currentRect
        previousColor = currentColor
        currentRect = rect
        currentColor = color
        activePane = pane
        changeTime = now
        self.duration = duration
        return true
    }

    func isActive(at now: CFTimeInterval) -> Bool {
        changeTime >= 0 && duration > 0 && now >= changeTime && (now - changeTime) < duration
    }

    mutating func uniforms(at now: CFTimeInterval,
                           viewportSize: SIMD2<Float>,
                           displayP3: Bool) -> CursorShaderUniforms? {
        guard isActive(at: now), viewportSize.x > 0, viewportSize.y > 0 else {
            return nil
        }
        let dt = max(0, now - lastFrameTime)
        lastFrameTime = now
        frameCounter &+= 1
        let vh = viewportSize.y
        // Convert top-left Metal pixel coordinates to bottom-up Shadertoy cursor coordinates
        // (xy = top-left corner in bottom-left origin, zw = width, height).
        let glCur = SIMD4<Float>(currentRect.x, vh - currentRect.y, currentRect.z, currentRect.w)
        let glPrev = SIMD4<Float>(previousRect.x, vh - previousRect.y, previousRect.z, previousRect.w)
        return CursorShaderUniforms(
            iResolution: SIMD3<Float>(viewportSize.x, viewportSize.y, 1.0),
            iCurrentCursor: glCur,
            iPreviousCursor: glPrev,
            iCurrentCursorColor: currentColor,
            iPreviousCursorColor: previousColor,
            iTime: Float(now - timeOrigin),
            iTimeDelta: Float(dt),
            iTimeCursorChange: Float(changeTime - timeOrigin),
            duration: Float(max(duration, 1e-4)),
            iFrame: frameCounter,
            displayP3: displayP3 ? 1 : 0
        )
    }
}

/// Safely reads custom `.glsl` shader files without following final symlinks and bounded to 64 KiB.
enum CursorShaderFileLoader {
    static let maxBytes = 65_536

    static func expandPath(_ rawPath: String) -> String? {
        let trimmed = rawPath.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !trimmed.utf8.contains(0) else { return nil }
        if trimmed == "~" {
            return FileManager.default.homeDirectoryForCurrentUser.path
        }
        if trimmed.hasPrefix("~/") {
            let home = FileManager.default.homeDirectoryForCurrentUser.path
            return home + String(trimmed.dropFirst(1))
        }
        return trimmed
    }

    static func readCustomShader(at rawPath: String, maxBytes: Int = CursorShaderFileLoader.maxBytes) -> Result<String, CursorShaderError> {
        guard let expanded = expandPath(rawPath) else {
            return .failure(rawPath.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? .emptyPath : .invalidPath)
        }
        let fd = expanded.withCString { cPath in
            Darwin.open(cPath, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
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
        guard st.st_size >= 0 && st.st_size <= off_t(maxBytes) else {
            return .failure(.fileTooLarge)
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
        return .success(text)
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
        "dFdx": "dfdx",
        "dFdy": "dfdy",
        "texture": "thurm_texture",
        "texture2D": "thurm_texture",
        "texelFetch": "thurm_texelFetch",
        "discard": "discard_fragment()",
    ]

    static func transpile(glsl: String) -> Result<String, CursorShaderError> {
        let stripped = stripComments(glsl)
        guard !stripped.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return .failure(.emptySource)
        }

        // Split preprocessor lines vs regular code, dropping GLSL-only directives.
        var fileScopeDirectives: [String] = []
        var codeLines: [String] = []
        for rawLine in stripped.split(separator: "\n", omittingEmptySubsequences: false) {
            let line = String(rawLine)
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed.hasPrefix("#") {
                if trimmed.hasPrefix("#version")
                    || trimmed.hasPrefix("#extension")
                    || trimmed.hasPrefix("#pragma") {
                    continue
                }
                let rewritten = rewriteIdentifiers(in: line, rewriteUniforms: true)
                fileScopeDirectives.append(rewritten)
            } else {
                codeLines.append(line)
            }
        }

        var body = codeLines.joined(separator: "\n")
        body = stripTopLevelDeclarations(body)
        body = rewriteParameterQualifiers(body)
        body = rewriteIdentifiers(in: body, rewriteUniforms: true)

        guard hasMainImage(body) else {
            return .failure(.missingMainImage)
        }

        let (topConstants, runnerBody) = extractTopLevelConstants(body)
        let directivesBlock = fileScopeDirectives.isEmpty ? "" : fileScopeDirectives.joined(separator: "\n") + "\n"
        let constantsBlock = topConstants.isEmpty ? "" : topConstants.joined(separator: "\n") + "\n"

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

        inline float thurm_smoothstep(float e0, float e1, float x) {
            float d = e1 - e0;
            if (abs(d) < 1e-6) return step(e0, x);
            float t = clamp((x - e0) / d, 0.0, 1.0);
            return t * t * (3.0 - 2.0 * t);
        }

        template<typename T, typename U>
        inline T thurm_pow(T x, U y) {
            return pow(max(x, T(0.0)), y);
        }

        template<typename T>
        inline T thurm_mod(T x, T y) {
            T safe_y = select(y, T(1.0), y == T(0.0));
            return select(x - safe_y * floor(x / safe_y), T(0.0), y == T(0.0));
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

        inline float4 thurm_texture(int, float2) { return float4(0.0); }
        inline float4 thurm_texelFetch(int, int2, int) { return float4(0.0); }

        inline float3 thurm_srgb_to_p3(float3 c) {
            float3 safe_c = max(c, float3(0.0));
            float3 lin = select(pow((safe_c + 0.055) / 1.055, 2.4), safe_c / 12.92, safe_c <= 0.04045);
            float3 p3 = float3(dot(lin, float3(0.8224621, 0.1775380, 0.0)),
                               dot(lin, float3(0.0331941, 0.9668058, 0.0)),
                               dot(lin, float3(0.0170827, 0.0723974, 0.9105199)));
            float3 safe_p3 = max(p3, float3(0.0));
            return select(1.055 * pow(safe_p3, 1.0 / 2.4) - 0.055, safe_p3 * 12.92, safe_p3 <= 0.0031308);
        }

        \(directivesBlock)\(constantsBlock)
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
            fragColor = clamp(fragColor, 0.0, 1.0);
            if (u.displayP3 != 0u && fragColor.a > 0.001) {
                float3 straight = fragColor.rgb / max(fragColor.a, 1e-4);
                fragColor.rgb = thurm_srgb_to_p3(straight) * fragColor.a;
            }
            return fragColor;
        }
        """
        return .success(metal)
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
        // Convert `out Type name` / `inout Type name` / `in Type name` inside parameter lists.
        var result = source
        let patterns: [(String, String)] = [
            (#"\binout\s+([A-Za-z_][A-Za-z0-9_]*)\s+([A-Za-z_][A-Za-z0-9_]*)"#, "thread $1 &$2"),
            (#"\bout\s+([A-Za-z_][A-Za-z0-9_]*)\s+([A-Za-z_][A-Za-z0-9_]*)"#, "thread $1 &$2"),
            (#"\bin\s+([A-Za-z_][A-Za-z0-9_]*)\s+([A-Za-z_][A-Za-z0-9_]*)"#, "$1 $2"),
        ]
        for (pattern, template) in patterns {
            if let regex = try? NSRegularExpression(pattern: pattern) {
                let ns = result as NSString
                result = regex.stringByReplacingMatches(
                    in: result,
                    range: NSRange(location: 0, length: ns.length),
                    withTemplate: template
                )
            }
        }
        return result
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

    private static func extractTopLevelConstants(_ source: String) -> (constants: [String], runnerBody: String) {
        var constants: [String] = []
        var bodyLines: [String] = []
        var braceDepth = 0
        for rawLine in source.split(separator: "\n", omittingEmptySubsequences: false) {
            let line = String(rawLine)
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if braceDepth == 0 && trimmed.hasPrefix("const ") && trimmed.hasSuffix(";") && !trimmed.contains("(") {
                // Simple constant scalar literal; vector `const` may use `float4(...)` so keep checking below.
            }
            if braceDepth == 0 && trimmed.hasPrefix("const ") && trimmed.hasSuffix(";") {
                let withoutConst = String(trimmed.dropFirst("const ".count))
                if trimmed.contains("u.") {
                    // Convert runtime-dependent top-level constant into a `#define`.
                    if let eq = withoutConst.firstIndex(of: "="),
                       let semi = withoutConst.lastIndex(of: ";") {
                        let lhs = withoutConst[..<eq].trimmingCharacters(in: .whitespaces)
                        let rhs = withoutConst[withoutConst.index(after: eq)..<semi].trimmingCharacters(in: .whitespaces)
                        if let name = lhs.split(whereSeparator: { $0.isWhitespace }).last {
                            constants.append("#define \(name) (\(rhs))")
                            continue
                        }
                    }
                } else {
                    constants.append("constant \(withoutConst)")
                    continue
                }
            }
            for ch in line {
                if ch == "{" { braceDepth += 1 }
                else if ch == "}" { braceDepth = max(0, braceDepth - 1) }
            }
            bodyLines.append(line)
        }
        return (constants, bodyLines.joined(separator: "\n"))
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
    };

    struct CursorOverlayVOut {
        float4 position [[position]];
    };

    inline float3 cursor_srgb_to_p3(float3 c) {
        float3 safe_c = max(c, float3(0.0));
        float3 lin = select(pow((safe_c + 0.055) / 1.055, 2.4), safe_c / 12.92, safe_c <= 0.04045);
        float3 p3 = float3(dot(lin, float3(0.8224621, 0.1775380, 0.0)),
                           dot(lin, float3(0.0331941, 0.9668058, 0.0)),
                           dot(lin, float3(0.0170827, 0.0723974, 0.9105199)));
        float3 safe_p3 = max(p3, float3(0.0));
        return select(1.055 * pow(safe_p3, 1.0 / 2.4) - 0.055, safe_p3 * 12.92, safe_p3 <= 0.0031308);
    }

    inline float4 cursor_output(float3 rgb, float alpha, uint displayP3) {
        float a = clamp(alpha, 0.0, 1.0);
        float3 c = clamp(rgb, 0.0, 1.0);
        if (displayP3 != 0u) {
            c = cursor_srgb_to_p3(c);
        }
        return float4(c * a, a);
    }

    inline float sd_box(float2 p, float2 center, float2 halfSize) {
        float2 d = abs(p - center) - max(halfSize, float2(0.5));
        return length(max(d, 0.0)) + min(max(d.x, d.y), 0.0);
    }

    inline float sd_segment(float2 p, float2 a, float2 b) {
        float2 pa = p - a;
        float2 ba = b - a;
        float denom = dot(ba, ba);
        if (denom < 1e-6) return length(pa);
        float h = clamp(dot(pa, ba) / denom, 0.0, 1.0);
        return length(pa - ba * h);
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
        return cursor_output(col, edge * fade, u.displayP3);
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
        return cursor_output(col, edge * fade, u.displayP3);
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
        return cursor_output(col, intensity * fade * 0.8, u.displayP3);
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
        float alpha = clamp(core * 0.85 + flameGlow * 0.55, 0.0, 1.0) * (1.0 - smoothstep(0.1, 1.0, ctx.progress));
        return cursor_output(col, alpha, u.displayP3);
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
        float alpha = clamp(core * 0.85 + flameGlow * 0.5, 0.0, 1.0)
            * (1.0 - smoothstep(0.1, 1.0, ctx.progress))
            * mix(0.25, 1.0, along);
        return cursor_output(col, alpha, u.displayP3);
    }

    fragment float4 cursor_preset_blaze_no_trail(CursorOverlayVOut in [[stage_in]],
                                                 constant CursorUniforms &u [[buffer(0)]]) {
        TrailCtx ctx;
        if (!make_trail_ctx(in.position.xy, u, ctx)) return float4(0.0);
        float radius = max(max(ctx.curHalf.x, ctx.curHalf.y) * (1.2 + ctx.progress * 3.0), 4.0);
        float distCur = length(ctx.p - ctx.curCenter);
        float ring = exp(-pow(max(abs(distCur - radius * 0.65), 0.0), 1.5) * 0.25);
        float bloom = exp(-distCur / max(radius * 0.55, 2.0)) * 0.65;
        float distPrev = length(ctx.p - ctx.prevCenter);
        float ember = exp(-distPrev / max(max(ctx.prevHalf.x, ctx.prevHalf.y) * 1.4, 3.0))
            * (1.0 - smoothstep(0.0, 0.45, ctx.progress)) * 0.55;
        float fade = 1.0 - smoothstep(0.0, 1.0, ctx.progress);
        float3 col = mix(float3(1.0, 0.38, 0.05), float3(1.0, 0.92, 0.65), clamp(ring * 0.7 + bloom * 0.4, 0.0, 1.0));
        float alpha = clamp((ring * 0.75 + bloom + ember) * fade, 0.0, 0.9);
        return cursor_output(col, alpha, u.displayP3);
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
        float alpha = clamp(edge * 0.7 + glow, 0.0, 1.0) * (1.0 - smoothstep(0.15, 1.0, ctx.progress));
        return cursor_output(col, alpha, u.displayP3);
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
        return cursor_output(col, edge * fade, u.displayP3);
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
        float fade = 1.0 - smoothstep(0.15, 1.0, ctx.progress);
        float alpha = clamp(body * 0.45 + rim * 0.55, 0.0, 0.85) * fade;
        return cursor_output(col, alpha, u.displayP3);
    }
    """
}

/// Compiles and caches Metal render pipelines for cursor trail presets and custom Shadertoy files.
final class CursorShaderPipelineCache {
    private let device: MTLDevice
    private var presetLibrary: MTLLibrary?
    private var presetPipelines: [CursorShaderPreset: MTLRenderPipelineState] = [:]
    private var cachedCustomPath: String?
    private var cachedCustomMtime: Date?
    private var cachedCustomPipeline: MTLRenderPipelineState?
    private var cachedCustomFailed = false

    init(device: MTLDevice) {
        self.device = device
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
        if let cached = presetPipelines[preset] {
            return cached
        }
        let lib: MTLLibrary
        if let existing = presetLibrary {
            lib = existing
        } else {
            guard let built = try? device.makeLibrary(source: CursorPresetShaders.metalSource, options: nil) else {
                return nil
            }
            presetLibrary = built
            lib = built
        }
        guard let pipe = try? Self.makePipeline(device: device, library: lib,
                                                fragmentName: fnName,
                                                label: "Thurm cursor preset (\(preset.rawValue))") else {
            return nil
        }
        presetPipelines[preset] = pipe
        return pipe
    }

    private func customPipeline(at path: String) -> MTLRenderPipelineState? {
        let mtime = (try? FileManager.default.attributesOfItem(atPath: CursorShaderFileLoader.expandPath(path) ?? path)[.modificationDate]) as? Date
        if cachedCustomPath == path && cachedCustomMtime == mtime {
            return cachedCustomFailed ? nil : cachedCustomPipeline
        }
        cachedCustomPath = path
        cachedCustomMtime = mtime
        cachedCustomPipeline = nil
        cachedCustomFailed = true

        switch CursorShaderFileLoader.readCustomShader(at: path) {
        case .failure:
            return nil
        case .success(let glsl):
            switch CursorShaderTranspiler.transpile(glsl: glsl) {
            case .failure:
                return nil
            case .success(let metalSource):
                guard let lib = try? device.makeLibrary(source: metalSource, options: nil),
                      let pipe = try? Self.makePipeline(device: device, library: lib,
                                                        fragmentName: "cursor_overlay_fragment",
                                                        label: "Thurm custom cursor shader") else {
                    return nil
                }
                cachedCustomPipeline = pipe
                cachedCustomFailed = false
                return pipe
            }
        }
    }

    func invalidateCustomCache() {
        cachedCustomPath = nil
        cachedCustomMtime = nil
        cachedCustomPipeline = nil
        cachedCustomFailed = false
    }

    static func makePipeline(device: MTLDevice,
                             library: MTLLibrary,
                             fragmentName: String,
                             label: String) throws -> MTLRenderPipelineState {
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
