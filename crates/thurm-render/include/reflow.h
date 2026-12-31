#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct {
    uint64_t full_hash, prefix_hash;
    uint8_t blank, prefix_valid;
} thurm_reflow_signature;

typedef struct {
    float old_height, new_height, old_pad, new_pad, viewport, progress;
} thurm_reflow_layout;

typedef struct {
    float source_top, dest_top, height, opacity;
    uint8_t matched;
} thurm_reflow_strip;

// Caller lends initialized, disjoint buffers for each call. Matches use -1
// for new rows without an old counterpart. Grid dimensions are 16-bit.
bool thurm_reflow_match(const thurm_reflow_signature *old_rows, size_t old_count,
                        const thurm_reflow_signature *new_rows, size_t new_count,
                        bool width_changed, intptr_t *matches, size_t capacity);

// Returns the number written, or -1 on invalid buffers. Allow two padding strips.
intptr_t thurm_reflow_plan(const intptr_t *matches, size_t count, thurm_reflow_layout layout,
                           thurm_reflow_strip *strips, size_t capacity);
