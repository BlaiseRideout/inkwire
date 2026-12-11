#pragma once
#include <vector>

#include "inkwire/compositor.h"

namespace inkwire {

enum class PresentPreference {
    LowLatency,  // MAILBOX if available (newest frame wins, no queueing), else FIFO
    Vsync,       // FIFO
};

// Swapchain on a VkSurfaceKHR (Android: from ANativeWindow).
class SwapchainTarget : public PresentTarget {
public:
    bool create(VkContext *ctx, VkSurfaceKHR surface, PresentPreference pref);
    void destroy();
    bool acquire(TargetImage &out) override;
    bool present(VkQueue queue, const TargetImage &img) override;
    bool needs_recreate() const { return out_of_date_; }
    bool recreate();
    VkExtent2D extent() const { return extent_; }
    VkPresentModeKHR mode() const { return mode_; }

private:
    bool build();
    void suboptimal();
    bool suboptimal_logged_ = false;
    VkContext *ctx_ = nullptr;
    VkSurfaceKHR surface_ = VK_NULL_HANDLE;
    VkSwapchainKHR swapchain_ = VK_NULL_HANDLE;
    PresentPreference pref_ = PresentPreference::LowLatency;
    VkPresentModeKHR mode_ = VK_PRESENT_MODE_FIFO_KHR;
    VkExtent2D extent_{};
    std::vector<VkImage> images_;
    uint64_t generation_ = 0;
    std::vector<VkSemaphore> acquire_sems_;  // ring, size images+1
    std::vector<VkSemaphore> render_sems_;   // per image
    uint32_t acquire_idx_ = 0;
    bool out_of_date_ = false;
};

// Offscreen image target for tests and headless runs.
class OffscreenTarget : public PresentTarget {
public:
    bool create(VkContext *ctx, uint32_t w, uint32_t h);
    void destroy();
    bool acquire(TargetImage &out) override;
    bool present(VkQueue, const TargetImage &) override { presents_++; return true; }
    bool read(std::vector<uint8_t> &rgba);  // waits idle
    int presents() const { return presents_; }

private:
    VkContext *ctx_ = nullptr;
    Image img_;
    int presents_ = 0;
    uint64_t generation_ = 0;
};

}  // namespace inkwire
