/*
 * UML4T Vulkan-RPC triangle test (M2b): render a 64x64 offscreen triangle
 * through the guest ICD, read the image back into a buffer and check one
 * pixel inside the triangle and one corner pixel.
 *
 * Build inside the guest:
 *   gcc -O2 -o vk_triangle_test vk_triangle_test.c -lvulkan
 *
 * Install the ICD JSON + library first (see uml4t_icd.c) and start the host
 * daemon (`uml4t __vk-daemon --port 9500 --token dev`), then:
 *   UML4T_VK_TOKEN=dev ./vk_triangle_test
 *
 * Prints "triangle OK pixel(32,32)=0x... corner=0x..." and exits 0.
 *
 * No shader compiler is needed: the two SPIR-V modules are embedded below.
 * Their GLSL sources are:
 *
 *   vertex:
 *     #version 450
 *     void main() {
 *         float a = float(gl_VertexIndex & 1);
 *         float b = float(gl_VertexIndex >> 1);
 *         vec2 p = vec2((a - 0.5) * (1.0 - b), b - 0.5);
 *         gl_Position = vec4(p, 0.0, 1.0);
 *     }
 *
 *   fragment:
 *     #version 450
 *     layout(location = 0) out vec4 color;
 *     void main() { color = vec4(1.0, 0.0, 0.0, 1.0); }
 *
 * The triangle is (-0.5,-0.5), (0.5,-0.5), (0,0.5) in NDC, so the center pixel
 * is covered and the (0,0) corner is not.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <vulkan/vulkan.h>

#define WIDTH 64u
#define HEIGHT 64u
#define TEST_FORMAT VK_FORMAT_R8G8B8A8_UNORM
/* R8G8B8A8_UNORM little-endian words: red (1,0,0,1) and opaque black. */
#define EXPECTED_PIXEL 0xFF0000FFu
#define EXPECTED_CORNER 0xFF000000u

/* SPIR-V 1.0, hand assembled (see the GLSL above). */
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

static VkInstance instance = VK_NULL_HANDLE;
static VkDevice device = VK_NULL_HANDLE;
static VkImage image = VK_NULL_HANDLE;
static VkDeviceMemory image_memory = VK_NULL_HANDLE;
static VkImageView image_view = VK_NULL_HANDLE;
static VkRenderPass render_pass = VK_NULL_HANDLE;
static VkFramebuffer framebuffer = VK_NULL_HANDLE;
static VkShaderModule vertex_shader = VK_NULL_HANDLE;
static VkShaderModule fragment_shader = VK_NULL_HANDLE;
static VkPipelineLayout pipeline_layout = VK_NULL_HANDLE;
static VkPipeline pipeline = VK_NULL_HANDLE;
static VkBuffer readback = VK_NULL_HANDLE;
static VkDeviceMemory readback_memory = VK_NULL_HANDLE;
static VkCommandPool pool = VK_NULL_HANDLE;
static VkCommandBuffer cmd = VK_NULL_HANDLE;
static VkFence fence = VK_NULL_HANDLE;

