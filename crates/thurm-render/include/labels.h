#pragma once
#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>

// Include after rows.h. Label text is borrowed UTF-8 (up to 256 bytes).
// Like row results the returned glyphs must be copied before the next cache
// mutation. The retry bit can accompany partial output.
typedef struct {
    float x, baseline_y, r, g, b, a;
    uint16_t width, height, baseline;
} thurm_label_style;
typedef struct {
    thurm_quad_slice quads;
    bool retry;
} thurm_label_result;

thurm_label_result thurm_label_quads(thurm_rows *rows, const uint8_t *text, size_t len,
                                     thurm_label_style style);
