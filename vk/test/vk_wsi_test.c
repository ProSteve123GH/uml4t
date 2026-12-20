/*
 * UML4T Vulkan-RPC WSI test (M3a): render a triangle into a real X11 window
 * through the guest ICD and verify the presented pixels with XGetImage.
 *
 * Build inside the guest (needs gcc, libvulkan-dev and libx11-dev):
 *   gcc -O2 -o vk_wsi_test vk_wsi_test.c -lvulkan -lX11
 *
 * Install the ICD JSON + library and start the host daemon, then:
 *   DISPLAY=:0 UML4T_VK_TOKEN=dev ./vk_wsi_test
 *
 * Prints "WSI OK pixel=0x..." and exits 0. The triangle is the same one as in
 * vk_triangle_test.c (embedded SPIR-V, no shader compiler needed): it covers
 * the window center and leaves the corners clear.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <X11/Xlib.h>
#include <X11/Xutil.h>

#include <vulkan/vulkan.h>
#include <vulkan/vulkan_xlib.h>

#define WIDTH 320u
#define HEIGHT 240u
#define FRAMES 10
#define MAX_SWAPCHAIN_IMAGES 4u
#define TEST_FORMAT VK_FORMAT_B8G8R8A8_UNORM
/* X11 TrueColor pixels: red is 0xFF0000 on the default visual. */
#define EXPECTED_PIXEL 0xFF0000ul

/* SPIR-V 1.0, hand assembled (same modules as vk_triangle_test.c). */
static const uint32_t vertex_spv[] = {
    0x07230203, 0x00010000, 0x00000000, 0x0000001D, 0x00000000,
    0x00020011, 0x00000001,                          /* OpCapability Shader */
    0x0003000E, 0x00000000, 0x00000001,              /* OpMemoryModel Logical GLSL450 */
    0x0007000F, 0x00000000, 0x0000000F, 0x6E69616D,  /* OpEntryPoint Vertex %15 "main" */
    0x00000000, 0x00000008, 0x0000000A,
    0x00040005, 0x0000000F, 0x6E69616D, 0x00000000,  /* OpName %15 "main" */
    0x00040047, 0x00000008, 0x0000000B, 0x0000002A,  /* OpDecorate %8 BuiltIn VertexIndex */
    0x00040047, 0x0000000A, 0x0000000B, 0x00000000,  /* OpDecorate %10 BuiltIn Position */
    0x00020013, 0x00000001,                          /* %1 = OpTypeVoid */
    0x00030021, 0x00000002, 0x00000001,              /* %2 = OpTypeFunction %1 */
    0x00030016, 0x00000003, 0x00000020,              /* %3 = OpTypeFloat 32 */
    0x00040015, 0x00000004, 0x00000020, 0x00000001,  /* %4 = OpTypeInt 32 1 */
    0x00040017, 0x00000005, 0x00000003, 0x00000002,  /* %5 = OpTypeVector %3 2 */
    0x00040017, 0x00000006, 0x00000003, 0x00000004,  /* %6 = OpTypeVector %3 4 */
    0x00040020, 0x00000007, 0x00000001, 0x00000004,  /* %7 = OpTypePointer Input %4 */
    0x0004003B, 0x00000007, 0x00000008, 0x00000001,  /* %8 = OpVariable %7 Input */
    0x00040020, 0x00000009, 0x00000003, 0x00000006,  /* %9 = OpTypePointer Output %6 */
    0x0004003B, 0x00000009, 0x0000000A, 0x00000003,  /* %10 = OpVariable %9 Output */
    0x0004002B, 0x00000004, 0x0000000B, 0x00000001,  /* %11 = OpConstant %4 1 */
    0x0004002B, 0x00000003, 0x0000000C, 0x3F000000,  /* %12 = OpConstant %3 0.5 */
    0x0004002B, 0x00000003, 0x0000000D, 0x3F800000,  /* %13 = OpConstant %3 1.0 */
    0x0004002B, 0x00000003, 0x0000000E, 0x00000000,  /* %14 = OpConstant %3 0.0 */
    0x00050036, 0x00000001, 0x0000000F, 0x00000000,  /* %15 = OpFunction %1 None %2 */
    0x00000002,
    0x000200F8, 0x00000010,                          /* %16 = OpLabel */
    0x0004003D, 0x00000004, 0x00000011, 0x00000008,  /* %17 = OpLoad %4 %8 */
    0x000500C7, 0x00000004, 0x00000012, 0x00000011,  /* %18 = OpBitwiseAnd %4 %17 %11 */
    0x0000000B,
    0x0004006F, 0x00000003, 0x00000013, 0x00000012,  /* %19 = OpConvertSToF %3 %18 */
    0x00050083, 0x00000003, 0x00000014, 0x00000013,  /* %20 = OpFSub %3 %19 %12 */
    0x0000000C,
    0x000500C2, 0x00000004, 0x00000015, 0x00000011,  /* %21 = OpShiftRightLogical %4 %17 %11 */
    0x0000000B,
    0x0004006F, 0x00000003, 0x00000016, 0x00000015,  /* %22 = OpConvertSToF %3 %21 */
    0x00050083, 0x00000003, 0x00000017, 0x0000000D,  /* %23 = OpFSub %3 %13 %22 */
    0x00000016,
    0x00050085, 0x00000003, 0x00000018, 0x00000014,  /* %24 = OpFMul %3 %20 %23 */
    0x00000017,
    0x00050083, 0x00000003, 0x00000019, 0x00000016,  /* %25 = OpFSub %3 %22 %12 */
    0x0000000C,
    0x00050050, 0x00000005, 0x0000001A, 0x00000018,  /* %26 = OpCompositeConstruct %5 %24 %25 */
    0x00000019,
    0x00060050, 0x00000006, 0x0000001B, 0x0000001A,  /* %27 = OpCompositeConstruct %6 %26 %14 %13 */
    0x0000000E, 0x0000000D,
    0x0003003E, 0x0000000A, 0x0000001B,              /* OpStore %10 %27 */
    0x000100FD,                                     /* OpReturn */
    0x00010038,                                     /* OpFunctionEnd */
};

