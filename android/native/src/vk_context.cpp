#include "inkwire/vk_context.h"

#include <cstring>

#include "inkwire/log.h"

namespace inkwire {

static bool has_ext(const std::vector<VkExtensionProperties> &v, const char *name) {
    for (auto &e : v)
        if (!std::strcmp(e.extensionName, name)) return true;
    return false;
}

bool VkContext::init(const std::vector<const char *> &instance_exts, bool want_swapchain) {
    // volk loads libvulkan at runtime; the same volk instance is shared with
    // Granite/PyroWave so both see one set of function pointers.
    if (volkGetInstanceVersion() == 0 && volkInitialize() != VK_SUCCESS) {
        MV_LOGE("Vulkan loader not found");
        return false;
    }
    uint32_t loader_version = volkGetInstanceVersion();
    uint32_t want_api = loader_version >= VK_API_VERSION_1_3 ? VK_API_VERSION_1_3
                        : loader_version >= VK_API_VERSION_1_1 ? VK_API_VERSION_1_1
                                                              : VK_API_VERSION_1_0;

    inst_exts = instance_exts;
    app_info = {VK_STRUCTURE_TYPE_APPLICATION_INFO};
    app_info.pApplicationName = "inkwire";
    app_info.apiVersion = want_api;
    instance_ci = {VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO};
    instance_ci.pApplicationInfo = &app_info;
    instance_ci.enabledExtensionCount = uint32_t(inst_exts.size());
    instance_ci.ppEnabledExtensionNames = inst_exts.data();
    if (vkCreateInstance(&instance_ci, nullptr, &instance) != VK_SUCCESS) {
        MV_LOGE("vkCreateInstance failed");
        return false;
    }
    volkLoadInstance(instance);

    uint32_t n = 0;
    vkEnumeratePhysicalDevices(instance, &n, nullptr);
    if (!n) return false;
    std::vector<VkPhysicalDevice> devs(n);
    vkEnumeratePhysicalDevices(instance, &n, devs.data());
    phys = devs[0];
    for (auto d : devs) {  // prefer a real GPU over a CPU implementation
        VkPhysicalDeviceProperties p;
        vkGetPhysicalDeviceProperties(d, &p);
        if (p.deviceType == VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU ||
            p.deviceType == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU) {
            phys = d;
            break;
        }
    }
    vkGetPhysicalDeviceProperties(phys, &props);
    vkGetPhysicalDeviceMemoryProperties(phys, &mem_props);
    api_version = props.apiVersion < want_api ? props.apiVersion : want_api;
    MV_LOGI("GPU: %s, Vulkan %u.%u.%u", props.deviceName, VK_API_VERSION_MAJOR(props.apiVersion),
            VK_API_VERSION_MINOR(props.apiVersion), VK_API_VERSION_PATCH(props.apiVersion));

    uint32_t qn = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(phys, &qn, nullptr);
    std::vector<VkQueueFamilyProperties> qf(qn);
    vkGetPhysicalDeviceQueueFamilyProperties(phys, &qn, qf.data());
    queue_family = UINT32_MAX;
    for (uint32_t i = 0; i < qn; i++)
        if ((qf[i].queueFlags & (VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT)) ==
            (VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT)) {
            queue_family = i;
            break;
        }
    if (queue_family == UINT32_MAX) return false;

    uint32_t en = 0;
    vkEnumerateDeviceExtensionProperties(phys, nullptr, &en, nullptr);
    std::vector<VkExtensionProperties> exts(en);
    vkEnumerateDeviceExtensionProperties(phys, nullptr, &en, exts.data());
    if (want_swapchain) {
        if (!has_ext(exts, VK_KHR_SWAPCHAIN_EXTENSION_NAME)) return false;
        dev_exts.push_back(VK_KHR_SWAPCHAIN_EXTENSION_NAME);
        has_swapchain = true;
    }

    // Query, then enable only what exists. Feature chain is 1.1+ only.
    features2 = {VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2};
    features11 = {VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_1_FEATURES};
    features12 = {VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES};
    features13 = {VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES};
    bool v13 = api_version >= VK_API_VERSION_1_3;
    if (api_version >= VK_API_VERSION_1_2) {
        features2.pNext = &features11;
        features11.pNext = &features12;
        if (v13) features12.pNext = &features13;
        vkGetPhysicalDeviceFeatures2(phys, &features2);
        // Keep only the bits we may use, to avoid enabling costly debug-ish features.
        VkPhysicalDeviceFeatures base{};
        base.shaderInt16 = features2.features.shaderInt16;
        base.shaderStorageImageWriteWithoutFormat = features2.features.shaderStorageImageWriteWithoutFormat;
        features2.features = base;
        VkPhysicalDeviceVulkan11Features f11{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_1_FEATURES};
        f11.pNext = features11.pNext;
        f11.storageBuffer16BitAccess = features11.storageBuffer16BitAccess;
        features11 = f11;
        VkPhysicalDeviceVulkan12Features f12{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES};
        f12.pNext = features12.pNext;
        f12.storageBuffer8BitAccess = features12.storageBuffer8BitAccess;
        f12.shaderFloat16 = features12.shaderFloat16;
        f12.timelineSemaphore = features12.timelineSemaphore;
        features12 = f12;
        if (v13) {
            VkPhysicalDeviceVulkan13Features f13{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES};
            f13.subgroupSizeControl = features13.subgroupSizeControl;
            f13.computeFullSubgroups = features13.computeFullSubgroups;
            f13.synchronization2 = features13.synchronization2;
            features13 = f13;
        }
        pyrowave_capable = v13 && features13.subgroupSizeControl;
    }

    queue_ci = {VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO};
    queue_ci.queueFamilyIndex = queue_family;
    queue_ci.queueCount = 1;
    queue_ci.pQueuePriorities = &queue_priority;
    device_ci = {VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO};
    device_ci.pNext = api_version >= VK_API_VERSION_1_2 ? &features2 : nullptr;
    device_ci.queueCreateInfoCount = 1;
    device_ci.pQueueCreateInfos = &queue_ci;
    device_ci.enabledExtensionCount = uint32_t(dev_exts.size());
    device_ci.ppEnabledExtensionNames = dev_exts.data();
    if (vkCreateDevice(phys, &device_ci, nullptr, &device) != VK_SUCCESS) {
        MV_LOGE("vkCreateDevice failed");
        return false;
    }
    volkLoadDevice(device);
    vkGetDeviceQueue(device, queue_family, 0, &queue);
    MV_LOGI("Vulkan device ready, PyroWave capable: %d", pyrowave_capable);
    return true;
}

void VkContext::destroy() {
    if (device) vkDestroyDevice(device, nullptr);
    if (instance) vkDestroyInstance(instance, nullptr);
    device = VK_NULL_HANDLE;
    instance = VK_NULL_HANDLE;
}

uint32_t VkContext::find_memory(uint32_t type_bits, VkMemoryPropertyFlags want) const {
    for (uint32_t i = 0; i < mem_props.memoryTypeCount; i++)
        if ((type_bits & (1u << i)) && (mem_props.memoryTypes[i].propertyFlags & want) == want) return i;
    return UINT32_MAX;
}

bool Buffer::create(const VkContext &ctx, VkDeviceSize sz, VkBufferUsageFlags usage, bool host_visible) {
    size = sz;
    VkBufferCreateInfo ci{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
    ci.size = sz;
    ci.usage = usage;
    if (vkCreateBuffer(ctx.device, &ci, nullptr, &buffer) != VK_SUCCESS) return false;
    VkMemoryRequirements req;
    vkGetBufferMemoryRequirements(ctx.device, buffer, &req);
    uint32_t type = UINT32_MAX;
    if (host_visible) {
        // Cached + coherent is best for CPU writes on mobile; fall back to coherent.
        type = ctx.find_memory(req.memoryTypeBits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT |
                                                       VK_MEMORY_PROPERTY_HOST_COHERENT_BIT |
                                                       VK_MEMORY_PROPERTY_HOST_CACHED_BIT);
        if (type == UINT32_MAX)
            type = ctx.find_memory(req.memoryTypeBits,
                                   VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
    } else {
        type = ctx.find_memory(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    }
    if (type == UINT32_MAX) return false;
    VkMemoryAllocateInfo ai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};
    ai.allocationSize = req.size;
    ai.memoryTypeIndex = type;
    if (vkAllocateMemory(ctx.device, &ai, nullptr, &memory) != VK_SUCCESS) return false;
    vkBindBufferMemory(ctx.device, buffer, memory, 0);
    if (host_visible && vkMapMemory(ctx.device, memory, 0, VK_WHOLE_SIZE, 0, &mapped) != VK_SUCCESS) return false;
    return true;
}

void Buffer::destroy(const VkContext &ctx) {
    if (buffer) vkDestroyBuffer(ctx.device, buffer, nullptr);
    if (memory) vkFreeMemory(ctx.device, memory, nullptr);
    *this = {};
}

bool Image::create(const VkContext &ctx, uint32_t w, uint32_t h, VkFormat fmt, VkImageUsageFlags usage,
                   bool with_view, VkImageCreateFlags flags) {
    width = w;
    height = h;
    format = fmt;
    VkImageCreateInfo ci{VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO};
    ci.flags = flags;
    ci.imageType = VK_IMAGE_TYPE_2D;
    ci.format = fmt;
    ci.extent = {w, h, 1};
    ci.mipLevels = 1;
    ci.arrayLayers = 1;
    ci.samples = VK_SAMPLE_COUNT_1_BIT;
    ci.tiling = VK_IMAGE_TILING_OPTIMAL;
    ci.usage = usage;
    ci.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
    if (vkCreateImage(ctx.device, &ci, nullptr, &image) != VK_SUCCESS) return false;
    VkMemoryRequirements req;
    vkGetImageMemoryRequirements(ctx.device, image, &req);
    VkMemoryAllocateInfo ai{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};
    ai.allocationSize = req.size;
    ai.memoryTypeIndex = ctx.find_memory(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (ai.memoryTypeIndex == UINT32_MAX) return false;
    if (vkAllocateMemory(ctx.device, &ai, nullptr, &memory) != VK_SUCCESS) return false;
    vkBindImageMemory(ctx.device, image, memory, 0);
    if (with_view) {
        VkImageViewCreateInfo vi{VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO};
        vi.image = image;
        vi.viewType = VK_IMAGE_VIEW_TYPE_2D;
        vi.format = fmt;
        vi.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        if (vkCreateImageView(ctx.device, &vi, nullptr, &view) != VK_SUCCESS) return false;
    }
    return true;
}

void Image::destroy(const VkContext &ctx) {
    if (view) vkDestroyImageView(ctx.device, view, nullptr);
    if (image) vkDestroyImage(ctx.device, image, nullptr);
    if (memory) vkFreeMemory(ctx.device, memory, nullptr);
    *this = {};
}

}  // namespace inkwire
