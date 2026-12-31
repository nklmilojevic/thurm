#pragma once
#include <stdint.h>

typedef struct {
    float pad_x, pad_y, cell_w, cell_h, scroll_y, anchor_y, width;
    intptr_t cols;
} thurm_command_grid;

// Zero width or height indicates an absent rectangle.
typedef struct { float x, y, w, h, radius, text_x; } thurm_command_shape;
typedef struct { float x, width; } thurm_command_gutter;
typedef struct {
    thurm_command_shape strip;
    intptr_t max_cols;
} thurm_command_fold;

thurm_command_gutter thurm_command_gutter_layout(float pad, float viewport);
thurm_command_shape thurm_command_rail(thurm_command_gutter gutter, float top, float bottom,
    float scroll, float cell_height, intptr_t first, intptr_t last);
thurm_command_shape thurm_command_badge(thurm_command_grid grid, intptr_t row,
    intptr_t scalars, intptr_t occupied_end);
thurm_command_fold thurm_command_strip(thurm_command_grid grid, intptr_t row);
thurm_command_shape thurm_command_pill(thurm_command_grid grid, intptr_t row, intptr_t scalars);
