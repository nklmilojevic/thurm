#pragma once
#include <stdbool.h>
#include <stdint.h>

typedef struct { float x, y, w, h; } thurm_overlay_rect;
typedef struct { float r, g, b, a; } thurm_overlay_color;
typedef struct {
    int32_t left, top, right, bottom;
    float offset_y;
} thurm_cursor_band;
typedef struct {
    float cell_w, cell_h, pad_x, pad_y, scroll_y, anchor_y, thickness;
    int32_t col, row;
    thurm_cursor_band band;           // Empty for no scroll band.
    thurm_overlay_rect override_rect; // Empty for the cell's usual position.
    uint8_t shape;
    bool wide;
} thurm_cursor_input;
// Each of four hollow cursor strokes can produce one inside and four
// outside strips. A set bit i routes rects[i] to the band layer.
typedef struct {
    thurm_overlay_rect rects[20], active, band_active;
    uint32_t band_mask;
    uint8_t count;
    bool under;
} thurm_cursor_batch;
thurm_cursor_batch thurm_cursor_overlays(thurm_cursor_input input);

// Both solids cover the viewport. Draw dim before flash, skipping zero alpha.
typedef struct {
    thurm_overlay_rect rect;
    thurm_overlay_color dim, flash;
} thurm_screen_batch;
thurm_screen_batch thurm_screen_overlays(float width, float height, uint32_t bg, uint32_t fg,
                                        float dim, float dim_fill, float flash);
