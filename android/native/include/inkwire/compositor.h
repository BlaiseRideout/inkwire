#pragma once
#include <functional>
#include <mutex>
#include <vector>

#include "inkwire/vk_context.h"

namespace inkwire {

// An image to draw the canvas into this frame: a swapchain image or, in tests,
// an offscreen image.
struct TargetImage {
    VkImage image = VK_NULL_HANDLE;
    VkExtent2D extent{};
    VkSemaphore wait = VK_NULL_HANDLE;    // signalled when the image may be written
    VkSemaphore signal = VK_NULL_HANDLE;  // we signal when rendering is done
    VkImageLayout final_layout = VK_IMAGE_LAYOUT_PRESENT_SRC_KHR;
    uint32_t index = 0;
};

class PresentTarget {
public:
    virtual ~PresentTarget() = default;
    virtual bool acquire(TargetImage &out) = 0;
    // Returns false if the target must be recreated.
    virtual bool present(VkQueue queue, const TargetImage &img) = 0;
};

// Keeps the persistent stream framebuffer ("canvas", RGBA8, GENERAL layout) and
// turns updates into GPU work. Usage per frame:
//   Slot *s = acquire_slot();  s->alloc_rgbx(...) per tile; record_gpu(...)
//   submit(s, target)
// acquire_slot/submit are thread-safe; a Slot belongs to one thread between them.
class Compositor {
public:
    struct Slot {
        Buffer staging;
        VkDeviceSize used = 0;
        std::vector<VkBufferImageCopy> copies;
        VkCommandBuffer cmd = VK_NULL_HANDLE;
        VkFence fence = VK_NULL_HANDLE;
        bool recording = false;
        bool has_gpu_work = false;  // canvas writes recorded directly (PyroWave)
        Compositor *owner = nullptr;
        // Returns a pointer to w*h*4 bytes of RGBX staging for a rect at (x,y).
        // Row pitch is w*4. Returns nullptr if allocation fails.
        uint8_t *alloc_rgbx(uint32_t x, uint32_t y, uint32_t w, uint32_t h);
    };

    bool init(VkContext *ctx, uint32_t width, uint32_t height);
    void destroy();
    // Re-creates the canvas for a new stream size (CONFIGURE). Waits for idle.
    bool resize(uint32_t width, uint32_t height);

    Slot *acquire_slot();
    // Records uploads, then (if target) draws the canvas into a target image and
    // presents. target may be null to only update the canvas. Returns false if
    // the present target is out of date.
    bool submit(Slot *slot, PresentTarget *target, uint64_t *present_ns = nullptr);
    // Presents the canvas again with no new content (refresh/redraw after resize).
    bool redraw(PresentTarget *target) { return submit(acquire_slot(), target); }

    VkImage canvas_image() const { return canvas_.image; }
    VkImageView canvas_view() const { return canvas_.view; }
    uint32_t width() const { return canvas_.width; }
    uint32_t height() const { return canvas_.height; }
    VkContext *ctx() const { return ctx_; }

    // Test helper: copies the canvas to host memory (RGBA8). Waits for idle.
    bool read_canvas(std::vector<uint8_t> &out);

    // COPY (§5.9): moves a w*h rect of the canvas by (dx, dy) with memmove
    // semantics, recorded into slot->cmd before the frame's other updates.
    // Caller has checked both rects are inside the canvas.
    void record_copy(Slot *slot, uint32_t sx, uint32_t sy, uint32_t w, uint32_t h, int32_t dx, int32_t dy);

    // Barrier the user must emit after writing the canvas from a shader inside
    // slot->cmd, so later transfers see the writes.
    static void canvas_write_barrier(VkCommandBuffer cmd);

private:
    bool create_canvas(uint32_t w, uint32_t h);
    bool begin_cmd(Slot &s);
    void record_present_blit(VkCommandBuffer cmd, const TargetImage &t);

    VkContext *ctx_ = nullptr;
    Image canvas_;
    bool canvas_cleared_ = false;
    Image scratch_;  // COPY bounce image (source and destination may overlap)
    bool scratch_ready_ = false;
    VkCommandPool pool_ = VK_NULL_HANDLE;
    static constexpr int kSlots = 3;
    Slot slots_[kSlots];
    int next_slot_ = 0;
    std::mutex slot_mu_, queue_mu_;
};

}  // namespace inkwire
