#pragma once
#include "rows.h"

/* Borrow rows * cols cells and either zero or cols peek cells for this call.
 * On success release the returned slice once with thurm_selection_free. */
typedef struct {
    size_t cols, rows;
    float width, height, pad_x, pad_y, scroll_y, radius;
} thurm_selection_grid;
bool thurm_selection_from_grid(thurm_selection_grid grid,
                               const thurm_cell *cells, size_t count,
                               const thurm_cell *peek, size_t peek_count,
                               const float *rgba, thurm_selection_result *out);
