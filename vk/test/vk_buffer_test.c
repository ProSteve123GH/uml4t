/*
 * UML4T Vulkan-RPC buffer smoke test (M2a): create an instance, a device,
 * allocate 4096 bytes, create and bind a buffer, fill it with 0x5A5A5A5A
 * through a command buffer, map it back and verify every byte.
 *
 * Build inside the guest:
 *   gcc -O2 -o vk_buffer_test vk_buffer_test.c -lvulkan
 *
 * Install the ICD JSON + library first (see uml4t_icd.c) and start the host
 * daemon (`uml4t __vk-daemon --port 9500 --token dev`), then:
 *   UML4T_VK_TOKEN=dev ./vk_buffer_test
 *
 * Prints "buffer fill/readback OK" and exits 0 on success.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <vulkan/vulkan.h>

#define BUFFER_SIZE 4096u
#define FILL_PATTERN 0x5A5A5A5Au

static VkInstance instance = VK_NULL_HANDLE;
static VkDevice device = VK_NULL_HANDLE;
static VkDeviceMemory memory = VK_NULL_HANDLE;
static VkBuffer buffer = VK_NULL_HANDLE;
static VkCommandPool pool = VK_NULL_HANDLE;
static VkCommandBuffer cmd = VK_NULL_HANDLE;
static void *mapped = NULL;

static void cleanup(void) {
    if (mapped && device && memory) {
        vkUnmapMemory(device, memory);
        mapped = NULL;
    }
    if (device && cmd && pool) {
        vkFreeCommandBuffers(device, pool, 1, &cmd);
        cmd = VK_NULL_HANDLE;
    }
    if (device && pool) {
        vkDestroyCommandPool(device, pool, NULL);
        pool = VK_NULL_HANDLE;
    }
    if (device && buffer) {
        vkDestroyBuffer(device, buffer, NULL);
        buffer = VK_NULL_HANDLE;
    }
    if (device && memory) {
        vkFreeMemory(device, memory, NULL);
        memory = VK_NULL_HANDLE;
    }
    if (device) {
        vkDestroyDevice(device, NULL);
        device = VK_NULL_HANDLE;
    }
    if (instance) {
        vkDestroyInstance(instance, NULL);
        instance = VK_NULL_HANDLE;
    }
}

#define CHECK(expr)                                                          \
    do {                                                                     \
        VkResult check_result = (expr);                                       \
        if (check_result != VK_SUCCESS) {                                     \
            fprintf(stderr, "%s failed: %d\n", #expr, (int)check_result);     \
            cleanup();                                                       \
            return 1;                                                        \
        }                                                                    \
    } while (0)

int main(void) {
    VkApplicationInfo app = {0};
    VkInstanceCreateInfo instance_info = {0};
    VkPhysicalDevice physical = VK_NULL_HANDLE;
    VkPhysicalDeviceMemoryProperties memory_properties;
    VkQueueFamilyProperties *families = NULL;
    uint32_t family_count = 0;
    uint32_t family = 0;
    uint32_t type_index = 0;
    int have_type = 0;
    VkDeviceQueueCreateInfo queue_info = {0};
    VkDeviceCreateInfo device_info = {0};
    VkQueue queue = VK_NULL_HANDLE;
    VkMemoryAllocateInfo allocate_info = {0};
    VkBufferCreateInfo buffer_info = {0};
    VkMemoryRequirements requirements;
    VkCommandPoolCreateInfo pool_info = {0};
    VkCommandBufferAllocateInfo cmd_info = {0};
    VkCommandBufferBeginInfo begin_info = {0};
    VkSubmitInfo submit_info = {0};
    float priority = 1.0f;
    uint32_t count = 0;

    app.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
    app.pApplicationName = "vk_buffer_test";
    app.applicationVersion = VK_MAKE_VERSION(1, 0, 0);
    app.pEngineName = "uml4t";
    app.engineVersion = VK_MAKE_VERSION(1, 0, 0);
    app.apiVersion = VK_API_VERSION_1_0;
    instance_info.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    instance_info.pApplicationInfo = &app;
    CHECK(vkCreateInstance(&instance_info, NULL, &instance));

    count = 1;
    CHECK(vkEnumeratePhysicalDevices(instance, &count, &physical));

    vkGetPhysicalDeviceMemoryProperties(physical, &memory_properties);
    for (uint32_t i = 0; i < memory_properties.memoryTypeCount; i++) {
        VkMemoryPropertyFlags flags = memory_properties.memoryTypes[i].propertyFlags;

        if ((flags & (VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT |
                     VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)) ==
            (VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT |
             VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)) {
            type_index = i;
            have_type = 1;
            break;
        }
    }
    if (!have_type) {
        for (uint32_t i = 0; i < memory_properties.memoryTypeCount; i++) {
            if (memory_properties.memoryTypes[i].propertyFlags &
                VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT) {
                type_index = i;
                have_type = 1;
                break;
            }
        }
    }
    if (!have_type) {
        fprintf(stderr, "no host-visible memory type\n");
        cleanup();
        return 1;
    }

    vkGetPhysicalDeviceQueueFamilyProperties(physical, &family_count, NULL);
    families = calloc(family_count, sizeof *families);
    if (!families) {
        cleanup();
        return 1;
    }
    vkGetPhysicalDeviceQueueFamilyProperties(physical, &family_count, families);
    for (uint32_t i = 0; i < family_count; i++) {
        if (families[i].queueFlags & (VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT)) {
            family = i;
            break;
        }
    }
    free(families);

    queue_info.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO;
    queue_info.queueFamilyIndex = family;
    queue_info.queueCount = 1;
    queue_info.pQueuePriorities = &priority;
    device_info.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO;
    device_info.queueCreateInfoCount = 1;
    device_info.pQueueCreateInfos = &queue_info;
    CHECK(vkCreateDevice(physical, &device_info, NULL, &device));
    vkGetDeviceQueue(device, family, 0, &queue);

    allocate_info.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    allocate_info.allocationSize = BUFFER_SIZE;
    allocate_info.memoryTypeIndex = type_index;
    CHECK(vkAllocateMemory(device, &allocate_info, NULL, &memory));

    buffer_info.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
    buffer_info.size = BUFFER_SIZE;
    buffer_info.usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT |
                        VK_BUFFER_USAGE_TRANSFER_SRC_BIT |
                        VK_BUFFER_USAGE_TRANSFER_DST_BIT;
    CHECK(vkCreateBuffer(device, &buffer_info, NULL, &buffer));
    vkGetBufferMemoryRequirements(device, buffer, &requirements);
    if (requirements.size > BUFFER_SIZE) {
        fprintf(stderr, "buffer needs %llu bytes, only %u allocated\n",
                (unsigned long long)requirements.size, BUFFER_SIZE);
        cleanup();
        return 1;
    }
    CHECK(vkBindBufferMemory(device, buffer, memory, 0));

    pool_info.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
    pool_info.queueFamilyIndex = family;
    CHECK(vkCreateCommandPool(device, &pool_info, NULL, &pool));

    cmd_info.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
    cmd_info.commandPool = pool;
    cmd_info.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
    cmd_info.commandBufferCount = 1;
    CHECK(vkAllocateCommandBuffers(device, &cmd_info, &cmd));

    begin_info.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
    begin_info.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
    CHECK(vkBeginCommandBuffer(cmd, &begin_info));
    vkCmdFillBuffer(cmd, buffer, 0, BUFFER_SIZE, FILL_PATTERN);
    CHECK(vkEndCommandBuffer(cmd));

    submit_info.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
    submit_info.commandBufferCount = 1;
    submit_info.pCommandBuffers = &cmd;
    CHECK(vkQueueSubmit(queue, 1, &submit_info, VK_NULL_HANDLE));
    CHECK(vkQueueWaitIdle(queue));

    CHECK(vkMapMemory(device, memory, 0, BUFFER_SIZE, 0, &mapped));
    for (uint32_t i = 0; i < BUFFER_SIZE; i++) {
        if (((const unsigned char *)mapped)[i] != (FILL_PATTERN & 0xFFu)) {
            fprintf(stderr, "readback mismatch at byte %u: 0x%02x\n", i,
                    ((const unsigned char *)mapped)[i]);
            cleanup();
            return 1;
        }
    }

    printf("buffer fill/readback OK\n");
    cleanup();
    return 0;
}
