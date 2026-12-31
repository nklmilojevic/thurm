#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

// Include after thurm_cell. Edits must have strictly increasing columns.
typedef struct { uint32_t col, scalar; } thurm_echo_edit;
// Borrow three disjoint initialized buffers. Both row and clear_cluster have
// cols entries. Only edit a private row copy. On success each nonzero mask
// byte discards the corresponding committed grapheme. Failure changes nothing.
bool thurm_apply_echo(thurm_cell *row, uint8_t *clear_cluster, size_t cols,
                      const thurm_echo_edit *edits, size_t count,
                      uint32_t foreground, uint32_t background);
