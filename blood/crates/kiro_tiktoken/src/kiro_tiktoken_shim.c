/*
 * Exact OpenAI tiktoken (cl100k_base & o200k_base) BPE token counter + Unicode 16.0.0
 * GeneralCategory::OtherLetter CJK correction matching Rust `src/tokenizer.rs` (tiktoken-rs 0.12.1).
 *
 * Vocabularies are embedded via C23 #embed as zstd-compressed compact blobs and lazily
 * decompressed into a compact open-addressing hash table (~3.7 MiB cl100k, ~7.5 MiB o200k)
 * compared to ~100 MiB for Rust's double HashMap<Vec<u8>, Rank>.
 */
#define PCRE2_CODE_UNIT_WIDTH 8
#include <pcre2.h>
#include <zstd.h>

#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "unicode_lo_tables.inc"

static const unsigned char KIRO_CL100K_ZST[] = {
#embed "../assets/cl100k.ktk.zst"
};

static const unsigned char KIRO_O200K_ZST[] = {
#embed "../assets/o200k.ktk.zst"
};

static const char *KIRO_CL100K_PATTERN =
    "'(?i:[sdmt]|ll|ve|re)|[^\\r\\n\\p{L}\\p{N}]?+\\p{L}++|\\p{N}{1,3}+| ?[^\\s\\p{L}\\p{N}]++[\\r\\n]*+|\\s++$|\\s*[\\r\\n]|\\s+(?!\\S)|\\s";

static const char *KIRO_O200K_PATTERN =
    "[^\\r\\n\\p{L}\\p{N}]?[\\p{Lu}\\p{Lt}\\p{Lm}\\p{Lo}\\p{M}]*[\\p{Ll}\\p{Lm}\\p{Lo}\\p{M}]+(?i:'s|'t|'re|'ve|'m|'ll|'d)?"
    "|[^\\r\\n\\p{L}\\p{N}]?[\\p{Lu}\\p{Lt}\\p{Lm}\\p{Lo}\\p{M}]+[\\p{Ll}\\p{Lm}\\p{Lo}\\p{M}]*(?i:'s|'t|'re|'ve|'m|'ll|'d)?"
    "|\\p{N}{1,3}"
    "| ?[^\\s\\p{L}\\p{N}]+[\\r\\n/]*"
    "|\\s*[\\r\\n]+"
    "|\\s+(?!\\S)"
    "|\\s+";

#define KIRO_RANK_NONE UINT32_MAX

typedef struct {
    uint32_t offset;
    uint32_t rank;
    uint16_t len;
    uint16_t tag;
} BpeSlot;

typedef struct {
    uint8_t *arena;
    size_t arena_len;
    BpeSlot *slots;
    size_t mask;
    pcre2_code *re;
    bool ok;
} BpeEncoder;

static BpeEncoder g_cl100k;
static BpeEncoder g_o200k;
static pthread_once_t g_cl100k_once = PTHREAD_ONCE_INIT;
static pthread_once_t g_o200k_once = PTHREAD_ONCE_INIT;

static inline uint64_t hash_bytes(const uint8_t *data, size_t len) {
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < len; i++) {
        h ^= (uint64_t)data[i];
        h *= 0x100000001b3ULL;
    }
    h ^= h >> 33;
    h *= 0xff51afd7ed558ccdULL;
    h ^= h >> 33;
    return h;
}

static inline uint16_t hash_tag(uint64_t h) {
    uint16_t t = (uint16_t)((h >> 48) ^ (h >> 32));
    return t == 0 ? 1 : t;
}

