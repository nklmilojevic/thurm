#pragma once
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>

// Cursor columns and frame row indices use -1 for absence.
typedef struct {
    intptr_t cursor_col, span_start, span_end;
    uint16_t hover_link;
    bool valid, has_link, has_span, has_echo, echo_matches;
} thurm_cached_row;

typedef struct {
    uint64_t dirty_rows;
    intptr_t shift, cursor_row, cursor_col, span_row, span_start, span_end, echo_row;
    uint16_t hover_link;
    bool reset, fractional;
} thurm_row_changes;

typedef struct {
    int32_t source; // Previous cache index, or -1 for a newly exposed row.
    bool dirty;
} thurm_row_update;

// Borrow disjoint arrays of count initialized rows and updates for this call.
bool thurm_plan_rows(thurm_row_changes changes, const thurm_cached_row *cached,
                     thurm_row_update *updates, size_t count);

// Cache changes accumulate until a draw. Clusters refresh on each snapshot.
typedef struct {
    uint64_t dirty_rows, cluster_dirty;
    intptr_t shift;
    bool full_rebuild;
} thurm_pending_rows;

thurm_pending_rows thurm_accumulate_rows(uint64_t pending_dirty, intptr_t pending_shift,
                                         bool pending_full, bool size_changed,
                                         intptr_t shift, uint64_t dirty, size_t rows);
