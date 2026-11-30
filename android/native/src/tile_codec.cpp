#include "inkwire/tile_codec.h"

#include <cstring>
#include <vector>

#include "inkwire_proto.h"

#if INKWIRE_WITH_LZ4
#include <lz4.h>
#endif
#if INKWIRE_WITH_ZSTD
#include <zstd.h>
#endif

#if defined(__ARM_NEON)
#include <arm_neon.h>
#endif

namespace inkwire {

uint32_t supported_tile_codecs() {
    uint32_t m = INKW_CODEC_TILE_RAW;
#if INKWIRE_WITH_LZ4
    m |= INKW_CODEC_TILE_LZ4;
#endif
#if INKWIRE_WITH_ZSTD
    m |= INKW_CODEC_TILE_ZSTD;
#endif
    return m;
}

static void rgb_to_rgbx_row(const uint8_t *src, uint8_t *dst, uint32_t w) {
    uint32_t i = 0;
#if defined(__ARM_NEON)
    const uint8x16_t opaque = vdupq_n_u8(0xff);
    for (; i + 16 <= w; i += 16) {
        uint8x16x3_t rgb = vld3q_u8(src + i * 3);
        uint8x16x4_t rgba = {{rgb.val[0], rgb.val[1], rgb.val[2], opaque}};
        vst4q_u8(dst + i * 4, rgba);
    }
#endif
    for (; i < w; i++) {
        dst[i * 4 + 0] = src[i * 3 + 0];
        dst[i * 4 + 1] = src[i * 3 + 1];
        dst[i * 4 + 2] = src[i * 3 + 2];
        dst[i * 4 + 3] = 0xff;
    }
}

bool decode_tile_rgb(uint8_t encoding, uint8_t format, const uint8_t *src, size_t src_len, uint32_t w, uint32_t h,
                     uint32_t raw_len, uint8_t *dst) {
    if (format != INKW_FMT_RGB888) return false;
    if (size_t(w) * h * 3 != raw_len) return false;
    switch (encoding) {
    case INKW_ENC_RAW:
        if (src_len != raw_len) return false;
        std::memcpy(dst, src, raw_len);
        return true;
#if INKWIRE_WITH_LZ4
    case INKW_ENC_LZ4:
        return LZ4_decompress_safe(reinterpret_cast<const char *>(src), reinterpret_cast<char *>(dst), int(src_len),
                                   int(raw_len)) == int(raw_len);
#endif
#if INKWIRE_WITH_ZSTD
    case INKW_ENC_ZSTD: {
        thread_local ZSTD_DCtx *ctx = ZSTD_createDCtx();
        size_t r = ZSTD_decompressDCtx(ctx, dst, raw_len, src, src_len);
        return !ZSTD_isError(r) && r == raw_len;
    }
#endif
    default:
        return false;
    }
}

bool decode_tile_rgbx(uint8_t encoding, uint8_t format, const uint8_t *src, size_t src_len, uint32_t w,
                      uint32_t h, uint32_t raw_len, uint8_t *dst, size_t dst_stride) {
    if (format != INKW_FMT_RGB888) return false;
    if (size_t(w) * h * 3 != raw_len) return false;

    const uint8_t *rgb = nullptr;
    thread_local std::vector<uint8_t> tmp;
    switch (encoding) {
    case INKW_ENC_RAW:
        if (src_len != raw_len) return false;
        rgb = src;
        break;
#if INKWIRE_WITH_LZ4
    case INKW_ENC_LZ4: {
        tmp.resize(raw_len);
        int r = LZ4_decompress_safe(reinterpret_cast<const char *>(src), reinterpret_cast<char *>(tmp.data()),
                                    int(src_len), int(raw_len));
        if (r != int(raw_len)) return false;
        rgb = tmp.data();
        break;
    }
#endif
#if INKWIRE_WITH_ZSTD
    case INKW_ENC_ZSTD: {
        thread_local ZSTD_DCtx *ctx = ZSTD_createDCtx();
        tmp.resize(raw_len);
        size_t r = ZSTD_decompressDCtx(ctx, tmp.data(), raw_len, src, src_len);
        if (ZSTD_isError(r) || r != raw_len) return false;
        rgb = tmp.data();
        break;
    }
#endif
    default:
        return false;
    }
    for (uint32_t y = 0; y < h; y++) rgb_to_rgbx_row(rgb + size_t(y) * w * 3, dst + y * dst_stride, w);
    return true;
}

}  // namespace inkwire
