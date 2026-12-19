#include "inkwire/compositor.h"

#include <algorithm>
#include <atomic>
#include <cstring>

#include "inkwire/log.h"
#include "../shaders/unpack_rgb.spv.h"
#include "../shaders/upscale_half.spv.h"

namespace inkwire {

uint64_t next_target_generation() {
    static std::atomic<uint64_t> g{0};
    return ++g;
}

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
    // Presents record into their own pool: they may run on another thread
    // while a slot is being recorded (a pool is single-threaded).
    if (vkCreateCommandPool(ctx->device, &pci, nullptr, &present_pool_) != VK_SUCCESS) return false;
    for (auto &pc : present_cmds_) {
        VkCommandBufferAllocateInfo ai{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};
        ai.commandPool = present_pool_;
        ai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
        ai.commandBufferCount = 1;
        if (vkAllocateCommandBuffers(ctx->device, &ai, &pc.cmd) != VK_SUCCESS) return false;
        VkFenceCreateInfo fci{VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
        fci.flags = VK_FENCE_CREATE_SIGNALED_BIT;
        if (vkCreateFence(ctx->device, &fci, nullptr, &pc.fence) != VK_SUCCESS) return false;
    }
    if (ctx->props.limits.timestampComputeAndGraphics && ctx->props.limits.timestampPeriod > 0) {
        VkQueryPoolCreateInfo qi{VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO};
        qi.queryType = VK_QUERY_TYPE_TIMESTAMP;
        qi.queryCount = kSlots * kQueriesPerSlot;
        if (vkCreateQueryPool(ctx->device, &qi, nullptr, &timestamps_) != VK_SUCCESS) timestamps_ = VK_NULL_HANDLE;
    }
    if (!create_unpack_pipeline()) {
        MV_LOGE("unpack pipeline creation failed");
        return false;
    }
    std::lock_guard<std::mutex> pl(present_mu_);
    return create_canvas(width, height);
}

// Caller holds present_mu_.
bool Compositor::create_canvas(uint32_t w, uint32_t h) {
    canvas_cleared_ = false;
    if (!canvas_.create(*ctx_, w, h, kCanvasFormat,
                        VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT |
                            VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT))
        return false;
    // Staging starts at one full frame of packed RGB; grows on demand.
    for (auto &s : slots_) {
        s.staging.destroy(*ctx_);
        if (!s.staging.create(*ctx_, VkDeviceSize(w) * h * 3 + 16, VK_BUFFER_USAGE_STORAGE_BUFFER_BIT, true))
            return false;
    }
    // Every target image must be fully redrawn from the new canvas.
    history_.clear();
    image_frame_.clear();
    MV_LOGI("canvas %ux%u", w, h);
    return true;
}

bool Compositor::resize(uint32_t width, uint32_t height) {
    // Same order as present(): present_mu_ before queue_mu_.
    std::lock_guard<std::mutex> l1(slot_mu_);
    std::lock_guard<std::mutex> l2(present_mu_);
    std::lock_guard<std::mutex> l3(queue_mu_);
    vkDeviceWaitIdle(ctx_->device);
    for (auto &s : slots_) {
        flush_abandoned_locked(s);
        s.uploads.clear();
        s.damage.clear();
        s.used = 0;
        s.has_gpu_work = false;
    }
    canvas_.destroy(*ctx_);
    return create_canvas(width, height);
}

void Compositor::destroy() {
    if (!ctx_) return;
    {
        std::lock_guard<std::mutex> lock(queue_mu_);
        for (auto &s : slots_) flush_abandoned_locked(s);
    }
    vkDeviceWaitIdle(ctx_->device);
    for (auto &s : slots_) {
        s.staging.destroy(*ctx_);
        if (s.fence) vkDestroyFence(ctx_->device, s.fence, nullptr);
        s.fence = VK_NULL_HANDLE;
    }
    if (pool_) vkDestroyCommandPool(ctx_->device, pool_, nullptr);
    pool_ = VK_NULL_HANDLE;
    for (auto &pc : present_cmds_) {
        if (pc.fence) vkDestroyFence(ctx_->device, pc.fence, nullptr);
        pc.fence = VK_NULL_HANDLE;
    }
    if (present_pool_) vkDestroyCommandPool(ctx_->device, present_pool_, nullptr);
    present_pool_ = VK_NULL_HANDLE;
    if (timestamps_) vkDestroyQueryPool(ctx_->device, timestamps_, nullptr);
    timestamps_ = VK_NULL_HANDLE;
    if (unpack_pool_) vkDestroyDescriptorPool(ctx_->device, unpack_pool_, nullptr);
    if (unpack_pipeline_) vkDestroyPipeline(ctx_->device, unpack_pipeline_, nullptr);
    if (half_pipeline_) vkDestroyPipeline(ctx_->device, half_pipeline_, nullptr);
    half_pipeline_ = VK_NULL_HANDLE;
    if (unpack_layout_) vkDestroyPipelineLayout(ctx_->device, unpack_layout_, nullptr);
    if (unpack_set_layout_) vkDestroyDescriptorSetLayout(ctx_->device, unpack_set_layout_, nullptr);
    unpack_pool_ = VK_NULL_HANDLE;
    unpack_pipeline_ = VK_NULL_HANDLE;
    unpack_layout_ = VK_NULL_HANDLE;
    unpack_set_layout_ = VK_NULL_HANDLE;
    canvas_.destroy(*ctx_);
    scratch_.destroy(*ctx_);
    ctx_ = nullptr;
}

// A slot recorded but never submitted: a frame cut short (the link dropped
// mid-frame, then the session went on over Wi-Fi) or a resize. Its commands
// still run, because PyroWave (Granite) wrote timestamp queries into it and
// later waits for their results when it recycles that frame context: a
// discarded command buffer left it waiting on a destroyed driver object
// (SIGABRT in vkGetQueryPoolResults on Mali). Caller holds queue_mu_.
void Compositor::flush_abandoned_locked(Slot &s) {
    if (!s.recording) return;
    vkEndCommandBuffer(s.cmd);
    s.recording = false;
    VkSubmitInfo si{VK_STRUCTURE_TYPE_SUBMIT_INFO};
    si.commandBufferCount = 1;
    si.pCommandBuffers = &s.cmd;
    vkResetFences(ctx_->device, 1, &s.fence);
    if (vkQueueSubmit(ctx_->queue, 1, &si, s.fence) != VK_SUCCESS) {
        MV_LOGE("vkQueueSubmit (abandoned frame) failed");
        vkQueueSubmit(ctx_->queue, 0, nullptr, s.fence);  // keep the fence signalable
    }
    vkWaitForFences(ctx_->device, 1, &s.fence, VK_TRUE, UINT64_MAX);
    MV_LOGW("submitted an unfinished frame's GPU work");
}

bool Compositor::begin_cmd(Slot &s) {
    vkResetCommandBuffer(s.cmd, 0);
    VkCommandBufferBeginInfo bi{VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    if (vkBeginCommandBuffer(s.cmd, &bi) != VK_SUCCESS) return false;
    s.recording = true;
    if (timestamps_) {
        const uint32_t q = uint32_t(&s - slots_) * kQueriesPerSlot;
        vkCmdResetQueryPool(s.cmd, timestamps_, q, kQueriesPerSlot);
        vkCmdWriteTimestamp(s.cmd, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, timestamps_, q);
        slot_pw_[&s - slots_] = false;
    }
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
        s.full_damage = true;
    }
    return true;
}

bool Compositor::create_unpack_pipeline() {
    VkDevice d = ctx_->device;
    VkDescriptorSetLayoutBinding b[2]{};
    b[0].binding = 0;
    b[0].descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER;
    b[0].descriptorCount = 1;
    b[0].stageFlags = VK_SHADER_STAGE_COMPUTE_BIT;
    b[1].binding = 1;
    b[1].descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE;
    b[1].descriptorCount = 1;
    b[1].stageFlags = VK_SHADER_STAGE_COMPUTE_BIT;
    VkDescriptorSetLayoutCreateInfo lci{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO};
    lci.bindingCount = 2;
    lci.pBindings = b;
    if (vkCreateDescriptorSetLayout(d, &lci, nullptr, &unpack_set_layout_) != VK_SUCCESS) return false;
    VkPushConstantRange pr{VK_SHADER_STAGE_COMPUTE_BIT, 0, 36};  // unpack: 20, upscale: 36
    VkPipelineLayoutCreateInfo pli{VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO};
    pli.setLayoutCount = 1;
    pli.pSetLayouts = &unpack_set_layout_;
    pli.pushConstantRangeCount = 1;
    pli.pPushConstantRanges = &pr;
    if (vkCreatePipelineLayout(d, &pli, nullptr, &unpack_layout_) != VK_SUCCESS) return false;
    auto make = [&](const uint32_t *code, size_t size, VkPipeline *out) {
        VkShaderModuleCreateInfo smi{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
        smi.codeSize = size;
        smi.pCode = code;
        VkShaderModule mod;
        if (vkCreateShaderModule(d, &smi, nullptr, &mod) != VK_SUCCESS) return false;
        VkComputePipelineCreateInfo cpi{VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO};
        cpi.stage = {VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO};
        cpi.stage.stage = VK_SHADER_STAGE_COMPUTE_BIT;
        cpi.stage.module = mod;
        cpi.stage.pName = "main";
        cpi.layout = unpack_layout_;
        VkResult r = vkCreateComputePipelines(d, VK_NULL_HANDLE, 1, &cpi, nullptr, out);
        vkDestroyShaderModule(d, mod, nullptr);
        return r == VK_SUCCESS;
    };
    if (!make(unpack_rgb_spv, sizeof(unpack_rgb_spv), &unpack_pipeline_)) return false;
    if (!make(upscale_half_spv, sizeof(upscale_half_spv), &half_pipeline_)) return false;
    VkDescriptorPoolSize sizes[2] = {{VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, kSlots},
                                     {VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, kSlots}};
    VkDescriptorPoolCreateInfo dpi{VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO};
    dpi.maxSets = kSlots;
    dpi.poolSizeCount = 2;
    dpi.pPoolSizes = sizes;
    if (vkCreateDescriptorPool(d, &dpi, nullptr, &unpack_pool_) != VK_SUCCESS) return false;
    for (auto &sl : slots_) {
        VkDescriptorSetAllocateInfo ai{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO};
        ai.descriptorPool = unpack_pool_;
        ai.descriptorSetCount = 1;
        ai.pSetLayouts = &unpack_set_layout_;
        if (vkAllocateDescriptorSets(d, &ai, &sl.set) != VK_SUCCESS) return false;
    }
    return true;
}

// Expands this frame's packed RGB tiles into the canvas, one small dispatch per
// tile (a few hundred dispatches cost microseconds; one grid over mixed tile
// sizes would waste most of its workgroups).
void Compositor::record_uploads(Slot &s) {
    if (s.uploads.empty()) return;
    if (s.set_buffer != s.staging.buffer || s.set_view != canvas_.view) {
        // Safe: this slot's previous submission finished (fence waited in acquire_slot).
        VkDescriptorBufferInfo bi{s.staging.buffer, 0, VK_WHOLE_SIZE};
        VkDescriptorImageInfo ii{VK_NULL_HANDLE, canvas_.view, VK_IMAGE_LAYOUT_GENERAL};
        VkWriteDescriptorSet w[2] = {{VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET}, {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET}};
        w[0].dstSet = s.set;
        w[0].dstBinding = 0;
        w[0].descriptorCount = 1;
        w[0].descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER;
        w[0].pBufferInfo = &bi;
        w[1].dstSet = s.set;
        w[1].dstBinding = 1;
        w[1].descriptorCount = 1;
        w[1].descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE;
        w[1].pImageInfo = &ii;
        vkUpdateDescriptorSets(ctx_->device, 2, w, 0, nullptr);
        s.set_buffer = s.staging.buffer;
        s.set_view = canvas_.view;
    }
    VkCommandBuffer cmd = s.cmd;
    vkCmdBindDescriptorSets(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, unpack_layout_, 0, 1, &s.set, 0, nullptr);
    VkPipeline bound = VK_NULL_HANDLE;
    for (const Slot::Upload &u : s.uploads) {
        VkPipeline want = u.half ? half_pipeline_ : unpack_pipeline_;
        if (want != bound) {
            vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, want);
            bound = want;
        }
        if (u.half) {
            // One invocation per half pixel under the rect, 8x8 per group.
            uint32_t pc[9] = {uint32_t(u.offset), u.x, u.y, u.w, u.h, u.sx, u.sy, u.sw, u.sh};
            vkCmdPushConstants(cmd, unpack_layout_, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(pc), pc);
            uint32_t nx = ((u.x + u.w - 1) >> 1) - (u.x >> 1) + 1;
            uint32_t ny = ((u.y + u.h - 1) >> 1) - (u.y >> 1) + 1;
            vkCmdDispatch(cmd, (nx + 7) / 8, (ny + 7) / 8, 1);
        } else {
            uint32_t pc[5] = {uint32_t(u.offset), u.x, u.y, u.w, u.h};
            vkCmdPushConstants(cmd, unpack_layout_, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(pc), pc);
            vkCmdDispatch(cmd, (u.w + 7) / 8, (u.h + 7) / 8, 1);
        }
    }
}

Compositor::Slot *Compositor::acquire_slot() {
    std::lock_guard<std::mutex> lock(slot_mu_);
    // Pick the next slot whose previous submission finished. With 3 slots and
    // the host's 2-frames-in-flight limit this rarely waits.
    const int idx = next_slot_;
    Slot &s = slots_[idx];
    next_slot_ = (next_slot_ + 1) % kSlots;
    const uint64_t w0 = now_ns();
    vkWaitForFences(ctx_->device, 1, &s.fence, VK_TRUE, UINT64_MAX);
    timing_.slot_wait = now_ns() - w0;
    if (timestamps_ && slot_timed_[idx]) {
        const double period = ctx_->props.limits.timestampPeriod;
        uint64_t ts[2] = {};
        const uint32_t q = uint32_t(idx) * kQueriesPerSlot;
        if (vkGetQueryPoolResults(ctx_->device, timestamps_, q, 2, sizeof(ts), ts, sizeof(uint64_t),
                                  VK_QUERY_RESULT_64_BIT) == VK_SUCCESS &&
            ts[1] >= ts[0])
            timing_.gpu = uint64_t(double(ts[1] - ts[0]) * period);
        timing_.gpu_pyrowave = 0;
        if (slot_pw_timed_[idx] &&
            vkGetQueryPoolResults(ctx_->device, timestamps_, q + 2, 2, sizeof(ts), ts, sizeof(uint64_t),
                                  VK_QUERY_RESULT_64_BIT) == VK_SUCCESS &&
            ts[1] >= ts[0])
            timing_.gpu_pyrowave = uint64_t(double(ts[1] - ts[0]) * period);
        slot_timed_[idx] = false;
        slot_pw_timed_[idx] = false;
    }
    {
        std::lock_guard<std::mutex> lock(queue_mu_);
        flush_abandoned_locked(s);
    }
    s.serial = ++serial_;
    s.used = 0;
    s.uploads.clear();
    s.damage.clear();
    s.full_damage = false;
    s.has_gpu_work = false;
    if (!begin_cmd(s)) return nullptr;
    return &s;
}

uint8_t *Compositor::Slot::alloc_rgb(uint32_t x, uint32_t y, uint32_t w, uint32_t h) {
    VkDeviceSize bytes = VkDeviceSize(w) * h * 3;
    VkDeviceSize off = (used + 15) & ~VkDeviceSize(15);  // the shader reads 32-bit words
    // +4: the shader may read one word past a tile's last pixel.
    if (off + bytes + 4 > staging.size) {
        // Grow: the slot's fence was waited in acquire_slot, so the old buffer
        // is idle. Keep already-written bytes.
        Buffer bigger;
        VkDeviceSize nsize = (off + bytes + 4) * 3 / 2;
        if (!bigger.create(*owner->ctx_, nsize, VK_BUFFER_USAGE_STORAGE_BUFFER_BIT, true)) return nullptr;
        std::memcpy(bigger.mapped, staging.mapped, size_t(used));
        staging.destroy(*owner->ctx_);
        staging = bigger;
    }
    uploads.push_back({off, x, y, w, h});
    add_damage(x, y, w, h);
    used = off + bytes;
    return static_cast<uint8_t *>(staging.mapped) + off;
}

uint8_t *Compositor::Slot::alloc_half(uint32_t x, uint32_t y, uint32_t w, uint32_t h, uint32_t sx, uint32_t sy,
                                      uint32_t sw, uint32_t sh) {
    // Same staging layout as an sw x sh RGB tile; then retarget the upload.
    uint8_t *p = alloc_rgb(x, y, sw, sh);
    if (!p) return nullptr;
    Upload &u = uploads.back();
    u.w = w;
    u.h = h;
    u.half = true;
    u.sx = sx, u.sy = sy, u.sw = sw, u.sh = sh;
    damage.back() = {{int32_t(x), int32_t(y)}, {w, h}};
    return p;
}

void Compositor::record_copy(Slot *s, uint32_t sx, uint32_t sy, uint32_t w, uint32_t h, int32_t dx, int32_t dy) {
    if (!s || !w || !h) return;
    VkCommandBuffer cmd = s->cmd;
    s->has_gpu_work = true;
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
    s->add_damage(uint32_t(int32_t(sx) + dx), uint32_t(int32_t(sy) + dy), w, h);
    vkCmdCopyImage(cmd, scratch_.image, VK_IMAGE_LAYOUT_GENERAL, canvas_.image, VK_IMAGE_LAYOUT_GENERAL, 1, &c);
    // Later updates in this frame (PyroWave compute writes, tile uploads) land on top.
    mb.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
    mb.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT | VK_ACCESS_TRANSFER_WRITE_BIT | VK_ACCESS_SHADER_READ_BIT |
                       VK_ACCESS_SHADER_WRITE_BIT;
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT,
                         VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, 1, &mb, 0, nullptr,
                         0, nullptr);
}