static const uint32_t fragment_spv[] = {
    0x07230203, 0x00010000, 0x00000000, 0x0000000C, 0x00000000,
    0x00020011, 0x00000001,                          /* OpCapability Shader */
    0x0003000E, 0x00000000, 0x00000001,              /* OpMemoryModel Logical GLSL450 */
    0x0006000F, 0x00000004, 0x0000000A, 0x6E69616D,  /* OpEntryPoint Fragment %10 "main" */
    0x00000000, 0x00000006,
    0x00030010, 0x0000000A, 0x00000007,              /* OpExecutionMode %10 OriginUpperLeft */
    0x00040005, 0x0000000A, 0x6E69616D, 0x00000000,  /* OpName %10 "main" */
    0x00040047, 0x00000006, 0x0000001E, 0x00000000,  /* OpDecorate %6 Location 0 */
    0x00020013, 0x00000001,                          /* %1 = OpTypeVoid */
    0x00030021, 0x00000002, 0x00000001,              /* %2 = OpTypeFunction %1 */
    0x00030016, 0x00000003, 0x00000020,              /* %3 = OpTypeFloat 32 */
    0x00040017, 0x00000004, 0x00000003, 0x00000004,  /* %4 = OpTypeVector %3 4 */
    0x00040020, 0x00000005, 0x00000003, 0x00000004,  /* %5 = OpTypePointer Output %4 */
    0x0004003B, 0x00000005, 0x00000006, 0x00000003,  /* %6 = OpVariable %5 Output */
    0x0004002B, 0x00000003, 0x00000007, 0x3F800000,  /* %7 = OpConstant %3 1.0 */
    0x0004002B, 0x00000003, 0x00000008, 0x00000000,  /* %8 = OpConstant %3 0.0 */
    0x0007002C, 0x00000004, 0x00000009, 0x00000007,  /* %9 = OpConstantComposite %4 %7 %8 %8 %7 */
    0x00000008, 0x00000008, 0x00000007,
    0x00050036, 0x00000001, 0x0000000A, 0x00000000,  /* %10 = OpFunction %1 None %2 */
    0x00000002,
    0x000200F8, 0x0000000B,                          /* %11 = OpLabel */
    0x0003003E, 0x00000006, 0x00000009,              /* OpStore %6 %9 */
    0x000100FD,                                     /* OpReturn */
    0x00010038,                                     /* OpFunctionEnd */
};

