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
