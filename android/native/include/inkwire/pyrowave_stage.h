#pragma once
#include <cstddef>
#include <cstdint>
#include <memory>
#include <vector>

#include "inkwire/compositor.h"

struct inkw_pyrowave;

namespace inkwire {

// Decodes PYROWAVE rects on the GPU straight into the canvas. PyroWave borrows
// our VkDevice and records into the frame's command buffer, so the decoded
// planes never leave the GPU; a small compute pass converts YCbCr (BT.709 full
// range) to RGB and writes the rect into the canvas.
class PyroWaveStage {
public:
    // A part of the decoded rect to write into the canvas, relative to the rect.
    struct Region {
        uint32_t x, y, w, h;
    };
    // Returns null if PyroWave is not compiled in or the device can't run it.
    static std::unique_ptr<PyroWaveStage> create(VkContext *ctx);
    virtual ~PyroWaveStage() = default;
    // INKW_CODEC_PYROWAVE_420 / _444 bits.
    virtual uint32_t codec_bits() const = 0;
    // Records decode of one PYROWAVE message into slot->cmd. data points just
    // past the 16-byte inkw_pyrowave header (num_packets x {u32 size, bytes}).
    // Only `regions` (the tiles set in the PYROWAVE mask, §5.4) are written; the
    // rest of the rect keeps its current pixels.
    virtual bool decode(Compositor::Slot *slot, Compositor &comp, uint32_t x, uint32_t y, uint32_t w, uint32_t h,
                        uint8_t chroma, uint32_t num_packets, const uint8_t *data, size_t len,
                        const std::vector<Region> &regions) = 0;
    // Drop cached decoders (new CONFIGURE).
    virtual void reset() = 0;
};

// Regions of a PYROWAVE rect to write, from its trailing tile mask (§5.4).
// data/len: the message after the inkw_pyrowave header. tile: CONFIGURE tile_size.
std::vector<PyroWaveStage::Region> pyrowave_regions(const inkw_pyrowave &pw, const uint8_t *data, size_t len,
                                                    uint32_t tile);

}  // namespace inkwire
