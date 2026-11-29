#pragma once
#include <cstddef>
#include <cstdint>
#include <memory>

#include "inkwire/compositor.h"

namespace inkwire {

// Decodes PYROWAVE rects on the GPU straight into the canvas. PyroWave borrows
// our VkDevice and records into the frame's command buffer, so the decoded
// planes never leave the GPU; a small compute pass converts YCbCr (BT.709 full
// range) to RGB and writes the rect into the canvas.
class PyroWaveStage {
public:
    // Returns null if PyroWave is not compiled in or the device can't run it.
    static std::unique_ptr<PyroWaveStage> create(VkContext *ctx);
    virtual ~PyroWaveStage() = default;
    // INKW_CODEC_PYROWAVE_420 / _444 bits.
    virtual uint32_t codec_bits() const = 0;
    // Records decode of one PYROWAVE message into slot->cmd. data points just
    // past the 16-byte inkw_pyrowave header (num_packets x {u32 size, bytes}).
    virtual bool decode(Compositor::Slot *slot, Compositor &comp, uint32_t x, uint32_t y, uint32_t w, uint32_t h,
                        uint8_t chroma, uint32_t num_packets, const uint8_t *data, size_t len) = 0;
    // Drop cached decoders (new CONFIGURE).
    virtual void reset() = 0;
};

}  // namespace inkwire
