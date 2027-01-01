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
