#pragma once
#include <stdint.h>

// Cursor and overlay indices use -1 for absence.
typedef struct {
    intptr_t cursor_row, cursor_col, span_row, span_start, span_end, echo_row;
    uint16_t hover_link;
} thurm_row_effects;
