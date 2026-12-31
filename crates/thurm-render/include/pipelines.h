#pragma once
#ifdef __OBJC__
#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>

@class NSString;
@protocol MTLDevice, MTLLibrary, MTLRenderPipelineState, MTLCommandBuffer, MTLTexture;

#pragma clang assume_nonnull begin

// All inputs are borrowed for the call. A non-null failure receives a retained
// NSError when Metal supplies one. Swift takes ownership of the result via ARC.
#define THURM_LIBRARY_TERMINAL 0u
#define THURM_LIBRARY_CURSOR_PRESETS 1u

id<MTLLibrary> _Nullable thurm_metal_builtin_library(id<MTLDevice> device, uint32_t kind,
    void * _Nullable *failure) __attribute__((ns_returns_retained));

// For validated custom cursor shaders.
id<MTLLibrary> _Nullable thurm_metal_library(id<MTLDevice> device, NSString *source,
    void * _Nullable *failure) __attribute__((ns_returns_retained));

#define THURM_PIPELINE_QUAD 0u
#define THURM_PIPELINE_PULSE 1u
#define THURM_PIPELINE_COVER 2u
#define THURM_PIPELINE_STRIP 3u
#define THURM_PIPELINE_TRANSITION 4u
#define THURM_PIPELINE_CURSOR 5u

id<MTLRenderPipelineState> _Nullable thurm_metal_pipeline(id<MTLDevice> device,
    id<MTLLibrary> library, uint32_t kind, NSString *label, NSString * _Nullable cursor_fragment,
    void * _Nullable *failure) __attribute__((ns_returns_retained));

typedef struct {
    float source_top, dest_top, height, opacity;
} thurm_metal_strip;

// Supply a recording command buffer and compatible textures/pipelines from
// one device. Keep the resources alive through GPU completion.
bool thurm_metal_resize(id<MTLCommandBuffer> commands, id<MTLTexture> target,
    id<MTLTexture> scene, id<MTLTexture> previous, id<MTLRenderPipelineState> strip,
    id<MTLRenderPipelineState> transition, const thurm_metal_strip * _Nullable strips,
    size_t count, float offset_x, float offset_y, float progress,
    float r, float g, float b, float a);

#pragma clang assume_nonnull end
#endif