void Compositor::mark_pyrowave_begin(Slot *s) {
    if (!timestamps_ || !s) return;
    const int idx = int(s - slots_);
    if (slot_pw_[idx]) return;
    // TOP_OF_PIPE would start the clock before earlier work in this command
    // buffer finished; BOTTOM_OF_PIPE marks when everything before it is done.
    vkCmdWriteTimestamp(s->cmd, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, timestamps_,
                        uint32_t(idx) * kQueriesPerSlot + 2);
    slot_pw_[idx] = true;
}

void Compositor::canvas_write_barrier(VkCommandBuffer cmd) {
    VkMemoryBarrier mb{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
    mb.srcAccessMask = VK_ACCESS_SHADER_WRITE_BIT | VK_ACCESS_TRANSFER_WRITE_BIT;
    mb.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT | VK_ACCESS_TRANSFER_WRITE_BIT | VK_ACCESS_SHADER_WRITE_BIT;
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_TRANSFER_BIT,
                         VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, 1, &mb, 0, nullptr,
                         0, nullptr);
}

void Compositor::record_present_damage(VkCommandBuffer cmd, const TargetImage &t,
                                       const std::vector<VkRect2D> &rects) {
    if (rects.empty()) return;  // the image already shows the current canvas
    VkImageSubresourceRange range{VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    VkImageMemoryBarrier ib{VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER};
    ib.srcAccessMask = 0;
    ib.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
    ib.oldLayout = t.final_layout;  // keep the earlier frame it holds
    ib.newLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
    ib.srcQueueFamilyIndex = ib.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
    ib.image = t.image;
    ib.subresourceRange = range;
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, nullptr, 0,
                         nullptr, 1, &ib);
    std::vector<VkImageBlit> blits;
    blits.reserve(rects.size());
    for (const VkRect2D &r : rects) {
        VkImageBlit b{};
        b.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
        b.dstSubresource = b.srcSubresource;
        b.srcOffsets[0] = {r.offset.x, r.offset.y, 0};
        b.srcOffsets[1] = {r.offset.x + int32_t(r.extent.width), r.offset.y + int32_t(r.extent.height), 1};
        b.dstOffsets[0] = b.srcOffsets[0];
        b.dstOffsets[1] = b.srcOffsets[1];
        blits.push_back(b);
    }
    // 1:1 nearest blit: a copy that also handles RGBA canvas -> BGRA swapchain.
    vkCmdBlitImage(cmd, canvas_.image, VK_IMAGE_LAYOUT_GENERAL, t.image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                   uint32_t(blits.size()), blits.data(), VK_FILTER_NEAREST);
    ib.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
    ib.dstAccessMask = t.final_layout == VK_IMAGE_LAYOUT_PRESENT_SRC_KHR ? 0 : VK_ACCESS_TRANSFER_READ_BIT;
    ib.oldLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
    ib.newLayout = t.final_layout;
    vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT,
                         t.final_layout == VK_IMAGE_LAYOUT_PRESENT_SRC_KHR ? VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT
                                                                           : VK_PIPELINE_STAGE_TRANSFER_BIT,
                         0, 0, nullptr, 0, nullptr, 1, &ib);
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

