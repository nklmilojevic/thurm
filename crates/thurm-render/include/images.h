#ifndef THURM_RENDER_IMAGES_H
#define THURM_RENDER_IMAGES_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct {
    size_t width;
    size_t height;
} thurm_render_image_size;

/* Returns the input size when no reduction is needed, or {0, 0} on invalid input. */
thurm_render_image_size thurm_render_image_target(size_t width, size_t height,
                                                   size_t max_dim, size_t max_bytes);

typedef struct {
    intptr_t key, bytes;
    double last_used;
} thurm_image_resident;

/* Borrow disjoint initialized arrays of count entries. The returned prefix
 * of keys is in eviction order. -1 rejects admission without evicting. */
enum { THURM_IMAGE_EVICTION_LIMIT = 262144 };
intptr_t thurm_render_image_evictions(intptr_t adding, const thurm_image_resident *resident,
                                      size_t count, intptr_t cap, double now, intptr_t *keys);

typedef struct {
    intptr_t bytes;
    double last_used;
    bool pending, pinned, matches;
} thurm_texture_entry;

typedef struct {
    intptr_t count, delta;
    bool pin_replacement;
} thurm_texture_reservation;

/* matches identifies the requested owner and image. Only an unpinned,
 * non-pending match can provide credit. Borrow disjoint arrays of count
 * entries. Negative result count rejects without changing the cache.
 * Otherwise evict indices[0..count), reserve delta, and pin if requested. */
thurm_texture_reservation thurm_render_image_reserve(
    intptr_t bytes, intptr_t reserved, const thurm_texture_entry *entries,
    size_t count, intptr_t cap, double now, intptr_t *indices);

/* After cache admission only. Device is a borrowed MTLDevice. Returns a +1 MTLTexture
 * or NULL. A non-NULL source must point to exactly admitted_bytes of locked, tightly
 * packed RGBA8. NULL leaves the texture unpublished for incremental downsampling. */
void *thurm_render_image_new(const void *device, size_t width, size_t height,
                             size_t admitted_bytes, const uint8_t *source);

/* Texture is a borrowed, unpublished texture produced above. Source must remain
 * locked for this call. Updates the next row and remaining source-pixel budget
 * only on success. Neither source nor texture is retained. */
bool thurm_render_image_downsample(const void *texture, const uint8_t *source,
                                   size_t source_len, size_t width, size_t height,
                                   size_t *next_row, size_t *budget);

#ifdef __cplusplus
}
#endif
#endif
