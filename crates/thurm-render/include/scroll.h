#pragma once
#include <stddef.h>
#include <stdbool.h>

typedef struct {
    size_t top, bottom;
    bool partial_width;
    float pad_y, cell_height, anchor_y, offset_y;
} thurm_scroll_band;
