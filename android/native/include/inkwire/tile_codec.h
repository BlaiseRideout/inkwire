#pragma once
#include <cstddef>
#include <cstdint>

namespace inkwire {

// INKW_CODEC_TILE_* bits this build can decode.
uint32_t supported_tile_codecs();

// Decodes one TILE payload (RGB888, any encoding) and writes it as RGBX8888
// rows into dst (row pitch dst_stride bytes). The canvas is RGBA8 because
// 3-byte formats are not usable as Vulkan copy/storage targets; the expansion
// happens here while the bytes are hot in cache. Returns false on malformed or
// unsupported input.
// Decodes one TILE payload straight into packed RGB888 (w*h*3 bytes, rows w*3),
// e.g. into compositor staging; the GPU expands it to the RGBA canvas. No
// intermediate copy: LZ4/zstd decompress directly into dst.
bool decode_tile_rgb(uint8_t encoding, uint8_t format, const uint8_t *src, size_t src_len, uint32_t w, uint32_t h,
                     uint32_t raw_len, uint8_t *dst);

bool decode_tile_rgbx(uint8_t encoding, uint8_t format, const uint8_t *src, size_t src_len, uint32_t w,
                      uint32_t h, uint32_t raw_len, uint8_t *dst, size_t dst_stride);

}  // namespace inkwire
