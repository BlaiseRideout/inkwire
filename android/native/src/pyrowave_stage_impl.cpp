#include <cstdlib>
#include <cstring>
#include <iterator>
#include <list>
#include <vector>

#include "inkwire/log.h"
#include "inkwire/pyrowave_stage.h"
#include "inkwire_proto.h"
#include "pyrowave.h"
#include "thread_id.hpp"  // granite/util
#include "ycbcr_to_rgb.spv.h"

// Inkwire's additions to PyroWave's C API (src/third_party/pyrowave_c_inkwire.cpp).
extern "C" {
void inkwire_pyrowave_device_init_frame_contexts(pyrowave_device device, unsigned count);
void inkwire_pyrowave_device_next_frame(pyrowave_device device);
pyrowave_result inkwire_pyrowave_decoder_record(pyrowave_decoder decoder, const pyrowave_gpu_buffers *buffers);
}

namespace inkwire {
namespace {

struct DecoderEntry {
    uint32_t w = 0, h = 0;
    uint8_t chroma = 0;
    pyrowave_decoder dec = nullptr;
    Image planes[3];
    VkDescriptorSet set = VK_NULL_HANDLE;
    bool initialized = false;  // planes transitioned to GENERAL
    uint64_t last_serial = 0;  // compositor slot serial of its latest decode
};

class PyroWaveStageImpl final : public PyroWaveStage {
public:
    ~PyroWaveStageImpl() override {
        reset();
        VkDevice d = ctx_->device;
        if (pipeline_) vkDestroyPipeline(d, pipeline_, nullptr);
        if (layout_) vkDestroyPipelineLayout(d, layout_, nullptr);
        if (set_layout_) vkDestroyDescriptorSetLayout(d, set_layout_, nullptr);
        if (pool_) vkDestroyDescriptorPool(d, pool_, nullptr);
        if (sampler_) vkDestroySampler(d, sampler_, nullptr);
        if (dev_) pyrowave_device_destroy(dev_);
    }

    bool init(VkContext *ctx) {
        ctx_ = ctx;
        Util::register_thread_index(0);
        pyrowave_device_create_queue_info q{ctx->queue, ctx->queue_family, 0};
        pyrowave_device_create_info ci{};
        ci.GetInstanceProcAddr = vkGetInstanceProcAddr;
        ci.instance = ctx->instance;
        ci.physical_device = ctx->phys;
        ci.device = ctx->device;
        ci.instance_create_info = &ctx->instance_ci;
        ci.device_create_info = &ctx->device_ci;
        ci.queue_info = &q;
        ci.queue_info_count = 1;
        if (pyrowave_create_device(&ci, &dev_) != PYROWAVE_SUCCESS) {
            MV_LOGW("PyroWave: device not supported, lossless-only");
            dev_ = nullptr;
            return false;
        }
        pyrowave_device_set_queue_type(dev_, VK_QUEUE_GRAPHICS_BIT);
        // One Granite frame context per compositor slot: staging memory and
        // descriptor sets of a slot's decodes are recycled only once the slot
        // comes round again, after its fence was waited (see decode()).
        inkwire_pyrowave_device_init_frame_contexts(dev_, Compositor::kSlots);
        // PyroWave picks the fragment path on Mali and Adreno. Measured on the
        // MovinkPad's Mali-G57 MC2 (tools/pyrowave_bench.cpp, 4:2:0, decodes
        // paced at 90 Hz), compute is as fast or faster on the GPU (full
        // screen 6.4 vs 6.3 ms, 1024x896 2.2 vs 2.5 ms, 512x512 1.5 vs 2.1 ms)
        // and takes a third to half the CPU time to record (0.24-0.64 vs
        // 0.6-1.6 ms). So Mali uses compute; Adreno keeps upstream's choice.
        constexpr uint32_t kArmVendorId = 0x13B5;
        fragment_path_ =
            pyrowave_decoder_device_prefers_fragment_path(dev_) && ctx_->props.vendorID != kArmVendorId;
        MV_LOGI("PyroWave ready (%s path)", fragment_path_ ? "fragment" : "compute");
        return create_pipeline();
    }

    uint32_t codec_bits() const override { return INKW_CODEC_PYROWAVE_420 | INKW_CODEC_PYROWAVE_444; }

    void reset() override {
        if (!ctx_) return;
        Util::register_thread_index(0);
        if (!decoders_.empty() || !retired_.empty()) vkDeviceWaitIdle(ctx_->device);
        for (auto &e : decoders_) destroy_entry(e);
        decoders_.clear();
        for (auto &e : retired_) destroy_entry(e);
        retired_.clear();
        if (pool_) vkResetDescriptorPool(ctx_->device, pool_, 0);
    }