bool Compositor::submit(Slot *s, PresentTarget *target, uint64_t *present_ns, PresentInfo *info) {
    if (!s) return false;
    VkCommandBuffer cmd = s->cmd;
    const int idx = int(s - slots_);
    if (timestamps_ && slot_pw_[idx]) {
        // After all of this frame's PyroWave work (tile uploads come next).
        vkCmdWriteTimestamp(cmd, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, timestamps_,
                            uint32_t(idx) * kQueriesPerSlot + 3);
        slot_pw_[idx] = false;
        slot_pw_timed_[idx] = true;
    }
    if (s->has_gpu_work && !s->uploads.empty()) canvas_write_barrier(cmd);  // PyroWave/COPY, then tiles
    record_uploads(*s);
    if (s->has_gpu_work || !s->uploads.empty()) canvas_write_barrier(cmd);  // canvas writes -> present reads
    if (timestamps_) {
        vkCmdWriteTimestamp(cmd, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, timestamps_,
                            uint32_t(idx) * kQueriesPerSlot + 1);
        slot_timed_[idx] = true;
    }
    vkEndCommandBuffer(cmd);
    s->recording = false;
    // At most one frame of canvas work on the GPU: queue this one only once the
    // previous one finished. When decoding takes the whole GPU (PyroWave on a
    // small mobile GPU), a deeper queue only delays the present copies queued
    // behind it: frames were decoded at 40/s but shown at 12/s, ~70 ms late.
    timing_.queue_wait = 0;
    if (last_submitted_ >= 0 && last_submitted_ != idx) {
        const uint64_t w0 = now_ns();
        vkWaitForFences(ctx_->device, 1, &slots_[last_submitted_].fence, VK_TRUE, UINT64_MAX);
        timing_.queue_wait = now_ns() - w0;
    }
    last_submitted_ = idx;
    {
        std::lock_guard<std::mutex> lock(queue_mu_);
        vkResetFences(ctx_->device, 1, &s->fence);
        VkSubmitInfo si{VK_STRUCTURE_TYPE_SUBMIT_INFO};
        si.commandBufferCount = 1;
        si.pCommandBuffers = &cmd;
        if (vkQueueSubmit(ctx_->queue, 1, &si, s->fence) != VK_SUCCESS) {
            MV_LOGE("vkQueueSubmit failed");
            return false;
        }
    }
    // Only now, with the canvas work queued, may a present (any thread) count
    // this frame as drawn: its copy is queued after it, so it sees the writes.
    uint64_t frame;
    {
        std::lock_guard<std::mutex> pl(present_mu_);
        frame = ++frame_;
        history_.push_back({frame, s->full_damage, std::move(s->damage)});
        s->damage.clear();
        if (history_.size() > kHistory) history_.erase(history_.begin());
    }
    if (info) info->frame = frame;
    if (!target) {
        if (present_ns) *present_ns = now_ns();
        return true;
    }
    bool ok = present(target, info);
    if (present_ns) *present_ns = now_ns();
    return ok;
}

