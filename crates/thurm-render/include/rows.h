#ifndef THURM_RENDER_ROWS_H
#define THURM_RENDER_ROWS_H
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>

/* Include after thurm_cell. The cache is confined to its owner's render thread.
 * Input pointers are borrowed only for the duration of each call. */
typedef struct thurm_rows thurm_rows;
typedef struct {
    uint16_t width, height, baseline, thickness;
    int32_t underline, strike;
    float x, y;
    int32_t cursor, hover_start, hover_end; /* inclusive; -1 disables */
    uint16_t hover_link;
    uint32_t foreground, background, selected_fg, cursor_text;
    double contrast;
    bool blend, map_text, p3;
} thurm_row_params;

typedef struct { uint32_t col, offset, length; } thurm_row_cluster;
typedef struct { const void *data; size_t count; } thurm_quad_slice;
typedef struct {
    thurm_quad_slice backgrounds, glyphs, decorations;
    bool has_link, has_selection, retry;
} thurm_row_result;
typedef struct { float x, y, w, h, left, top; bool color; } thurm_row_glyph;

thurm_rows *thurm_rows_new(const void *device, const void *regular, const void *bold,
                           const void *italic, const void *bold_italic, double thicken);
void thurm_rows_clear(thurm_rows *cache);
void thurm_rows_free(thurm_rows *cache);
/* Textures and untaken slices are borrowed until the next mutation or free. */
#ifdef __OBJC__
@protocol MTLTexture;
id<MTLTexture> thurm_rows_texture(const thurm_rows *cache, bool color)
    __attribute__((ns_returns_not_retained));
#else
const void *thurm_rows_texture(const thurm_rows *cache, bool color);
#endif
// Replaces the gray texture and increments its epoch on success. Rebuild cached rows.
bool thurm_rows_reset_gray(thurm_rows *cache);
uint64_t thurm_rows_epoch(const thurm_rows *cache, bool color);
bool thurm_rows_lookup(thurm_rows *cache, const void *font, uint16_t glyph, bool color,
                       uint8_t span, uint16_t width, uint16_t height, uint16_t baseline,
                       thurm_row_glyph *out);
bool thurm_rows_build(thurm_rows *cache, const thurm_row_params *params,
                      const thurm_cell *cells, size_t cols,
                      const thurm_row_cluster *clusters, size_t cluster_count,
                      const uint8_t *utf8, size_t utf8_len, const uint32_t *palette,
                      size_t palette_len, thurm_row_result *out);

/* Take the last successful build once. Its result slices remain immutable
 * and valid until batch_free, even after clearing or freeing the cache.
 * Returns NULL without a successful pending build. */
typedef struct thurm_batch thurm_batch;
thurm_batch *thurm_rows_take(thurm_rows *cache);
void thurm_batch_free(thurm_batch *batch);

typedef struct { const thurm_batch *batch; float y; } thurm_placed_row;
/* Borrow live batches and write to exclusive 16-byte aligned storage.
 * Capacity and the three ascending offsets are in quads (64 bytes each).
 * Gaps remain untouched. Invalid layouts fail before writing anything.
 * rows may be NULL for zero count, dest may be NULL for zero capacity. */
bool thurm_pack_rows(const thurm_placed_row *rows, size_t count, void *dest, size_t capacity,
                     size_t backgrounds, size_t glyphs, size_t decorations);

typedef struct { uint32_t row; float x0, x1, y; } thurm_selection_span;
typedef struct { thurm_quad_slice quads; float x0, y0, x1, y1; bool has_bounds; } thurm_selection_result;
/* Release the returned slice with thurm_selection_free after copying. */
bool thurm_selection_quads(const thurm_selection_span *spans, size_t count,
                           float height, float radius, const float *rgba,
                           thurm_selection_result *out);
void thurm_selection_free(thurm_quad_slice quads);
#endif