    bool decode(Compositor::Slot *slot, Compositor &comp, uint32_t x, uint32_t y, uint32_t w, uint32_t h,
                uint8_t chroma, uint32_t num_packets, const uint8_t *data, size_t len,
                const std::vector<Region> &regions) override {
        if ((w | h) & 1) return false;
        // Granite keeps per-thread state; pyrowave_c only registers the calling
        // thread in some entry points (not decoder_create), and we call it from
        // the session's receive thread, so register it ourselves.
        Util::register_thread_index(0);
        // Evicted decoders whose last frame has finished: slot serial s's slot is
        // acquired again (and its fence waited) by serial s + kSlots.
        while (!retired_.empty() && retired_.front().last_serial + Compositor::kSlots <= slot->serial) {
            destroy_entry(retired_.front());
            retired_.pop_front();
        }
        DecoderEntry *e = get_decoder(w, h, chroma, slot->serial, comp);
        if (!e) return false;
        e->last_serial = slot->serial;
        if (slot->serial != last_serial_) {
            // First decode in a newly acquired slot: its previous submission
            // finished, so the frame context it used can be recycled.
            inkwire_pyrowave_device_next_frame(dev_);
            last_serial_ = slot->serial;
        }

        // Feed packets: num_packets x {u32 size, bytes}.
        size_t off = 0;
        for (uint32_t i = 0; i < num_packets; i++) {
            uint32_t sz;
            if (off + 4 > len) return false;
            std::memcpy(&sz, data + off, 4);
            off += 4;
            if (off + sz > len) return false;
            if (pyrowave_decoder_push_packet(e->dec, data + off, sz) != PYROWAVE_SUCCESS) return false;
            off += sz;
        }
        if (!pyrowave_decoder_decode_is_ready(e->dec, false))
            MV_LOGW("PyroWave %ux%u: incomplete frame, decoding anyway", w, h);

        VkCommandBuffer cmd = slot->cmd;
        comp.mark_pyrowave_begin(slot);
        VkImageLayout plane_layout = VK_IMAGE_LAYOUT_GENERAL;
        // Each rect of a frame has a decoder of its own (see get_decoder), but a
        // decoder's planes and payload buffers are reused by the next frames:
        // order every decode after all earlier work (this command buffer and
        // earlier frames).
        {
            VkMemoryBarrier all{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
            all.srcAccessMask = VK_ACCESS_MEMORY_WRITE_BIT | VK_ACCESS_MEMORY_READ_BIT;
            all.dstAccessMask = VK_ACCESS_MEMORY_WRITE_BIT | VK_ACCESS_MEMORY_READ_BIT;
            vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0, 1, &all,
                                 0, nullptr, 0, nullptr);
        }
        if (!e->initialized) {
            VkImageMemoryBarrier b[3];
            for (int i = 0; i < 3; i++) {
                b[i] = {VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER};
                b[i].oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
                b[i].newLayout = plane_layout;
                b[i].srcQueueFamilyIndex = b[i].dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
                b[i].image = e->planes[i].image;
                b[i].subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
                b[i].dstAccessMask = VK_ACCESS_SHADER_WRITE_BIT | VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
            }
            vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0, 0,
                                 nullptr, 0, nullptr, 3, b);
            e->initialized = true;
        }

        pyrowave_gpu_buffers bufs{};
        for (int i = 0; i < 3; i++) {
            auto &v = bufs.planes[i];
            v.image = e->planes[i].image;
            v.width = w;  // luma extent, per API
            v.height = h;
            v.image_format = VK_FORMAT_R8_UNORM;
            v.view_format = VK_FORMAT_R8_UNORM;
            v.aspect = VK_IMAGE_ASPECT_COLOR_BIT;
            v.swizzle = VK_COMPONENT_SWIZZLE_IDENTITY;
            v.layout = plane_layout;
        }
        pyrowave_device_set_command_buffer(dev_, cmd);
        pyrowave_result r = inkwire_pyrowave_decoder_record(e->dec, &bufs);
        pyrowave_device_set_command_buffer(dev_, VK_NULL_HANDLE);
        if (r != PYROWAVE_SUCCESS) return false;

        // Decoder writes (compute or colour attachment) -> our sampling.
        VkMemoryBarrier mb{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
        mb.srcAccessMask = VK_ACCESS_SHADER_WRITE_BIT | VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT;
        mb.dstAccessMask = VK_ACCESS_SHADER_READ_BIT;
        vkCmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                             VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, 1, &mb, 0, nullptr, 0, nullptr);

        vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, pipeline_);
        vkCmdBindDescriptorSets(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, layout_, 0, 1, &e->set, 0, nullptr);
        for (const Region &r : regions) {
            if (!r.w || !r.h || r.x + r.w > w || r.y + r.h > h) continue;
            int32_t pc[8] = {int32_t(x), int32_t(y), int32_t(w), int32_t(h),
                             int32_t(r.x), int32_t(r.y), int32_t(r.w), int32_t(r.h)};
            vkCmdPushConstants(cmd, layout_, VK_SHADER_STAGE_COMPUTE_BIT, 0, sizeof(pc), pc);
            vkCmdDispatch(cmd, (r.w + 7) / 8, (r.h + 7) / 8, 1);
            slot->add_damage(x + r.x, y + r.y, r.w, r.h);
        }
        slot->has_gpu_work = true;
        return true;
    }

private:
    bool create_pipeline() {
        VkDevice d = ctx_->device;
        VkSamplerCreateInfo si{VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO};
        si.magFilter = si.minFilter = VK_FILTER_LINEAR;
        si.addressModeU = si.addressModeV = si.addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
        if (vkCreateSampler(d, &si, nullptr, &sampler_) != VK_SUCCESS) return false;

        VkDescriptorSetLayoutBinding b[4]{};
        for (int i = 0; i < 3; i++) {
            b[i].binding = uint32_t(i);
            b[i].descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;
            b[i].descriptorCount = 1;
            b[i].stageFlags = VK_SHADER_STAGE_COMPUTE_BIT;
            b[i].pImmutableSamplers = &sampler_;
        }
        b[3].binding = 3;
        b[3].descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE;
        b[3].descriptorCount = 1;
        b[3].stageFlags = VK_SHADER_STAGE_COMPUTE_BIT;
        VkDescriptorSetLayoutCreateInfo lci{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO};
        lci.bindingCount = 4;
        lci.pBindings = b;
        if (vkCreateDescriptorSetLayout(d, &lci, nullptr, &set_layout_) != VK_SUCCESS) return false;

        VkPushConstantRange pr{VK_SHADER_STAGE_COMPUTE_BIT, 0, 32};
        VkPipelineLayoutCreateInfo pli{VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO};
        pli.setLayoutCount = 1;
        pli.pSetLayouts = &set_layout_;
        pli.pushConstantRangeCount = 1;
        pli.pPushConstantRanges = &pr;
        if (vkCreatePipelineLayout(d, &pli, nullptr, &layout_) != VK_SUCCESS) return false;

        VkShaderModuleCreateInfo smi{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
        smi.codeSize = sizeof(ycbcr_to_rgb_spv);
        smi.pCode = ycbcr_to_rgb_spv;
        VkShaderModule mod;
        if (vkCreateShaderModule(d, &smi, nullptr, &mod) != VK_SUCCESS) return false;
        VkComputePipelineCreateInfo cpi{VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO};
        cpi.stage = {VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO};
        cpi.stage.stage = VK_SHADER_STAGE_COMPUTE_BIT;
        cpi.stage.module = mod;
        cpi.stage.pName = "main";
        cpi.layout = layout_;
        VkResult r = vkCreateComputePipelines(d, VK_NULL_HANDLE, 1, &cpi, nullptr, &pipeline_);
        vkDestroyShaderModule(d, mod, nullptr);
        if (r != VK_SUCCESS) return false;

        constexpr uint32_t sets = kMaxDecoders + kMaxRetired;
        VkDescriptorPoolSize sizes[2] = {{VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 3 * sets},
                                         {VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, sets}};
        VkDescriptorPoolCreateInfo dpi{VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO};
        dpi.flags = VK_DESCRIPTOR_POOL_CREATE_FREE_DESCRIPTOR_SET_BIT;
        dpi.maxSets = sets;
        dpi.poolSizeCount = 2;
        dpi.pPoolSizes = sizes;
        return vkCreateDescriptorPool(d, &dpi, nullptr, &pool_) == VK_SUCCESS;
    }

    void destroy_entry(DecoderEntry &e) {
        if (e.dec) pyrowave_decoder_destroy(e.dec);
        for (auto &p : e.planes) p.destroy(*ctx_);
        if (e.set) vkFreeDescriptorSets(ctx_->device, pool_, 1, &e.set);
        e = {};
    }

    // LRU of decoders keyed by (w, h, chroma): PyroWave decoders have fixed
    // dimensions, and the host snaps motion rects to a few sizes (§5.4 note).
    // A decoder already used in this slot is skipped, so two same-size rects
    // of one frame (the two halves of a striped region) get one each. Sharing
    // one showed the second rect's picture in both places on the MovinkPad.
    DecoderEntry *get_decoder(uint32_t w, uint32_t h, uint8_t chroma, uint64_t serial, Compositor &comp) {
        for (auto it = decoders_.begin(); it != decoders_.end(); ++it)
            if (it->w == w && it->h == h && it->chroma == chroma && it->last_serial != serial) {
                decoders_.splice(decoders_.begin(), decoders_, it);
                return &decoders_.front();
            }
        if (decoders_.size() >= kMaxDecoders) {
            // Destroyed once the frames that used it are done, not here: waiting
            // for the GPU to go idle on every eviction stalled pans that cycle
            // through many rect sizes.
            if (retired_.size() >= kMaxRetired) {
                vkDeviceWaitIdle(ctx_->device);
                for (auto &r : retired_) destroy_entry(r);
                retired_.clear();
            }
            retired_.splice(retired_.end(), decoders_, std::prev(decoders_.end()));
        }
        decoders_.emplace_front();
        DecoderEntry &e = decoders_.front();
        e.w = w;
        e.h = h;
        e.chroma = chroma;
        pyrowave_decoder_create_info dci{};
        dci.device = dev_;
        dci.width = int(w);
        dci.height = int(h);
        dci.chroma = chroma ? PYROWAVE_CHROMA_SUBSAMPLING_444 : PYROWAVE_CHROMA_SUBSAMPLING_420;
        dci.fragment_path = fragment_path_;
        bool ok = pyrowave_decoder_create(&dci, &e.dec) == PYROWAVE_SUCCESS;
        VkImageUsageFlags usage = VK_IMAGE_USAGE_SAMPLED_BIT |
                                  (fragment_path_ ? VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT : VK_IMAGE_USAGE_STORAGE_BIT);
        for (int i = 0; ok && i < 3; i++) {
            uint32_t pw = (i && !chroma) ? w / 2 : w, ph = (i && !chroma) ? h / 2 : h;
            ok = e.planes[i].create(*ctx_, pw, ph, VK_FORMAT_R8_UNORM, usage);
        }
        if (ok) {
            VkDescriptorSetAllocateInfo ai{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO};
            ai.descriptorPool = pool_;
            ai.descriptorSetCount = 1;
            ai.pSetLayouts = &set_layout_;
            ok = vkAllocateDescriptorSets(ctx_->device, &ai, &e.set) == VK_SUCCESS;
        }
        if (ok) {
            VkDescriptorImageInfo ii[4];
            VkWriteDescriptorSet w4[4];
            for (int i = 0; i < 4; i++) {
                ii[i] = {VK_NULL_HANDLE, i < 3 ? e.planes[i].view : comp.canvas_view(), VK_IMAGE_LAYOUT_GENERAL};
                w4[i] = {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET};
                w4[i].dstSet = e.set;
                w4[i].dstBinding = uint32_t(i);
                w4[i].descriptorCount = 1;
                w4[i].descriptorType =
                    i < 3 ? VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER : VK_DESCRIPTOR_TYPE_STORAGE_IMAGE;
                w4[i].pImageInfo = &ii[i];
            }
            vkUpdateDescriptorSets(ctx_->device, 4, w4, 0, nullptr);
        }
        if (!ok) {
            MV_LOGE("PyroWave decoder %ux%u chroma=%u failed", w, h, chroma);
            destroy_entry(e);
            decoders_.pop_front();
            return nullptr;
        }
        MV_LOGI("PyroWave decoder %ux%u %s created", w, h, chroma ? "4:4:4" : "4:2:0");
        return &e;
    }

    // Live decoders, and evicted ones waiting for their last frame to finish.
    static constexpr uint32_t kMaxDecoders = 12, kMaxRetired = 8;
    VkContext *ctx_ = nullptr;
    pyrowave_device dev_ = nullptr;
    bool fragment_path_ = false;
    uint64_t last_serial_ = 0;  // slot serial of the last decode
    VkSampler sampler_ = VK_NULL_HANDLE;
    VkDescriptorSetLayout set_layout_ = VK_NULL_HANDLE;
    VkPipelineLayout layout_ = VK_NULL_HANDLE;
    VkPipeline pipeline_ = VK_NULL_HANDLE;
    VkDescriptorPool pool_ = VK_NULL_HANDLE;
    std::list<DecoderEntry> decoders_;  // most recently used first
    std::list<DecoderEntry> retired_;   // oldest first
};

}  // namespace

std::unique_ptr<PyroWaveStage> PyroWaveStage::create(VkContext *ctx) {
    if (!ctx->pyrowave_capable) {
        MV_LOGI("PyroWave: device lacks Vulkan 1.3 subgroup size control, lossless-only");
        return nullptr;
    }
    auto s = std::make_unique<PyroWaveStageImpl>();
    if (!s->init(ctx)) return nullptr;
    return s;
}

}  // namespace inkwire