static bool init_encoder(
    BpeEncoder *enc,
    const unsigned char *zst_data,
    size_t zst_len,
    const char *pattern,
    size_t table_cap
) {
    unsigned long long raw_sz = ZSTD_getFrameContentSize(zst_data, zst_len);
    if (raw_sz == ZSTD_CONTENTSIZE_ERROR || raw_sz == ZSTD_CONTENTSIZE_UNKNOWN || raw_sz < 4) {
        return false;
    }
    uint8_t *arena = (uint8_t *)malloc((size_t)raw_sz);
    if (!arena) return false;
    size_t dec = ZSTD_decompress(arena, (size_t)raw_sz, zst_data, zst_len);
    if (ZSTD_isError(dec) || dec != (size_t)raw_sz) {
        free(arena);
        return false;
    }

    uint32_t count = 0;
    memcpy(&count, arena, 4);
    BpeSlot *slots = (BpeSlot *)calloc(table_cap, sizeof(BpeSlot));
    if (!slots) {
        free(arena);
        return false;
    }
    size_t mask = table_cap - 1;
    size_t pos = 4;
    for (uint32_t rank = 0; rank < count; rank++) {
        if (pos >= dec) {
            free(slots);
            free(arena);
            return false;
        }
        uint8_t tok_len = arena[pos++];
        if (pos + tok_len > dec) {
            free(slots);
            free(arena);
            return false;
        }
        uint64_t h = hash_bytes(arena + pos, tok_len);
        uint16_t tag = hash_tag(h);
        size_t idx = (size_t)h & mask;
        while (slots[idx].tag != 0) {
            idx = (idx + 1) & mask;
        }
        slots[idx].offset = (uint32_t)pos;
        slots[idx].rank = rank;
        slots[idx].len = tok_len;
        slots[idx].tag = tag;
        pos += tok_len;
    }

    int errcode = 0;
    PCRE2_SIZE erroff = 0;
    pcre2_code *re = pcre2_compile(
        (PCRE2_SPTR)pattern,
        PCRE2_ZERO_TERMINATED,
        PCRE2_UTF | PCRE2_UCP | PCRE2_DOLLAR_ENDONLY,
        &errcode,
        &erroff,
        NULL
    );
    if (!re) {
        free(slots);
        free(arena);
        return false;
    }
    (void)pcre2_jit_compile(re, PCRE2_JIT_COMPLETE);

    enc->arena = arena;
    enc->arena_len = dec;
    enc->slots = slots;
    enc->mask = mask;
    enc->re = re;
    enc->ok = true;
    return true;
}

static void init_cl100k_once(void) {
    (void)init_encoder(&g_cl100k, KIRO_CL100K_ZST, sizeof(KIRO_CL100K_ZST), KIRO_CL100K_PATTERN, 262144u);
}

static void init_o200k_once(void) {
    (void)init_encoder(&g_o200k, KIRO_O200K_ZST, sizeof(KIRO_O200K_ZST), KIRO_O200K_PATTERN, 524288u);
}

static const BpeEncoder *get_encoder(int32_t enc_id) {
    if (enc_id == 1) {
        pthread_once(&g_o200k_once, init_o200k_once);
        return g_o200k.ok ? &g_o200k : NULL;
    }
    pthread_once(&g_cl100k_once, init_cl100k_once);
    return g_cl100k.ok ? &g_cl100k : NULL;
}

static inline uint32_t bpe_lookup(const BpeEncoder *enc, const uint8_t *data, size_t len) {
    uint64_t h = hash_bytes(data, len);
    uint16_t tag = hash_tag(h);
    size_t idx = (size_t)h & enc->mask;
    for (;;) {
        const BpeSlot *s = &enc->slots[idx];
        if (s->tag == 0) return KIRO_RANK_NONE;
        if (s->tag == tag && s->len == len && memcmp(enc->arena + s->offset, data, len) == 0) {
            return s->rank;
        }
        idx = (idx + 1) & enc->mask;
    }
}

typedef struct {
    size_t pos;
    uint32_t rank;
} BpePart;