static void cleanup(void) {
    if (device) {
        vkDeviceWaitIdle(device);
        if (fence) {
            vkDestroyFence(device, fence, NULL);
        }
        if (cmd && pool) {
            vkFreeCommandBuffers(device, pool, 1, &cmd);
        }
        if (pool) {
            vkDestroyCommandPool(device, pool, NULL);
        }
        if (readback) {
            vkDestroyBuffer(device, readback, NULL);
        }
        if (readback_memory) {
            vkFreeMemory(device, readback_memory, NULL);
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
        if (framebuffer) {
            vkDestroyFramebuffer(device, framebuffer, NULL);
        }
        if (render_pass) {
            vkDestroyRenderPass(device, render_pass, NULL);
        }
        if (image_view) {
            vkDestroyImageView(device, image_view, NULL);
        }
        if (image) {
            vkDestroyImage(device, image, NULL);
        }
        if (image_memory) {
            vkFreeMemory(device, image_memory, NULL);
        }
        vkDestroyDevice(device, NULL);
    }
    if (instance) {
        vkDestroyInstance(instance, NULL);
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

static uint32_t find_memory_type(const VkPhysicalDeviceMemoryProperties *props,
                                 uint32_t type_bits, VkMemoryPropertyFlags required) {
    for (uint32_t i = 0; i < props->memoryTypeCount; i++) {
        if ((type_bits & (1u << i)) &&
            (props->memoryTypes[i].propertyFlags & required) == required) {
            return i;
        }
    }
    for (uint32_t i = 0; i < props->memoryTypeCount; i++) {
        if (type_bits & (1u << i)) {
            return i;
        }
    }
    return 0;
}

int main(void) {
    VkApplicationInfo app = {0};
    VkInstanceCreateInfo instance_info = {0};
    VkPhysicalDevice physical = VK_NULL_HANDLE;
    VkPhysicalDeviceMemoryProperties memory_properties;
    VkQueueFamilyProperties families[16];
    uint32_t family_count = 16;
    uint32_t family = 0;
    int have_family = 0;
    float priority = 1.0f;
    VkDeviceQueueCreateInfo queue_info = {0};
    VkDeviceCreateInfo device_info = {0};
    VkQueue queue = VK_NULL_HANDLE;
    uint32_t count = 1;
    void *mapped = NULL;
    uint32_t pixel;
    uint32_t corner;

    app.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
    app.pApplicationName = "vk_triangle_test";
    app.applicationVersion = VK_MAKE_VERSION(1, 0, 0);
    app.pEngineName = "uml4t";
    app.engineVersion = VK_MAKE_VERSION(1, 0, 0);
    app.apiVersion = VK_API_VERSION_1_0;
    instance_info.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    instance_info.pApplicationInfo = &app;
    CHECK(vkCreateInstance(&instance_info, NULL, &instance));

    CHECK(vkEnumeratePhysicalDevices(instance, &count, &physical));
    vkGetPhysicalDeviceMemoryProperties(physical, &memory_properties);
    vkGetPhysicalDeviceQueueFamilyProperties(physical, &family_count, families);
    for (uint32_t i = 0; i < family_count; i++) {
        if (families[i].queueFlags & VK_QUEUE_GRAPHICS_BIT) {
            family = i;
            have_family = 1;
            break;
        }
    }
    if (!have_family) {
        fprintf(stderr, "no graphics queue family\n");
        cleanup();
        return 1;
    }
    queue_info.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO;
    queue_info.queueFamilyIndex = family;
    queue_info.queueCount = 1;
    queue_info.pQueuePriorities = &priority;
    device_info.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO;
    device_info.queueCreateInfoCount = 1;
    device_info.pQueueCreateInfos = &queue_info;
    CHECK(vkCreateDevice(physical, &device_info, NULL, &device));
    vkGetDeviceQueue(device, family, 0, &queue);

    /* 64x64 color image, backed by host-visible memory. */
    {
        VkImageCreateInfo image_info = {0};
        VkMemoryRequirements requirements;
        VkMemoryAllocateInfo allocate_info = {0};

        image_info.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
        image_info.imageType = VK_IMAGE_TYPE_2D;
        image_info.format = TEST_FORMAT;
        image_info.extent.width = WIDTH;
        image_info.extent.height = HEIGHT;
        image_info.extent.depth = 1;
        image_info.mipLevels = 1;
        image_info.arrayLayers = 1;
        image_info.samples = VK_SAMPLE_COUNT_1_BIT;
        image_info.tiling = VK_IMAGE_TILING_OPTIMAL;
        image_info.usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT |
                           VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
        image_info.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        image_info.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        CHECK(vkCreateImage(device, &image_info, NULL, &image));
        vkGetImageMemoryRequirements(device, image, &requirements);
        allocate_info.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        allocate_info.allocationSize = requirements.size;
        allocate_info.memoryTypeIndex = find_memory_type(
            &memory_properties, requirements.memoryTypeBits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT);
        CHECK(vkAllocateMemory(device, &allocate_info, NULL, &image_memory));
        CHECK(vkBindImageMemory(device, image, image_memory, 0));
    }

    {
        VkImageViewCreateInfo view_info = {0};

        view_info.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
        view_info.image = image;
        view_info.viewType = VK_IMAGE_VIEW_TYPE_2D;
        view_info.format = TEST_FORMAT;
        view_info.subresourceRange.aspectMask = VK_IMAGE_ASPECT_COLOR_BIT;
        view_info.subresourceRange.levelCount = 1;
        view_info.subresourceRange.layerCount = 1;
        CHECK(vkCreateImageView(device, &view_info, NULL, &image_view));
    }

    {
        VkAttachmentDescription attachment = {0};
        VkAttachmentReference color_reference = {0};
        VkSubpassDescription subpass = {0};
        VkRenderPassCreateInfo info = {0};

        attachment.format = TEST_FORMAT;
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

    {
        VkFramebufferCreateInfo info = {0};

        info.sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO;
        info.renderPass = render_pass;
        info.attachmentCount = 1;
        info.pAttachments = &image_view;
        info.width = WIDTH;
        info.height = HEIGHT;
        info.layers = 1;
        CHECK(vkCreateFramebuffer(device, &info, NULL, &framebuffer));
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

    /* Readback buffer: 64x64 RGBA, host visible. */
    {
        VkBufferCreateInfo info = {0};
        VkMemoryRequirements requirements;
        VkMemoryAllocateInfo allocate_info = {0};

        info.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
        info.size = WIDTH * HEIGHT * 4u;
        info.usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT;
        info.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        CHECK(vkCreateBuffer(device, &info, NULL, &readback));
        vkGetBufferMemoryRequirements(device, readback, &requirements);
        allocate_info.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        allocate_info.allocationSize = requirements.size;
        allocate_info.memoryTypeIndex = find_memory_type(
            &memory_properties, requirements.memoryTypeBits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        CHECK(vkAllocateMemory(device, &allocate_info, NULL, &readback_memory));
        CHECK(vkBindBufferMemory(device, readback, readback_memory, 0));
    }

    {
        VkCommandPoolCreateInfo pool_info = {0};
        VkCommandBufferAllocateInfo allocate_info = {0};
        VkCommandBufferBeginInfo begin_info = {0};
        VkClearValue clear = {0};
        VkRenderPassBeginInfo pass_info = {0};
        VkViewport viewport = {0};
        VkRect2D scissor = {{0, 0}, {WIDTH, HEIGHT}};
        VkBufferImageCopy region = {0};
        VkFenceCreateInfo fence_info = {0};
        VkSubmitInfo submit_info = {0};

        pool_info.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
        pool_info.queueFamilyIndex = family;
        CHECK(vkCreateCommandPool(device, &pool_info, NULL, &pool));
        allocate_info.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
        allocate_info.commandPool = pool;
        allocate_info.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
        allocate_info.commandBufferCount = 1;
        CHECK(vkAllocateCommandBuffers(device, &allocate_info, &cmd));
        begin_info.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
        begin_info.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
        CHECK(vkBeginCommandBuffer(cmd, &begin_info));

        clear.color.float32[3] = 1.0f; /* opaque black */
        pass_info.sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO;
        pass_info.renderPass = render_pass;
        pass_info.framebuffer = framebuffer;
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

        region.imageSubresource.aspectMask = VK_IMAGE_ASPECT_COLOR_BIT;
        region.imageSubresource.layerCount = 1;
        region.imageExtent.width = WIDTH;
        region.imageExtent.height = HEIGHT;
        region.imageExtent.depth = 1;
        vkCmdCopyImageToBuffer(cmd, image, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                               readback, 1, &region);
        CHECK(vkEndCommandBuffer(cmd));

        fence_info.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO;
        CHECK(vkCreateFence(device, &fence_info, NULL, &fence));
        submit_info.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
        submit_info.commandBufferCount = 1;
        submit_info.pCommandBuffers = &cmd;
        CHECK(vkQueueSubmit(queue, 1, &submit_info, fence));
        CHECK(vkWaitForFences(device, 1, &fence, VK_TRUE, UINT64_MAX));
    }

    CHECK(vkMapMemory(device, readback_memory, 0, VK_WHOLE_SIZE, 0, &mapped));
    memcpy(&pixel, (const unsigned char *)mapped + (32u * WIDTH + 32u) * 4u,
           sizeof pixel);
    memcpy(&corner, mapped, sizeof corner);
    vkUnmapMemory(device, readback_memory);

    printf("triangle OK pixel(32,32)=0x%08x corner=0x%08x\n", pixel, corner);
    if (pixel != EXPECTED_PIXEL || corner != EXPECTED_CORNER) {
        fprintf(stderr, "expected pixel=0x%08x corner=0x%08x\n", EXPECTED_PIXEL,
                EXPECTED_CORNER);
        cleanup();
        return 1;
    }
    cleanup();
    return 0;
}
