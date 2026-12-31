#pragma once
// Included by renderer.h after thurm_pass_clip and thurm_overlay_rect.
// Each pass has at most 4 fixed layers and 11 runs per visible grid.
// An image run expands to one draw per texture in source order.
typedef enum {
    THURM_PADDING, THURM_BACKGROUNDS, THURM_DIRECT, THURM_SELECTION, THURM_CURSOR_UNDER,
    THURM_IMAGES_BELOW, THURM_GLYPHS, THURM_DECORATIONS, THURM_IMAGES_ABOVE, THURM_CURSOR_OVER,
    THURM_BLOCK_BACKGROUNDS, THURM_BLOCK_GLYPHS, THURM_OVERLAY
} thurm_frame_source;
typedef struct { size_t backgrounds, glyphs, decorations; } thurm_frame_layers;
typedef struct {
    thurm_frame_layers host, direct;
    size_t selection, cursor_under, cursor_over, below, above;
} thurm_frame_counts;
typedef struct {
    size_t padding, block_backgrounds, block_glyphs, overlay;
    thurm_frame_counts grid, band;
    intptr_t viewport_w, viewport_h, target_w, target_h, pad_x, pad_y, cell_w, cell_h, rows;
    intptr_t left, right, top, bottom, anchor_y;
    float scroll_y, pulse_progress, pulse_intensity;
    thurm_overlay_rect cursor, band_cursor;
} thurm_frame_input;
typedef struct {
    size_t start, count;
    thurm_frame_source source;
    uint32_t clip, kind;
} thurm_frame_run;
typedef struct {
    thurm_frame_run runs[26];
    size_t run_count, segments, quads;
    thurm_frame_layers grid_starts, band_starts;
    thurm_pass_clip full, grid, band;
    thurm_overlay_rect cursor, band_cursor;
    bool pulse, valid;
} thurm_frame_plan;
thurm_frame_plan thurm_plan_frame(thurm_frame_input input);

typedef struct {
    float progress, scroll_y;
    bool valid, alternate;
    intptr_t previous_width, previous_height;
    uint64_t revision, cached_revision;
    bool has_signatures;
} thurm_draw_input;
typedef struct { bool resize, capture_previous, refresh_matches; } thurm_draw_plan;
thurm_draw_plan thurm_plan_draw(thurm_draw_input input);