static size_t bpe_count_piece(const BpeEncoder *enc, const uint8_t *piece, size_t len) {
    if (len == 0) return 0;
    if (len == 1) return 1;
    if (bpe_lookup(enc, piece, len) != KIRO_RANK_NONE) {
        return 1;
    }

    BpePart stack_parts[256];
    BpePart *parts = (len + 1 <= 256)
        ? stack_parts
        : (BpePart *)malloc((len + 1) * sizeof(BpePart));
    if (!parts) return len;

    size_t n = len + 1;
    uint32_t min_rank = KIRO_RANK_NONE;
    size_t min_idx = 0;

    for (size_t i = 0; i + 2 <= len; i++) {
        uint32_t r = bpe_lookup(enc, piece + i, 2);
        parts[i].pos = i;
        parts[i].rank = r;
        if (r < min_rank) {
            min_rank = r;
            min_idx = i;
        }
    }
    parts[len - 1].pos = len - 1;
    parts[len - 1].rank = KIRO_RANK_NONE;
    parts[len].pos = len;
    parts[len].rank = KIRO_RANK_NONE;

    while (min_rank != KIRO_RANK_NONE) {
        size_t i = min_idx;
        if (i > 0) {
            size_t start = parts[i - 1].pos;
            size_t end = parts[i + 2].pos;
            parts[i - 1].rank = bpe_lookup(enc, piece + start, end - start);
        }
        if (i + 3 < n) {
            size_t start = parts[i].pos;
            size_t end = parts[i + 3].pos;
            parts[i].rank = bpe_lookup(enc, piece + start, end - start);
        } else {
            parts[i].rank = KIRO_RANK_NONE;
        }
        /* Remove parts[i + 1] */
        memmove(&parts[i + 1], &parts[i + 2], (n - i - 2) * sizeof(BpePart));
        n--;

        min_rank = KIRO_RANK_NONE;
        min_idx = 0;
        for (size_t k = 0; k + 2 < n; k++) {
            if (parts[k].rank < min_rank) {
                min_rank = parts[k].rank;
                min_idx = k;
            }
        }
    }

    size_t result = n - 1;
    if (parts != stack_parts) free(parts);
    return result;
}

static bool cp_in_ranges(uint32_t cp, const KiroCpRange *ranges, size_t count) {
    size_t lo = 0;
    size_t hi = count;
    while (lo < hi) {
        size_t mid = lo + ((hi - lo) >> 1);
        if (cp < ranges[mid].lo) {
            hi = mid;
        } else if (cp > ranges[mid].hi) {
            lo = mid + 1;
        } else {
            return true;
        }
    }
    return false;
}

static double compute_cjk_ratio(const uint8_t *data, size_t len) {
    if (len == 0) return 0.0;
    bool all_ascii = true;
    for (size_t i = 0; i < len; i++) {
        if (data[i] >= 0x80u) {
            all_ascii = false;
            break;
        }
    }
    if (all_ascii) return 0.0;

    size_t cjk = 0;
    size_t counted = 0;
    size_t i = 0;
    while (i < len) {
        uint8_t b0 = data[i];
        uint32_t cp = 0;
        if (b0 < 0x80u) {
            cp = b0;
            i += 1;
        } else if ((b0 & 0xE0u) == 0xC0u && i + 1 < len) {
            cp = ((uint32_t)(b0 & 0x1Fu) << 6) | (uint32_t)(data[i + 1] & 0x3Fu);
            i += 2;
        } else if ((b0 & 0xF0u) == 0xE0u && i + 2 < len) {
            cp = ((uint32_t)(b0 & 0x0Fu) << 12)
               | ((uint32_t)(data[i + 1] & 0x3Fu) << 6)
               | (uint32_t)(data[i + 2] & 0x3Fu);
            i += 3;
        } else if ((b0 & 0xF8u) == 0xF0u && i + 3 < len) {
            cp = ((uint32_t)(b0 & 0x07u) << 18)
               | ((uint32_t)(data[i + 1] & 0x3Fu) << 12)
               | ((uint32_t)(data[i + 2] & 0x3Fu) << 6)
               | (uint32_t)(data[i + 3] & 0x3Fu);
            i += 4;
        } else {
            cp = 0xFFFDu;
            i += 1;
        }

        if (cp <= 0x20u) {
            if (cp == 0x20u || (cp >= 0x09u && cp <= 0x0Du)) continue;
        } else if (cp >= 0x85u && cp_in_ranges(cp, KIRO_UNICODE_WS_RANGES, KIRO_UNICODE_WS_COUNT)) {
            continue;
        }

        counted++;
        if (cp >= 0xAAu && cp_in_ranges(cp, KIRO_UNICODE_LO_RANGES, KIRO_UNICODE_LO_COUNT)) {
            cjk++;
        }
    }
    if (counted == 0) return 0.0;
    return (double)cjk / (double)counted;
}

