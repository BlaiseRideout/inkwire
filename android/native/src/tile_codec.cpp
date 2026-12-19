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

bool half_tile_valid(const inkw_half_tile &h, uint32_t width, uint32_t height) {
    const uint32_t x = h.x, y = h.y, w = h.w, hh = h.h, sx = h.sx, sy = h.sy, sw = h.sw, sh = h.sh;
    return w && hh && x + w <= width && y + hh <= height && sx + sw <= (width + 1) / 2 &&
           sy + sh <= (height + 1) / 2 && sx <= x / 2 && sy <= y / 2 && (x + w - 1) / 2 < sx + sw &&
           (y + hh - 1) / 2 < sy + sh && uint64_t(h.raw_len) == uint64_t(sw) * sh * 3;
}

void upscale_half_rgb(const inkw_half_tile &h, const uint8_t *half, uint8_t *out) {
    static const int W[6] = INKW_HALF_WEIGHTS;
    auto tap = [](uint32_t p, int k, uint32_t lo, uint32_t n) {
        int64_t i = p / 2;
        int64_t u = (p & 1) ? i + k - 2 : i + 2 - k;
        if (u < int64_t(lo)) u = lo;
        if (u > int64_t(lo + n - 1)) u = lo + n - 1;
        return uint32_t(u - lo);
    };
    for (uint32_t oy = 0; oy < h.h; oy++) {
        uint32_t rows[6];
        for (int k = 0; k < 6; k++) rows[k] = tap(h.y + oy, k, h.sy, h.sh);
        for (uint32_t ox = 0; ox < h.w; ox++) {
            uint32_t cols[6];
            for (int k = 0; k < 6; k++) cols[k] = tap(h.x + ox, k, h.sx, h.sw);
            for (int c = 0; c < 3; c++) {
                int32_t acc = 0;
                for (int ky = 0; ky < 6; ky++) {
                    const uint8_t *row = half + size_t(rows[ky]) * h.sw * 3;
                    int32_t hs = 0;
                    for (int kx = 0; kx < 6; kx++) hs += W[kx] * row[cols[kx] * 3 + c];
                    acc += W[ky] * hs;
                }
                int32_t v = (acc + 32768) >> 16;
                out[(size_t(oy) * h.w + ox) * 3 + c] = uint8_t(v < 0 ? 0 : v > 255 ? 255 : v);
            }
        }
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
