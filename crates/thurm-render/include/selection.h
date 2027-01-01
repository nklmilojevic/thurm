#pragma once
#include "rows.h"

typedef struct {
    size_t cols, rows;
    float width, height, pad_x, pad_y, scroll_y, radius;
} thurm_selection_grid;
typedef struct {
    size_t top, bottom, left, right;
    float offset_y;
} thurm_selection_band;
typedef struct { intptr_t row, start, end; } thurm_selection_pulse;

/* Borrow rows * cols cells, optional peek row, and one full row per edge
 * in edge_rows order. A zero-initialized band disables band scrolling.
 * On success out contains the main quads and combined bounds. Release both
 * out->quads and shifted once with thurm_selection_free. */
bool thurm_selection_from_grid(thurm_selection_grid grid,
                               const thurm_cell *cells, size_t count,
                               const thurm_cell *peek, size_t peek_count,
                               thurm_selection_band band,
                               const intptr_t *edge_rows, size_t edge_count,
                               const thurm_cell *edge_cells, size_t edge_cell_count,
                               const thurm_selection_pulse *pulse, size_t pulse_count,
                               const float *rgba, thurm_selection_result *out,
                               thurm_quad_slice *shifted);