int32_t kiro_tiktoken_warm_up(void) {
    const BpeEncoder *c = get_encoder(0);
    const BpeEncoder *o = get_encoder(1);
    return (c && o) ? 0 : -1;
}

static bool is_valid_utf8(const uint8_t *s, size_t len) {
    size_t i = 0;
    while (i < len) {
        uint8_t b0 = s[i];
        if (b0 < 0x80u) {
            i += 1;
        } else if ((b0 & 0xE0u) == 0xC0u) {
            if (i + 1 >= len) return false;
            uint8_t b1 = s[i + 1];
            if ((b1 & 0xC0u) != 0x80u || b0 < 0xC2u) return false;
            i += 2;
        } else if ((b0 & 0xF0u) == 0xE0u) {
            if (i + 2 >= len) return false;
            uint8_t b1 = s[i + 1], b2 = s[i + 2];
            if ((b1 & 0xC0u) != 0x80u || (b2 & 0xC0u) != 0x80u) return false;
            if (b0 == 0xE0u && b1 < 0xA0u) return false;
            if (b0 == 0xEDu && b1 >= 0xA0u) return false;
            i += 3;
        } else if ((b0 & 0xF8u) == 0xF0u) {
            if (i + 3 >= len) return false;
            uint8_t b1 = s[i + 1], b2 = s[i + 2], b3 = s[i + 3];
            if ((b1 & 0xC0u) != 0x80u || (b2 & 0xC0u) != 0x80u || (b3 & 0xC0u) != 0x80u) return false;
            if (b0 == 0xF0u && b1 < 0x90u) return false;
            if (b0 > 0xF4u || (b0 == 0xF4u && b1 >= 0x90u)) return false;
            i += 4;
        } else {
            return false;
        }
    }
    return true;
}

int64_t kiro_tiktoken_count_raw(int32_t enc_id, const uint8_t *data, size_t len) {
    if (!data || len == 0) return 0;
    const BpeEncoder *enc = get_encoder(enc_id);
    if (!enc) return (int64_t)((len + 3) / 4);

    pcre2_match_data *mdata = pcre2_match_data_create(2, NULL);
    if (!mdata) return (int64_t)((len + 3) / 4);

    /* Validate UTF-8 once up front so PCRE2 does not re-scan the tail O(N^2) on every token. */
    uint32_t match_opts = is_valid_utf8(data, len) ? PCRE2_NO_UTF_CHECK : 0u;

    size_t total = 0;
    PCRE2_SIZE offset = 0;
    while (offset < len) {
        int rc = pcre2_match(enc->re, (PCRE2_SPTR)data, len, offset, match_opts, mdata, NULL);
        if (rc < 0) {
            if (rc == PCRE2_ERROR_NOMATCH) break;
            /* Invalid UTF-8 fallback: advance one byte safely. */
            total += 1;
            offset += 1;
            continue;
        }
        PCRE2_SIZE *ov = pcre2_get_ovector_pointer(mdata);
        PCRE2_SIZE m_start = ov[0];
        PCRE2_SIZE m_end = ov[1];
        if (m_end <= m_start) {
            offset += 1;
            continue;
        }
        total += bpe_count_piece(enc, data + m_start, (size_t)(m_end - m_start));
        offset = m_end;
    }

    pcre2_match_data_free(mdata);
    return (int64_t)total;
}

int64_t kiro_tiktoken_count_corrected(
    int32_t enc_id,
    const uint8_t *data,
    size_t len,
    double cjk_factor
) {
    int64_t base = kiro_tiktoken_count_raw(enc_id, data, len);
    if (base <= 0 || cjk_factor == 1.0) return base;
    double ratio = compute_cjk_ratio(data, len);
    if (ratio <= 0.0) return base;
    return (int64_t)((double)base * (1.0 + (cjk_factor - 1.0) * ratio));
}
