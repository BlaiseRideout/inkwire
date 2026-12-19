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
    // Changes whenever the target's images are (re)created, so the compositor
    // knows which images still hold earlier frames (damage-only presents).
    uint64_t generation = 0;
};

// A fresh value for TargetImage::generation.
uint64_t next_target_generation();

class PresentTarget {
public:
    virtual ~PresentTarget() = default;
    virtual bool acquire(TargetImage &out) = 0;
    // Returns false if the target must be recreated.
    virtual bool present(VkQueue queue, const TargetImage &img) = 0;
};

// Keeps the persistent stream framebuffer ("canvas", RGBA8, GENERAL layout) and
// turns updates into GPU work. Usage per frame:
//   Slot *s = acquire_slot();  s->alloc_rgb(...) per tile; record GPU writes (add_damage)
//   submit(s, target)
// acquire_slot/submit are thread-safe; a Slot belongs to one thread between them.
class Compositor {
public:
    struct Slot {
        Buffer staging;
        VkDeviceSize used = 0;
        struct Upload {
            VkDeviceSize offset;
            uint32_t x, y, w, h;
            // HALF_TILE (§5.10): staging holds a half-res block (sx, sy, sw,
            // sh in the half-res grid) that is upscaled into x, y, w, h.
            bool half = false;
            uint32_t sx = 0, sy = 0, sw = 0, sh = 0;
        };
        std::vector<Upload> uploads;
        // Canvas areas this frame changes; only these are copied to the screen.
        std::vector<VkRect2D> damage;
        bool full_damage = false;
        VkDescriptorSet set = VK_NULL_HANDLE;  // unpack shader: staging + canvas
        VkBuffer set_buffer = VK_NULL_HANDLE;
        VkImageView set_view = VK_NULL_HANDLE;
        VkCommandBuffer cmd = VK_NULL_HANDLE;
        VkFence fence = VK_NULL_HANDLE;
        bool recording = false;
        bool has_gpu_work = false;  // canvas writes recorded directly (PyroWave)
        uint64_t serial = 0;        // bumped on every acquire_slot (never 0 once acquired)
        Compositor *owner = nullptr;
        // Returns a pointer to w*h*3 bytes of packed RGB888 staging for a rect at
        // (x,y), rows w*3 bytes. The GPU expands it into the canvas at submit.
        // Returns nullptr if allocation fails.
        uint8_t *alloc_rgb(uint32_t x, uint32_t y, uint32_t w, uint32_t h);
        // Like alloc_rgb, for a HALF_TILE: returns sw*sh*3 bytes of staging for
        // the half-res block; the GPU upscales it 2x (§5.10) into the canvas
        // rect x, y, w, h at submit. The caller has validated the geometry.
        uint8_t *alloc_half(uint32_t x, uint32_t y, uint32_t w, uint32_t h, uint32_t sx, uint32_t sy, uint32_t sw,
                            uint32_t sh);
        // Records a canvas area written by GPU work recorded into cmd.
        void add_damage(uint32_t x, uint32_t y, uint32_t w, uint32_t h) {
            damage.push_back({{int32_t(x), int32_t(y)}, {w, h}});
        }
    };

    // Frame slots; a slot is reused only after its previous submission finished.
    static constexpr int kSlots = 3;

    bool init(VkContext *ctx, uint32_t width, uint32_t height);
    void destroy();
    // Re-creates the canvas for a new stream size (CONFIGURE). Waits for idle.
    bool resize(uint32_t width, uint32_t height);

    Slot *acquire_slot();
    // What a present did (all optional outputs), nanoseconds.
    struct PresentInfo {
        uint64_t frame = 0;    // canvas frame shown (submit: the frame it made)
        uint64_t acquire = 0;  // waiting for a target image
        uint64_t call = 0;     // queueing the copy + the present call
        uint64_t at = 0;       // now_ns() when the present call returned
    };
    // Records uploads and queues them, then (if target) presents the canvas as
    // present() does. target may be null to only update the canvas. Returns
    // false if the present target is out of date.
    bool submit(Slot *slot, PresentTarget *target, uint64_t *present_ns = nullptr, PresentInfo *info = nullptr);
    // Copies the canvas, as of the latest submit, into a target image and
    // presents it. May run on another thread than submit (one presenting thread
    // per target); waiting for the image blocks only the caller.
    bool present(PresentTarget *target, PresentInfo *info = nullptr);
    // Number of the latest submitted canvas frame.
    uint64_t canvas_frame();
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

