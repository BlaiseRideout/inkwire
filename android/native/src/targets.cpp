#include "inkwire/targets.h"

#include <cstring>

#include "inkwire/log.h"

namespace inkwire {

bool SwapchainTarget::create(VkContext *ctx, VkSurfaceKHR surface, PresentPreference pref) {
    ctx_ = ctx;
    surface_ = surface;
    pref_ = pref;
    return build();
}

bool SwapchainTarget::build() {
    VkSurfaceCapabilitiesKHR caps;
    vkGetPhysicalDeviceSurfaceCapabilitiesKHR(ctx_->phys, surface_, &caps);
    uint32_t n = 0;
    vkGetPhysicalDeviceSurfaceFormatsKHR(ctx_->phys, surface_, &n, nullptr);
    std::vector<VkSurfaceFormatKHR> fmts(n);
    vkGetPhysicalDeviceSurfaceFormatsKHR(ctx_->phys, surface_, &n, fmts.data());
    // UNORM, not SRGB: the stream is already sRGB-encoded, so a UNORM->UNORM
    // blit passes the bytes through untouched (exact colour).
    VkSurfaceFormatKHR fmt = fmts.empty() ? VkSurfaceFormatKHR{} : fmts[0];
    for (auto &f : fmts)
        if ((f.format == VK_FORMAT_R8G8B8A8_UNORM || f.format == VK_FORMAT_B8G8R8A8_UNORM) &&
            f.colorSpace == VK_COLOR_SPACE_SRGB_NONLINEAR_KHR) {
            fmt = f;
            break;
        }

    vkGetPhysicalDeviceSurfacePresentModesKHR(ctx_->phys, surface_, &n, nullptr);
    std::vector<VkPresentModeKHR> modes(n);
    vkGetPhysicalDeviceSurfacePresentModesKHR(ctx_->phys, surface_, &n, modes.data());
    mode_ = VK_PRESENT_MODE_FIFO_KHR;
    if (pref_ == PresentPreference::LowLatency)
        for (auto m : modes)
            if (m == VK_PRESENT_MODE_MAILBOX_KHR) mode_ = m;

    extent_ = caps.currentExtent;
    if (extent_.width == UINT32_MAX) extent_ = caps.minImageExtent;
    if (extent_.width == 0 || extent_.height == 0) return false;

    // 3 images: with 2 under FIFO the presenting thread waits for the shown
    // image to come back after every present (about two vsyncs on Android),
    // which capped presents at ~35-45/s on a 90 Hz panel. Presents always show
    // the newest canvas, so the third image adds at most one refresh of queueing.
    uint32_t count = 3;
    if (count < caps.minImageCount) count = caps.minImageCount;
    if (caps.maxImageCount && count > caps.maxImageCount) count = caps.maxImageCount;

    VkSwapchainKHR old = swapchain_;
    VkSwapchainCreateInfoKHR ci{VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR};
    ci.surface = surface_;
    ci.minImageCount = count;
    ci.imageFormat = fmt.format;
    ci.imageColorSpace = fmt.colorSpace;
    ci.imageExtent = extent_;
    ci.imageArrayLayers = 1;
    ci.imageUsage = VK_IMAGE_USAGE_TRANSFER_DST_BIT;
    ci.imageSharingMode = VK_SHARING_MODE_EXCLUSIVE;
    // Identity: we lock the activity to the panel's natural orientation, so no
    // pre-rotation is needed. Anything else is composed by SurfaceFlinger.
    ci.preTransform = (caps.supportedTransforms & VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR)
                          ? VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR
                          : caps.currentTransform;
    ci.compositeAlpha = (caps.supportedCompositeAlpha & VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR)
                            ? VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR
                            : VK_COMPOSITE_ALPHA_INHERIT_BIT_KHR;
    ci.presentMode = mode_;
    ci.clipped = VK_TRUE;
    ci.oldSwapchain = old;
    if (vkCreateSwapchainKHR(ctx_->device, &ci, nullptr, &swapchain_) != VK_SUCCESS) {
        MV_LOGE("vkCreateSwapchainKHR failed");
        swapchain_ = VK_NULL_HANDLE;
        return false;
    }
    if (old) vkDestroySwapchainKHR(ctx_->device, old, nullptr);

    vkGetSwapchainImagesKHR(ctx_->device, swapchain_, &n, nullptr);
    images_.resize(n);
    vkGetSwapchainImagesKHR(ctx_->device, swapchain_, &n, images_.data());
    generation_ = next_target_generation();
    VkSemaphoreCreateInfo sci{VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO};
    for (auto s : acquire_sems_) vkDestroySemaphore(ctx_->device, s, nullptr);
    for (auto s : render_sems_) vkDestroySemaphore(ctx_->device, s, nullptr);
    acquire_sems_.assign(n + 1, VK_NULL_HANDLE);
    render_sems_.assign(n, VK_NULL_HANDLE);
    for (auto &s : acquire_sems_) vkCreateSemaphore(ctx_->device, &sci, nullptr, &s);
    for (auto &s : render_sems_) vkCreateSemaphore(ctx_->device, &sci, nullptr, &s);
    out_of_date_ = false;
    MV_LOGI("swapchain %ux%u, %u images, %s, format %d", extent_.width, extent_.height, n,
            mode_ == VK_PRESENT_MODE_MAILBOX_KHR ? "MAILBOX" : "FIFO", fmt.format);
    return true;
}

bool SwapchainTarget::recreate() {
    if (!ctx_ || !surface_) return false;
    vkDeviceWaitIdle(ctx_->device);
    return build();
}

void SwapchainTarget::destroy() {
    if (!ctx_) return;
    vkDeviceWaitIdle(ctx_->device);
    for (auto s : acquire_sems_) vkDestroySemaphore(ctx_->device, s, nullptr);
    for (auto s : render_sems_) vkDestroySemaphore(ctx_->device, s, nullptr);
    acquire_sems_.clear();
    render_sems_.clear();
    if (swapchain_) vkDestroySwapchainKHR(ctx_->device, swapchain_, nullptr);
    swapchain_ = VK_NULL_HANDLE;
    ctx_ = nullptr;
}

bool SwapchainTarget::acquire(TargetImage &out) {
    if (!ctx_) return false;  // destroyed
    // Recreate on the render thread after a resize/rotation reported out-of-date.
    if (out_of_date_ && !recreate()) return false;
    if (!swapchain_) return false;
    VkSemaphore sem = acquire_sems_[acquire_idx_];
    uint32_t index = 0;
    VkResult r = vkAcquireNextImageKHR(ctx_->device, swapchain_, UINT64_MAX, sem, VK_NULL_HANDLE, &index);
    if (r == VK_ERROR_OUT_OF_DATE_KHR) {
        out_of_date_ = true;
        return false;
    }
    if (r == VK_SUBOPTIMAL_KHR) suboptimal();  // use this image; maybe rebuild next frame
    if (r != VK_SUCCESS && r != VK_SUBOPTIMAL_KHR) return false;
    acquire_idx_ = (acquire_idx_ + 1) % uint32_t(acquire_sems_.size());
    out.image = images_[index];
    out.extent = extent_;
    out.wait = sem;
    out.signal = render_sems_[index];
    out.final_layout = VK_IMAGE_LAYOUT_PRESENT_SRC_KHR;
    out.index = index;
    out.generation = generation_;
    return true;
}

bool SwapchainTarget::present(VkQueue queue, const TargetImage &img) {
    VkPresentInfoKHR pi{VK_STRUCTURE_TYPE_PRESENT_INFO_KHR};
    pi.waitSemaphoreCount = 1;
    pi.pWaitSemaphores = &img.signal;
    pi.swapchainCount = 1;
    pi.pSwapchains = &swapchain_;
    pi.pImageIndices = &img.index;
    VkResult r = vkQueuePresentKHR(queue, &pi);
    if (r == VK_ERROR_OUT_OF_DATE_KHR) {
        out_of_date_ = true;
        return false;
    }
    if (r == VK_SUBOPTIMAL_KHR) suboptimal();  // still presented
    return r == VK_SUCCESS || r == VK_SUBOPTIMAL_KHR;
}

// Android also reports SUBOPTIMAL on every frame when the surface's transform
// isn't the one we render for (the MovinkPad's panel is rotated from the
// display's natural orientation): rebuilding then changes nothing and cost a
// device-wide GPU wait plus a new swapchain about every 30 ms. Rebuild only
// when the size changed; SurfaceFlinger applies the rotation.
void SwapchainTarget::suboptimal() {
    VkSurfaceCapabilitiesKHR caps;
    if (vkGetPhysicalDeviceSurfaceCapabilitiesKHR(ctx_->phys, surface_, &caps) != VK_SUCCESS) {
        out_of_date_ = true;
        return;
    }
    const bool same = caps.currentExtent.width == UINT32_MAX ||
                      (caps.currentExtent.width == extent_.width && caps.currentExtent.height == extent_.height);
    if (!same) {
        out_of_date_ = true;
        return;
    }
    if (!suboptimal_logged_) {
        suboptimal_logged_ = true;
        MV_LOGI("swapchain suboptimal (surface transform %u): keeping it, the system rotates",
                unsigned(caps.currentTransform));
    }
}

bool OffscreenTarget::create(VkContext *ctx, uint32_t w, uint32_t h) {
    ctx_ = ctx;
    generation_ = next_target_generation();
    return img_.create(*ctx, w, h, VK_FORMAT_B8G8R8A8_UNORM,
                       VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT, false);
}

void OffscreenTarget::destroy() {
    if (ctx_) img_.destroy(*ctx_);
}

bool OffscreenTarget::acquire(TargetImage &out) {
    out.image = img_.image;
    out.extent = {img_.width, img_.height};
    out.final_layout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
    out.generation = generation_;
    return true;
}

bool OffscreenTarget::read(std::vector<uint8_t> &bgra) {
    vkDeviceWaitIdle(ctx_->device);
    Buffer rb;
    VkDeviceSize sz = VkDeviceSize(img_.width) * img_.height * 4;
    if (!rb.create(*ctx_, sz, VK_BUFFER_USAGE_TRANSFER_DST_BIT, true)) return false;
    VkCommandPool pool;
    VkCommandPoolCreateInfo pci{VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};
    pci.queueFamilyIndex = ctx_->queue_family;
    vkCreateCommandPool(ctx_->device, &pci, nullptr, &pool);
    VkCommandBuffer cmd;
    VkCommandBufferAllocateInfo ai{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};
    ai.commandPool = pool;
    ai.commandBufferCount = 1;
    vkAllocateCommandBuffers(ctx_->device, &ai, &cmd);
    VkCommandBufferBeginInfo bi{VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    vkBeginCommandBuffer(cmd, &bi);
    VkBufferImageCopy c{};
    c.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
    c.imageExtent = {img_.width, img_.height, 1};
    vkCmdCopyImageToBuffer(cmd, img_.image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, rb.buffer, 1, &c);
    vkEndCommandBuffer(cmd);
    VkSubmitInfo si{VK_STRUCTURE_TYPE_SUBMIT_INFO};
    si.commandBufferCount = 1;
    si.pCommandBuffers = &cmd;
    vkQueueSubmit(ctx_->queue, 1, &si, VK_NULL_HANDLE);
    vkQueueWaitIdle(ctx_->queue);
    bgra.resize(size_t(sz));
    std::memcpy(bgra.data(), rb.mapped, size_t(sz));
    vkDestroyCommandPool(ctx_->device, pool, nullptr);
    rb.destroy(*ctx_);
    return true;
}

}  // namespace inkwire
