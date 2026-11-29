#include "inkwire/compositor.h"

#include <cstring>

#include "inkwire/log.h"

namespace inkwire {

static constexpr VkFormat kCanvasFormat = VK_FORMAT_R8G8B8A8_UNORM;

bool Compositor::init(VkContext *ctx, uint32_t width, uint32_t height) {
    ctx_ = ctx;
    VkCommandPoolCreateInfo pci{VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};
    pci.flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
    pci.queueFamilyIndex = ctx->queue_family;
    if (vkCreateCommandPool(ctx->device, &pci, nullptr, &pool_) != VK_SUCCESS) return false;
    for (auto &s : slots_) {
        s.owner = this;
        VkCommandBufferAllocateInfo ai{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};
        ai.commandPool = pool_;
        ai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
        ai.commandBufferCount = 1;
        if (vkAllocateCommandBuffers(ctx->device, &ai, &s.cmd) != VK_SUCCESS) return false;
        VkFenceCreateInfo fci{VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
        fci.flags = VK_FENCE_CREATE_SIGNALED_BIT;
        if (vkCreateFence(ctx->device, &fci, nullptr, &s.fence) != VK_SUCCESS) return false;
    }
    return create_canvas(width, height);
}

bool Compositor::create_canvas(uint32_t w, uint32_t h) {
    canvas_cleared_ = false;
    if (!canvas_.create(*ctx_, w, h, kCanvasFormat,
                        VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT |
                            VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT))
        return false;
    // Staging starts at one full frame; grows on demand.
    for (auto &s : slots_) {
        s.staging.destroy(*ctx_);
        if (!s.staging.create(*ctx_, VkDeviceSize(w) * h * 4, VK_BUFFER_USAGE_TRANSFER_SRC_BIT, true))
            return false;
    }
    MV_LOGI("canvas %ux%u", w, h);
    return true;
}

bool Compositor::resize(uint32_t width, uint32_t height) {
    std::lock_guard<std::mutex> l1(slot_mu_);
    std::lock_guard<std::mutex> l2(queue_mu_);
    vkDeviceWaitIdle(ctx_->device);
    for (auto &s : slots_) {
        if (s.recording) {
            vkEndCommandBuffer(s.cmd);
            s.recording = false;
        }
        s.copies.clear();
        s.used = 0;
        s.has_gpu_work = false;
    }
    canvas_.destroy(*ctx_);
    return create_canvas(width, height);
}

void Compositor::destroy() {
    if (!ctx_) return;
    vkDeviceWaitIdle(ctx_->device);
    for (auto &s : slots_) {
        s.staging.destroy(*ctx_);
        if (s.fence) vkDestroyFence(ctx_->device, s.fence, nullptr);
        s.fence = VK_NULL_HANDLE;
    }
    if (pool_) vkDestroyCommandPool(ctx_->device, pool_, nullptr);
    pool_ = VK_NULL_HANDLE;
    canvas_.destroy(*ctx_);
    scratch_.destroy(*ctx_);
    ctx_ = nullptr;
}

bool Compositor::begin_cmd(Slot &s) {
    vkResetCommandBuffer(s.cmd, 0);
    VkCommandBufferBeginInfo bi{VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    if (vkBeginCommandBuffer(s.cmd, &bi) != VK_SUCCESS) return false;
    s.recording = true;
    // Make previous frames' canvas reads/writes (blit, copies, shader writes)
    // complete before this frame writes to the canvas.
    // This also orders PyroWave's reuse of its internal buffers (payload,
    // coefficient planes) after the previous frame's reads, whichever stage
    // (compute or fragment path) they happened in. One full barrier per frame
    // is cheap.
    VkMemoryBarrier mb{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
    mb.srcAccessMask = VK_ACCESS_MEMORY_WRITE_BIT;
    mb.dstAccessMask = VK_ACCESS_MEMORY_READ_BIT | VK_ACCESS_MEMORY_WRITE_BIT;
    vkCmdPipelineBarrier(s.cmd, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0, 1, &mb,
                         0, nullptr, 0, nullptr);
    if (!canvas_cleared_) {
        VkImageMemoryBarrier ib{VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER};
        ib.srcAccessMask = 0;
        ib.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        ib.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        ib.newLayout = VK_IMAGE_LAYOUT_GENERAL;
        ib.srcQueueFamilyIndex = ib.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        ib.image = canvas_.image;
        ib.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        vkCmdPipelineBarrier(s.cmd, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0,
                             nullptr, 0, nullptr, 1, &ib);
        VkClearColorValue black{};
        black.float32[3] = 1.0f;
        VkImageSubresourceRange r{VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        vkCmdClearColorImage(s.cmd, canvas_.image, VK_IMAGE_LAYOUT_GENERAL, &black, 1, &r);
        mb.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        vkCmdPipelineBarrier(s.cmd, VK_PIPELINE_STAGE_TRANSFER_BIT,
                             VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, 1, &mb, 0,
                             nullptr, 0, nullptr);
        canvas_cleared_ = true;
    }
    return true;
}

Compositor::Slot *Compositor::acquire_slot() {
    std::lock_guard<std::mutex> lock(slot_mu_);
    // Pick the next slot whose previous submission finished. With 3 slots and
    // the host's 2-frames-in-flight limit this rarely waits.
    Slot &s = slots_[next_slot_];
    next_slot_ = (next_slot_ + 1) % kSlots;
    vkWaitForFences(ctx_->device, 1, &s.fence, VK_TRUE, UINT64_MAX);
    s.used = 0;
    s.copies.clear();
    s.has_gpu_work = false;
    if (!begin_cmd(s)) return nullptr;
    return &s;
}

uint8_t *Compositor::Slot::alloc_rgbx(uint32_t x, uint32_t y, uint32_t w, uint32_t h) {
    VkDeviceSize bytes = VkDeviceSize(w) * h * 4;
    VkDeviceSize off = (used + 15) & ~VkDeviceSize(15);  // texel-size aligned
    if (off + bytes > staging.size) {
        // Grow: the slot's fence was waited in acquire_slot, so the old buffer
        // is idle. Keep already-written bytes.
        Buffer bigger;
        VkDeviceSize nsize = (off + bytes) * 3 / 2;
        if (!bigger.create(*owner->ctx_, nsize, VK_BUFFER_USAGE_TRANSFER_SRC_BIT, true)) return nullptr;
        std::memcpy(bigger.mapped, staging.mapped, size_t(used));
        staging.destroy(*owner->ctx_);
        staging = bigger;
    }
    VkBufferImageCopy c{};
    c.bufferOffset = off;
    c.bufferRowLength = w;
    c.bufferImageHeight = h;
    c.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
    c.imageOffset = {int32_t(x), int32_t(y), 0};
    c.imageExtent = {w, h, 1};
    copies.push_back(c);
    used = off + bytes;
    return static_cast<uint8_t *>(staging.mapped) + off;
}

void Compositor::record_copy(Slot *s, uint32_t sx, uint32_t sy, uint32_t w, uint32_t h, int32_t dx, int32_t dy) {
    if (!s || !w || !h) return;
    VkCommandBuffer cmd = s->cmd;
    if (scratch_.width != canvas_.width || scratch_.height != canvas_.height) {
        scratch_.destroy(*ctx_);
        if (!scratch_.create(*ctx_, canvas_.width, canvas_.height, kCanvasFormat,
                             VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT, false)) {
            MV_LOGE("COPY: scratch image allocation failed");
            return;
        }
        scratch_ready_ = false;
    }
    if (!scratch_ready_) {
        VkImageMemoryBarrier ib{VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER};
        ib.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        ib.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        ib.newLayout = VK_IMAGE_LAYOUT_GENERAL;
        ib.srcQueueFamilyIndex = ib.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
        ib.image = scratch_.image;
        ib.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, nullptr,
                             0, nullptr, 1, &ib);
        scratch_ready_ = true;
    }
    // Canvas rect -> scratch (0,0), then scratch -> canvas at the destination.
    // vkCmdCopyImage forbids overlapping regions in one image, hence the bounce.
    VkImageCopy c{};
    c.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
    c.dstSubresource = c.srcSubresource;
    c.srcOffset = {int32_t(sx), int32_t(sy), 0};
    c.dstOffset = {0, 0, 0};
    c.extent = {w, h, 1};
    vkCmdCopyImage(cmd, canvas_.image, VK_IMAGE_LAYOUT_GENERAL, scratch_.image, VK_IMAGE_LAYOUT_GENERAL, 1, &c);
    VkMemoryBarrier mb{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
    mb.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT | VK_ACCESS_TRANSFER_READ_BIT;
    mb.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT | VK_ACCESS_TRANSFER_WRITE_BIT;
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 1, &mb, 0, nullptr,
                         0, nullptr);
    c.srcOffset = {0, 0, 0};
    c.dstOffset = {int32_t(sx) + dx, int32_t(sy) + dy, 0};
    vkCmdCopyImage(cmd, scratch_.image, VK_IMAGE_LAYOUT_GENERAL, canvas_.image, VK_IMAGE_LAYOUT_GENERAL, 1, &c);
    // Later updates in this frame (PyroWave compute writes, tile uploads) land on top.
    mb.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
    mb.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT | VK_ACCESS_TRANSFER_WRITE_BIT | VK_ACCESS_SHADER_READ_BIT |
                       VK_ACCESS_SHADER_WRITE_BIT;
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT,
                         VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, 1, &mb, 0, nullptr,
                         0, nullptr);
}

void Compositor::canvas_write_barrier(VkCommandBuffer cmd) {
    VkMemoryBarrier mb{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
    mb.srcAccessMask = VK_ACCESS_SHADER_WRITE_BIT | VK_ACCESS_TRANSFER_WRITE_BIT;
    mb.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT | VK_ACCESS_TRANSFER_WRITE_BIT;
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_TRANSFER_BIT,
                         VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 1, &mb, 0, nullptr, 0, nullptr);
}

void Compositor::record_present_blit(VkCommandBuffer cmd, const TargetImage &t) {
    VkImageSubresourceRange range{VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    VkImageMemoryBarrier ib{VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER};
    ib.srcAccessMask = 0;
    ib.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
    ib.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;  // contents are fully replaced
    ib.newLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
    ib.srcQueueFamilyIndex = ib.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
    ib.image = t.image;
    ib.subresourceRange = range;
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, nullptr, 0,
                         nullptr, 1, &ib);

    const uint32_t cw = canvas_.width, ch = canvas_.height;
    VkImageBlit blit{};
    blit.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
    blit.srcOffsets[1] = {int32_t(cw), int32_t(ch), 1};
    blit.dstSubresource = blit.srcSubresource;
    VkFilter filter = VK_FILTER_NEAREST;
    if (t.extent.width == cw && t.extent.height == ch) {
        // 1:1 is the normal case: a pure copy, bit-exact colour.
        blit.dstOffsets[1] = {int32_t(cw), int32_t(ch), 1};
    } else {
        // Letterbox: fit keeping aspect ratio, black bars.
        VkClearColorValue black{};
        black.float32[3] = 1.0f;
        vkCmdClearColorImage(cmd, t.image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, &black, 1, &range);
        VkMemoryBarrier mb{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
        mb.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        mb.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 1, &mb, 0,
                             nullptr, 0, nullptr);
        double sx = double(t.extent.width) / cw, sy = double(t.extent.height) / ch;
        double s = sx < sy ? sx : sy;
        int32_t dw = int32_t(cw * s + 0.5), dh = int32_t(ch * s + 0.5);
        int32_t ox = (int32_t(t.extent.width) - dw) / 2, oy = (int32_t(t.extent.height) - dh) / 2;
        blit.dstOffsets[0] = {ox, oy, 0};
        blit.dstOffsets[1] = {ox + dw, oy + dh, 1};
        filter = VK_FILTER_LINEAR;
    }
    vkCmdBlitImage(cmd, canvas_.image, VK_IMAGE_LAYOUT_GENERAL, t.image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1,
                   &blit, filter);

    ib.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
    ib.dstAccessMask = t.final_layout == VK_IMAGE_LAYOUT_PRESENT_SRC_KHR ? 0 : VK_ACCESS_TRANSFER_READ_BIT;
    ib.oldLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
    ib.newLayout = t.final_layout;
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT,
                         t.final_layout == VK_IMAGE_LAYOUT_PRESENT_SRC_KHR ? VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT
                                                                           : VK_PIPELINE_STAGE_TRANSFER_BIT,
                         0, 0, nullptr, 0, nullptr, 1, &ib);
}

bool Compositor::submit(Slot *s, PresentTarget *target, uint64_t *present_ns) {
    if (!s) return false;
    VkCommandBuffer cmd = s->cmd;
    if (s->has_gpu_work) canvas_write_barrier(cmd);
    if (!s->copies.empty())
        vkCmdCopyBufferToImage(cmd, s->staging.buffer, canvas_.image, VK_IMAGE_LAYOUT_GENERAL,
                               uint32_t(s->copies.size()), s->copies.data());
    if (!s->copies.empty()) {
        VkMemoryBarrier mb{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
        mb.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        mb.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT;
        vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 1, &mb, 0,
                             nullptr, 0, nullptr);
    }

    TargetImage t;
    bool have_target = target && target->acquire(t);
    if (have_target) record_present_blit(cmd, t);
    vkEndCommandBuffer(cmd);
    s->recording = false;

    VkPipelineStageFlags wait_stage = VK_PIPELINE_STAGE_TRANSFER_BIT;
    VkSubmitInfo si{VK_STRUCTURE_TYPE_SUBMIT_INFO};
    si.commandBufferCount = 1;
    si.pCommandBuffers = &cmd;
    if (have_target && t.wait) {
        si.waitSemaphoreCount = 1;
        si.pWaitSemaphores = &t.wait;
        si.pWaitDstStageMask = &wait_stage;
    }
    if (have_target && t.signal) {
        si.signalSemaphoreCount = 1;
        si.pSignalSemaphores = &t.signal;
    }
    std::lock_guard<std::mutex> lock(queue_mu_);
    vkResetFences(ctx_->device, 1, &s->fence);
    if (vkQueueSubmit(ctx_->queue, 1, &si, s->fence) != VK_SUCCESS) {
        MV_LOGE("vkQueueSubmit failed");
        return false;
    }
    bool ok = true;
    if (have_target) ok = target->present(ctx_->queue, t);
    if (present_ns) *present_ns = now_ns();
    return ok;
}

bool Compositor::read_canvas(std::vector<uint8_t> &out) {
    Buffer rb;
    VkDeviceSize sz = VkDeviceSize(canvas_.width) * canvas_.height * 4;
    if (!rb.create(*ctx_, sz, VK_BUFFER_USAGE_TRANSFER_DST_BIT, true)) return false;
    Slot *s = acquire_slot();
    VkMemoryBarrier mb{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
    VkBufferImageCopy c{};
    c.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
    c.imageExtent = {canvas_.width, canvas_.height, 1};
    vkCmdCopyImageToBuffer(s->cmd, canvas_.image, VK_IMAGE_LAYOUT_GENERAL, rb.buffer, 1, &c);
    mb.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
    mb.dstAccessMask = VK_ACCESS_HOST_READ_BIT;
    vkCmdPipelineBarrier(s->cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_HOST_BIT, 0, 1, &mb, 0, nullptr,
                         0, nullptr);
    submit(s, nullptr);
    vkWaitForFences(ctx_->device, 1, &s->fence, VK_TRUE, UINT64_MAX);
    out.resize(size_t(sz));
    std::memcpy(out.data(), rb.mapped, size_t(sz));
    rb.destroy(*ctx_);
    return true;
}

}  // namespace inkwire
