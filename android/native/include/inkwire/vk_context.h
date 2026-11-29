#pragma once
#include <vector>
#include <vulkan/vulkan.h>

namespace inkwire {

// One Vulkan instance + device + graphics queue shared by the compositor and the
// PyroWave decoder (PyroWave borrows our VkDevice so decoded planes never leave
// the GPU). The create-info structs are kept alive because PyroWave reads them.
struct VkContext {
    VkInstance instance = VK_NULL_HANDLE;
    VkPhysicalDevice phys = VK_NULL_HANDLE;
    VkDevice device = VK_NULL_HANDLE;
    VkQueue queue = VK_NULL_HANDLE;
    uint32_t queue_family = 0;
    uint32_t api_version = 0;
    VkPhysicalDeviceProperties props{};
    VkPhysicalDeviceMemoryProperties mem_props{};
    bool has_swapchain = false;
    // Device meets PyroWave decoder requirements (Vulkan 1.3, subgroup size control).
    bool pyrowave_capable = false;

    // instance_exts: e.g. VK_KHR_surface + VK_KHR_android_surface. Empty for headless.
    bool init(const std::vector<const char *> &instance_exts, bool want_swapchain);
    void destroy();
    // Returns UINT32_MAX if none.
    uint32_t find_memory(uint32_t type_bits, VkMemoryPropertyFlags want) const;

    // Kept alive for pyrowave_create_device.
    VkApplicationInfo app_info{};
    VkInstanceCreateInfo instance_ci{};
    VkDeviceCreateInfo device_ci{};
    VkDeviceQueueCreateInfo queue_ci{};
    float queue_priority = 1.0f;
    VkPhysicalDeviceFeatures2 features2{};
    VkPhysicalDeviceVulkan11Features features11{};
    VkPhysicalDeviceVulkan12Features features12{};
    VkPhysicalDeviceVulkan13Features features13{};
    std::vector<const char *> inst_exts, dev_exts;
};

struct Buffer {
    VkBuffer buffer = VK_NULL_HANDLE;
    VkDeviceMemory memory = VK_NULL_HANDLE;
    VkDeviceSize size = 0;
    void *mapped = nullptr;
    bool create(const VkContext &ctx, VkDeviceSize size, VkBufferUsageFlags usage, bool host_visible);
    void destroy(const VkContext &ctx);
};

struct Image {
    VkImage image = VK_NULL_HANDLE;
    VkDeviceMemory memory = VK_NULL_HANDLE;
    VkImageView view = VK_NULL_HANDLE;
    VkFormat format = VK_FORMAT_UNDEFINED;
    uint32_t width = 0, height = 0;
    bool create(const VkContext &ctx, uint32_t w, uint32_t h, VkFormat fmt, VkImageUsageFlags usage,
                bool with_view = true, VkImageCreateFlags flags = 0);
    void destroy(const VkContext &ctx);
};

}  // namespace inkwire
