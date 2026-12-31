#pragma once
#include <stdint.h>
#include <stddef.h>
#include <stdbool.h>

typedef struct {
    float width, height, cell_w, cell_h, pad_x, pad_y, anchor_y, scroll_y;
    uint32_t foreground, background, fill;
    uint16_t cols, rows;
    bool dominant, blend, p3;
} thurm_padding;

// Borrow the grid and optional peek row for this call. Output is disjoint,
// 16-byte aligned storage for capacity quads. Returns initialized count or -1.
intptr_t thurm_padding_quads(thurm_padding p, const thurm_cell *cells, size_t count,
    const thurm_cell *peek, size_t peek_count, const uint32_t *palette, size_t palette_count,
    void *output, size_t capacity);