uint64_t Compositor::canvas_frame() {
    std::lock_guard<std::mutex> pl(present_mu_);
    return frame_;
}

bool Compositor::present(PresentTarget *target, PresentInfo *info) {
    if (!target) return false;
    TargetImage t;
    const uint64_t a0 = now_ns();
    const bool have_target = target->acquire(t);
    if (info) info->acquire = now_ns() - a0;
    if (!have_target) return false;

    // Draw only what changed since the acquired image last showed the canvas
    // (its age), or everything when that is unknown. present_mu_ is held until
    // the copy is queued, so no canvas resize can come in between.
    std::lock_guard<std::mutex> pl(present_mu_);
    PresentCmd &pc = present_cmds_[next_present_];
    next_present_ = (next_present_ + 1) % kPresentCmds;
    vkWaitForFences(ctx_->device, 1, &pc.fence, VK_TRUE, UINT64_MAX);
    VkCommandBuffer cmd = pc.cmd;
    vkResetCommandBuffer(cmd, 0);
    VkCommandBufferBeginInfo bi{VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    if (vkBeginCommandBuffer(cmd, &bi) != VK_SUCCESS) return false;
    const uint64_t frame = frame_;
    if (t.generation != target_generation_) {
        target_generation_ = t.generation;
        image_frame_.clear();
    }
    if (image_frame_.size() <= t.index) image_frame_.resize(t.index + 1, 0);
    const uint64_t last = image_frame_[t.index];
    bool full = last == 0 || history_.empty() || t.extent.width != canvas_.width ||
                t.extent.height != canvas_.height || history_.front().frame > last + 1;
    std::vector<VkRect2D> rects;
    for (size_t i = 0; !full && i < history_.size(); i++) {
        const FrameDamage &h = history_[i];
        if (h.frame <= last) continue;
        if (h.full) full = true;
        for (const VkRect2D &r : h.rects) {
            // Clip to the canvas (callers pass in-bounds rects; be safe).
            int32_t x0 = std::max(r.offset.x, 0), y0 = std::max(r.offset.y, 0);
            int32_t x1 = std::min(r.offset.x + int32_t(r.extent.width), int32_t(canvas_.width));
            int32_t y1 = std::min(r.offset.y + int32_t(r.extent.height), int32_t(canvas_.height));
            if (x1 > x0 && y1 > y0) rects.push_back({{x0, y0}, {uint32_t(x1 - x0), uint32_t(y1 - y0)}});
        }
    }
    if (!full && rects.size() > kMaxPresentRects) {
        // Many small rects: one bounding box is cheaper to record and still
        // usually far smaller than the whole canvas.
        int32_t x0 = INT32_MAX, y0 = INT32_MAX, x1 = 0, y1 = 0;
        for (const VkRect2D &r : rects) {
            x0 = std::min(x0, r.offset.x);
            y0 = std::min(y0, r.offset.y);
            x1 = std::max(x1, r.offset.x + int32_t(r.extent.width));
            y1 = std::max(y1, r.offset.y + int32_t(r.extent.height));
        }
        rects.assign(1, {{x0, y0}, {uint32_t(x1 - x0), uint32_t(y1 - y0)}});
    }
    if (full)
        record_present_blit(cmd, t);
    else
        record_present_damage(cmd, t, rects);
    image_frame_[t.index] = frame;
    vkEndCommandBuffer(cmd);

    const uint64_t p0 = now_ns();
    VkPipelineStageFlags wait_stage = VK_PIPELINE_STAGE_TRANSFER_BIT;
    VkSubmitInfo si{VK_STRUCTURE_TYPE_SUBMIT_INFO};
    si.commandBufferCount = 1;
    si.pCommandBuffers = &cmd;
    if (t.wait) {
        si.waitSemaphoreCount = 1;
        si.pWaitSemaphores = &t.wait;
        si.pWaitDstStageMask = &wait_stage;
    }
    if (t.signal) {
        si.signalSemaphoreCount = 1;
        si.pSignalSemaphores = &t.signal;
    }
    bool ok;
    {
        std::lock_guard<std::mutex> lock(queue_mu_);
        vkResetFences(ctx_->device, 1, &pc.fence);
        if (vkQueueSubmit(ctx_->queue, 1, &si, pc.fence) != VK_SUCCESS) {
            MV_LOGE("vkQueueSubmit (present) failed");
            return false;
        }
        ok = target->present(ctx_->queue, t);
    }
    const uint64_t done = now_ns();
    if (info) {
        info->frame = frame;
        info->call = done - p0;
        info->at = done;
    }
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
