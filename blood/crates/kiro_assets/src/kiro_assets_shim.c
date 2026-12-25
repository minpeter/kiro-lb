/*
 * Embedded React dashboard static assets compiled into .rodata via C23 #embed.
 * Matches Rust `include_dir!("$CARGO_MANIFEST_DIR/static")` without duplicating static/ files.
 */
#include <stddef.h>
#include <stdint.h>
#include <string.h>

#include "static_manifest.inc"

static const KiroEmbeddedAsset *find_asset(const uint8_t *path, size_t path_len) {
    if (!path || path_len == 0) return NULL;
    size_t lo = 0;
    size_t hi = KIRO_EMBEDDED_ASSET_COUNT;
    while (lo < hi) {
        size_t mid = lo + (hi - lo) / 2;
        const KiroEmbeddedAsset *e = &KIRO_EMBEDDED_ASSETS[mid];
        size_t min_len = path_len < e->path_len ? path_len : e->path_len;
        int cmp = memcmp(path, e->path, min_len);
        if (cmp == 0) {
            if (path_len == e->path_len) return e;
            cmp = (path_len < e->path_len) ? -1 : 1;
        }
        if (cmp < 0) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    return NULL;
}

uint64_t kiro_assets_count(void) {
    return (uint64_t)KIRO_EMBEDDED_ASSET_COUNT;
}

int64_t kiro_assets_lookup_len(const uint8_t *path, size_t path_len) {
    const KiroEmbeddedAsset *e = find_asset(path, path_len);
    if (!e) return -1;
    return (int64_t)e->len;
}

int64_t kiro_assets_copy(
    const uint8_t *path,
    size_t path_len,
    uint8_t *out,
    size_t out_cap
) {
    const KiroEmbeddedAsset *e = find_asset(path, path_len);
    if (!e || !out || out_cap < e->len) return -1;
    if (e->len > 0) {
        memcpy(out, e->data, e->len);
    }
    return (int64_t)e->len;
}
