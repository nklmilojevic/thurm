#pragma once
#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>
// Included by CThurm after thurm.h. All resources are borrowed for the call.
// Segment offsets count quads. Keep their descriptors live during encoding.
// Use retaining command buffers so encoded resources outlive GPU execution.
typedef struct { size_t x,y,w,h; } thurm_pass_clip;
typedef struct { size_t start,count; const void *texture; uint32_t clip,kind; } thurm_pass_segment;
typedef struct {
    const void *commands,*target,*buffer,*gray,*color,*empty,*normal,*selection,*cover,*trail;
    float r,g,b,a;
    thurm_pass_clip full,grid,band;
} thurm_pass_input;
bool thurm_encode_pass(const thurm_pass_input *,const thurm_pass_segment *,size_t,const void *,const void *,const void *);

#ifdef __OBJC__
@protocol MTLCommandBuffer, MTLDrawable, MTLTexture, MTLRenderPipelineState, MTLBuffer, MTLDevice;
// Borrow one recording buffer and drawable texture from the same device.
// Pass a cursor pipeline and 128-byte CursorShaderUniforms, or two nulls to clear.
bool thurm_encode_cursor_overlay(id<MTLCommandBuffer> commands, id<MTLTexture> target,
                                 id<MTLRenderPipelineState> pipeline, const void *cursor);
void thurm_commit(id<MTLCommandBuffer> commands);
void thurm_present(id<MTLCommandBuffer> commands, id<MTLDrawable> drawable, bool transaction);
#endif
#include "pipelines.h"
#include "images.h"
#include "rows.h"

typedef struct thurm_ring thurm_ring;
thurm_ring *thurm_ring_new(void);
void thurm_ring_free(thurm_ring *ring);
// The render thread reserves a slot before requesting a drawable. If busy,
// skip the frame and retry on the next tick. Only a successful begin needs finish.
bool thurm_ring_begin(thurm_ring *ring);
// Request at most once per reservation. The buffer is borrowed for CPU writes
// until finish. Use the same live Metal device for the lifetime of the ring.
#ifdef __OBJC__
id<MTLBuffer> thurm_ring_buffer(thurm_ring *ring, id<MTLDevice> device, size_t bytes)
    __attribute__((ns_returns_not_retained));
#else
const void *thurm_ring_buffer(thurm_ring *ring, const void *device, size_t bytes);
#endif
// Before commit, pass the uncommitted command buffer even for a clear-only
// frame. Pass NULL to cancel on any failure, including allocation failure.
void thurm_ring_finish(thurm_ring *ring, const void *commands);
#include "reflow.h"

// Renderer-local scheduling state. All times are monotonic seconds. Begin a
// draw once, collect requests, then finish even if the draw returns early.
typedef struct {
    double deadline, delay;
    bool pending, immediate, retrying;
} thurm_frame_schedule;
thurm_frame_schedule thurm_frame_reset(void);
thurm_frame_schedule thurm_frame_begin(thurm_frame_schedule state);
thurm_frame_schedule thurm_frame_finish(thurm_frame_schedule state);
thurm_frame_schedule thurm_frame_retry(thurm_frame_schedule state, double now);
bool thurm_frame_wants(thurm_frame_schedule state, double now);
#include "scroll.h"
#include "invalidation.h"
#include "overlays.h"
#include "echo.h"
#include "selection.h"
#include "padding.h"
#include "commands.h"
#include "labels.h"
#include "frame.h"