/* ------------------------------------------------------------------------- */

static Display *display = NULL;
static Window window = 0;
static VkInstance instance = VK_NULL_HANDLE;
static VkDevice device = VK_NULL_HANDLE;
static VkSurfaceKHR surface = VK_NULL_HANDLE;
static VkSwapchainKHR swapchain = VK_NULL_HANDLE;
static VkRenderPass render_pass = VK_NULL_HANDLE;
static VkShaderModule vertex_shader = VK_NULL_HANDLE;
static VkShaderModule fragment_shader = VK_NULL_HANDLE;
static VkPipelineLayout pipeline_layout = VK_NULL_HANDLE;
static VkPipeline pipeline = VK_NULL_HANDLE;
static VkCommandPool pool = VK_NULL_HANDLE;
static VkCommandBuffer cmd = VK_NULL_HANDLE;
static VkImageView views[MAX_SWAPCHAIN_IMAGES] = {0};
static VkFramebuffer framebuffers[MAX_SWAPCHAIN_IMAGES] = {0};
static uint32_t image_count = 0;
static PFN_vkDestroySurfaceKHR p_destroy_surface = NULL;
static PFN_vkDestroySwapchainKHR p_destroy_swapchain = NULL;

static void cleanup(void) {
    if (device) {
        vkDeviceWaitIdle(device);
        if (cmd && pool) {
            vkFreeCommandBuffers(device, pool, 1, &cmd);
        }
        if (pool) {
            vkDestroyCommandPool(device, pool, NULL);
        }
        if (pipeline) {
            vkDestroyPipeline(device, pipeline, NULL);
        }
        if (pipeline_layout) {
            vkDestroyPipelineLayout(device, pipeline_layout, NULL);
        }
        if (vertex_shader) {
            vkDestroyShaderModule(device, vertex_shader, NULL);
        }
        if (fragment_shader) {
            vkDestroyShaderModule(device, fragment_shader, NULL);
        }
        if (render_pass) {
            vkDestroyRenderPass(device, render_pass, NULL);
        }
        for (uint32_t i = 0; i < image_count; i++) {
            if (framebuffers[i]) {
                vkDestroyFramebuffer(device, framebuffers[i], NULL);
            }
            if (views[i]) {
                vkDestroyImageView(device, views[i], NULL);
            }
        }
    }
    if (swapchain && p_destroy_swapchain) {
        p_destroy_swapchain(device, swapchain, NULL);
    }
    if (surface && p_destroy_surface) {
        p_destroy_surface(instance, surface, NULL);
    }
    if (device) {
        vkDestroyDevice(device, NULL);
    }
    if (instance) {
        vkDestroyInstance(instance, NULL);
    }
    if (window && display) {
        XDestroyWindow(display, window);
    }
    if (display) {
        XCloseDisplay(display);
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
    const char *extensions[] = {VK_KHR_SURFACE_EXTENSION_NAME,
                                VK_KHR_XLIB_SURFACE_EXTENSION_NAME};
    VkPhysicalDevice physical = VK_NULL_HANDLE;
    VkQueueFamilyProperties families[16];
    uint32_t family_count = 16;
    uint32_t family = 0;
    VkDeviceQueueCreateInfo queue_info = {0};
    VkDeviceCreateInfo device_info = {0};
    const char *device_extensions[] = {VK_KHR_SWAPCHAIN_EXTENSION_NAME};
    VkQueue queue = VK_NULL_HANDLE;
    float priority = 1.0f;
    PFN_vkCreateXlibSurfaceKHR p_create_xlib_surface;
    PFN_vkGetPhysicalDeviceSurfaceSupportKHR p_surface_support;
    PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR p_surface_caps;
    PFN_vkGetPhysicalDeviceSurfaceFormatsKHR p_surface_formats;
    PFN_vkGetPhysicalDeviceSurfacePresentModesKHR p_surface_present_modes;
    PFN_vkCreateSwapchainKHR p_create_swapchain;
    PFN_vkGetSwapchainImagesKHR p_get_swapchain_images;
    PFN_vkAcquireNextImageKHR p_acquire;
    PFN_vkQueuePresentKHR p_present;
    VkBool32 supported = VK_FALSE;
    VkSurfaceCapabilitiesKHR caps;
    VkSurfaceFormatKHR surface_format = {0};
    uint32_t format_count = 1;
    uint32_t present_mode_count = 1;
    VkPresentModeKHR present_mode = VK_PRESENT_MODE_FIFO_KHR;
    VkSwapchainCreateInfoKHR swapchain_info = {0};
    VkImage images[MAX_SWAPCHAIN_IMAGES] = {0};
    int frame;
    unsigned long pixel = 0;
    int status = 0;

    display = XOpenDisplay(NULL);
    if (!display) {
        fprintf(stderr, "cannot open display\n");
        return 1;
    }
    window = XCreateSimpleWindow(display, RootWindow(display, DefaultScreen(display)),
                                 0, 0, WIDTH, HEIGHT, 0,
                                 BlackPixel(display, DefaultScreen(display)),
                                 WhitePixel(display, DefaultScreen(display)));
    XStoreName(display, window, "uml4t vk_wsi_test");
    XSelectInput(display, window, ExposureMask | StructureNotifyMask);
    XMapWindow(display, window);
    /* Wait until the window is viewable so XGetImage/XPutImage work. */
    for (;;) {
        XEvent event;

        XNextEvent(display, &event);
        if (event.type == MapNotify) {
            break;
        }
    }
    XSync(display, False);

    app.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
    app.pApplicationName = "vk_wsi_test";
    app.applicationVersion = VK_MAKE_VERSION(1, 0, 0);
    app.pEngineName = "uml4t";
    app.engineVersion = VK_MAKE_VERSION(1, 0, 0);
    app.apiVersion = VK_API_VERSION_1_0;
    instance_info.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    instance_info.pApplicationInfo = &app;
    instance_info.enabledExtensionCount = 2;
    instance_info.ppEnabledExtensionNames = extensions;
    CHECK(vkCreateInstance(&instance_info, NULL, &instance));

    p_create_xlib_surface =
        (PFN_vkCreateXlibSurfaceKHR)vkGetInstanceProcAddr(instance, "vkCreateXlibSurfaceKHR");
    p_destroy_surface =
        (PFN_vkDestroySurfaceKHR)vkGetInstanceProcAddr(instance, "vkDestroySurfaceKHR");
    p_surface_support = (PFN_vkGetPhysicalDeviceSurfaceSupportKHR)vkGetInstanceProcAddr(
        instance, "vkGetPhysicalDeviceSurfaceSupportKHR");
    p_surface_caps = (PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR)vkGetInstanceProcAddr(
        instance, "vkGetPhysicalDeviceSurfaceCapabilitiesKHR");
    p_surface_formats = (PFN_vkGetPhysicalDeviceSurfaceFormatsKHR)vkGetInstanceProcAddr(
        instance, "vkGetPhysicalDeviceSurfaceFormatsKHR");
    p_surface_present_modes =
        (PFN_vkGetPhysicalDeviceSurfacePresentModesKHR)vkGetInstanceProcAddr(
            instance, "vkGetPhysicalDeviceSurfacePresentModesKHR");
    if (!p_create_xlib_surface || !p_destroy_surface || !p_surface_support ||
        !p_surface_caps || !p_surface_formats || !p_surface_present_modes) {
        fprintf(stderr, "missing WSI instance entry points\n");
        cleanup();
        return 1;
    }

    {
        uint32_t count = 1;

        CHECK(vkEnumeratePhysicalDevices(instance, &count, &physical));
    }
    vkGetPhysicalDeviceQueueFamilyProperties(physical, &family_count, families);
    for (uint32_t i = 0; i < family_count; i++) {
        if (families[i].queueFlags & VK_QUEUE_GRAPHICS_BIT) {
            family = i;
            break;
        }
    }
    queue_info.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO;
    queue_info.queueFamilyIndex = family;
    queue_info.queueCount = 1;
    queue_info.pQueuePriorities = &priority;
    device_info.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO;
    device_info.queueCreateInfoCount = 1;
    device_info.pQueueCreateInfos = &queue_info;
    device_info.enabledExtensionCount = 1;
    device_info.ppEnabledExtensionNames = device_extensions;
    CHECK(vkCreateDevice(physical, &device_info, NULL, &device));
    vkGetDeviceQueue(device, family, 0, &queue);

    p_create_swapchain =
        (PFN_vkCreateSwapchainKHR)vkGetDeviceProcAddr(device, "vkCreateSwapchainKHR");
    p_destroy_swapchain =
        (PFN_vkDestroySwapchainKHR)vkGetDeviceProcAddr(device, "vkDestroySwapchainKHR");
    p_get_swapchain_images =
        (PFN_vkGetSwapchainImagesKHR)vkGetDeviceProcAddr(device, "vkGetSwapchainImagesKHR");
    p_acquire = (PFN_vkAcquireNextImageKHR)vkGetDeviceProcAddr(device, "vkAcquireNextImageKHR");
    p_present = (PFN_vkQueuePresentKHR)vkGetDeviceProcAddr(device, "vkQueuePresentKHR");
    if (!p_create_swapchain || !p_destroy_swapchain || !p_get_swapchain_images ||
        !p_acquire || !p_present) {
        fprintf(stderr, "missing WSI device entry points\n");
        cleanup();
        return 1;
    }

    {
        VkXlibSurfaceCreateInfoKHR info = {0};

        info.sType = VK_STRUCTURE_TYPE_XLIB_SURFACE_CREATE_INFO_KHR;
        info.dpy = display;
        info.window = window;
        CHECK(p_create_xlib_surface(instance, &info, NULL, &surface));
    }

    CHECK(p_surface_support(physical, family, surface, &supported));
    if (!supported) {
        fprintf(stderr, "queue family %u cannot present\n", family);
        cleanup();
        return 1;
    }
    CHECK(p_surface_caps(physical, surface, &caps));
    CHECK(p_surface_formats(physical, surface, &format_count, &surface_format));
    {
        /* The ICD may offer more present modes than this one-element array:
         * VK_INCOMPLETE is a successful partial enumeration. */
        VkResult modes = p_surface_present_modes(physical, surface,
                                                 &present_mode_count, &present_mode);

        if (modes != VK_SUCCESS && modes != VK_INCOMPLETE) {
            CHECK(modes);
        }
    }
    if (format_count < 1 || present_mode_count < 1 ||
        caps.currentExtent.width != WIDTH || caps.currentExtent.height != HEIGHT) {
        fprintf(stderr, "unexpected surface data\n");
        cleanup();
        return 1;
    }

    swapchain_info.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR;
    swapchain_info.surface = surface;
    swapchain_info.minImageCount = caps.minImageCount + 1;
    if (caps.maxImageCount && swapchain_info.minImageCount > caps.maxImageCount) {
        swapchain_info.minImageCount = caps.maxImageCount;
    }
    swapchain_info.imageFormat = surface_format.format;
    swapchain_info.imageColorSpace = surface_format.colorSpace;
    swapchain_info.imageExtent = caps.currentExtent;
    swapchain_info.imageArrayLayers = 1;
    swapchain_info.imageUsage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
    swapchain_info.imageSharingMode = VK_SHARING_MODE_EXCLUSIVE;
    swapchain_info.preTransform = caps.currentTransform;
    swapchain_info.compositeAlpha = VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR;
    swapchain_info.presentMode = VK_PRESENT_MODE_FIFO_KHR;
    swapchain_info.clipped = VK_TRUE;
    CHECK(p_create_swapchain(device, &swapchain_info, NULL, &swapchain));
    CHECK(p_get_swapchain_images(device, swapchain, &image_count, NULL));
    if (image_count < 2 || image_count > MAX_SWAPCHAIN_IMAGES) {
        fprintf(stderr, "unexpected swapchain image count %u\n", image_count);
        cleanup();
        return 1;
    }
    CHECK(p_get_swapchain_images(device, swapchain, &image_count, images));

    for (uint32_t i = 0; i < image_count; i++) {
        VkImageViewCreateInfo view_info = {0};

        view_info.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
        view_info.image = images[i];
        view_info.viewType = VK_IMAGE_VIEW_TYPE_2D;
        view_info.format = surface_format.format;
        view_info.subresourceRange.aspectMask = VK_IMAGE_ASPECT_COLOR_BIT;
        view_info.subresourceRange.levelCount = 1;
        view_info.subresourceRange.layerCount = 1;
        CHECK(vkCreateImageView(device, &view_info, NULL, &views[i]));
    }

    {
        VkAttachmentDescription attachment = {0};
        VkAttachmentReference color_reference = {0};
        VkSubpassDescription subpass = {0};
        VkRenderPassCreateInfo info = {0};

        attachment.format = surface_format.format;
        attachment.samples = VK_SAMPLE_COUNT_1_BIT;
        attachment.loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR;
        attachment.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
        attachment.stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE;
        attachment.stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE;
        attachment.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        attachment.finalLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
        color_reference.attachment = 0;
        color_reference.layout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
        subpass.pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS;
        subpass.colorAttachmentCount = 1;
        subpass.pColorAttachments = &color_reference;
        info.sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO;
        info.attachmentCount = 1;
        info.pAttachments = &attachment;
        info.subpassCount = 1;
        info.pSubpasses = &subpass;
        CHECK(vkCreateRenderPass(device, &info, NULL, &render_pass));
    }

    for (uint32_t i = 0; i < image_count; i++) {
        VkFramebufferCreateInfo info = {0};

        info.sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO;
        info.renderPass = render_pass;
        info.attachmentCount = 1;
        info.pAttachments = &views[i];
        info.width = WIDTH;
        info.height = HEIGHT;
        info.layers = 1;
        CHECK(vkCreateFramebuffer(device, &info, NULL, &framebuffers[i]));
    }

    {
        VkShaderModuleCreateInfo info = {0};

        info.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO;
        info.codeSize = sizeof vertex_spv;
        info.pCode = vertex_spv;
        CHECK(vkCreateShaderModule(device, &info, NULL, &vertex_shader));
        info.codeSize = sizeof fragment_spv;
        info.pCode = fragment_spv;
        CHECK(vkCreateShaderModule(device, &info, NULL, &fragment_shader));
    }

    {
        VkPipelineLayoutCreateInfo info = {0};

        info.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO;
        CHECK(vkCreatePipelineLayout(device, &info, NULL, &pipeline_layout));
    }

    {
        VkPipelineShaderStageCreateInfo stages[2] = {{0}};
        VkPipelineVertexInputStateCreateInfo vertex_input = {0};
        VkPipelineInputAssemblyStateCreateInfo input_assembly = {0};
        VkPipelineViewportStateCreateInfo viewport_state = {0};
        VkPipelineRasterizationStateCreateInfo rasterization = {0};
        VkPipelineMultisampleStateCreateInfo multisample = {0};
        VkPipelineColorBlendAttachmentState blend_attachment = {0};
        VkPipelineColorBlendStateCreateInfo color_blend = {0};
        VkDynamicState dynamic_states[2] = {VK_DYNAMIC_STATE_VIEWPORT,
                                           VK_DYNAMIC_STATE_SCISSOR};
        VkPipelineDynamicStateCreateInfo dynamic = {0};
        VkGraphicsPipelineCreateInfo info = {0};

        stages[0].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
        stages[0].stage = VK_SHADER_STAGE_VERTEX_BIT;
        stages[0].module = vertex_shader;
        stages[0].pName = "main";
        stages[1].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
        stages[1].stage = VK_SHADER_STAGE_FRAGMENT_BIT;
        stages[1].module = fragment_shader;
        stages[1].pName = "main";
        vertex_input.sType =
            VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO;
        input_assembly.sType =
            VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO;
        input_assembly.topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST;
        viewport_state.sType =
            VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO;
        viewport_state.viewportCount = 1;
        viewport_state.scissorCount = 1;
        rasterization.sType =
            VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO;
        rasterization.polygonMode = VK_POLYGON_MODE_FILL;
        rasterization.cullMode = VK_CULL_MODE_NONE;
        rasterization.frontFace = VK_FRONT_FACE_COUNTER_CLOCKWISE;
        rasterization.lineWidth = 1.0f;
        multisample.sType =
            VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO;
        multisample.rasterizationSamples = VK_SAMPLE_COUNT_1_BIT;
        blend_attachment.colorWriteMask = 0xf;
        color_blend.sType =
            VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO;
        color_blend.attachmentCount = 1;
        color_blend.pAttachments = &blend_attachment;
        dynamic.sType = VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO;
        dynamic.dynamicStateCount = 2;
        dynamic.pDynamicStates = dynamic_states;
        info.sType = VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO;
        info.stageCount = 2;
        info.pStages = stages;
        info.pVertexInputState = &vertex_input;
        info.pInputAssemblyState = &input_assembly;
        info.pViewportState = &viewport_state;
        info.pRasterizationState = &rasterization;
        info.pMultisampleState = &multisample;
        info.pColorBlendState = &color_blend;
        info.pDynamicState = &dynamic;
        info.layout = pipeline_layout;
        info.renderPass = render_pass;
        info.subpass = 0;
        CHECK(vkCreateGraphicsPipelines(device, VK_NULL_HANDLE, 1, &info, NULL,
                                        &pipeline));
    }

    {
        VkCommandPoolCreateInfo pool_info = {0};
        VkCommandBufferAllocateInfo allocate_info = {0};

        pool_info.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
        pool_info.queueFamilyIndex = family;
        CHECK(vkCreateCommandPool(device, &pool_info, NULL, &pool));
        allocate_info.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
        allocate_info.commandPool = pool;
        allocate_info.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
        allocate_info.commandBufferCount = 1;
        CHECK(vkAllocateCommandBuffers(device, &allocate_info, &cmd));
    }

    for (frame = 0; frame < FRAMES; frame++) {
        uint32_t index = 0;
        VkCommandBufferBeginInfo begin_info = {0};
        VkClearValue clear = {0};
        VkRenderPassBeginInfo pass_info = {0};
        VkViewport viewport = {0};
        VkRect2D scissor = {{0, 0}, {WIDTH, HEIGHT}};
        VkSubmitInfo submit_info = {0};
        VkPresentInfoKHR present_info = {0};

        CHECK(p_acquire(device, swapchain, UINT64_MAX, VK_NULL_HANDLE,
                        VK_NULL_HANDLE, &index));
        if (index >= image_count) {
            fprintf(stderr, "acquire returned index %u\n", index);
            cleanup();
            return 1;
        }
        begin_info.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
        begin_info.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
        CHECK(vkBeginCommandBuffer(cmd, &begin_info));
        clear.color.float32[3] = 1.0f; /* opaque black */
        pass_info.sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO;
        pass_info.renderPass = render_pass;
        pass_info.framebuffer = framebuffers[index];
        pass_info.renderArea.extent.width = WIDTH;
        pass_info.renderArea.extent.height = HEIGHT;
        pass_info.clearValueCount = 1;
        pass_info.pClearValues = &clear;
        vkCmdBeginRenderPass(cmd, &pass_info, VK_SUBPASS_CONTENTS_INLINE);
        vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, pipeline);
        viewport.width = WIDTH;
        viewport.height = HEIGHT;
        viewport.maxDepth = 1.0f;
        vkCmdSetViewport(cmd, 0, 1, &viewport);
        vkCmdSetScissor(cmd, 0, 1, &scissor);
        vkCmdDraw(cmd, 3, 1, 0, 0);
        vkCmdEndRenderPass(cmd);
        CHECK(vkEndCommandBuffer(cmd));
        submit_info.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
        submit_info.commandBufferCount = 1;
        submit_info.pCommandBuffers = &cmd;
        CHECK(vkQueueSubmit(queue, 1, &submit_info, VK_NULL_HANDLE));
        present_info.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR;
        present_info.swapchainCount = 1;
        present_info.pSwapchains = &swapchain;
        present_info.pImageIndices = &index;
        CHECK(p_present(queue, &present_info));
    }

    {
        XImage *image;

        XSync(display, False);
        image = XGetImage(display, window, 0, 0, WIDTH, HEIGHT, AllPlanes, ZPixmap);
        if (!image) {
            fprintf(stderr, "XGetImage failed\n");
            cleanup();
            return 1;
        }
        pixel = XGetPixel(image, WIDTH / 2, 120) & 0xFFFFFFul;
        XDestroyImage(image);
    }
    printf("WSI OK pixel=0x%06lx\n", pixel);
    if (pixel != EXPECTED_PIXEL) {
        fprintf(stderr, "expected pixel=0x%06lx\n", EXPECTED_PIXEL);
        status = 1;
    }
    cleanup();
    return status;
}
