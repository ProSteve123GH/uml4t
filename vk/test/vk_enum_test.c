/*
 * UML4T Vulkan-RPC smoke test: create an instance, enumerate physical
 * devices and print their names/API versions.
 *
 * Build inside the guest:
 *   gcc -O2 -o vk_enum_test vk_enum_test.c -lvulkan
 *
 * Install the ICD JSON + library first (see uml4t_icd.c) and start the host
 * daemon (`uml4t __vk-daemon --port 9500 --token dev`), then:
 *   UML4T_VK_TOKEN=dev ./vk_enum_test
 *
 * Exits 0 when at least one physical device is visible.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <vulkan/vulkan.h>

static void print_version(uint32_t version) {
    printf("%u.%u.%u", version >> 22, (version >> 12) & 0x3ff, version & 0xfff);
}

int main(void) {
    VkApplicationInfo app = {0};
    VkInstanceCreateInfo create = {0};
    VkInstance instance = VK_NULL_HANDLE;
    VkPhysicalDevice *devices = NULL;
    uint32_t count = 0;
    VkResult result;

    app.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
    app.pApplicationName = "vk_enum_test";
    app.applicationVersion = VK_MAKE_VERSION(1, 0, 0);
    app.pEngineName = "uml4t";
    app.engineVersion = VK_MAKE_VERSION(1, 0, 0);
    app.apiVersion = VK_API_VERSION_1_0;

    create.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    create.pApplicationInfo = &app;

    result = vkCreateInstance(&create, NULL, &instance);
    if (result != VK_SUCCESS) {
        fprintf(stderr, "vkCreateInstance failed: %d\n", (int)result);
        return 1;
    }

    result = vkEnumeratePhysicalDevices(instance, &count, NULL);
    if ((result != VK_SUCCESS && result != VK_INCOMPLETE) || count == 0) {
        fprintf(stderr, "no physical devices (result %d, count %u)\n", (int)result,
                count);
        vkDestroyInstance(instance, NULL);
        return 1;
    }

    devices = calloc(count, sizeof *devices);
    if (!devices) {
        vkDestroyInstance(instance, NULL);
        return 1;
    }
    result = vkEnumeratePhysicalDevices(instance, &count, devices);
    if (result != VK_SUCCESS && result != VK_INCOMPLETE) {
        fprintf(stderr, "vkEnumeratePhysicalDevices failed: %d\n", (int)result);
        free(devices);
        vkDestroyInstance(instance, NULL);
        return 1;
    }

    for (uint32_t i = 0; i < count; i++) {
        VkPhysicalDeviceProperties props;

        vkGetPhysicalDeviceProperties(devices[i], &props);
        printf("device %u: %s (api ", i, props.deviceName);
        print_version(props.apiVersion);
        printf(", vendor 0x%04x)\n", props.vendorID);
    }

    free(devices);
    vkDestroyInstance(instance, NULL);
    return 0;
}