    // Where a frame's time went (debug stats), nanoseconds. Written by
    // acquire_slot/submit on the session thread; read there too.
    struct Timing {
        uint64_t slot_wait = 0;       // acquire_slot waiting for a free slot (GPU busy)
        uint64_t queue_wait = 0;      // submit waiting for the previous frame's GPU work
        uint64_t gpu = 0;             // GPU time of the latest finished frame (0 = unknown)
        uint64_t gpu_pyrowave = 0;    // of which PyroWave decode + conversion (0 = none)
    };
    // Brackets a frame's PyroWave GPU work for timing: call before recording
    // the first decode into the slot (later calls do nothing).
    void mark_pyrowave_begin(Slot *slot);
    const Timing &timing() const { return timing_; }

    // Barrier the user must emit after writing the canvas from a shader inside
    // slot->cmd, so later transfers see the writes.
    static void canvas_write_barrier(VkCommandBuffer cmd);

private:
    bool create_canvas(uint32_t w, uint32_t h);
    bool create_unpack_pipeline();
    void record_uploads(Slot &s);
    bool begin_cmd(Slot &s);
    void flush_abandoned_locked(Slot &s);
    void record_present_blit(VkCommandBuffer cmd, const TargetImage &t);
    void record_present_damage(VkCommandBuffer cmd, const TargetImage &t, const std::vector<VkRect2D> &rects);
    static constexpr size_t kMaxPresentRects = 64;

    VkContext *ctx_ = nullptr;
    Image canvas_;
    bool canvas_cleared_ = false;
    // Unpack (RGB888 -> canvas) compute pipeline.
    VkDescriptorSetLayout unpack_set_layout_ = VK_NULL_HANDLE;
    VkPipelineLayout unpack_layout_ = VK_NULL_HANDLE;
    VkPipeline unpack_pipeline_ = VK_NULL_HANDLE;
    VkPipeline half_pipeline_ = VK_NULL_HANDLE;  // HALF_TILE upscale, same layout
    VkDescriptorPool unpack_pool_ = VK_NULL_HANDLE;
    // Damage history for presenting only what changed since a swapchain image
    // last showed the canvas. Guarded by present_mu_ (lock order: slot_mu_,
    // present_mu_, queue_mu_).
    struct FrameDamage {
        uint64_t frame;
        bool full;
        std::vector<VkRect2D> rects;
    };
    std::mutex present_mu_;
    uint64_t frame_ = 0;
    std::vector<FrameDamage> history_;  // oldest first, at most kHistory
    uint64_t target_generation_ = 0;
    std::vector<uint64_t> image_frame_;  // per target image: frame it last showed (0 = unknown)
    static constexpr size_t kHistory = 8;
    Image scratch_;  // COPY bounce image (source and destination may overlap)
    bool scratch_ready_ = false;
    VkCommandPool pool_ = VK_NULL_HANDLE;
    // Present copies: own pool and command buffers, used under present_mu_.
    struct PresentCmd {
        VkCommandBuffer cmd = VK_NULL_HANDLE;
        VkFence fence = VK_NULL_HANDLE;
    };
    static constexpr int kPresentCmds = 3;
    VkCommandPool present_pool_ = VK_NULL_HANDLE;
    PresentCmd present_cmds_[kPresentCmds];
    int next_present_ = 0;
    Slot slots_[kSlots];
    int next_slot_ = 0;
    int last_submitted_ = -1;  // slot submitted last (submit runs on one thread at a time)
    uint64_t serial_ = 0;
    std::mutex slot_mu_, queue_mu_;
    // GPU timestamps: two per slot (start, end), when the queue supports them.
    VkQueryPool timestamps_ = VK_NULL_HANDLE;
    bool slot_timed_[kSlots] = {};
    bool slot_pw_[kSlots] = {};      // PyroWave begin written in this recording
    bool slot_pw_timed_[kSlots] = {};  // PyroWave begin/end both written (submitted)
    static constexpr uint32_t kQueriesPerSlot = 4;  // frame start, end, PyroWave start, end
    Timing timing_;
};

}  // namespace inkwire
