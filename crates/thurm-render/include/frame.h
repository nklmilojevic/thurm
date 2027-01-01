#pragma once
// One render-thread cache per terminal. Supply the requested source in order.
// The shaper can be shared. All input arrays are borrowed for one call.
typedef struct thurm_grid_cache thurm_grid_cache;
typedef struct {
    thurm_row_params style;
    thurm_row_effects effects;
    thurm_scroll_band band;
    size_t cols, rows;
    intptr_t echo_cursor;
    uint32_t selected_bg;
    float scroll_y;
    bool echo_wide, peek;
} thurm_grid_input;
typedef enum {
    THURM_GRID_DONE, THURM_GRID_ROW, THURM_GRID_PEEK, THURM_GRID_EDGE, THURM_GRID_INVALID
} thurm_grid_source;
typedef struct { intptr_t row; size_t index; thurm_grid_source source; } thurm_grid_request;
typedef struct { size_t rebuilt; bool selected, retry, valid; } thurm_grid_summary;

thurm_grid_cache *thurm_grid_cache_new(void);
void thurm_grid_cache_free(thurm_grid_cache *cache);
void thurm_grid_cache_clear(thurm_grid_cache *cache);
// Accumulate updates until begin. The return value is this snapshot's cluster mask.
uint64_t thurm_grid_record(thurm_grid_cache *cache, bool size_changed, intptr_t shift,
                           uint64_t dirty, size_t rows);
// Edits must be sorted by column and unique. Edges are indexed in paint order.
thurm_grid_request thurm_grid_begin(thurm_grid_cache *cache, const thurm_rows *fonts,
                                    const thurm_grid_input *input, const uint32_t *palette,
                                    size_t palette_len, const thurm_echo_edit *edits, size_t edit_count,
                                    const intptr_t *edges, size_t edge_count);
// A missing row invalidates only that slot and requests a retry.
thurm_grid_request thurm_grid_supply(thurm_grid_cache *cache, thurm_rows *fonts,
                                     const thurm_cell *cells, size_t cols,
                                     const thurm_row_cluster *clusters, size_t cluster_count,
                                     const uint8_t *utf8, size_t utf8_len);
thurm_grid_summary thurm_grid_finish(thurm_grid_cache *cache);

typedef struct { size_t offset, count; } thurm_frame_span;
typedef struct { thurm_frame_span quads; size_t first_texture; } thurm_frame_images;
typedef struct {
    thurm_frame_span background, selection, cursor_under, cursor_over;
    thurm_frame_images below, above;
} thurm_frame_extras;
typedef struct {
    thurm_frame_span padding, block_backgrounds, block_glyphs, overlay;
    thurm_frame_extras grid, band;
    intptr_t viewport_w, viewport_h, target_w, target_h, pad_x, pad_y, cell_w, cell_h, rows;
    intptr_t left, right, top, bottom, anchor_y;
    float scroll_y, pulse_progress, pulse_intensity;
    thurm_overlay_rect cursor, band_cursor;
} thurm_frame_input;
typedef struct {
    size_t segments, quads;
    thurm_pass_clip full, grid, band;
    thurm_overlay_rect cursor, band_cursor;
    bool pulse, valid;
} thurm_frame_info;
thurm_frame_info thurm_plan_frame(thurm_grid_cache *cache, thurm_frame_input input);
// The two outputs are disjoint and have exactly the planned lengths. Offsets and
// lengths count 64-byte, 16-byte aligned quads. Keep textures alive through encoding.
bool thurm_pack_frame(const thurm_grid_cache *cache, void *dest, size_t capacity,
                      const void *host, size_t count, const void *const *textures,
                      size_t texture_count, thurm_pass_segment *draws, size_t segments,
                      bool staged);

typedef struct {
    float progress, scroll_y;
    bool valid, alternate;
    intptr_t previous_width, previous_height;
    uint64_t revision, cached_revision;
    bool has_signatures;
} thurm_draw_input;
typedef struct { bool resize, capture_previous, refresh_matches; } thurm_draw_plan;
thurm_draw_plan thurm_plan_draw(thurm_draw_input input);
