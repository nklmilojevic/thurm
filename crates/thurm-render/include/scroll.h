#pragma once
#include <stddef.h>
#include <stdbool.h>

typedef struct {
    size_t top, bottom;
    bool partial_width;
    float pad_y, cell_height, anchor_y, offset_y;
} thurm_scroll_band;
typedef struct {
    float grid_y, band_y;
    bool grid, band;
} thurm_scroll_placement;

/* Supply one initialized placement per grid row. Ignore output on failure. */
bool thurm_scroll_plan(thurm_scroll_band band, thurm_scroll_placement *out, size_t count);
