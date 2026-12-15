//! Hidden Vulkan diagnostics: `__vk-daemon`.
//!
//! M0: load Android's Vulkan loader, create a minimal instance and print the
//! first physical device. The vendor ICD cannot be driven directly; everything
//! goes through the Android loader, which dispatches to the Mali driver.
//!
//! M1: host side of the Vulkan-RPC shim. The daemon speaks the `vk_rpc.h`
//! protocol over TCP to the guest ICD (`rust/vk/icd/uml4t_icd.c`), creates real
//! Vulkan objects through the loader on the client's behalf, and never puts
//! host pointers on the wire: clients only see opaque `u64` handles from a
//! typed handle table.
//!
//! All Vulkan FFI is hand-declared (std only), same approach as probe.rs and
//! x11.rs.

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

// libc FFI: dlopen/dlsym/dlclose live in libdl on Android.
#[link(name = "dl")]
extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn dlerror() -> *mut c_char;
}

const RTLD_NOW: c_int = 2;
const RTLD_LOCAL: c_int = 0;

pub const DEFAULT_LOADER: &str = "/system/lib64/libvulkan.so";
pub const USAGE: &str = "Usage: uml4t __vk-daemon --selftest [--loader PATH]\n\
       uml4t __vk-daemon --port <port> --token <token> [--bind 127.0.0.1] [--log FILE] [--once] [--loader PATH]";

// ---------------------------------------------------------------------------
// Vulkan types (hand-declared, aarch64 LP64)
// ---------------------------------------------------------------------------

type VkInstance = *mut c_void;
type VkPhysicalDevice = *mut c_void;
type VkDevice = *mut c_void;
type VkDeviceMemory = *mut c_void;
type VkBuffer = *mut c_void;
type VkBufferView = *mut c_void;
type VkQueue = *mut c_void;
type VkCommandPool = *mut c_void;
type VkCommandBuffer = *mut c_void;
type VkFence = *mut c_void;
type VkImage = *mut c_void;
type VkImageView = *mut c_void;
type VkRenderPass = *mut c_void;
type VkFramebuffer = *mut c_void;
type VkShaderModule = *mut c_void;
type VkPipelineLayout = *mut c_void;
type VkPipeline = *mut c_void;
type VkPipelineCache = *mut c_void;
type VkDescriptorSetLayout = *mut c_void;
type VkDescriptorPool = *mut c_void;
type VkDescriptorSet = *mut c_void;
type VkSampler = *mut c_void;

#[allow(non_camel_case_types)]
type PFN_vkVoidFunction = unsafe extern "C" fn();
type VkGetInstanceProcAddr =
    unsafe extern "C" fn(VkInstance, *const c_char) -> Option<PFN_vkVoidFunction>;
type VkGetDeviceProcAddr =
    unsafe extern "C" fn(VkDevice, *const c_char) -> Option<PFN_vkVoidFunction>;
type VkCreateInstance = unsafe extern "C" fn(
    *const VkInstanceCreateInfo,
    *const c_void,
    *mut VkInstance,
) -> i32;
type VkEnumeratePhysicalDevices =
    unsafe extern "C" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> i32;
type VkGetPhysicalDeviceProperties =
    unsafe extern "C" fn(VkPhysicalDevice, *mut VkPhysicalDeviceProperties);
type VkDestroyInstance = unsafe extern "C" fn(VkInstance, *const c_void);
type VkCreateDevice = unsafe extern "C" fn(
    VkPhysicalDevice,
    *const VkDeviceCreateInfo,
    *const c_void,
    *mut VkDevice,
) -> i32;
type VkDestroyDevice = unsafe extern "C" fn(VkDevice, *const c_void);
type VkGetDeviceQueue = unsafe extern "C" fn(VkDevice, u32, u32, *mut VkQueue);
type VkAllocateMemory = unsafe extern "C" fn(
    VkDevice,
    *const VkMemoryAllocateInfo,
    *const c_void,
    *mut VkDeviceMemory,
) -> i32;
type VkFreeMemory = unsafe extern "C" fn(VkDevice, VkDeviceMemory, *const c_void);
type VkMapMemory =
    unsafe extern "C" fn(VkDevice, VkDeviceMemory, u64, u64, u32, *mut *mut c_void) -> i32;
type VkUnmapMemory = unsafe extern "C" fn(VkDevice, VkDeviceMemory);
type VkCreateBuffer =
    unsafe extern "C" fn(VkDevice, *const VkBufferCreateInfo, *const c_void, *mut VkBuffer) -> i32;
type VkDestroyBuffer = unsafe extern "C" fn(VkDevice, VkBuffer, *const c_void);
type VkGetBufferMemoryRequirements =
    unsafe extern "C" fn(VkDevice, VkBuffer, *mut VkMemoryRequirements);
type VkBindBufferMemory = unsafe extern "C" fn(VkDevice, VkBuffer, VkDeviceMemory, u64) -> i32;
type VkCreateCommandPool = unsafe extern "C" fn(
    VkDevice,
    *const VkCommandPoolCreateInfo,
    *const c_void,
    *mut VkCommandPool,
) -> i32;
type VkDestroyCommandPool = unsafe extern "C" fn(VkDevice, VkCommandPool, *const c_void);
type VkAllocateCommandBuffers = unsafe extern "C" fn(
    VkDevice,
    *const VkCommandBufferAllocateInfo,
    *mut VkCommandBuffer,
) -> i32;
type VkFreeCommandBuffers =
    unsafe extern "C" fn(VkDevice, VkCommandPool, u32, *const VkCommandBuffer);
type VkBeginCommandBuffer =
    unsafe extern "C" fn(VkCommandBuffer, *const VkCommandBufferBeginInfo) -> i32;
type VkEndCommandBuffer = unsafe extern "C" fn(VkCommandBuffer) -> i32;
type VkCmdFillBuffer = unsafe extern "C" fn(VkCommandBuffer, VkBuffer, u64, u64, u32);
type VkQueueSubmit =
    unsafe extern "C" fn(VkQueue, u32, *const VkSubmitInfo, VkFence) -> i32;
type VkQueueWaitIdle = unsafe extern "C" fn(VkQueue) -> i32;
type VkCreateImage = unsafe extern "C" fn(
    VkDevice,
    *const VkImageCreateInfo,
    *const c_void,
    *mut VkImage,
) -> i32;
type VkDestroyImage = unsafe extern "C" fn(VkDevice, VkImage, *const c_void);
type VkGetImageMemoryRequirements =
    unsafe extern "C" fn(VkDevice, VkImage, *mut VkMemoryRequirements);
type VkBindImageMemory = unsafe extern "C" fn(VkDevice, VkImage, VkDeviceMemory, u64) -> i32;
type VkCreateImageView = unsafe extern "C" fn(
    VkDevice,
    *const VkImageViewCreateInfo,
    *const c_void,
    *mut VkImageView,
) -> i32;
type VkDestroyImageView = unsafe extern "C" fn(VkDevice, VkImageView, *const c_void);
type VkCreateBufferView = unsafe extern "C" fn(
    VkDevice,
    *const VkBufferViewCreateInfo,
    *const c_void,
    *mut VkBufferView,
) -> i32;
type VkDestroyBufferView = unsafe extern "C" fn(VkDevice, VkBufferView, *const c_void);
type VkCreateRenderPass = unsafe extern "C" fn(
    VkDevice,
    *const VkRenderPassCreateInfo,
    *const c_void,
    *mut VkRenderPass,
) -> i32;
type VkDestroyRenderPass = unsafe extern "C" fn(VkDevice, VkRenderPass, *const c_void);
type VkCreateFramebuffer = unsafe extern "C" fn(
    VkDevice,
    *const VkFramebufferCreateInfo,
    *const c_void,
    *mut VkFramebuffer,
) -> i32;
type VkDestroyFramebuffer = unsafe extern "C" fn(VkDevice, VkFramebuffer, *const c_void);
type VkCreateShaderModule = unsafe extern "C" fn(
    VkDevice,
    *const VkShaderModuleCreateInfo,
    *const c_void,
    *mut VkShaderModule,
) -> i32;
type VkDestroyShaderModule = unsafe extern "C" fn(VkDevice, VkShaderModule, *const c_void);
type VkCreatePipelineLayout = unsafe extern "C" fn(
    VkDevice,
    *const VkPipelineLayoutCreateInfo,
    *const c_void,
    *mut VkPipelineLayout,
) -> i32;
type VkDestroyPipelineLayout = unsafe extern "C" fn(VkDevice, VkPipelineLayout, *const c_void);
type VkCreateGraphicsPipelines = unsafe extern "C" fn(
    VkDevice,
    VkPipelineCache,
    u32,
    *const VkGraphicsPipelineCreateInfo,
    *const c_void,
    *mut VkPipeline,
) -> i32;
type VkDestroyPipeline = unsafe extern "C" fn(VkDevice, VkPipeline, *const c_void);
type VkCreateFence =
    unsafe extern "C" fn(VkDevice, *const VkFenceCreateInfo, *const c_void, *mut VkFence) -> i32;
type VkDestroyFence = unsafe extern "C" fn(VkDevice, VkFence, *const c_void);
type VkWaitForFences = unsafe extern "C" fn(VkDevice, u32, *const VkFence, u32, u64) -> i32;
type VkResetFences = unsafe extern "C" fn(VkDevice, u32, *const VkFence) -> i32;
type VkCmdBeginRenderPass =
    unsafe extern "C" fn(VkCommandBuffer, *const VkRenderPassBeginInfo, u32);
type VkCmdEndRenderPass = unsafe extern "C" fn(VkCommandBuffer);
type VkCmdBindPipeline = unsafe extern "C" fn(VkCommandBuffer, u32, VkPipeline);
type VkCmdDraw = unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32, u32);
type VkCmdCopyImageToBuffer =
    unsafe extern "C" fn(VkCommandBuffer, VkImage, u32, VkBuffer, u32, *const VkBufferImageCopy);
type VkCmdUpdateBuffer =
    unsafe extern "C" fn(VkCommandBuffer, VkBuffer, u64, u64, *const c_void);
type VkCmdCopyBuffer =
    unsafe extern "C" fn(VkCommandBuffer, VkBuffer, VkBuffer, u32, *const VkBufferCopy);
type VkCmdCopyBufferToImage = unsafe extern "C" fn(
    VkCommandBuffer,
    VkBuffer,
    VkImage,
    u32,
    u32,
    *const VkBufferImageCopy,
);
type VkCmdCopyImage = unsafe extern "C" fn(
    VkCommandBuffer,
    VkImage,
    u32,
    VkImage,
    u32,
    u32,
    *const VkImageCopy,
);
type VkCmdBlitImage = unsafe extern "C" fn(
    VkCommandBuffer,
    VkImage,
    u32,
    VkImage,
    u32,
    u32,
    *const VkImageBlit,
    u32,
);
type VkCmdSetViewport = unsafe extern "C" fn(VkCommandBuffer, u32, u32, *const VkViewport);
type VkCmdSetScissor = unsafe extern "C" fn(VkCommandBuffer, u32, u32, *const VkRect2D);
type VkCmdPipelineBarrier = unsafe extern "C" fn(
    VkCommandBuffer,
    u32,
    u32,
    u32,
    u32,
    *const VkMemoryBarrier,
    u32,
    *const c_void,
    u32,
    *const c_void,
);
type VkCreateDescriptorSetLayout = unsafe extern "C" fn(
    VkDevice,
    *const VkDescriptorSetLayoutCreateInfo,
    *const c_void,
    *mut VkDescriptorSetLayout,
) -> i32;
type VkDestroyDescriptorSetLayout =
    unsafe extern "C" fn(VkDevice, VkDescriptorSetLayout, *const c_void);
type VkCreateDescriptorPool = unsafe extern "C" fn(
    VkDevice,
    *const VkDescriptorPoolCreateInfo,
    *const c_void,
    *mut VkDescriptorPool,
) -> i32;
type VkDestroyDescriptorPool = unsafe extern "C" fn(VkDevice, VkDescriptorPool, *const c_void);
type VkResetDescriptorPool = unsafe extern "C" fn(VkDevice, VkDescriptorPool, u32) -> i32;
type VkAllocateDescriptorSets = unsafe extern "C" fn(
    VkDevice,
    *const VkDescriptorSetAllocateInfo,
    *mut VkDescriptorSet,
) -> i32;
type VkFreeDescriptorSets =
    unsafe extern "C" fn(VkDevice, VkDescriptorPool, u32, *const VkDescriptorSet) -> i32;
type VkUpdateDescriptorSets = unsafe extern "C" fn(
    VkDevice,
    u32,
    *const VkWriteDescriptorSet,
    u32,
    *const VkCopyDescriptorSet,
);
type VkCreateSampler = unsafe extern "C" fn(
    VkDevice,
    *const VkSamplerCreateInfo,
    *const c_void,
    *mut VkSampler,
) -> i32;
type VkDestroySampler = unsafe extern "C" fn(VkDevice, VkSampler, *const c_void);
type VkCmdBindDescriptorSets = unsafe extern "C" fn(
    VkCommandBuffer,
    u32,
    VkPipelineLayout,
    u32,
    u32,
    *const VkDescriptorSet,
    u32,
    *const u32,
);
type VkCmdPushConstants =
    unsafe extern "C" fn(VkCommandBuffer, VkPipelineLayout, u32, u32, u32, *const c_void);
type VkCmdBindVertexBuffers =
    unsafe extern "C" fn(VkCommandBuffer, u32, u32, *const VkBuffer, *const u64);
type VkCmdBindIndexBuffer = unsafe extern "C" fn(VkCommandBuffer, VkBuffer, u64, u32);
type VkCmdDrawIndexed = unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32, i32, u32);
type VkCmdDrawIndirect = unsafe extern "C" fn(VkCommandBuffer, VkBuffer, u64, u32, u32);
type VkCmdBindVertexBuffers2 = unsafe extern "C" fn(
    VkCommandBuffer,
    u32,
    u32,
    *const VkBuffer,
    *const u64,
    *const u64,
    *const u64,
);
type VkCmdSetDepthTestEnable = unsafe extern "C" fn(VkCommandBuffer, u32);
type VkCmdSetDepthWriteEnable = unsafe extern "C" fn(VkCommandBuffer, u32);
type VkCmdSetCullMode = unsafe extern "C" fn(VkCommandBuffer, u32);
type VkCmdSetFrontFace = unsafe extern "C" fn(VkCommandBuffer, u32);
type VkCmdSetPrimitiveTopology = unsafe extern "C" fn(VkCommandBuffer, u32);
type VkCmdSetDepthBounds = unsafe extern "C" fn(VkCommandBuffer, f32, f32);
type VkCmdSetStencilOp = unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32, u32, u32);
type VkCmdSetBlendConstants = unsafe extern "C" fn(VkCommandBuffer, *const f32);
type VkCmdSetLineWidth = unsafe extern "C" fn(VkCommandBuffer, f32);
type VkCmdSetDepthBias = unsafe extern "C" fn(VkCommandBuffer, f32, f32, f32);
type VkCmdSetStencilCompareMask = unsafe extern "C" fn(VkCommandBuffer, u32, u32);
type VkCmdSetStencilWriteMask = unsafe extern "C" fn(VkCommandBuffer, u32, u32);
type VkCmdSetStencilReference = unsafe extern "C" fn(VkCommandBuffer, u32, u32);
type VkCmdSetDepthCompareOp = unsafe extern "C" fn(VkCommandBuffer, u32);
type VkCmdSetDepthBoundsTestEnable = unsafe extern "C" fn(VkCommandBuffer, u32);
type VkCmdSetDepthBiasEnable = unsafe extern "C" fn(VkCommandBuffer, u32);
type VkCmdSetStencilTestEnable = unsafe extern "C" fn(VkCommandBuffer, u32);
type VkCmdClearAttachments = unsafe extern "C" fn(
    VkCommandBuffer,
    u32,
    *const VkClearAttachment,
    u32,
    *const VkClearRect,
);
type VkCmdClearColorImage = unsafe extern "C" fn(
    VkCommandBuffer,
    VkImage,
    u32,
    *const VkClearValue,
    u32,
    *const VkImageSubresourceRange,
);
type VkCmdClearDepthStencilImage = unsafe extern "C" fn(
    VkCommandBuffer,
    VkImage,
    u32,
    *const VkClearDepthStencilValue,
    u32,
    *const VkImageSubresourceRange,
);
type VkCmdBeginRendering = unsafe extern "C" fn(VkCommandBuffer, *const VkRenderingInfo);
type VkCmdEndRendering = unsafe extern "C" fn(VkCommandBuffer);

// The functions below only ever write opaque, pre-sized output structs, so the
// out-pointer is `*mut c_void` over an aligned byte buffer.
type VkGetPhysicalDeviceFeatures = unsafe extern "C" fn(VkPhysicalDevice, *mut c_void);
type VkGetPhysicalDeviceFeatures2 = unsafe extern "C" fn(VkPhysicalDevice, *mut c_void);
type VkGetPhysicalDeviceProperties2 = unsafe extern "C" fn(VkPhysicalDevice, *mut c_void);
type VkGetPhysicalDeviceQueueFamilyProperties =
    unsafe extern "C" fn(VkPhysicalDevice, *mut u32, *mut c_void);
type VkGetPhysicalDeviceMemoryProperties = unsafe extern "C" fn(VkPhysicalDevice, *mut c_void);
type VkEnumerateDeviceExtensionProperties =
    unsafe extern "C" fn(VkPhysicalDevice, *const c_char, *mut u32, *mut c_void) -> i32;
type VkGetPhysicalDeviceFormatProperties =
    unsafe extern "C" fn(VkPhysicalDevice, u32, *mut c_void);
type VkGetPhysicalDeviceImageFormatProperties =
    unsafe extern "C" fn(VkPhysicalDevice, u32, u32, u32, u32, u32, *mut c_void) -> i32;
type VkEnumerateInstanceExtensionProperties =
    unsafe extern "C" fn(*const c_char, *mut u32, *mut c_void) -> i32;

const VK_STRUCTURE_TYPE_APPLICATION_INFO: u32 = 0;
const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: u32 = 1;
const VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO: u32 = 2;
const VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO: u32 = 3;
const VK_STRUCTURE_TYPE_SUBMIT_INFO: u32 = 4;
const VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO: u32 = 5;
const VK_STRUCTURE_TYPE_FENCE_CREATE_INFO: u32 = 8;
const VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO: u32 = 12;
const VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO: u32 = 14;
const VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO: u32 = 15;
const VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO: u32 = 16;
const VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO: u32 = 18;
const VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO: u32 = 19;
const VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO: u32 = 20;
const VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO: u32 = 22;
const VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO: u32 = 23;
const VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO: u32 = 24;
const VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO: u32 = 26;
const VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO: u32 = 27;
const VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO: u32 = 28;
const VK_STRUCTURE_TYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO: u32 = 29;
const VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO: u32 = 30;
const VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO: u32 = 31;
const VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO: u32 = 32;
const VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO: u32 = 33;
const VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO: u32 = 34;
const VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET: u32 = 35;
const VK_STRUCTURE_TYPE_COPY_DESCRIPTOR_SET: u32 = 36;
const VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO: u32 = 37;
const VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO: u32 = 38;
const VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO: u32 = 39;
const VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO: u32 = 40;
const VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO: u32 = 42;
const VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO: u32 = 43;
const VK_STRUCTURE_TYPE_RENDERING_INFO: u32 = 1000044000;
const VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO: u32 = 1000044001;
const VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO: u32 = 1000044002;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2: u32 = 1000059000;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2: u32 = 1000059001;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ROBUSTNESS_2_FEATURES_EXT: u32 = 1000286000;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MAINTENANCE_5_FEATURES_KHR: u32 = 1000470000;

const VK_SUCCESS: i32 = 0;
const VK_INCOMPLETE: i32 = 5;
const VK_ERROR_OUT_OF_DEVICE_MEMORY: i32 = -2;
const VK_ERROR_INITIALIZATION_FAILED: i32 = -3;
const VK_ERROR_MEMORY_MAP_FAILED: i32 = -5;
const VK_ERROR_INCOMPATIBLE_DRIVER: i32 = -9;
/// The protocol pins the reply for an unknown opcode at -3. The Vulkan enum
/// calls that `VK_ERROR_FEATURE_NOT_PRESENT` (canonically -8), but the wire
/// value is part of the agreed protocol, so keep -3.
const VK_ERROR_FEATURE_NOT_PRESENT: i32 = -3;

const VK_MAX_PHYSICAL_DEVICE_NAME_SIZE: usize = 256;
const VK_UUID_SIZE: usize = 16;

#[repr(C)]
struct VkApplicationInfo {
    s_type: u32,
    p_next: *const c_void,
    p_application_name: *const c_char,
    application_version: u32,
    p_engine_name: *const c_char,
    engine_version: u32,
    api_version: u32,
}

#[repr(C)]
struct VkInstanceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    p_application_info: *const VkApplicationInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
}

/// The fields we read are the leading prefix of the real struct; the tail
/// (VkPhysicalDeviceLimits + VkPhysicalDeviceSparseProperties) stays opaque.
/// The C struct is 824 bytes on LP64 (8-byte alignment, padding before limits).
#[repr(C, align(8))]
struct VkPhysicalDeviceProperties {
    api_version: u32,
    driver_version: u32,
    vendor_id: u32,
    device_id: u32,
    device_type: u32,
    device_name: [c_char; VK_MAX_PHYSICAL_DEVICE_NAME_SIZE],
    pipeline_cache_uuid: [u8; VK_UUID_SIZE],
    _rest: [u8; 824 - (5 * 4 + VK_MAX_PHYSICAL_DEVICE_NAME_SIZE + VK_UUID_SIZE)],
}

/// 40 bytes on LP64: sType(4) pad(4) pNext(8) flags(4) family(4) count(4)
/// pad(4) pQueuePriorities(8).
#[repr(C)]
struct VkDeviceQueueCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    queue_family_index: u32,
    queue_count: u32,
    p_queue_priorities: *const f32,
}

/// 72 bytes on LP64. Extensions, layers and features are left empty in M1b.
#[repr(C)]
struct VkDeviceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    queue_create_info_count: u32,
    p_queue_create_infos: *const VkDeviceQueueCreateInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
    p_enabled_features: *const c_void,
}

/// 32 bytes on LP64.
#[repr(C)]
struct VkMemoryAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    allocation_size: u64,
    memory_type_index: u32,
}

/// 24 bytes on LP64.
#[repr(C)]
#[derive(Default)]
struct VkMemoryRequirements {
    size: u64,
    alignment: u64,
    memory_type_bits: u32,
}

/// 56 bytes on LP64.
#[repr(C)]
struct VkBufferCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    size: u64,
    usage: u32,
    sharing_mode: u32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
}

/// 24 bytes on LP64.
#[repr(C)]
struct VkCommandPoolCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    queue_family_index: u32,
}

/// 32 bytes on LP64.
#[repr(C)]
struct VkCommandBufferAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    command_pool: VkCommandPool,
    level: u32,
    command_buffer_count: u32,
}

/// 32 bytes on LP64.
#[repr(C)]
struct VkCommandBufferBeginInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    p_inheritance_info: *const c_void,
}

/// 72 bytes on LP64.
#[repr(C)]
struct VkSubmitInfo {
    s_type: u32,
    p_next: *const c_void,
    wait_semaphore_count: u32,
    p_wait_semaphores: *const c_void,
    p_wait_dst_stage_mask: *const c_void,
    command_buffer_count: u32,
    p_command_buffers: *const VkCommandBuffer,
    signal_semaphore_count: u32,
    p_signal_semaphores: *const c_void,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkExtent2D {
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkExtent3D {
    width: u32,
    height: u32,
    depth: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkOffset2D {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkOffset3D {
    x: i32,
    y: i32,
    z: i32,
}

/// 16 bytes on LP64.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkRect2D {
    offset: VkOffset2D,
    extent: VkExtent2D,
}

/// 24 bytes on LP64.
#[repr(C)]
struct VkViewport {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    min_depth: f32,
    max_depth: f32,
}

/// 16 bytes on LP64 (VkClearValue is a 16-byte union).
#[repr(C)]
#[derive(Clone, Copy)]
struct VkClearValue {
    words: [u32; 4],
}

/// 24 bytes on LP64.
#[repr(C)]
struct VkClearAttachment {
    aspect_mask: u32,
    color_attachment: u32,
    clear_value: [u32; 4],
}

/// 24 bytes on LP64.
#[repr(C)]
struct VkClearRect {
    rect: VkRect2D,
    base_array_layer: u32,
    layer_count: u32,
}

/// 8 bytes.
#[repr(C)]
struct VkClearDepthStencilValue {
    depth: f32,
    stencil: u32,
}

/// 88 bytes on LP64.
#[repr(C)]
struct VkImageCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    image_type: u32,
    format: u32,
    extent: VkExtent3D,
    mip_levels: u32,
    array_layers: u32,
    samples: u32,
    tiling: u32,
    usage: u32,
    sharing_mode: u32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
    initial_layout: u32,
}

/// 16 bytes on LP64.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkComponentMapping {
    r: u32,
    g: u32,
    b: u32,
    a: u32,
}

/// 20 bytes on LP64.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkImageSubresourceRange {
    aspect_mask: u32,
    base_mip_level: u32,
    level_count: u32,
    base_array_layer: u32,
    layer_count: u32,
}

/// 80 bytes on LP64.
#[repr(C)]
struct VkImageViewCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    image: VkImage,
    view_type: u32,
    format: u32,
    components: VkComponentMapping,
    subresource_range: VkImageSubresourceRange,
}

/// 48 bytes on LP64.
#[repr(C)]
struct VkBufferViewCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    buffer: VkBuffer,
    format: u32,
    offset: u64,
    range: u64,
}

/// 36 bytes on LP64.
#[repr(C)]
struct VkAttachmentDescription {
    flags: u32,
    format: u32,
    samples: u32,
    load_op: u32,
    store_op: u32,
    stencil_load_op: u32,
    stencil_store_op: u32,
    initial_layout: u32,
    final_layout: u32,
}

/// 8 bytes on LP64.
#[repr(C)]
struct VkAttachmentReference {
    attachment: u32,
    layout: u32,
}

/// 72 bytes on LP64.
#[repr(C)]
struct VkSubpassDescription {
    flags: u32,
    pipeline_bind_point: u32,
    input_attachment_count: u32,
    p_input_attachments: *const VkAttachmentReference,
    color_attachment_count: u32,
    p_color_attachments: *const VkAttachmentReference,
    p_resolve_attachments: *const VkAttachmentReference,
    p_depth_stencil_attachment: *const VkAttachmentReference,
    preserve_attachment_count: u32,
    p_preserve_attachments: *const u32,
}

/// 64 bytes on LP64.
#[repr(C)]
struct VkRenderPassCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    attachment_count: u32,
    p_attachments: *const VkAttachmentDescription,
    subpass_count: u32,
    p_subpasses: *const VkSubpassDescription,
    dependency_count: u32,
    p_dependencies: *const c_void,
}

/// 64 bytes on LP64.
#[repr(C)]
struct VkFramebufferCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    render_pass: VkRenderPass,
    attachment_count: u32,
    p_attachments: *const VkImageView,
    width: u32,
    height: u32,
    layers: u32,
}

/// 32 bytes on LP64.
#[repr(C)]
struct VkShaderModuleCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    code_size: usize,
    p_code: *const u32,
}

/// 48 bytes on LP64.
#[repr(C)]
struct VkPipelineLayoutCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    set_layout_count: u32,
    p_set_layouts: *const c_void,
    push_constant_range_count: u32,
    p_push_constant_ranges: *const c_void,
}

/// 24 bytes on LP64.
#[repr(C)]
struct VkDescriptorSetLayoutBinding {
    binding: u32,
    descriptor_type: u32,
    descriptor_count: u32,
    stage_flags: u32,
    p_immutable_samplers: *const VkSampler,
}

/// 32 bytes on LP64.
#[repr(C)]
struct VkDescriptorSetLayoutCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    binding_count: u32,
    p_bindings: *const VkDescriptorSetLayoutBinding,
}

/// 8 bytes on LP64.
#[repr(C)]
#[derive(Clone, Copy)]
struct VkDescriptorPoolSize {
    descriptor_type: u32,
    descriptor_count: u32,
}

/// 40 bytes on LP64.
#[repr(C)]
struct VkDescriptorPoolCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    max_sets: u32,
    pool_size_count: u32,
    p_pool_sizes: *const VkDescriptorPoolSize,
}

/// 40 bytes on LP64.
#[repr(C)]
struct VkDescriptorSetAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    descriptor_pool: VkDescriptorPool,
    descriptor_set_count: u32,
    p_set_layouts: *const VkDescriptorSetLayout,
}

/// 24 bytes on LP64.
#[repr(C)]
#[derive(Clone, Copy)]
struct VkDescriptorBufferInfo {
    buffer: VkBuffer,
    offset: u64,
    range: u64,
}

/// 24 bytes on LP64.
#[repr(C)]
#[derive(Clone, Copy)]
struct VkDescriptorImageInfo {
    sampler: VkSampler,
    image_view: VkImageView,
    image_layout: u32,
}

/// 64 bytes on LP64.
#[repr(C)]
struct VkWriteDescriptorSet {
    s_type: u32,
    p_next: *const c_void,
    dst_set: VkDescriptorSet,
    dst_binding: u32,
    dst_array_element: u32,
    descriptor_count: u32,
    descriptor_type: u32,
    p_image_info: *const VkDescriptorImageInfo,
    p_buffer_info: *const VkDescriptorBufferInfo,
    p_texel_buffer_view: *const VkImageView,
}

/// 56 bytes on LP64.
#[repr(C)]
struct VkCopyDescriptorSet {
    s_type: u32,
    p_next: *const c_void,
    src_set: VkDescriptorSet,
    src_binding: u32,
    src_array_element: u32,
    dst_set: VkDescriptorSet,
    dst_binding: u32,
    dst_array_element: u32,
    descriptor_count: u32,
}

/// 80 bytes on LP64.
#[repr(C)]
struct VkSamplerCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    mag_filter: u32,
    min_filter: u32,
    mipmap_mode: u32,
    address_mode_u: u32,
    address_mode_v: u32,
    address_mode_w: u32,
    mip_lod_bias: f32,
    anisotropy_enable: u32,
    max_anisotropy: f32,
    compare_enable: u32,
    compare_op: u32,
    min_lod: f32,
    max_lod: f32,
    border_color: u32,
    unnormalized_coordinates: u32,
}

/// 12 bytes on LP64.
#[repr(C)]
struct VkPushConstantRange {
    stage_flags: u32,
    offset: u32,
    size: u32,
}

/// 16 bytes on LP64.
#[repr(C)]
#[derive(Clone, Copy)]
struct VkSpecializationMapEntry {
    constant_id: u32,
    offset: u32,
    size: usize,
}

/// 32 bytes on LP64.
#[repr(C)]
struct VkSpecializationInfo {
    map_entry_count: u32,
    p_map_entries: *const VkSpecializationMapEntry,
    data_size: usize,
    p_data: *const c_void,
}

/// 48 bytes on LP64.
#[repr(C)]
struct VkPipelineShaderStageCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    stage: u32,
    module: VkShaderModule,
    p_name: *const c_char,
    p_specialization_info: *const c_void,
}

/// 48 bytes on LP64.
#[repr(C)]
struct VkPipelineVertexInputStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    vertex_binding_description_count: u32,
    p_vertex_binding_descriptions: *const VkVertexInputBindingDescription,
    vertex_attribute_description_count: u32,
    p_vertex_attribute_descriptions: *const VkVertexInputAttributeDescription,
}

/// 12 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct VkVertexInputBindingDescription {
    binding: u32,
    stride: u32,
    input_rate: u32,
}

/// 16 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct VkVertexInputAttributeDescription {
    location: u32,
    binding: u32,
    format: u32,
    offset: u32,
}

/// 28 bytes.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VkStencilOpState {
    fail_op: u32,
    pass_op: u32,
    depth_fail_op: u32,
    compare_op: u32,
    compare_mask: u32,
    write_mask: u32,
    reference: u32,
}

/// 104 bytes on LP64.
#[repr(C)]
struct VkPipelineDepthStencilStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    depth_test_enable: u32,
    depth_write_enable: u32,
    depth_compare_op: u32,
    depth_bounds_test_enable: u32,
    stencil_test_enable: u32,
    front: VkStencilOpState,
    back: VkStencilOpState,
    min_depth_bounds: f32,
    max_depth_bounds: f32,
}

/// 40 bytes on LP64.
#[repr(C)]
struct VkPipelineRenderingCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    view_mask: u32,
    color_attachment_count: u32,
    p_color_attachment_formats: *const u32,
    depth_attachment_format: u32,
    stencil_attachment_format: u32,
}

/// 32 bytes on LP64.
#[repr(C)]
struct VkPipelineInputAssemblyStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    topology: u32,
    primitive_restart_enable: u32,
}

/// 48 bytes on LP64.
#[repr(C)]
struct VkPipelineViewportStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    viewport_count: u32,
    p_viewports: *const VkViewport,
    scissor_count: u32,
    p_scissors: *const VkRect2D,
}

/// 60 bytes on LP64.
#[repr(C)]
struct VkPipelineRasterizationStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    depth_clamp_enable: u32,
    rasterizer_discard_enable: u32,
    polygon_mode: u32,
    cull_mode: u32,
    front_face: u32,
    depth_bias_enable: u32,
    depth_bias_constant_factor: f32,
    depth_bias_clamp: f32,
    depth_bias_slope_factor: f32,
    line_width: f32,
}

/// 48 bytes on LP64.
#[repr(C)]
struct VkPipelineMultisampleStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    rasterization_samples: u32,
    sample_shading_enable: u32,
    min_sample_shading: f32,
    p_sample_mask: *const u32,
    alpha_to_coverage_enable: u32,
    alpha_to_one_enable: u32,
}

/// 32 bytes on LP64.
#[repr(C)]
struct VkPipelineColorBlendAttachmentState {
    blend_enable: u32,
    src_color_blend_factor: u32,
    dst_color_blend_factor: u32,
    color_blend_op: u32,
    src_alpha_blend_factor: u32,
    dst_alpha_blend_factor: u32,
    alpha_blend_op: u32,
    color_write_mask: u32,
}

/// 56 bytes on LP64.
#[repr(C)]
struct VkPipelineColorBlendStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    logic_op_enable: u32,
    logic_op: u32,
    attachment_count: u32,
    p_attachments: *const VkPipelineColorBlendAttachmentState,
    blend_constants: [f32; 4],
}

/// 32 bytes on LP64.
#[repr(C)]
struct VkPipelineDynamicStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    dynamic_state_count: u32,
    p_dynamic_states: *const u32,
}

/// 144 bytes on LP64.
#[repr(C)]
struct VkGraphicsPipelineCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    stage_count: u32,
    p_stages: *const VkPipelineShaderStageCreateInfo,
    p_vertex_input_state: *const VkPipelineVertexInputStateCreateInfo,
    p_input_assembly_state: *const VkPipelineInputAssemblyStateCreateInfo,
    p_tessellation_state: *const c_void,
    p_viewport_state: *const VkPipelineViewportStateCreateInfo,
    p_rasterization_state: *const VkPipelineRasterizationStateCreateInfo,
    p_multisample_state: *const VkPipelineMultisampleStateCreateInfo,
    p_depth_stencil_state: *const c_void,
    p_color_blend_state: *const VkPipelineColorBlendStateCreateInfo,
    p_dynamic_state: *const VkPipelineDynamicStateCreateInfo,
    layout: VkPipelineLayout,
    render_pass: VkRenderPass,
    subpass: u32,
    base_pipeline_handle: VkPipeline,
    base_pipeline_index: i32,
}

/// 24 bytes on LP64.
#[repr(C)]
struct VkFenceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
}

/// 64 bytes on LP64.
#[repr(C)]
struct VkRenderPassBeginInfo {
    s_type: u32,
    p_next: *const c_void,
    render_pass: VkRenderPass,
    framebuffer: VkFramebuffer,
    render_area: VkRect2D,
    clear_value_count: u32,
    p_clear_values: *const c_void,
}

/// 16 bytes on LP64.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkImageSubresourceLayers {
    aspect_mask: u32,
    mip_level: u32,
    base_array_layer: u32,
    layer_count: u32,
}

/// 56 bytes on LP64.
#[repr(C)]
struct VkBufferImageCopy {
    buffer_offset: u64,
    buffer_row_length: u32,
    buffer_image_height: u32,
    image_subresource: VkImageSubresourceLayers,
    image_offset: VkOffset3D,
    image_extent: VkExtent3D,
}

/// 24 bytes on LP64.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkBufferCopy {
    src_offset: u64,
    dst_offset: u64,
    size: u64,
}

/// 40 bytes on LP64.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkImageCopy {
    src_subresource: VkImageSubresourceLayers,
    src_offset: VkOffset3D,
    dst_subresource: VkImageSubresourceLayers,
    dst_offset: VkOffset3D,
    extent: VkExtent3D,
}

/// 56 bytes on LP64.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct VkImageBlit {
    src_subresource: VkImageSubresourceLayers,
    src_offsets: [VkOffset3D; 2],
    dst_subresource: VkImageSubresourceLayers,
    dst_offsets: [VkOffset3D; 2],
}

/// 72 bytes on LP64.
#[repr(C)]
struct VkImageMemoryBarrier {
    s_type: u32,
    p_next: *const c_void,
    src_access_mask: u32,
    dst_access_mask: u32,
    old_layout: u32,
    new_layout: u32,
    src_queue_family_index: u32,
    dst_queue_family_index: u32,
    image: VkImage,
    subresource_range: VkImageSubresourceRange,
}

/// 24 bytes on LP64.
#[repr(C)]
struct VkMemoryBarrier {
    s_type: u32,
    p_next: *const c_void,
    src_access_mask: u32,
    dst_access_mask: u32,
}

/// 72 bytes on LP64 (`VkClearValue` is 16 bytes of raw bits).
#[repr(C)]
struct VkRenderingAttachmentInfo {
    s_type: u32,
    p_next: *const c_void,
    image_view: VkImageView,
    image_layout: u32,
    resolve_mode: u32,
    resolve_image_view: VkImageView,
    resolve_image_layout: u32,
    load_op: u32,
    store_op: u32,
    clear_value: [u32; 4],
}

/// 72 bytes on LP64.
#[repr(C)]
struct VkRenderingInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    render_area: VkRect2D,
    layer_count: u32,
    view_mask: u32,
    color_attachment_count: u32,
    p_color_attachments: *const VkRenderingAttachmentInfo,
    p_depth_attachment: *const VkRenderingAttachmentInfo,
    p_stencil_attachment: *const VkRenderingAttachmentInfo,
}

const VK_SHARING_MODE_EXCLUSIVE: u32 = 0;
const VK_QUEUE_FAMILY_IGNORED: u32 = u32::MAX;
const VK_COMMAND_BUFFER_LEVEL_PRIMARY: u32 = 0;
const VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT: u32 = 0x2;
const VK_MEMORY_PROPERTY_HOST_COHERENT_BIT: u32 = 0x4;
const VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT: u32 = 0x1;
const VK_MAX_MEMORY_TYPES: usize = 32;

// Null-descriptor dummy resources (VK_EXT_robustness2 emulation).
const VK_STRUCTURE_TYPE_BUFFER_VIEW_CREATE_INFO: u32 = 13;
const VK_FORMAT_R8G8B8A8_UNORM: u32 = 37;
const VK_FILTER_NEAREST: u32 = 0;
const VK_SAMPLER_MIPMAP_MODE_NEAREST: u32 = 0;
const VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE: u32 = 2;
const VK_BUFFER_USAGE_TRANSFER_DST_BIT: u32 = 0x2;
const VK_BUFFER_USAGE_UNIFORM_BUFFER_BIT: u32 = 0x10;
const VK_BUFFER_USAGE_STORAGE_BUFFER_BIT: u32 = 0x20;
const VK_BUFFER_USAGE_UNIFORM_TEXEL_BUFFER_BIT: u32 = 0x40;
const VK_BUFFER_USAGE_STORAGE_TEXEL_BUFFER_BIT: u32 = 0x80;
const VK_IMAGE_USAGE_TRANSFER_DST_BIT: u32 = 0x2;
const VK_IMAGE_USAGE_SAMPLED_BIT: u32 = 0x4;
const VK_IMAGE_USAGE_STORAGE_BIT: u32 = 0x8;
const VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT: u32 = 0x10;

// M2b constants (Vulkan 1.0 values).
const VK_IMAGE_TILING_OPTIMAL: u32 = 0;
const VK_IMAGE_TYPE_2D: u32 = 1;
const VK_IMAGE_VIEW_TYPE_2D: u32 = 1;
const VK_IMAGE_ASPECT_COLOR_BIT: u32 = 0x1;
const VK_SAMPLE_COUNT_1_BIT: u32 = 1;
const VK_IMAGE_LAYOUT_UNDEFINED: u32 = 0;
const VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL: u32 = 2;
const VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL: u32 = 6;
const VK_ATTACHMENT_LOAD_OP_LOAD: u32 = 0;
const VK_ATTACHMENT_LOAD_OP_CLEAR: u32 = 1;
const VK_ATTACHMENT_LOAD_OP_DONT_CARE: u32 = 2;
const VK_ATTACHMENT_STORE_OP_STORE: u32 = 0;
const VK_ATTACHMENT_STORE_OP_DONT_CARE: u32 = 1;
const VK_PIPELINE_BIND_POINT_GRAPHICS: u32 = 0;
const VK_SHADER_STAGE_VERTEX_BIT: u32 = 0x1;
const VK_SHADER_STAGE_FRAGMENT_BIT: u32 = 0x10;
const VK_SHADER_STAGE_GEOMETRY_BIT: u32 = 0x8;
const VK_DYNAMIC_STATE_VIEWPORT: u32 = 0;
const VK_DYNAMIC_STATE_SCISSOR: u32 = 1;
const VK_SUBPASS_CONTENTS_INLINE: u32 = 0;
const VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT: u32 = 0x100;
const VK_ACCESS_TRANSFER_READ_BIT: u32 = 0x800;
const VK_ACCESS_TRANSFER_WRITE_BIT: u32 = 0x1000;
const VK_ACCESS_HOST_READ_BIT: u32 = 0x2000;
const VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT: u32 = 0x400;
const VK_PIPELINE_STAGE_TRANSFER_BIT: u32 = 0x1000;
const VK_PIPELINE_STAGE_HOST_BIT: u32 = 0x4000;

/// Map a guest dynamic state to the host state we actually replay. The
/// "with count" viewport/scissor variants are expanded into per-element
/// records, so they map to the base states; anything else unknown is dropped
/// (the host pipeline then keeps its static state).
fn host_dynamic_state(state: u32) -> Option<u32> {
    match state {
        // Vulkan 1.0 core states.
        VK_DYNAMIC_STATE_VIEWPORT..=8 => Some(state),
        // VK_EXT_extended_dynamic_state / Vulkan 1.3 states.
        1_000_267_000..=1_000_267_011 => Some(match state {
            1_000_267_003 => VK_DYNAMIC_STATE_VIEWPORT,
            1_000_267_004 => VK_DYNAMIC_STATE_SCISSOR,
            other => other,
        }),
        1_000_377_002 => Some(state), // DEPTH_BIAS_ENABLE
        _ => None,
    }
}

// Descriptor types (VkDescriptorType); the update protocol switches on these.
const VK_DESCRIPTOR_TYPE_SAMPLER: u32 = 0;
const VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER: u32 = 1;
const VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE: u32 = 2;
const VK_DESCRIPTOR_TYPE_STORAGE_IMAGE: u32 = 3;
const VK_DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER: u32 = 4;
const VK_DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER: u32 = 5;
const VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER: u32 = 6;
const VK_DESCRIPTOR_TYPE_STORAGE_BUFFER: u32 = 7;
const VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC: u32 = 8;
const VK_DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC: u32 = 9;
const VK_DESCRIPTOR_TYPE_INPUT_ATTACHMENT: u32 = 10;
const VK_DESCRIPTOR_TYPE_INLINE_UNIFORM_BLOCK: u32 = 1_000_138_000;

/// True for descriptor types whose update carries a `VkDescriptorImageInfo`.
fn descriptor_is_image(descriptor_type: u32) -> bool {
    matches!(
        descriptor_type,
        VK_DESCRIPTOR_TYPE_SAMPLER
            | VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER
            | VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE
            | VK_DESCRIPTOR_TYPE_STORAGE_IMAGE
            | VK_DESCRIPTOR_TYPE_INPUT_ATTACHMENT
    )
}

/// True for descriptor types whose update carries a `VkDescriptorBufferInfo`.
fn descriptor_is_buffer(descriptor_type: u32) -> bool {
    matches!(
        descriptor_type,
        VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER
            | VK_DESCRIPTOR_TYPE_STORAGE_BUFFER
            | VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC
            | VK_DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC
    )
}

/// True for descriptor types whose update carries a `VkBufferView`.
fn descriptor_is_texel_buffer(descriptor_type: u32) -> bool {
    matches!(
        descriptor_type,
        VK_DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER | VK_DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER
    )
}

/// One `VkMemoryType` parsed out of the 520-byte
/// `VkPhysicalDeviceMemoryProperties` blob (`u32 count` then 8-byte entries).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MemoryType {
    property_flags: u32,
    heap_index: u32,
}

fn memory_types(props: &[u8; PD_MEMORY_SIZE]) -> Vec<MemoryType> {
    let count = u32::from_le_bytes(props[0..4].try_into().unwrap()) as usize;
    let count = count.min(VK_MAX_MEMORY_TYPES);
    (0..count)
        .map(|i| {
            let off = 4 + i * 8;
            MemoryType {
                property_flags: u32::from_le_bytes(props[off..off + 4].try_into().unwrap()),
                heap_index: u32::from_le_bytes(props[off + 4..off + 8].try_into().unwrap()),
            }
        })
        .collect()
}

/// Pick the memory type used for an allocation. A valid host-visible request
/// is honoured; otherwise prefer HOST_VISIBLE|HOST_COHERENT, then the first
/// HOST_VISIBLE type. `None` when the request is out of range or nothing is
/// host visible.
fn choose_memory_type(
    props: &[u8; PD_MEMORY_SIZE],
    requested: u32,
) -> Option<(u32, MemoryType)> {
    let types = memory_types(props);
    let requested_type = *types.get(requested as usize)?;
    if requested_type.property_flags & VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT != 0 {
        return Some((requested, requested_type));
    }
    let index = types
        .iter()
        .position(|t| {
            t.property_flags
                & (VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)
                == (VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)
        })
        .or_else(|| {
            types
                .iter()
                .position(|t| t.property_flags & VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT != 0)
        })?;
    Some((index as u32, types[index]))
}

// ---------------------------------------------------------------------------
// version helpers
// ---------------------------------------------------------------------------

/// `VK_MAKE_API_VERSION(0, major, minor, patch)`.
pub const fn pack_version(major: u32, minor: u32, patch: u32) -> u32 {
    (major << 22) | (minor << 12) | patch
}

pub fn format_version(version: u32) -> String {
    format!(
        "{}.{}.{}",
        version >> 22,
        (version >> 12) & 0x3ff,
        version & 0xfff
    )
}

const VK_API_VERSION_1_3: u32 = pack_version(1, 3, 0);

fn vk_result_name(r: i32) -> &'static str {
    match r {
        0 => "VK_SUCCESS",
        1 => "VK_NOT_READY",
        2 => "VK_TIMEOUT",
        5 => "VK_INCOMPLETE",
        -1 => "VK_ERROR_OUT_OF_HOST_MEMORY",
        -2 => "VK_ERROR_OUT_OF_DEVICE_MEMORY",
        -3 => "VK_ERROR_INITIALIZATION_FAILED",
        -4 => "VK_ERROR_DEVICE_LOST",
        -9 => "VK_ERROR_INCOMPATIBLE_DRIVER",
        _ => "VkResult",
    }
}

fn vk_result(r: i32) -> String {
    format!("{} ({r})", vk_result_name(r))
}

// ---------------------------------------------------------------------------
// loader plumbing
// ---------------------------------------------------------------------------

struct DlHandle(*mut c_void);

impl Drop for DlHandle {
    fn drop(&mut self) {
        unsafe {
            dlclose(self.0);
        }
    }
}

fn dlerror_string() -> String {
    unsafe {
        let p = dlerror();
        if p.is_null() {
            "unknown dynamic loader error".to_string()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

/// dlopen `loader` and resolve `vkGetInstanceProcAddr`.
fn open_loader(loader: &str) -> Result<(DlHandle, VkGetInstanceProcAddr), String> {
    let loader_c =
        CString::new(loader).map_err(|_| format!("loader path contains a NUL byte: {loader}"))?;
    let handle = unsafe { dlopen(loader_c.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
    if handle.is_null() {
        return Err(format!("dlopen {loader}: {}", dlerror_string()));
    }
    let handle = DlHandle(handle);

    let symbol = CString::new("vkGetInstanceProcAddr").unwrap();
    let gipa_ptr = unsafe { dlsym(handle.0, symbol.as_ptr()) };
    if gipa_ptr.is_null() {
        return Err(format!("dlsym vkGetInstanceProcAddr: {}", dlerror_string()));
    }
    let gipa: VkGetInstanceProcAddr = unsafe { std::mem::transmute(gipa_ptr) };
    Ok((handle, gipa))
}

unsafe fn get_proc<T: Copy>(
    gipa: VkGetInstanceProcAddr,
    instance: VkInstance,
    name: &str,
) -> Result<T, String> {
    let cname = CString::new(name).map_err(|_| format!("invalid Vulkan command name: {name}"))?;
    match gipa(instance, cname.as_ptr()) {
        Some(f) => Ok(std::mem::transmute_copy(&f)),
        None => Err(format!("Vulkan loader has no {name}")),
    }
}

/// Enumerate the instance extensions advertised by the loaded Vulkan loader.
/// Returns the raw `VkExtensionProperties` records (`EXTENSION_PROPERTIES_SIZE`
/// bytes each: a NUL-terminated name followed by the spec version).
unsafe fn enumerate_instance_extensions(gipa: VkGetInstanceProcAddr) -> Result<Vec<u8>, i32> {
    let get: VkEnumerateInstanceExtensionProperties =
        get_proc(gipa, ptr::null_mut(), "vkEnumerateInstanceExtensionProperties")
            .map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
    let mut count: u32 = 0;
    let r = get(ptr::null(), &mut count, ptr::null_mut());
    if r != VK_SUCCESS && r != VK_INCOMPLETE {
        return Err(r);
    }
    let cap = (count as usize).min(MAX_EXTENSIONS);
    if cap == 0 {
        return Ok(Vec::new());
    }
    let bytes = cap * EXTENSION_PROPERTIES_SIZE;
    let mut words = vec![0u64; bytes.div_ceil(8)];
    let mut written = cap as u32;
    let r = get(ptr::null(), &mut written, words.as_mut_ptr() as *mut c_void);
    if r != VK_SUCCESS && r != VK_INCOMPLETE {
        return Err(r);
    }
    let len = (written as usize).min(cap) * EXTENSION_PROPERTIES_SIZE;
    Ok(words_to_vec(&words, len))
}

/// Instance extensions implemented guest-locally by the ICD. Surfaces wrap the
/// guest's own X11 window, so the host instance never needs them - and the
/// Android loader rejects them when the driver lacks them (Mali only has
/// `VK_KHR_android_surface`).
const GUEST_LOCAL_INSTANCE_EXTENSIONS: &[&[u8]] = &[
    b"VK_KHR_surface",
    b"VK_KHR_xlib_surface",
    b"VK_KHR_xcb_surface",
    b"VK_KHR_wayland_surface",
    b"VK_KHR_android_surface",
    b"VK_EXT_surface_maintenance1",
    b"VK_KHR_display",
    b"VK_EXT_display_surface_counter",
];

/// Intersect the instance extensions the guest requested with the ones the
/// host loader advertises, always dropping the guest-local surface
/// extensions. Returns `(forwarded, dropped)`.
fn filter_instance_extensions(
    requested: &[Vec<u8>],
    host_extensions: &[u8],
) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut forwarded = Vec::new();
    let mut dropped = Vec::new();
    for ext in requested {
        let guest_local = GUEST_LOCAL_INSTANCE_EXTENSIONS
            .iter()
            .any(|local| *local == ext.as_slice());
        let supported = host_extensions
            .chunks_exact(EXTENSION_PROPERTIES_SIZE)
            .any(|record| {
                let end = record
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(record.len());
                &record[..end] == ext.as_slice()
            });
        if supported && !guest_local {
            forwarded.push(ext.clone());
        } else {
            dropped.push(ext.clone());
        }
    }
    (forwarded, dropped)
}

/// Device extensions implemented or emulated by the ICD itself. They are
/// advertised in the guest even when the host driver lacks them.
const VK_EXT_ROBUSTNESS_2_EXTENSION_NAME: &[u8] = b"VK_EXT_robustness2";
const VK_KHR_MAINTENANCE_5_EXTENSION_NAME: &[u8] = b"VK_KHR_maintenance5";

fn extension_supported(host_extensions: &[u8], name: &[u8]) -> bool {
    host_extensions
        .chunks_exact(EXTENSION_PROPERTIES_SIZE)
        .any(|record| {
            let end = record.iter().position(|&b| b == 0).unwrap_or(record.len());
            &record[..end] == name
        })
}

/// Intersect the device extensions the guest requested with the ones the host
/// advertises. Emulated extensions (maintenance5, robustness2) are dropped
/// when the host does not have them - the ICD fakes them guest-side - so the
/// host `vkCreateDevice` never fails with VK_ERROR_EXTENSION_NOT_PRESENT.
fn filter_device_extensions(
    requested: &[Vec<u8>],
    host_extensions: &[u8],
) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut forwarded = Vec::new();
    let mut dropped = Vec::new();
    for ext in requested {
        if extension_supported(host_extensions, ext) {
            forwarded.push(ext.clone());
        } else {
            dropped.push(ext.clone());
        }
    }
    (forwarded, dropped)
}

/// Intersects a requested feature chain with the values the host supports.
/// Every 32-bit word after the sType/pNext prefix is treated as a feature
/// value: booleans (the host reports 0/1) are ANDed, numeric limits keep the
/// smaller value. Entries the host did not fill come back zeroed, so the
/// device is created with exactly the subset the host can honor.
fn intersect_feature_chain(requested: &[ChainEntry], supported: &[ChainEntry]) -> Vec<ChainEntry> {
    requested
        .iter()
        .enumerate()
        .map(|(i, req)| {
            let mut data = req.data.clone();
            let support = supported
                .get(i)
                .filter(|s| s.s_type == req.s_type && s.data.len() == req.data.len());
            let mut offset = 16.min(data.len());
            while offset + 4 <= data.len() {
                let req_word = u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());
                let word = match support {
                    Some(s) => {
                        let sup =
                            u32::from_le_bytes(s.data[offset..offset + 4].try_into().unwrap());
                        if req_word == 0 || sup == 0 {
                            0
                        } else if sup == 1 {
                            req_word & 1
                        } else {
                            req_word.min(sup)
                        }
                    }
                    None => 0,
                };
                data[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
                offset += 4;
            }
            ChainEntry {
                s_type: req.s_type,
                data,
            }
        })
        .collect()
}

/// Feature structs whose extension was not forwarded must not reach the host
/// `vkCreateDevice`; the driver would ignore them at best and reject the
/// unknown feature bits at worst. The ICD emulates them guest-side instead.
fn filter_feature_chain(
    chain: &[ChainEntry],
    forwarded_extensions: &[Vec<u8>],
) -> Vec<ChainEntry> {
    let has = |name: &[u8]| forwarded_extensions.iter().any(|e| e.as_slice() == name);
    let robustness2 = has(VK_EXT_ROBUSTNESS_2_EXTENSION_NAME);
    let maintenance5 = has(VK_KHR_MAINTENANCE_5_EXTENSION_NAME);
    chain
        .iter()
        .filter(|entry| match entry.s_type {
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ROBUSTNESS_2_FEATURES_EXT => robustness2,
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MAINTENANCE_5_FEATURES_KHR => maintenance5,
            _ => true,
        })
        .cloned()
        .collect()
}

unsafe fn create_instance(gipa: VkGetInstanceProcAddr) -> Result<VkInstance, String> {
    let create: VkCreateInstance = get_proc(gipa, ptr::null_mut(), "vkCreateInstance")?;
    let app_name = CString::new("uml4t").unwrap();
    let engine_name = CString::new("uml4t").unwrap();
    let app = VkApplicationInfo {
        s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
        p_next: ptr::null(),
        p_application_name: app_name.as_ptr(),
        application_version: pack_version(1, 0, 0),
        p_engine_name: engine_name.as_ptr(),
        engine_version: pack_version(1, 0, 0),
        api_version: VK_API_VERSION_1_3,
    };
    let info = VkInstanceCreateInfo {
        s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        p_next: ptr::null(),
        flags: 0,
        p_application_info: &app,
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: 0,
        pp_enabled_extension_names: ptr::null(),
    };
    let mut instance: VkInstance = ptr::null_mut();
    let r = create(&info, ptr::null(), &mut instance);
    if r != VK_SUCCESS {
        return Err(format!("vkCreateInstance failed: {}", vk_result(r)));
    }
    if instance.is_null() {
        return Err("vkCreateInstance returned a null instance".to_string());
    }
    Ok(instance)
}

/// Create a device with the given queue create infos (priority clamped to
/// [0, 1]) and feature chain. Shared by `--selftest` and the RPC host.
unsafe fn create_device_raw(
    gipa: VkGetInstanceProcAddr,
    instance: VkInstance,
    pd: VkPhysicalDevice,
    queues: &[QueueCreateInfo],
    extensions: &[CString],
    feature_nodes: &mut [Vec<u64>],
) -> Result<VkDevice, i32> {
    let create: VkCreateDevice = get_proc(gipa, instance, "vkCreateDevice")
        .map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
    let priorities: Vec<Vec<f32>> = queues
        .iter()
        .map(|q| {
            (0..q.queue_count as usize)
                .map(|i| {
                    let p = f32::from_bits(q.priorities.get(i).copied().unwrap_or(1.0f32.to_bits()));
                    if p.is_nan() { 1.0 } else { p.clamp(0.0, 1.0) }
                })
                .collect()
        })
        .collect();
    let queue_infos: Vec<VkDeviceQueueCreateInfo> = queues
        .iter()
        .zip(&priorities)
        .map(|(q, prio)| VkDeviceQueueCreateInfo {
            s_type: VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            queue_family_index: q.family_index,
            queue_count: q.queue_count,
            p_queue_priorities: if prio.is_empty() {
                ptr::null()
            } else {
                prio.as_ptr()
            },
        })
        .collect();
    let ext_ptrs: Vec<*const c_char> = extensions.iter().map(|e| e.as_ptr()).collect();
    let info = VkDeviceCreateInfo {
        s_type: VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        p_next: if feature_nodes.is_empty() {
            ptr::null()
        } else {
            feature_nodes[0].as_mut_ptr() as *const c_void
        },
        flags: 0,
        queue_create_info_count: queue_infos.len() as u32,
        p_queue_create_infos: if queue_infos.is_empty() {
            ptr::null()
        } else {
            queue_infos.as_ptr()
        },
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: ext_ptrs.len() as u32,
        pp_enabled_extension_names: if ext_ptrs.is_empty() {
            ptr::null()
        } else {
            ext_ptrs.as_ptr()
        },
        p_enabled_features: ptr::null(),
    };
    let mut device: VkDevice = ptr::null_mut();
    let r = create(pd, &info, ptr::null(), &mut device);
    if r != VK_SUCCESS {
        return Err(r);
    }
    if device.is_null() {
        return Err(VK_ERROR_INITIALIZATION_FAILED);
    }
    Ok(device)
}

const SELFTEST_BUFFER_SIZE: u64 = 4096;
const SELFTEST_FILL_PATTERN: u32 = 0xA5A5_A5A5;

/// M2a selftest: allocate 4096 bytes, create a buffer, fill it through a
/// command buffer, read it back through a mapping and verify every byte.
/// Failures are reported, never fatal to the rest of the selftest.
unsafe fn probe_buffer(
    gipa: VkGetInstanceProcAddr,
    instance: VkInstance,
    pd: VkPhysicalDevice,
    device: VkDevice,
) -> Result<(), String> {
    let get_memory: VkGetPhysicalDeviceMemoryProperties =
        get_proc(gipa, instance, "vkGetPhysicalDeviceMemoryProperties")?;
    let mut words = [0u64; PD_MEMORY_SIZE / 8];
    get_memory(pd, words.as_mut_ptr() as *mut c_void);
    let mut props = [0u8; PD_MEMORY_SIZE];
    props.copy_from_slice(std::slice::from_raw_parts(
        words.as_ptr() as *const u8,
        PD_MEMORY_SIZE,
    ));
    let types = memory_types(&props);
    let type_index = types
        .iter()
        .position(|t| {
            t.property_flags
                & (VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)
                == (VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)
        })
        .or_else(|| {
            types
                .iter()
                .position(|t| t.property_flags & VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT != 0)
        })
        .ok_or("no host-visible memory type")? as u32;

    let allocate: VkAllocateMemory = get_proc(gipa, instance, "vkAllocateMemory")?;
    let create_buffer: VkCreateBuffer = get_proc(gipa, instance, "vkCreateBuffer")?;
    let get_requirements: VkGetBufferMemoryRequirements =
        get_proc(gipa, instance, "vkGetBufferMemoryRequirements")?;
    let bind: VkBindBufferMemory = get_proc(gipa, instance, "vkBindBufferMemory")?;
    let get_queue: VkGetDeviceQueue = get_proc(gipa, instance, "vkGetDeviceQueue")?;
    let create_pool: VkCreateCommandPool =
        get_proc(gipa, instance, "vkCreateCommandPool")?;
    let allocate_cmd: VkAllocateCommandBuffers =
        get_proc(gipa, instance, "vkAllocateCommandBuffers")?;
    let begin: VkBeginCommandBuffer = get_proc(gipa, instance, "vkBeginCommandBuffer")?;
    let fill: VkCmdFillBuffer = get_proc(gipa, instance, "vkCmdFillBuffer")?;
    let end: VkEndCommandBuffer = get_proc(gipa, instance, "vkEndCommandBuffer")?;
    let submit: VkQueueSubmit = get_proc(gipa, instance, "vkQueueSubmit")?;
    let wait: VkQueueWaitIdle = get_proc(gipa, instance, "vkQueueWaitIdle")?;
    let map: VkMapMemory = get_proc(gipa, instance, "vkMapMemory")?;
    let unmap: VkUnmapMemory = get_proc(gipa, instance, "vkUnmapMemory")?;

    let mut memory: VkDeviceMemory = ptr::null_mut();
    let mut buffer: VkBuffer = ptr::null_mut();
    let mut pool: VkCommandPool = ptr::null_mut();
    let mut cmd: VkCommandBuffer = ptr::null_mut();
    let mut mapped: *mut c_void = ptr::null_mut();
    let mut queue: VkQueue = ptr::null_mut();

    let result = (|| -> Result<(), String> {
        let info = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: ptr::null(),
            allocation_size: SELFTEST_BUFFER_SIZE,
            memory_type_index: type_index,
        };
        let r = allocate(device, &info, ptr::null(), &mut memory);
        if r != VK_SUCCESS {
            return Err(format!("vkAllocateMemory: {}", vk_result(r)));
        }

        let buffer_info = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            size: SELFTEST_BUFFER_SIZE,
            usage: BUFFER_USAGE_STORAGE | BUFFER_USAGE_TRANSFER_SRC | BUFFER_USAGE_TRANSFER_DST,
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            p_queue_family_indices: ptr::null(),
        };
        let r = create_buffer(device, &buffer_info, ptr::null(), &mut buffer);
        if r != VK_SUCCESS {
            return Err(format!("vkCreateBuffer: {}", vk_result(r)));
        }
        let mut requirements = VkMemoryRequirements::default();
        get_requirements(device, buffer, &mut requirements);
        if requirements.size > SELFTEST_BUFFER_SIZE {
            return Err(format!(
                "buffer needs {} bytes, only {} allocated",
                requirements.size, SELFTEST_BUFFER_SIZE
            ));
        }
        let r = bind(device, buffer, memory, 0);
        if r != VK_SUCCESS {
            return Err(format!("vkBindBufferMemory: {}", vk_result(r)));
        }

        get_queue(device, 0, 0, &mut queue);
        if queue.is_null() {
            return Err("vkGetDeviceQueue returned null".to_string());
        }
        let pool_info = VkCommandPoolCreateInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            queue_family_index: 0,
        };
        let r = create_pool(device, &pool_info, ptr::null(), &mut pool);
        if r != VK_SUCCESS {
            return Err(format!("vkCreateCommandPool: {}", vk_result(r)));
        }
        let alloc_info = VkCommandBufferAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
            p_next: ptr::null(),
            command_pool: pool,
            level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
            command_buffer_count: 1,
        };
        let r = allocate_cmd(device, &alloc_info, &mut cmd);
        if r != VK_SUCCESS {
            return Err(format!("vkAllocateCommandBuffers: {}", vk_result(r)));
        }
        let begin_info = VkCommandBufferBeginInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
            p_next: ptr::null(),
            flags: 0,
            p_inheritance_info: ptr::null(),
        };
        let r = begin(cmd, &begin_info);
        if r != VK_SUCCESS {
            return Err(format!("vkBeginCommandBuffer: {}", vk_result(r)));
        }
        fill(cmd, buffer, 0, SELFTEST_BUFFER_SIZE, SELFTEST_FILL_PATTERN);
        let r = end(cmd);
        if r != VK_SUCCESS {
            return Err(format!("vkEndCommandBuffer: {}", vk_result(r)));
        }
        let submit_info = VkSubmitInfo {
            s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
            p_next: ptr::null(),
            wait_semaphore_count: 0,
            p_wait_semaphores: ptr::null(),
            p_wait_dst_stage_mask: ptr::null(),
            command_buffer_count: 1,
            p_command_buffers: &cmd,
            signal_semaphore_count: 0,
            p_signal_semaphores: ptr::null(),
        };
        let r = submit(queue, 1, &submit_info, ptr::null_mut());
        if r != VK_SUCCESS {
            return Err(format!("vkQueueSubmit: {}", vk_result(r)));
        }
        let r = wait(queue);
        if r != VK_SUCCESS {
            return Err(format!("vkQueueWaitIdle: {}", vk_result(r)));
        }

        let r = map(device, memory, 0, SELFTEST_BUFFER_SIZE, 0, &mut mapped);
        if r != VK_SUCCESS {
            return Err(format!("vkMapMemory: {}", vk_result(r)));
        }
        let bytes =
            std::slice::from_raw_parts(mapped as *const u8, SELFTEST_BUFFER_SIZE as usize);
        let expected = SELFTEST_FILL_PATTERN.to_le_bytes();
        for (i, byte) in bytes.iter().enumerate() {
            if *byte != expected[i % 4] {
                return Err(format!(
                    "readback mismatch at byte {i}: 0x{byte:02x} != 0x{:02x}",
                    expected[i % 4]
                ));
            }
        }
        Ok(())
    })();

    if !mapped.is_null() {
        unmap(device, memory);
    }
    if !cmd.is_null() {
        if let Ok(free) = get_proc::<VkFreeCommandBuffers>(gipa, instance, "vkFreeCommandBuffers")
        {
            free(device, pool, 1, &cmd);
        }
    }
    if !pool.is_null() {
        if let Ok(destroy) =
            get_proc::<VkDestroyCommandPool>(gipa, instance, "vkDestroyCommandPool")
        {
            destroy(device, pool, ptr::null());
        }
    }
    if !buffer.is_null() {
        if let Ok(destroy) = get_proc::<VkDestroyBuffer>(gipa, instance, "vkDestroyBuffer") {
            destroy(device, buffer, ptr::null());
        }
    }
    if !memory.is_null() {
        if let Ok(free) = get_proc::<VkFreeMemory>(gipa, instance, "vkFreeMemory") {
            free(device, memory, ptr::null());
        }
    }
    result
}

unsafe fn probe_device(
    gipa: VkGetInstanceProcAddr,
    instance: VkInstance,
) -> Result<(), String> {
    let enumerate: VkEnumeratePhysicalDevices =
        get_proc(gipa, instance, "vkEnumeratePhysicalDevices")?;
    let get_props: VkGetPhysicalDeviceProperties =
        get_proc(gipa, instance, "vkGetPhysicalDeviceProperties")?;

    // Two-call idiom: count first, then the handles.
    let mut count: u32 = 0;
    let r = enumerate(instance, &mut count, ptr::null_mut());
    if r != VK_SUCCESS && r != VK_INCOMPLETE {
        return Err(format!(
            "vkEnumeratePhysicalDevices(count) failed: {}",
            vk_result(r)
        ));
    }
    if count == 0 {
        return Err("no Vulkan physical devices".to_string());
    }
    let mut devices: Vec<VkPhysicalDevice> = vec![ptr::null_mut(); count as usize];
    let r = enumerate(instance, &mut count, devices.as_mut_ptr());
    if r != VK_SUCCESS && r != VK_INCOMPLETE {
        return Err(format!(
            "vkEnumeratePhysicalDevices(devices) failed: {}",
            vk_result(r)
        ));
    }
    let device = devices[0];
    if device.is_null() {
        return Err("Vulkan returned a null physical device".to_string());
    }

    let mut props: VkPhysicalDeviceProperties = std::mem::zeroed();
    get_props(device, &mut props);

    let name = CStr::from_ptr(props.device_name.as_ptr()).to_string_lossy();
    println!("device: {name}");
    println!("api: {}", format_version(props.api_version));
    println!("driver: 0x{:x}", props.driver_version);
    println!("vendor: 0x{:x}", props.vendor_id);
    println!("type: {}", props.device_type);

    // Best-effort device creation; a failure is reported but not fatal.
    let selftest_queue = QueueCreateInfo {
        family_index: 0,
        queue_count: 1,
        priorities: vec![1.0f32.to_bits()],
    };
    match create_device_raw(gipa, instance, device, &[selftest_queue], &[], &mut []) {
        Ok(dev) => {
            println!("device: ok");
            match probe_buffer(gipa, instance, device, dev) {
                Ok(()) => println!("buffer: ok"),
                Err(e) => println!("buffer: {e}"),
            }
            if let Ok(destroy) = get_proc::<VkDestroyDevice>(gipa, instance, "vkDestroyDevice")
            {
                destroy(dev, ptr::null());
            }
        }
        Err(e) => println!("device: {}", vk_result(e)),
    }
    Ok(())
}

/// Load `loader`, create a Vulkan 1.3 instance and print physical device 0.
pub fn selftest(loader: &str) -> Result<(), String> {
    let (_handle, gipa) = open_loader(loader)?;
    let instance = unsafe { create_instance(gipa)? };
    let result = unsafe { probe_device(gipa, instance) };
    if let Ok(destroy) = unsafe { get_proc::<VkDestroyInstance>(gipa, instance, "vkDestroyInstance") }
    {
        unsafe {
            destroy(instance, ptr::null());
        }
    }
    result
}

// ---------------------------------------------------------------------------
// Vulkan-RPC protocol (mirrored by rust/vk/icd/vk_rpc.h)
// ---------------------------------------------------------------------------

/// `"U4VK"` read as a little-endian u32.
pub const PROTOCOL_MAGIC: u32 = 0x4B56_3455;
pub const PROTOCOL_VERSION: u16 = 1;
pub const HEADER_LEN: usize = 16;
pub const MAX_PAYLOAD: usize = 1024 * 1024;
pub const REPLY_FLAG: u16 = 0x8000;

pub const OP_HELLO: u16 = 1;
pub const OP_INSTANCE_CREATE: u16 = 2;
pub const OP_INSTANCE_DESTROY: u16 = 3;
pub const OP_ENUM_PHYSICAL_DEVICES: u16 = 4;
pub const OP_PD_PROPERTIES: u16 = 5;
pub const OP_PD_FEATURES: u16 = 6;
pub const OP_PD_QUEUE_FAMILIES: u16 = 7;
pub const OP_PD_MEMORY: u16 = 8;
pub const OP_PD_EXTENSIONS: u16 = 9;
pub const OP_INSTANCE_EXTENSIONS: u16 = 10;
pub const OP_PD_FEATURES2: u16 = 11;
pub const OP_PD_PROPERTIES2: u16 = 12;
pub const OP_PD_FORMAT_PROPERTIES: u16 = 13;
pub const OP_PD_IMAGE_FORMAT_PROPERTIES: u16 = 14;
pub const OP_DEVICE_CREATE: u16 = 20;
pub const OP_DEVICE_DESTROY: u16 = 21;
pub const OP_MEMORY_ALLOCATE: u16 = 30;
pub const OP_MEMORY_FREE: u16 = 31;
pub const OP_BUFFER_CREATE: u16 = 32;
pub const OP_BUFFER_DESTROY: u16 = 33;
pub const OP_BUFFER_WRITE: u16 = 34;
pub const OP_BUFFER_READ: u16 = 35;
pub const OP_FILL_AND_WAIT: u16 = 36;
pub const OP_MEMORY_QUERY: u16 = 37;
pub const OP_IMAGE_READ: u16 = 38;
pub const OP_IMAGE_CREATE: u16 = 40;
pub const OP_IMAGE_DESTROY: u16 = 41;
pub const OP_IMAGE_BIND: u16 = 42;
pub const OP_IMAGE_VIEW_CREATE: u16 = 43;
pub const OP_IMAGE_VIEW_DESTROY: u16 = 44;
pub const OP_RENDER_PASS_CREATE: u16 = 50;
pub const OP_RENDER_PASS_DESTROY: u16 = 51;
pub const OP_FRAMEBUFFER_CREATE: u16 = 52;
pub const OP_FRAMEBUFFER_DESTROY: u16 = 53;
pub const OP_SHADER_CREATE: u16 = 60;
pub const OP_SHADER_DESTROY: u16 = 61;
pub const OP_PIPELINE_LAYOUT_CREATE: u16 = 62;
pub const OP_PIPELINE_LAYOUT_DESTROY: u16 = 63;
pub const OP_PIPELINE_CREATE: u16 = 64;
pub const OP_PIPELINE_DESTROY: u16 = 65;
pub const OP_FENCE_CREATE: u16 = 70;
pub const OP_FENCE_DESTROY: u16 = 71;
pub const OP_FENCE_WAIT: u16 = 72;
pub const OP_FENCE_RESET: u16 = 73;
pub const OP_CMD_EXECUTE: u16 = 80;
pub const OP_DESCRIPTOR_SET_LAYOUT_CREATE: u16 = 90;
pub const OP_DESCRIPTOR_SET_LAYOUT_DESTROY: u16 = 91;
pub const OP_DESCRIPTOR_POOL_CREATE: u16 = 92;
pub const OP_DESCRIPTOR_POOL_DESTROY: u16 = 93;
pub const OP_DESCRIPTOR_POOL_RESET: u16 = 94;
pub const OP_DESCRIPTOR_SET_ALLOCATE: u16 = 95;
pub const OP_DESCRIPTOR_SET_FREE: u16 = 96;
pub const OP_DESCRIPTOR_SET_UPDATE: u16 = 97;
pub const OP_SAMPLER_CREATE: u16 = 98;
pub const OP_SAMPLER_DESTROY: u16 = 99;

/// Command stream record types (`OP_CMD_EXECUTE` payload).
pub const REC_BEGIN_RENDER_PASS: u32 = 1;
pub const REC_END_RENDER_PASS: u32 = 2;
pub const REC_BIND_PIPELINE: u32 = 3;
pub const REC_SET_VIEWPORT: u32 = 4;
pub const REC_SET_SCISSOR: u32 = 5;
pub const REC_DRAW: u32 = 6;
pub const REC_COPY_IMAGE_TO_BUFFER: u32 = 7;
pub const REC_BIND_DESCRIPTOR_SETS: u32 = 8;
pub const REC_PUSH_CONSTANTS: u32 = 9;
pub const REC_BIND_VERTEX_BUFFERS: u32 = 10;
pub const REC_BIND_INDEX_BUFFER: u32 = 11;
pub const REC_DRAW_INDEXED: u32 = 12;
pub const REC_DRAW_INDIRECT: u32 = 13;
pub const REC_BEGIN_RENDERING: u32 = 14;
pub const REC_END_RENDERING: u32 = 15;
/* M4 dynamic state records, replayed with the matching vkCmdSet* call. */
pub const REC_SET_DEPTH_TEST_ENABLE: u32 = 16;
pub const REC_SET_DEPTH_WRITE_ENABLE: u32 = 17;
pub const REC_SET_CULL_MODE: u32 = 18;
pub const REC_SET_FRONT_FACE: u32 = 19;
pub const REC_SET_PRIMITIVE_TOPOLOGY: u32 = 20;
pub const REC_SET_DEPTH_BOUNDS: u32 = 21;
pub const REC_SET_STENCIL_OP: u32 = 22;
pub const REC_SET_BLEND_CONSTANTS: u32 = 23;
pub const REC_SET_LINE_WIDTH: u32 = 24;
pub const REC_SET_DEPTH_BIAS: u32 = 25;
pub const REC_SET_STENCIL_COMPARE_MASK: u32 = 26;
pub const REC_SET_STENCIL_WRITE_MASK: u32 = 27;
pub const REC_SET_STENCIL_REFERENCE: u32 = 28;
pub const REC_SET_DEPTH_COMPARE_OP: u32 = 29;
pub const REC_SET_DEPTH_BOUNDS_TEST_ENABLE: u32 = 30;
pub const REC_SET_DEPTH_BIAS_ENABLE: u32 = 31;
pub const REC_SET_STENCIL_TEST_ENABLE: u32 = 32;
pub const REC_BIND_VERTEX_BUFFERS2: u32 = 33;
pub const REC_CLEAR_ATTACHMENTS: u32 = 34;
pub const REC_CLEAR_COLOR_IMAGE: u32 = 35;
pub const REC_CLEAR_DEPTH_STENCIL_IMAGE: u32 = 36;
pub const REC_UPDATE_BUFFER: u32 = 37;
pub const REC_COPY_BUFFER: u32 = 38;
pub const REC_COPY_BUFFER_TO_IMAGE: u32 = 39;
pub const REC_COPY_IMAGE: u32 = 40;
pub const REC_BLIT_IMAGE: u32 = 41;
pub const REC_PIPELINE_BARRIER: u32 = 42;

/// Buffer usage flags used by the selftest and the lavapipe loopback.
pub const BUFFER_USAGE_TRANSFER_SRC: u32 = 0x1;
pub const BUFFER_USAGE_TRANSFER_DST: u32 = 0x2;
pub const BUFFER_USAGE_STORAGE: u32 = 0x20;

/// Caps agreed with the guest ICD.
pub const MAX_PHYSICAL_DEVICES: usize = 16;
pub const MAX_QUEUE_FAMILIES: usize = 64;
pub const MAX_EXTENSIONS: usize = 1024;
/// Queue create infos forwarded by one `vkCreateDevice`
/// (`UML4T_VK_MAX_QUEUE_INFOS` in the ICD protocol).
pub const MAX_QUEUE_CREATE_INFOS: usize = 8;
/// Per-info queue count accepted off the wire; the host family's queueCount
/// is the real limit and clamps this further.
pub const MAX_QUEUES_PER_CREATE_INFO: u32 = 64;
/// Color attachments accepted by one recorded dynamic rendering pass.
pub const MAX_RENDER_ATTACHMENTS: usize = 4;
/// Viewport/scissor rectangles accepted per graphics pipeline
/// (`UML4T_VK_MAX_VIEWPORTS` in the ICD protocol).
pub const MAX_VIEWPORTS: usize = 16;
/// Attachments of one classic render pass (4 color + depth/stencil).
pub const MAX_RENDER_PASS_ATTACHMENTS: usize = 5;
/// Clear values accepted by one recorded classic render pass begin
/// (4 color attachments + depth/stencil).
pub const MAX_CLEAR_VALUES: usize = 5;
/// Upper bounds for one recorded clear command.
pub const MAX_CLEAR_ATTACHMENTS: usize = 4;
pub const MAX_CLEAR_RECTS: usize = 16;
pub const MAX_IMAGE_RANGES: usize = 8;

pub const PD_PROPERTIES_SIZE: usize = 824;
pub const PD_FEATURES_SIZE: usize = 220;
pub const QUEUE_FAMILY_PROPERTIES_SIZE: usize = 24;
pub const PD_MEMORY_SIZE: usize = 520;
pub const EXTENSION_PROPERTIES_SIZE: usize = 260;

/// Upper bounds for a forwarded pNext chain (`u32 count, entries...`).
pub const MAX_CHAIN: usize = 32;
pub const MAX_CHAIN_STRUCT: usize = 4096;
/// LP64 offset of `pNext` inside every Vulkan struct that has one.
pub const VK_PNEXT_OFFSET: usize = 8;

/// UDP health check: the ICD sends `U4VP`, the daemon answers `U4VQ`.
pub const PING_REQUEST: &[u8; 4] = b"U4VP";
pub const PING_REPLY: &[u8; 4] = b"U4VQ";

/// 16-byte little-endian header, used for requests and replies alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Header {
    magic: u32,
    version: u16,
    opcode: u16,
    request_id: u32,
    payload_len: u32,
}

impl Header {
    fn parse(buf: &[u8]) -> Option<Header> {
        if buf.len() < HEADER_LEN {
            return None;
        }
        Some(Header {
            magic: u32::from_le_bytes(buf[0..4].try_into().unwrap()),
            version: u16::from_le_bytes(buf[4..6].try_into().unwrap()),
            opcode: u16::from_le_bytes(buf[6..8].try_into().unwrap()),
            request_id: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            payload_len: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
        })
    }

    fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.opcode.to_le_bytes());
        out[8..12].copy_from_slice(&self.request_id.to_le_bytes());
        out[12..16].copy_from_slice(&self.payload_len.to_le_bytes());
        out
    }
}

/// Bounds-checked reader for protocol payloads.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Reader<'a> {
        Reader { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn u16(&mut self) -> Option<u16> {
        let b = self.bytes(2)?;
        Some(u16::from_le_bytes(b.try_into().unwrap()))
    }

    fn u32(&mut self) -> Option<u32> {
        let b = self.bytes(4)?;
        Some(u32::from_le_bytes(b.try_into().unwrap()))
    }

    fn u64(&mut self) -> Option<u64> {
        let b = self.bytes(8)?;
        Some(u64::from_le_bytes(b.try_into().unwrap()))
    }

    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.remaining() < n {
            return None;
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Some(out)
    }

    /// `u32 len + bytes`; the bytes are returned verbatim (they become C
    /// strings on the other side, so they need not be UTF-8).
    fn string(&mut self) -> Option<Vec<u8>> {
        let len = self.u32()? as usize;
        Some(self.bytes(len)?.to_vec())
    }

    /// `u32 count` followed by `count` x (u32 sType, u32 size, bytes).
    fn chain(&mut self) -> Option<Vec<ChainEntry>> {
        let count = self.u32()? as usize;
        if count > MAX_CHAIN {
            return None;
        }
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let s_type = self.u32()?;
            let size = self.u32()? as usize;
            if size > MAX_CHAIN_STRUCT {
                return None;
            }
            let data = self.bytes(size)?.to_vec();
            out.push(ChainEntry { s_type, data });
        }
        Some(out)
    }
}

/// Append-only writer for protocol payloads (tests and the loopback client).
#[cfg(test)]
#[derive(Default)]
struct Writer {
    buf: Vec<u8>,
}

#[cfg(test)]
impl Writer {
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn raw(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn string(&mut self, bytes: &[u8]) {
        self.u32(bytes.len() as u32);
        self.raw(bytes);
    }
}

/// A reply frame under construction: `i32 VkResult` first, then the body.
struct Reply {
    opcode: u16,
    request_id: u32,
    payload: Vec<u8>,
}

impl Reply {
    fn new(opcode: u16, request_id: u32, result: i32) -> Reply {
        Reply {
            opcode,
            request_id,
            payload: result.to_le_bytes().to_vec(),
        }
    }

    fn u16(&mut self, v: u16) {
        self.payload.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.payload.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.payload.extend_from_slice(&v.to_le_bytes());
    }

    fn raw(&mut self, bytes: &[u8]) {
        self.payload.extend_from_slice(bytes);
    }

    fn chain(&mut self, entries: &[ChainEntry]) {
        self.u32(entries.len() as u32);
        for entry in entries {
            self.u32(entry.s_type);
            self.u32(entry.data.len() as u32);
            self.raw(&entry.data);
        }
    }

    fn encode(&self) -> Vec<u8> {
        let header = Header {
            magic: PROTOCOL_MAGIC,
            version: PROTOCOL_VERSION,
            opcode: self.opcode | REPLY_FLAG,
            request_id: self.request_id,
            payload_len: self.payload.len() as u32,
        };
        let mut out = header.encode().to_vec();
        out.extend_from_slice(&self.payload);
        out
    }
}

/// What the connection loop should do after a request.
struct Outcome {
    reply: Vec<u8>,
    close: bool,
}

impl Outcome {
    fn reply(reply: Reply) -> Outcome {
        Outcome {
            reply: reply.encode(),
            close: false,
        }
    }

    fn error(opcode: u16, request_id: u32, result: i32) -> Outcome {
        Outcome::reply(Reply::new(opcode, request_id, result))
    }

    /// Malformed payload: answer with an error, then drop the connection.
    fn malformed(opcode: u16, request_id: u32) -> Outcome {
        Outcome {
            reply: Reply::new(opcode, request_id, VK_ERROR_INITIALIZATION_FAILED).encode(),
            close: true,
        }
    }

    fn result(&self) -> i32 {
        i32::from_le_bytes(self.reply[HEADER_LEN..HEADER_LEN + 4].try_into().unwrap())
    }
}

/// Constant-time byte comparison (length is not secret).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// typed handle table
// ---------------------------------------------------------------------------

/// A created device plus the single queue M1b/M2a support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeviceObj {
    device: VkDevice,
    /// Physical-device handle, for memory-properties queries.
    pd: u64,
    queue: VkQueue,
    queue_family_index: u32,
    /// The host lacks VK_EXT_robustness2, so null descriptors are replaced
    /// with dummy resources before they reach the driver.
    null_emulation: bool,
}

/// A `VkDeviceMemory` allocation. `mapping` is filled lazily on first use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MemoryObj {
    device: u64,
    memory: VkDeviceMemory,
    size: u64,
    type_index: u32,
    host_visible: bool,
    mapping: *mut c_void,
}

/// A `VkBuffer` bound into a memory allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BufferObj {
    device: u64,
    buffer: VkBuffer,
    memory: u64,
    offset: u64,
    size: u64,
    usage: u32,
}

/// A `VkImage` plus the memory requirements reported at creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ImageObj {
    device: u64,
    image: VkImage,
    memory: u64,
    offset: u64,
    size: u64,
    alignment: u64,
    memory_type_bits: u32,
    width: u32,
    height: u32,
    format: u32,
    usage: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ImageViewObj {
    device: u64,
    view: VkImageView,
    image: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RenderPassObj {
    device: u64,
    render_pass: VkRenderPass,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FramebufferObj {
    device: u64,
    framebuffer: VkFramebuffer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShaderObj {
    device: u64,
    shader: VkShaderModule,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PipelineLayoutObj {
    device: u64,
    layout: VkPipelineLayout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PipelineObj {
    device: u64,
    pipeline: VkPipeline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FenceObj {
    device: u64,
    fence: VkFence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DescriptorSetLayoutObj {
    device: u64,
    layout: VkDescriptorSetLayout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DescriptorPoolObj {
    device: u64,
    pool: VkDescriptorPool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DescriptorSetObj {
    device: u64,
    pool: u64,
    set: VkDescriptorSet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SamplerObj {
    device: u64,
    sampler: VkSampler,
}

/// Dummy resources bound in place of null descriptor entries. The Mali driver
/// crashes on VK_NULL_HANDLE descriptors even though the ICD advertises
/// VK_EXT_robustness2 nullDescriptor (emulated); zink relies on it. Created
/// lazily on the first null descriptor write of a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NullDescriptorObjects {
    buffer: VkBuffer,
    buffer_memory: VkDeviceMemory,
    buffer_view: VkBufferView,
    image: VkImage,
    image_memory: VkDeviceMemory,
    view: VkImageView,
    sampler: VkSampler,
}

const NULL_DESCRIPTOR_BUFFER_SIZE: u64 = 4096;

/// Which handles of one descriptor item are null and must be replaced.
/// Bit 0: sampler, bit 1: image view / texel buffer view, bit 2: buffer.
fn descriptor_null_mask(descriptor_type: u32, item: [u64; 3]) -> u32 {
    match descriptor_type {
        VK_DESCRIPTOR_TYPE_SAMPLER => (item[0] == 0) as u32,
        VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER => {
            (item[0] == 0) as u32 | (((item[1] == 0) as u32) << 1)
        }
        VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE
        | VK_DESCRIPTOR_TYPE_STORAGE_IMAGE
        | VK_DESCRIPTOR_TYPE_INPUT_ATTACHMENT => ((item[1] == 0) as u32) << 1,
        VK_DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER
        | VK_DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER => ((item[0] == 0) as u32) << 1,
        _ if descriptor_is_buffer(descriptor_type) => ((item[0] == 0) as u32) << 2,
        _ => 0,
    }
}

/// Pick a memory type matching `bits`, preferring `want`; falls back to any
/// type in `bits`.
fn choose_memory_type_for(
    props: &[u8; PD_MEMORY_SIZE],
    bits: u32,
    want: u32,
) -> Option<u32> {
    let types = memory_types(props);
    types
        .iter()
        .enumerate()
        .find(|(i, t)| bits & (1 << i) != 0 && t.property_flags & want == want)
        .or_else(|| {
            types
                .iter()
                .enumerate()
                .find(|(i, _)| bits & (1 << i) != 0)
        })
        .map(|(i, _)| i as u32)
}

/// Host objects hidden behind wire handles. The discriminant is the type tag
/// (see `vk_rpc.h`) and is never sent to the client.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Obj {
    Instance(VkInstance),
    PhysicalDevice(VkPhysicalDevice),
    Device(DeviceObj),
    Memory(MemoryObj),
    Buffer(BufferObj),
    Image(ImageObj),
    ImageView(ImageViewObj),
    RenderPass(RenderPassObj),
    Framebuffer(FramebufferObj),
    Shader(ShaderObj),
    PipelineLayout(PipelineLayoutObj),
    Pipeline(PipelineObj),
    Fence(FenceObj),
    DescriptorSetLayout(DescriptorSetLayoutObj),
    DescriptorPool(DescriptorPoolObj),
    DescriptorSet(DescriptorSetObj),
    Sampler(SamplerObj),
}

impl Obj {
    #[cfg(test)]
    fn type_tag(&self) -> u32 {
        match self {
            Obj::Instance(_) => 1,
            Obj::PhysicalDevice(_) => 2,
            Obj::Device(_) => 3,
            Obj::Memory(_) => 5,
            Obj::Buffer(_) => 6,
            Obj::Image(_) => 9,
            Obj::ImageView(_) => 10,
            Obj::RenderPass(_) => 11,
            Obj::Framebuffer(_) => 12,
            Obj::Shader(_) => 13,
            Obj::PipelineLayout(_) => 14,
            Obj::Pipeline(_) => 15,
            Obj::Fence(_) => 16,
            Obj::DescriptorSetLayout(_) => 21,
            Obj::DescriptorPool(_) => 22,
            Obj::DescriptorSet(_) => 23,
            Obj::Sampler(_) => 24,
        }
    }

    /// Device that owns a child object (None for instances, physical devices
    /// and the device itself).
    fn owner(&self) -> Option<u64> {
        match self {
            Obj::Instance(_) | Obj::PhysicalDevice(_) | Obj::Device(_) => None,
            Obj::Memory(m) => Some(m.device),
            Obj::Buffer(b) => Some(b.device),
            Obj::Image(i) => Some(i.device),
            Obj::ImageView(v) => Some(v.device),
            Obj::RenderPass(r) => Some(r.device),
            Obj::Framebuffer(f) => Some(f.device),
            Obj::Shader(s) => Some(s.device),
            Obj::PipelineLayout(l) => Some(l.device),
            Obj::Pipeline(p) => Some(p.device),
            Obj::Fence(f) => Some(f.device),
            Obj::DescriptorSetLayout(l) => Some(l.device),
            Obj::DescriptorPool(p) => Some(p.device),
            Obj::DescriptorSet(s) => Some(s.device),
            Obj::Sampler(s) => Some(s.device),
        }
    }
}

#[derive(Debug)]
struct HandleTable {
    map: HashMap<u64, Obj>,
    next: u64,
}

impl Default for HandleTable {
    fn default() -> Self {
        HandleTable {
            map: HashMap::new(),
            next: 1,
        }
    }
}

impl HandleTable {
    fn insert(&mut self, obj: Obj) -> u64 {
        let id = self.next;
        self.next += 1;
        self.map.insert(id, obj);
        id
    }

    fn get(&self, id: u64) -> Option<Obj> {
        self.map.get(&id).cloned()
    }

    fn get_mut(&mut self, id: u64) -> Option<&mut Obj> {
        self.map.get_mut(&id)
    }

    #[cfg(test)]
    fn instance(&self, id: u64) -> Option<VkInstance> {
        match self.get(id) {
            Some(Obj::Instance(p)) => Some(p),
            _ => None,
        }
    }

    fn physical_device(&self, id: u64) -> Option<VkPhysicalDevice> {
        match self.get(id) {
            Some(Obj::PhysicalDevice(p)) => Some(p),
            _ => None,
        }
    }

    #[cfg(test)]
    fn device(&self, id: u64) -> Option<VkDevice> {
        match self.get(id) {
            Some(Obj::Device(d)) => Some(d.device),
            _ => None,
        }
    }

    fn image(&self, id: u64) -> Option<ImageObj> {
        match self.get(id) {
            Some(Obj::Image(i)) => Some(i),
            _ => None,
        }
    }

    fn image_view(&self, id: u64) -> Option<ImageViewObj> {
        match self.get(id) {
            Some(Obj::ImageView(v)) => Some(v),
            _ => None,
        }
    }

    fn render_pass(&self, id: u64) -> Option<RenderPassObj> {
        match self.get(id) {
            Some(Obj::RenderPass(r)) => Some(r),
            _ => None,
        }
    }

    fn framebuffer(&self, id: u64) -> Option<FramebufferObj> {
        match self.get(id) {
            Some(Obj::Framebuffer(f)) => Some(f),
            _ => None,
        }
    }

    fn shader(&self, id: u64) -> Option<ShaderObj> {
        match self.get(id) {
            Some(Obj::Shader(s)) => Some(s),
            _ => None,
        }
    }

    fn pipeline_layout(&self, id: u64) -> Option<PipelineLayoutObj> {
        match self.get(id) {
            Some(Obj::PipelineLayout(l)) => Some(l),
            _ => None,
        }
    }

    fn pipeline(&self, id: u64) -> Option<PipelineObj> {
        match self.get(id) {
            Some(Obj::Pipeline(p)) => Some(p),
            _ => None,
        }
    }

    fn fence(&self, id: u64) -> Option<FenceObj> {
        match self.get(id) {
            Some(Obj::Fence(f)) => Some(f),
            _ => None,
        }
    }

    fn descriptor_set_layout(&self, id: u64) -> Option<DescriptorSetLayoutObj> {
        match self.get(id) {
            Some(Obj::DescriptorSetLayout(l)) => Some(l),
            _ => None,
        }
    }

    fn descriptor_pool(&self, id: u64) -> Option<DescriptorPoolObj> {
        match self.get(id) {
            Some(Obj::DescriptorPool(p)) => Some(p),
            _ => None,
        }
    }

    fn descriptor_set(&self, id: u64) -> Option<DescriptorSetObj> {
        match self.get(id) {
            Some(Obj::DescriptorSet(s)) => Some(s),
            _ => None,
        }
    }

    fn sampler(&self, id: u64) -> Option<SamplerObj> {
        match self.get(id) {
            Some(Obj::Sampler(s)) => Some(s),
            _ => None,
        }
    }

    /// Drop every child handle owned by `device` without host-side destroys
    /// (vkDestroyDevice frees them).
    fn remove_children(&mut self, device: u64) {
        self.map.retain(|_, obj| obj.owner() != Some(device));
    }

    fn remove(&mut self, id: u64) -> Option<Obj> {
        self.map.remove(&id)
    }

    /// Physical-device handles die with their instance.
    fn remove_physical_devices(&mut self) {
        self.map
            .retain(|_, obj| !matches!(obj, Obj::PhysicalDevice(_)));
    }

    /// Device handles and their memory/buffer children die with their
    /// instance too (they are already invalid).
    fn remove_devices(&mut self) {
        self.map.retain(|_, obj| matches!(obj, Obj::Instance(_)));
    }

    /// Handles of memory/buffer objects owned by `device`.
    fn children_of(&self, device: u64) -> (Vec<u64>, Vec<u64>) {
        let mut buffers = Vec::new();
        let mut memories = Vec::new();
        for (id, obj) in &self.map {
            match obj {
                Obj::Buffer(b) if b.device == device => buffers.push(*id),
                Obj::Memory(m) if m.device == device => memories.push(*id),
                _ => {}
            }
        }
        (buffers, memories)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }
}

// ---------------------------------------------------------------------------
// VkHost: everything dispatch needs from a Vulkan implementation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstanceCreateRequest {
    pub api_version: u32,
    pub app_version: u32,
    pub engine_version: u32,
    pub app_name: Vec<u8>,
    pub engine_name: Vec<u8>,
    pub extensions: Vec<Vec<u8>>,
}

/// One struct in a forwarded pNext chain: `sType` plus the raw struct bytes
/// (both sides are aarch64 LP64 and share the Vulkan headers).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChainEntry {
    pub s_type: u32,
    pub data: Vec<u8>,
}

/// One `VkDeviceQueueCreateInfo` forwarded on device creation. Priorities
/// travel as raw `f32` bits so the request stays comparable in tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueCreateInfo {
    pub family_index: u32,
    pub queue_count: u32,
    pub priorities: Vec<u32>,
}

/// `api_version` is the instance's negotiated version, carried for Vulkan
/// 1.1+ clients. The daemon clamps each queue count to the host family's
/// `queueCount` and intersects the requested features with the host's
/// supported ones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceCreateRequest {
    pub pd: u64,
    pub queues: Vec<QueueCreateInfo>,
    pub api_version: u32,
    pub extensions: Vec<Vec<u8>>,
    pub features: Vec<ChainEntry>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryAllocateRequest {
    pub device: u64,
    pub size: u64,
    pub memory_type_index: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BufferCreateRequest {
    pub device: u64,
    pub memory: u64,
    pub offset: u64,
    pub size: u64,
    pub usage: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryInfo {
    pub size: u64,
    pub memory_type_index: u32,
    /// Offset of the allocation inside the host mapping used by MAP.
    pub map_offset: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageCreateRequest {
    pub device: u64,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub usage: u32,
    pub tiling: u32,
    pub image_type: u32,
    pub mip_levels: u32,
    pub array_layers: u32,
    pub samples: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageInfo {
    pub size: u64,
    pub alignment: u64,
    pub memory_type_bits: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageViewCreateRequest {
    pub image: u64,
    pub view_type: u32,
    pub format: u32,
    pub aspect: u32,
    pub base_mip: u32,
    pub level_count: u32,
    pub base_layer: u32,
    pub layer_count: u32,
}

/// One attachment of a classic render pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RenderPassAttachment {
    pub format: u32,
    pub samples: u32,
    pub load_op: u32,
    pub store_op: u32,
    pub stencil_load_op: u32,
    pub stencil_store_op: u32,
    pub initial_layout: u32,
    pub final_layout: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderPassCreateRequest {
    pub device: u64,
    /// 1..=5 attachments (4 color + depth); subpass color reference `i` must be
    /// attachment `i`, the optional depth attachment follows them.
    pub attachments: Vec<RenderPassAttachment>,
    /// Index of the depth/stencil attachment in `attachments`, if any.
    pub depth_attachment: Option<u32>,
    pub depth_layout: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FramebufferCreateRequest {
    pub device: u64,
    pub render_pass: u64,
    /// 1..=4 attachment views.
    pub views: Vec<u64>,
    pub width: u32,
    pub height: u32,
    pub layers: u32,
}

/// One `VkPipelineColorBlendAttachmentState`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlendAttachment {
    pub blend_enable: u32,
    pub src_color: u32,
    pub dst_color: u32,
    pub color_op: u32,
    pub src_alpha: u32,
    pub dst_alpha: u32,
    pub alpha_op: u32,
    pub write_mask: u32,
}

/// Static depth/stencil pipeline state (front/back are 7 raw stencil fields:
/// fail, pass, depth-fail, compare, compare mask, write mask, reference).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DepthStencilState {
    pub depth_test_enable: u32,
    pub depth_write_enable: u32,
    pub depth_compare_op: u32,
    pub depth_bounds_test_enable: u32,
    pub stencil_test_enable: u32,
    pub min_depth_bounds: f32,
    pub max_depth_bounds: f32,
    pub front: [u32; 7],
    pub back: [u32; 7],
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PipelineCreateRequest {
    pub device: u64,
    pub layout: u64,
    /// 0 = dynamic rendering (`VkPipelineRenderingCreateInfo` in pNext).
    pub render_pass: u64,
    pub vert: u64,
    pub frag: u64,
    /// Optional geometry shader (0 = none).
    pub geom: u64,
    pub subpass: u32,
    pub topology: u32,
    pub polygon_mode: u32,
    pub cull_mode: u32,
    pub front_face: u32,
    pub samples: u32,
    /// One blend state per color attachment.
    pub blends: Vec<BlendAttachment>,
    pub depth_bias_enable: u32,
    pub depth_bias_constant_factor: f32,
    pub depth_bias_clamp: f32,
    pub depth_bias_slope_factor: f32,
    pub view_mask: u32,
    /// Color attachment formats (dynamic rendering only; empty otherwise).
    pub color_formats: Vec<u32>,
    pub depth_format: u32,
    pub stencil_format: u32,
    /// Dynamic states enabled by the guest pipeline.
    pub dynamic_states: Vec<u32>,
    pub depth_stencil: DepthStencilState,
    /// `(binding, stride, input_rate)` per vertex binding.
    pub vertex_bindings: Vec<(u32, u32, u32)>,
    /// `(location, binding, format, offset)` per vertex attribute.
    pub vertex_attributes: Vec<(u32, u32, u32, u32)>,
    /// Specialization info for the vertex, fragment and geometry stages.
    pub spec: [StageSpec; 3],
    /// Static viewport rectangles as raw `(x, y, width, height, min_depth,
    /// max_depth)` f32 bits; empty when the pipeline only uses dynamic state.
    pub viewports: Vec<(u32, u32, u32, u32, u32, u32)>,
    /// Static scissor rectangles `(x, y, width, height)`; empty when dynamic.
    pub scissors: Vec<(i32, i32, u32, u32)>,
}

/// `VkSpecializationInfo` of one shader stage, de-serialized.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StageSpec {
    /// `(constant_id, offset, size)` per map entry.
    pub entries: Vec<(u32, u32, u32)>,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipelineLayoutCreateRequest {
    pub device: u64,
    pub set_layouts: Vec<u64>,
    /// `(stage_flags, offset, size)` triples.
    pub push_constant_ranges: Vec<(u32, u32, u32)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DescriptorBinding {
    pub binding: u32,
    pub descriptor_type: u32,
    pub descriptor_count: u32,
    pub stage_flags: u32,
    /// Host sampler ids for immutable samplers (empty when none).
    pub immutable_samplers: Vec<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DescriptorSetLayoutCreateRequest {
    pub device: u64,
    pub flags: u32,
    pub bindings: Vec<DescriptorBinding>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DescriptorPoolSize {
    pub descriptor_type: u32,
    pub descriptor_count: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DescriptorPoolCreateRequest {
    pub device: u64,
    pub flags: u32,
    pub max_sets: u32,
    pub sizes: Vec<DescriptorPoolSize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DescriptorSetAllocateRequest {
    pub device: u64,
    pub pool: u64,
    /// One host layout id per set to allocate.
    pub layouts: Vec<u64>,
}

/// One descriptor write. `items` holds one entry per descriptor element:
/// image writes store (sampler, view, layout), buffer writes (buffer, offset,
/// range), texel-buffer writes (view, 0, 0); all as u64 triples.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DescriptorWrite {
    pub dst_set: u64,
    pub dst_binding: u32,
    pub dst_array_element: u32,
    pub descriptor_type: u32,
    pub items: Vec<[u64; 3]>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DescriptorCopy {
    pub src_set: u64,
    pub dst_set: u64,
    pub src_binding: u32,
    pub dst_binding: u32,
    pub src_array_element: u32,
    pub dst_array_element: u32,
    pub count: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DescriptorSetUpdateRequest {
    pub device: u64,
    pub writes: Vec<DescriptorWrite>,
    pub copies: Vec<DescriptorCopy>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SamplerCreateRequest {
    pub device: u64,
    pub flags: u32,
    pub mag_filter: u32,
    pub min_filter: u32,
    pub mipmap_mode: u32,
    pub address_mode_u: u32,
    pub address_mode_v: u32,
    pub address_mode_w: u32,
    pub mip_lod_bias: f32,
    pub anisotropy_enable: u32,
    pub max_anisotropy: f32,
    pub compare_enable: u32,
    pub compare_op: u32,
    pub min_lod: f32,
    pub max_lod: f32,
    pub border_color: u32,
    pub unnormalized_coordinates: u32,
}

/// One recorded command in a submitted command buffer.
#[derive(Debug, Clone, PartialEq)]
pub enum CmdRecord {
    BeginRenderPass {
        render_pass: u64,
        framebuffer: u64,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        /// Raw `VkClearValue` words, one entry per attachment (16 bytes each).
        clears: Vec<[u32; 4]>,
    },
    EndRenderPass,
    BindPipeline {
        pipeline: u64,
    },
    SetViewport {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        min_depth: f32,
        max_depth: f32,
    },
    SetScissor {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
    Draw {
        vertex_count: u32,
        instance_count: u32,
        first_vertex: u32,
        first_instance: u32,
    },
    CopyImageToBuffer {
        image: u64,
        buffer: u64,
        buffer_offset: u64,
        image_x: i32,
        image_y: i32,
        width: u32,
        height: u32,
        mip: u32,
        layer: u32,
        layout: u32,
    },
    BindDescriptorSets {
        bind_point: u32,
        layout: u64,
        first_set: u32,
        sets: Vec<u64>,
        dynamic_offsets: Vec<u32>,
    },
    PushConstants {
        layout: u64,
        stage_flags: u32,
        offset: u32,
        data: Vec<u8>,
    },
    BindVertexBuffers {
        first_binding: u32,
        buffers: Vec<u64>,
        offsets: Vec<u64>,
    },
    BindIndexBuffer {
        buffer: u64,
        offset: u64,
        index_type: u32,
    },
    DrawIndexed {
        index_count: u32,
        instance_count: u32,
        first_index: u32,
        vertex_offset: i32,
        first_instance: u32,
    },
    DrawIndirect {
        buffer: u64,
        offset: u64,
        draw_count: u32,
        stride: u32,
    },
    BeginRendering {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        color_attachments: Vec<RenderingAttachment>,
        depth_attachment: Option<RenderingAttachment>,
    },
    EndRendering,
    SetDepthTestEnable {
        enable: u32,
    },
    SetDepthWriteEnable {
        enable: u32,
    },
    SetCullMode {
        cull_mode: u32,
    },
    SetFrontFace {
        front_face: u32,
    },
    SetPrimitiveTopology {
        topology: u32,
    },
    SetDepthBounds {
        min: f32,
        max: f32,
    },
    SetStencilOp {
        face_mask: u32,
        fail_op: u32,
        pass_op: u32,
        depth_fail_op: u32,
        compare_op: u32,
    },
    SetBlendConstants {
        constants: [f32; 4],
    },
    SetLineWidth {
        line_width: f32,
    },
    SetDepthBias {
        constant_factor: f32,
        clamp: f32,
        slope_factor: f32,
    },
    SetStencilCompareMask {
        face_mask: u32,
        compare_mask: u32,
    },
    SetStencilWriteMask {
        face_mask: u32,
        write_mask: u32,
    },
    SetStencilReference {
        face_mask: u32,
        reference: u32,
    },
    SetDepthCompareOp {
        compare_op: u32,
    },
    SetDepthBoundsTestEnable {
        enable: u32,
    },
    SetDepthBiasEnable {
        enable: u32,
    },
    SetStencilTestEnable {
        enable: u32,
    },
    BindVertexBuffers2 {
        first_binding: u32,
        buffers: Vec<u64>,
        offsets: Vec<u64>,
        sizes: Vec<u64>,
        strides: Vec<u64>,
    },
    ClearAttachments {
        attachments: Vec<ClearAttachment>,
        rects: Vec<ClearRect>,
    },
    ClearColorImage {
        image: u64,
        layout: u32,
        clear: [u32; 4],
        ranges: Vec<ImageSubresourceRange>,
    },
    ClearDepthStencilImage {
        image: u64,
        layout: u32,
        depth: f32,
        stencil: u32,
        ranges: Vec<ImageSubresourceRange>,
    },
    UpdateBuffer {
        buffer: u64,
        offset: u64,
        data: Vec<u8>,
    },
    CopyBuffer {
        src: u64,
        dst: u64,
        regions: Vec<BufferCopyRegion>,
    },
    CopyBufferToImage {
        buffer: u64,
        image: u64,
        layout: u32,
        regions: Vec<BufferImageRegion>,
    },
    CopyImage {
        src: u64,
        dst: u64,
        src_layout: u32,
        dst_layout: u32,
        regions: Vec<ImageCopyRegion>,
    },
    BlitImage {
        src: u64,
        dst: u64,
        src_layout: u32,
        dst_layout: u32,
        filter: u32,
        regions: Vec<ImageBlitRegion>,
    },
    PipelineBarrier {
        src_stage: u64,
        dst_stage: u64,
        flags: u32,
        memory: Vec<MemoryBarrierRecord>,
        images: Vec<ImageBarrierRecord>,
    },
}

/// One `VkMemoryBarrier` of a recorded pipeline barrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryBarrierRecord {
    pub src_access: u32,
    pub dst_access: u32,
}

/// One `VkImageMemoryBarrier` of a recorded pipeline barrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImageBarrierRecord {
    pub image: u64,
    pub old_layout: u32,
    pub new_layout: u32,
    pub src_family: u32,
    pub dst_family: u32,
    pub src_access: u32,
    pub dst_access: u32,
    pub aspect: u32,
    pub base_mip: u32,
    pub level_count: u32,
    pub base_layer: u32,
    pub layer_count: u32,
}

/// One `VkBufferCopy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BufferCopyRegion {
    pub src_offset: u64,
    pub dst_offset: u64,
    pub size: u64,
}

/// One `VkBufferImageCopy` of a buffer-to-image copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BufferImageRegion {
    pub buffer_offset: u64,
    pub buffer_row_length: u32,
    pub buffer_image_height: u32,
    pub x: i32,
    pub y: i32,
    pub z: i32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub mip: u32,
    pub base_layer: u32,
    pub layer_count: u32,
    pub aspect: u32,
}

/// One `VkImageCopy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImageCopyRegion {
    pub src_x: i32,
    pub src_y: i32,
    pub src_z: i32,
    pub dst_x: i32,
    pub dst_y: i32,
    pub dst_z: i32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub src_mip: u32,
    pub src_layer: u32,
    pub src_aspect: u32,
    pub dst_mip: u32,
    pub dst_layer: u32,
    pub dst_aspect: u32,
}

/// One `VkImageBlit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImageBlitRegion {
    pub src_x0: i32,
    pub src_y0: i32,
    pub src_z0: i32,
    pub src_x1: i32,
    pub src_y1: i32,
    pub src_z1: i32,
    pub dst_x0: i32,
    pub dst_y0: i32,
    pub dst_z0: i32,
    pub dst_x1: i32,
    pub dst_y1: i32,
    pub dst_z1: i32,
    pub src_mip: u32,
    pub src_layer: u32,
    pub src_aspect: u32,
    pub dst_mip: u32,
    pub dst_layer: u32,
    pub dst_aspect: u32,
}

/// One `VkClearAttachment` with the raw 16-byte clear value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearAttachment {
    pub aspect_mask: u32,
    pub color_attachment: u32,
    pub clear: [u32; 4],
}

/// One `VkClearRect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub base_array_layer: u32,
    pub layer_count: u32,
}

/// One `VkImageSubresourceRange`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSubresourceRange {
    pub aspect_mask: u32,
    pub base_mip: u32,
    pub level_count: u32,
    pub base_layer: u32,
    pub layer_count: u32,
}

/// One color/depth attachment of a dynamic rendering pass.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderingAttachment {
    pub view: u64,
    pub layout: u32,
    pub load_op: u32,
    pub store_op: u32,
    /// Raw `VkClearValue` bits (float color or depth/stencil).
    pub clear: [u32; 4],
}

/// The request dispatch is factored behind this trait so unit tests can use a
/// `MockHost` without the Android loader.
pub trait VkHost {
    fn instance_create(&mut self, req: &InstanceCreateRequest) -> Result<u64, i32>;
    fn instance_destroy(&mut self, instance: u64) -> i32;
    fn enumerate_physical_devices(&mut self) -> Result<Vec<u64>, i32>;
    fn physical_device_properties(&mut self, pd: u64) -> Result<[u8; PD_PROPERTIES_SIZE], i32>;
    fn physical_device_features(&mut self, pd: u64) -> Result<[u8; PD_FEATURES_SIZE], i32>;
    /// pNext chain forwarding (`VkPhysicalDeviceFeatures2` head first).
    fn physical_device_features2(&mut self, pd: u64, chain: &[ChainEntry])
        -> Result<Vec<ChainEntry>, i32>;
    /// pNext chain forwarding (`VkPhysicalDeviceProperties2` head first).
    fn physical_device_properties2(
        &mut self,
        pd: u64,
        chain: &[ChainEntry],
    ) -> Result<Vec<ChainEntry>, i32>;
    /// `count * QUEUE_FAMILY_PROPERTIES_SIZE` raw bytes.
    fn physical_device_queue_families(&mut self, pd: u64) -> Result<Vec<u8>, i32>;
    fn physical_device_memory(&mut self, pd: u64) -> Result<[u8; PD_MEMORY_SIZE], i32>;
    /// `count * EXTENSION_PROPERTIES_SIZE` raw bytes.
    fn physical_device_extensions(&mut self, pd: u64) -> Result<Vec<u8>, i32>;
    /// 12 raw bytes: `VkFormatProperties`.
    fn physical_device_format_properties(&mut self, pd: u64, format: u32)
        -> Result<[u8; 12], i32>;
    /// 32 raw bytes: `VkImageFormatProperties`.
    fn physical_device_image_format_properties(
        &mut self,
        pd: u64,
        format: u32,
        image_type: u32,
        tiling: u32,
        usage: u32,
        flags: u32,
    ) -> Result<[u8; 32], i32>;
    /// `count * EXTENSION_PROPERTIES_SIZE` raw bytes.
    fn instance_extensions(&mut self) -> Result<Vec<u8>, i32>;
    fn device_create(
        &mut self,
        req: &DeviceCreateRequest,
    ) -> Result<(u64, Vec<ChainEntry>), i32>;
    fn device_destroy(&mut self, device: u64) -> i32;
    fn memory_allocate(&mut self, req: &MemoryAllocateRequest) -> Result<u64, i32>;
    fn memory_free(&mut self, memory: u64) -> i32;
    fn memory_query(&mut self, memory: u64) -> Result<MemoryInfo, i32>;
    fn buffer_create(&mut self, req: &BufferCreateRequest) -> Result<u64, i32>;
    fn buffer_destroy(&mut self, buffer: u64) -> i32;
    fn buffer_write(&mut self, buffer: u64, offset: u64, data: &[u8]) -> i32;
    fn buffer_read(&mut self, buffer: u64, offset: u64, len: u32) -> Result<Vec<u8>, i32>;
    fn fill_and_wait(&mut self, buffer: u64, offset: u64, size: u64, pattern: u32) -> i32;
    /// Copy a TRANSFER_SRC_OPTIMAL image into a buffer (offset 0) and wait.
    fn image_read(&mut self, image: u64, buffer: u64, width: u32, height: u32) -> i32;

    // M2b: images, render passes, pipelines, fences and submission.
    fn image_create(&mut self, req: &ImageCreateRequest) -> Result<(u64, ImageInfo), i32>;
    fn image_destroy(&mut self, image: u64) -> i32;
    fn image_bind(&mut self, image: u64, memory: u64, offset: u64) -> i32;
    fn image_view_create(&mut self, req: &ImageViewCreateRequest) -> Result<u64, i32>;
    fn image_view_destroy(&mut self, view: u64) -> i32;
    fn render_pass_create(&mut self, req: &RenderPassCreateRequest) -> Result<u64, i32>;
    fn render_pass_destroy(&mut self, render_pass: u64) -> i32;
    fn framebuffer_create(&mut self, req: &FramebufferCreateRequest) -> Result<u64, i32>;
    fn framebuffer_destroy(&mut self, framebuffer: u64) -> i32;
    fn shader_create(&mut self, device: u64, code: &[u8]) -> Result<u64, i32>;
    fn shader_destroy(&mut self, shader: u64) -> i32;
    fn pipeline_layout_create(&mut self, req: &PipelineLayoutCreateRequest) -> Result<u64, i32>;
    fn pipeline_layout_destroy(&mut self, layout: u64) -> i32;
    fn pipeline_create(&mut self, req: &PipelineCreateRequest) -> Result<u64, i32>;
    fn pipeline_destroy(&mut self, pipeline: u64) -> i32;
    fn fence_create(&mut self, device: u64, flags: u32) -> Result<u64, i32>;
    fn fence_destroy(&mut self, fence: u64) -> i32;
    fn fence_wait(&mut self, fence: u64, timeout: u64) -> i32;
    fn fence_reset(&mut self, fence: u64) -> i32;
    fn cmd_execute(&mut self, device: u64, fence: u64, records: &[CmdRecord]) -> i32;

    // M4b: descriptor sets and samplers.
    fn descriptor_set_layout_create(
        &mut self,
        req: &DescriptorSetLayoutCreateRequest,
    ) -> Result<u64, i32>;
    fn descriptor_set_layout_destroy(&mut self, layout: u64) -> i32;
    fn descriptor_pool_create(&mut self, req: &DescriptorPoolCreateRequest) -> Result<u64, i32>;
    fn descriptor_pool_destroy(&mut self, pool: u64) -> i32;
    fn descriptor_pool_reset(&mut self, pool: u64, flags: u32) -> i32;
    fn descriptor_set_allocate(&mut self, req: &DescriptorSetAllocateRequest)
        -> Result<Vec<u64>, i32>;
    fn descriptor_set_free(&mut self, device: u64, pool: u64, sets: &[u64]) -> i32;
    fn descriptor_set_update(&mut self, req: &DescriptorSetUpdateRequest) -> i32;
    fn sampler_create(&mut self, req: &SamplerCreateRequest) -> Result<u64, i32>;
    fn sampler_destroy(&mut self, sampler: u64) -> i32;
}

// ---------------------------------------------------------------------------
// RealHost: drives the Vulkan loader
// ---------------------------------------------------------------------------

struct RealHost {
    _loader: DlHandle,
    gipa: VkGetInstanceProcAddr,
    handles: HandleTable,
    /// Most recent instance; the protocol's empty-payload enumerations apply
    /// to the session's current instance.
    latest_instance: Option<VkInstance>,
    /// Per-device dummy resources bound in place of null descriptors.
    null_descriptors: HashMap<u64, NullDescriptorObjects>,
}

/// `UML4T_VK_DEBUG=1` enables host-side replay tracing (development aid).
fn vk_debug() -> bool {
    use std::sync::OnceLock;
    static DEBUG: OnceLock<bool> = OnceLock::new();
    *DEBUG.get_or_init(|| matches!(std::env::var("UML4T_VK_DEBUG"), Ok(v) if v != "0"))
}

/// `UML4T_VK_LOG=1` enables daemon logging (the switch the guest ICD uses).
fn vk_log() -> bool {
    use std::sync::OnceLock;
    static LOG: OnceLock<bool> = OnceLock::new();
    *LOG.get_or_init(|| matches!(std::env::var("UML4T_VK_LOG"), Ok(v) if v != "0"))
}

impl RealHost {
    fn new(loader: &str) -> Result<RealHost, String> {
        let (handle, gipa) = open_loader(loader)?;
        Ok(RealHost {
            _loader: handle,
            gipa,
            handles: HandleTable::default(),
            latest_instance: None,
            null_descriptors: HashMap::new(),
        })
    }

    unsafe fn instance_proc<T: Copy>(&self, name: &str) -> Result<T, i32> {
        let instance = self.latest_instance.ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
        get_proc(self.gipa, instance, name).map_err(|_| VK_ERROR_INITIALIZATION_FAILED)
    }

    /// Resolve a device command through `vkGetDeviceProcAddr` of the device's
    /// dispatch table (the loader may return a different trampoline than
    /// `vkGetInstanceProcAddr` does).
    unsafe fn device_proc<T: Copy>(&self, device: VkDevice, name: &str) -> Result<T, i32> {
        let instance = self.latest_instance.ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
        let gdpa: VkGetDeviceProcAddr =
            get_proc(self.gipa, instance, "vkGetDeviceProcAddr")
                .map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
        let cname = CString::new(name).map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
        match gdpa(device, cname.as_ptr()) {
            Some(f) => Ok(std::mem::transmute_copy(&f)),
            None => Err(VK_ERROR_INITIALIZATION_FAILED),
        }
    }

    fn physical_device(&self, pd: u64) -> Result<VkPhysicalDevice, i32> {
        self.handles
            .physical_device(pd)
            .ok_or(VK_ERROR_INITIALIZATION_FAILED)
    }

    fn device_obj(&self, device: u64) -> Result<DeviceObj, i32> {
        match self.handles.get(device) {
            Some(Obj::Device(d)) => Ok(d),
            _ => Err(VK_ERROR_INITIALIZATION_FAILED),
        }
    }

    fn memory_obj(&self, memory: u64) -> Result<MemoryObj, i32> {
        match self.handles.get(memory) {
            Some(Obj::Memory(m)) => Ok(m),
            _ => Err(VK_ERROR_INITIALIZATION_FAILED),
        }
    }

    fn buffer_obj(&self, buffer: u64) -> Result<BufferObj, i32> {
        match self.handles.get(buffer) {
            Some(Obj::Buffer(b)) => Ok(b),
            _ => Err(VK_ERROR_INITIALIZATION_FAILED),
        }
    }

    fn image_obj(&self, image: u64) -> Result<ImageObj, i32> {
        self.handles.image(image).ok_or(VK_ERROR_INITIALIZATION_FAILED)
    }

    fn image_view_obj(&self, view: u64) -> Result<ImageViewObj, i32> {
        self.handles
            .image_view(view)
            .ok_or(VK_ERROR_INITIALIZATION_FAILED)
    }

    fn render_pass_obj(&self, render_pass: u64) -> Result<RenderPassObj, i32> {
        self.handles
            .render_pass(render_pass)
            .ok_or(VK_ERROR_INITIALIZATION_FAILED)
    }

    fn framebuffer_obj(&self, framebuffer: u64) -> Result<FramebufferObj, i32> {
        self.handles
            .framebuffer(framebuffer)
            .ok_or(VK_ERROR_INITIALIZATION_FAILED)
    }

    fn shader_obj(&self, shader: u64) -> Result<ShaderObj, i32> {
        self.handles.shader(shader).ok_or(VK_ERROR_INITIALIZATION_FAILED)
    }

    fn pipeline_layout_obj(&self, layout: u64) -> Result<PipelineLayoutObj, i32> {
        self.handles
            .pipeline_layout(layout)
            .ok_or(VK_ERROR_INITIALIZATION_FAILED)
    }

    fn pipeline_obj(&self, pipeline: u64) -> Result<PipelineObj, i32> {
        self.handles
            .pipeline(pipeline)
            .ok_or(VK_ERROR_INITIALIZATION_FAILED)
    }

    fn fence_obj(&self, fence: u64) -> Result<FenceObj, i32> {
        self.handles.fence(fence).ok_or(VK_ERROR_INITIALIZATION_FAILED)
    }

    /// Map (once) the whole host allocation of `memory` and return the pointer.
    unsafe fn map_memory(&mut self, memory: u64) -> Result<*mut c_void, i32> {
        let m = self.memory_obj(memory)?;
        if !m.mapping.is_null() {
            return Ok(m.mapping);
        }
        if !m.host_visible {
            return Err(VK_ERROR_MEMORY_MAP_FAILED);
        }
        let dev = self.device_obj(m.device)?;
        let map: VkMapMemory = self.instance_proc("vkMapMemory")?;
        let mut ptr: *mut c_void = ptr::null_mut();
        let r = map(dev.device, m.memory, 0, m.size, 0, &mut ptr);
        if r != VK_SUCCESS {
            return Err(r);
        }
        if ptr.is_null() {
            return Err(VK_ERROR_MEMORY_MAP_FAILED);
        }
        if let Some(Obj::Memory(slot)) = self.handles.get_mut(memory) {
            slot.mapping = ptr;
        }
        Ok(ptr)
    }
    /// Create (once per device) the dummy buffer/image/view/sampler bound in
    /// place of null descriptors. The host driver never sees a null handle.
    unsafe fn ensure_null_descriptor_objects(
        &mut self,
        device: u64,
    ) -> Result<NullDescriptorObjects, i32> {
        if let Some(objects) = self.null_descriptors.get(&device) {
            return Ok(*objects);
        }
        let dev = self.device_obj(device)?;
        let props = self.physical_device_memory(dev.pd)?;
        let mut objects = NullDescriptorObjects {
            buffer: ptr::null_mut(),
            buffer_memory: ptr::null_mut(),
            buffer_view: ptr::null_mut(),
            image: ptr::null_mut(),
            image_memory: ptr::null_mut(),
            view: ptr::null_mut(),
            sampler: ptr::null_mut(),
        };
        let outcome: Result<(), i32> = (|| {
            let create_buffer: VkCreateBuffer = self.instance_proc("vkCreateBuffer")?;
            let get_buffer_requirements: VkGetBufferMemoryRequirements =
                self.instance_proc("vkGetBufferMemoryRequirements")?;
            let allocate: VkAllocateMemory = self.instance_proc("vkAllocateMemory")?;
            let bind_buffer: VkBindBufferMemory = self.instance_proc("vkBindBufferMemory")?;
            let buffer_info = VkBufferCreateInfo {
                s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                size: NULL_DESCRIPTOR_BUFFER_SIZE,
                usage: VK_BUFFER_USAGE_TRANSFER_DST_BIT
                    | VK_BUFFER_USAGE_UNIFORM_BUFFER_BIT
                    | VK_BUFFER_USAGE_STORAGE_BUFFER_BIT
                    | VK_BUFFER_USAGE_UNIFORM_TEXEL_BUFFER_BIT
                    | VK_BUFFER_USAGE_STORAGE_TEXEL_BUFFER_BIT,
                sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
                queue_family_index_count: 0,
                p_queue_family_indices: ptr::null(),
            };
            let r = create_buffer(
                dev.device,
                &buffer_info,
                ptr::null(),
                &mut objects.buffer,
            );
            if r != VK_SUCCESS {
                return Err(r);
            }
            let mut requirements = VkMemoryRequirements::default();
            get_buffer_requirements(dev.device, objects.buffer, &mut requirements);
            let type_index = choose_memory_type_for(
                &props,
                requirements.memory_type_bits,
                VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
            )
            .ok_or(VK_ERROR_FEATURE_NOT_PRESENT)?;
            let alloc = VkMemoryAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                p_next: ptr::null(),
                allocation_size: requirements.size,
                memory_type_index: type_index,
            };
            let r = allocate(dev.device, &alloc, ptr::null(), &mut objects.buffer_memory);
            if r != VK_SUCCESS {
                return Err(r);
            }
            let r = bind_buffer(dev.device, objects.buffer, objects.buffer_memory, 0);
            if r != VK_SUCCESS {
                return Err(r);
            }
            let create_buffer_view: VkCreateBufferView =
                self.instance_proc("vkCreateBufferView")?;
            let view_info = VkBufferViewCreateInfo {
                s_type: VK_STRUCTURE_TYPE_BUFFER_VIEW_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                buffer: objects.buffer,
                format: VK_FORMAT_R8G8B8A8_UNORM,
                offset: 0,
                range: NULL_DESCRIPTOR_BUFFER_SIZE,
            };
            let r = create_buffer_view(
                dev.device,
                &view_info,
                ptr::null(),
                &mut objects.buffer_view,
            );
            if r != VK_SUCCESS {
                return Err(r);
            }

            let create_image: VkCreateImage = self.instance_proc("vkCreateImage")?;
            let get_image_requirements: VkGetImageMemoryRequirements =
                self.instance_proc("vkGetImageMemoryRequirements")?;
            let bind_image: VkBindImageMemory = self.instance_proc("vkBindImageMemory")?;
            let image_info = VkImageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                image_type: VK_IMAGE_TYPE_2D,
                format: VK_FORMAT_R8G8B8A8_UNORM,
                extent: VkExtent3D {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
                mip_levels: 1,
                array_layers: 1,
                samples: VK_SAMPLE_COUNT_1_BIT,
                tiling: VK_IMAGE_TILING_OPTIMAL,
                usage: VK_IMAGE_USAGE_SAMPLED_BIT
                    | VK_IMAGE_USAGE_STORAGE_BIT
                    | VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT
                    | VK_IMAGE_USAGE_TRANSFER_DST_BIT,
                sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
                queue_family_index_count: 0,
                p_queue_family_indices: ptr::null(),
                initial_layout: VK_IMAGE_LAYOUT_UNDEFINED,
            };
            let r = create_image(dev.device, &image_info, ptr::null(), &mut objects.image);
            if r != VK_SUCCESS {
                return Err(r);
            }
            let mut requirements = VkMemoryRequirements::default();
            get_image_requirements(dev.device, objects.image, &mut requirements);
            let type_index = choose_memory_type_for(
                &props,
                requirements.memory_type_bits,
                VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT,
            )
            .ok_or(VK_ERROR_FEATURE_NOT_PRESENT)?;
            let alloc = VkMemoryAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                p_next: ptr::null(),
                allocation_size: requirements.size,
                memory_type_index: type_index,
            };
            let r = allocate(dev.device, &alloc, ptr::null(), &mut objects.image_memory);
            if r != VK_SUCCESS {
                return Err(r);
            }
            let r = bind_image(dev.device, objects.image, objects.image_memory, 0);
            if r != VK_SUCCESS {
                return Err(r);
            }
            let create_view: VkCreateImageView = self.instance_proc("vkCreateImageView")?;
            let view_info = VkImageViewCreateInfo {
                s_type: VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                image: objects.image,
                view_type: VK_IMAGE_VIEW_TYPE_2D,
                format: VK_FORMAT_R8G8B8A8_UNORM,
                components: VkComponentMapping::default(),
                subresource_range: VkImageSubresourceRange {
                    aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                },
            };
            let r = create_view(dev.device, &view_info, ptr::null(), &mut objects.view);
            if r != VK_SUCCESS {
                return Err(r);
            }
            let create_sampler: VkCreateSampler = self.instance_proc("vkCreateSampler")?;
            let sampler_info = VkSamplerCreateInfo {
                s_type: VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                mag_filter: VK_FILTER_NEAREST,
                min_filter: VK_FILTER_NEAREST,
                mipmap_mode: VK_SAMPLER_MIPMAP_MODE_NEAREST,
                address_mode_u: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
                address_mode_v: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
                address_mode_w: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
                mip_lod_bias: 0.0,
                anisotropy_enable: 0,
                max_anisotropy: 1.0,
                compare_enable: 0,
                compare_op: 0,
                min_lod: 0.0,
                max_lod: 0.0,
                border_color: 0,
                unnormalized_coordinates: 0,
            };
            let r = create_sampler(dev.device, &sampler_info, ptr::null(), &mut objects.sampler);
            if r != VK_SUCCESS {
                return Err(r);
            }
            Ok(())
        })();
        if let Err(e) = outcome {
            self.destroy_null_descriptor_objects(dev.device, &objects);
            return Err(e);
        }
        self.null_descriptors.insert(device, objects);
        Ok(objects)
    }

    unsafe fn destroy_null_descriptor_objects(
        &self,
        device: VkDevice,
        objects: &NullDescriptorObjects,
    ) {
        if !objects.sampler.is_null() {
            if let Ok(destroy) = self.instance_proc::<VkDestroySampler>("vkDestroySampler") {
                destroy(device, objects.sampler, ptr::null());
            }
        }
        if !objects.view.is_null() {
            if let Ok(destroy) = self.instance_proc::<VkDestroyImageView>("vkDestroyImageView") {
                destroy(device, objects.view, ptr::null());
            }
        }
        if !objects.buffer_view.is_null() {
            if let Ok(destroy) = self.instance_proc::<VkDestroyBufferView>("vkDestroyBufferView") {
                destroy(device, objects.buffer_view, ptr::null());
            }
        }
        if !objects.image.is_null() {
            if let Ok(destroy) = self.instance_proc::<VkDestroyImage>("vkDestroyImage") {
                destroy(device, objects.image, ptr::null());
            }
        }
        if !objects.image_memory.is_null() {
            if let Ok(free) = self.instance_proc::<VkFreeMemory>("vkFreeMemory") {
                free(device, objects.image_memory, ptr::null());
            }
        }
        if !objects.buffer.is_null() {
            if let Ok(destroy) = self.instance_proc::<VkDestroyBuffer>("vkDestroyBuffer") {
                destroy(device, objects.buffer, ptr::null());
            }
        }
        if !objects.buffer_memory.is_null() {
            if let Ok(free) = self.instance_proc::<VkFreeMemory>("vkFreeMemory") {
                free(device, objects.buffer_memory, ptr::null());
            }
        }
    }
}

/// Copy `len` bytes out of an over-aligned scratch buffer.
unsafe fn words_to_vec(words: &[u64], len: usize) -> Vec<u8> {
    std::slice::from_raw_parts(words.as_ptr() as *const u8, len).to_vec()
}

/// Drops entries the guest could not size (unknown sType, zero bytes).
fn chain_known(chain: &[ChainEntry]) -> Vec<ChainEntry> {
    chain
        .iter()
        .filter(|entry| !entry.data.is_empty())
        .cloned()
        .collect()
}

/// Rebuilds a pNext chain from wire entries: one 8-aligned buffer per struct,
/// linked through `pNext` (offset 8 on LP64). Entry 0 is the head struct.
fn build_chain(chain: &[ChainEntry]) -> Result<Vec<Vec<u64>>, i32> {
    if chain.len() > MAX_CHAIN {
        return Err(VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut nodes: Vec<Vec<u64>> = Vec::with_capacity(chain.len());
    for entry in chain {
        if entry.data.len() < 16 || entry.data.len() > MAX_CHAIN_STRUCT {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        let words = entry.data.len().div_ceil(8);
        let mut node = vec![0u64; words];
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(node.as_mut_ptr() as *mut u8, words * 8)
        };
        bytes[..entry.data.len()].copy_from_slice(&entry.data);
        nodes.push(node);
    }
    for i in 0..nodes.len() {
        let next: *mut u8 = if i + 1 < nodes.len() {
            nodes[i + 1].as_mut_ptr() as *mut u8
        } else {
            ptr::null_mut()
        };
        unsafe {
            let slot = (nodes[i].as_mut_ptr() as *mut u8).add(VK_PNEXT_OFFSET) as *mut *mut u8;
            ptr::write_unaligned(slot, next);
        }
    }
    Ok(nodes)
}

/// Reads the chain back after the host call filled it in.
fn chain_collect(nodes: &[Vec<u64>], chain: &[ChainEntry]) -> Vec<ChainEntry> {
    nodes
        .iter()
        .zip(chain)
        .map(|(node, entry)| ChainEntry {
            s_type: entry.s_type,
            data: unsafe {
                std::slice::from_raw_parts(node.as_ptr() as *const u8, entry.data.len())
            }
            .to_vec(),
        })
        .collect()
}

impl VkHost for RealHost {
    fn instance_create(&mut self, req: &InstanceCreateRequest) -> Result<u64, i32> {
        if vk_debug() {
            eprintln!(
                "vk-daemon: InstanceCreate api={}.{}.{} extensions={:?}",
                (req.api_version >> 22) & 0x7f,
                (req.api_version >> 12) & 0x3ff,
                req.api_version & 0xfff,
                req.extensions
            );
        }
        unsafe {
            let create: VkCreateInstance =
                get_proc(self.gipa, ptr::null_mut(), "vkCreateInstance")
                    .map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
            // The Android loader fails instance creation for extensions the
            // driver does not implement, so forward only what it advertises.
            let host_extensions = enumerate_instance_extensions(self.gipa)?;
            let (forwarded, dropped) =
                filter_instance_extensions(&req.extensions, &host_extensions);
            if vk_log() || vk_debug() {
                for name in &dropped {
                    eprintln!(
                        "host: dropping unsupported instance extension {}",
                        String::from_utf8_lossy(name)
                    );
                }
            }
            let app_name =
                CString::new(req.app_name.clone()).map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
            let engine_name = CString::new(req.engine_name.clone())
                .map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
            let extensions: Vec<CString> = forwarded
                .iter()
                .map(|e| CString::new(e.clone()))
                .collect::<Result<_, _>>()
                .map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
            let ext_ptrs: Vec<*const c_char> = extensions.iter().map(|e| e.as_ptr()).collect();
            let app = VkApplicationInfo {
                s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
                p_next: ptr::null(),
                p_application_name: app_name.as_ptr(),
                application_version: req.app_version,
                p_engine_name: engine_name.as_ptr(),
                engine_version: req.engine_version,
                api_version: req.api_version,
            };
            let info = VkInstanceCreateInfo {
                s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                p_application_info: &app,
                enabled_layer_count: 0,
                pp_enabled_layer_names: ptr::null(),
                enabled_extension_count: ext_ptrs.len() as u32,
                pp_enabled_extension_names: if ext_ptrs.is_empty() {
                    ptr::null()
                } else {
                    ext_ptrs.as_ptr()
                },
            };
            let mut instance: VkInstance = ptr::null_mut();
            let r = create(&info, ptr::null(), &mut instance);
            if r != VK_SUCCESS {
                return Err(r);
            }
            if instance.is_null() {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            self.latest_instance = Some(instance);
            Ok(self.handles.insert(Obj::Instance(instance)))
        }
    }

    fn instance_destroy(&mut self, instance: u64) -> i32 {
        match self.handles.remove(instance) {
            Some(Obj::Instance(p)) => {
                unsafe {
                    if let Ok(destroy) =
                        get_proc::<VkDestroyInstance>(self.gipa, p, "vkDestroyInstance")
                    {
                        destroy(p, ptr::null());
                    }
                }
                if self.latest_instance == Some(p) {
                    self.latest_instance = None;
                }
                self.handles.remove_physical_devices();
                self.handles.remove_devices();
                VK_SUCCESS
            }
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn enumerate_physical_devices(&mut self) -> Result<Vec<u64>, i32> {
        let instance = self.latest_instance.ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
        unsafe {
            let enumerate: VkEnumeratePhysicalDevices =
                get_proc(self.gipa, instance, "vkEnumeratePhysicalDevices")
                    .map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
            let mut count: u32 = 0;
            let r = enumerate(instance, &mut count, ptr::null_mut());
            if r != VK_SUCCESS && r != VK_INCOMPLETE {
                return Err(r);
            }
            let cap = (count as usize).min(MAX_PHYSICAL_DEVICES);
            if cap == 0 {
                return Ok(Vec::new());
            }
            let mut devices: Vec<VkPhysicalDevice> = vec![ptr::null_mut(); cap];
            let mut written = cap as u32;
            let r = enumerate(instance, &mut written, devices.as_mut_ptr());
            if r != VK_SUCCESS && r != VK_INCOMPLETE {
                return Err(r);
            }
            let mut out = Vec::new();
            for device in devices.into_iter().take(written as usize) {
                if !device.is_null() {
                    out.push(self.handles.insert(Obj::PhysicalDevice(device)));
                }
            }
            Ok(out)
        }
    }

    fn physical_device_properties(&mut self, pd: u64) -> Result<[u8; PD_PROPERTIES_SIZE], i32> {
        let device = self.physical_device(pd)?;
        unsafe {
            let get: VkGetPhysicalDeviceProperties =
                self.instance_proc("vkGetPhysicalDeviceProperties")?;
            let mut words = [0u64; PD_PROPERTIES_SIZE / 8];
            get(
                device,
                words.as_mut_ptr() as *mut VkPhysicalDeviceProperties,
            );
            let bytes = std::slice::from_raw_parts(
                words.as_ptr() as *const u8,
                PD_PROPERTIES_SIZE,
            );
            let mut out = [0u8; PD_PROPERTIES_SIZE];
            out.copy_from_slice(bytes);
            Ok(out)
        }
    }

    fn physical_device_features(&mut self, pd: u64) -> Result<[u8; PD_FEATURES_SIZE], i32> {
        let device = self.physical_device(pd)?;
        unsafe {
            let get: VkGetPhysicalDeviceFeatures =
                self.instance_proc("vkGetPhysicalDeviceFeatures")?;
            // 220 bytes rounded up to a whole number of u64 words.
            let mut words = [0u64; PD_FEATURES_SIZE.div_ceil(8)];
            get(device, words.as_mut_ptr() as *mut c_void);
            let bytes =
                std::slice::from_raw_parts(words.as_ptr() as *const u8, PD_FEATURES_SIZE);
            let mut out = [0u8; PD_FEATURES_SIZE];
            out.copy_from_slice(bytes);
            Ok(out)
        }
    }

    fn physical_device_features2(
        &mut self,
        pd: u64,
        chain: &[ChainEntry],
    ) -> Result<Vec<ChainEntry>, i32> {
        let device = self.physical_device(pd)?;
        let known = chain_known(chain);
        match known.first() {
            Some(head) if head.s_type == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2 => {}
            _ => return Err(VK_ERROR_INITIALIZATION_FAILED),
        }
        unsafe {
            let get: VkGetPhysicalDeviceFeatures2 =
                self.instance_proc("vkGetPhysicalDeviceFeatures2")?;
            let mut nodes = build_chain(&known)?;
            get(device, nodes[0].as_mut_ptr() as *mut c_void);
            Ok(chain_collect(&nodes, &known))
        }
    }

    fn physical_device_properties2(
        &mut self,
        pd: u64,
        chain: &[ChainEntry],
    ) -> Result<Vec<ChainEntry>, i32> {
        let device = self.physical_device(pd)?;
        let known = chain_known(chain);
        match known.first() {
            Some(head) if head.s_type == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2 => {}
            _ => return Err(VK_ERROR_INITIALIZATION_FAILED),
        }
        unsafe {
            let get: VkGetPhysicalDeviceProperties2 =
                self.instance_proc("vkGetPhysicalDeviceProperties2")?;
            let mut nodes = build_chain(&known)?;
            get(device, nodes[0].as_mut_ptr() as *mut c_void);
            Ok(chain_collect(&nodes, &known))
        }
    }

    fn physical_device_queue_families(&mut self, pd: u64) -> Result<Vec<u8>, i32> {
        let device = self.physical_device(pd)?;
        unsafe {
            let get: VkGetPhysicalDeviceQueueFamilyProperties =
                self.instance_proc("vkGetPhysicalDeviceQueueFamilyProperties")?;
            let mut count: u32 = 0;
            get(device, &mut count, ptr::null_mut());
            let cap = (count as usize).min(MAX_QUEUE_FAMILIES);
            if cap == 0 {
                return Ok(Vec::new());
            }
            let bytes = cap * QUEUE_FAMILY_PROPERTIES_SIZE;
            let mut words = vec![0u64; bytes / 8];
            let mut written = cap as u32;
            get(device, &mut written, words.as_mut_ptr() as *mut c_void);
            let len = (written as usize).min(cap) * QUEUE_FAMILY_PROPERTIES_SIZE;
            Ok(words_to_vec(&words, len))
        }
    }

    fn physical_device_memory(&mut self, pd: u64) -> Result<[u8; PD_MEMORY_SIZE], i32> {
        let device = self.physical_device(pd)?;
        unsafe {
            let get: VkGetPhysicalDeviceMemoryProperties =
                self.instance_proc("vkGetPhysicalDeviceMemoryProperties")?;
            let mut words = [0u64; PD_MEMORY_SIZE / 8];
            get(device, words.as_mut_ptr() as *mut c_void);
            let bytes =
                std::slice::from_raw_parts(words.as_ptr() as *const u8, PD_MEMORY_SIZE);
            let mut out = [0u8; PD_MEMORY_SIZE];
            out.copy_from_slice(bytes);
            Ok(out)
        }
    }

    fn physical_device_extensions(&mut self, pd: u64) -> Result<Vec<u8>, i32> {
        let device = self.physical_device(pd)?;
        unsafe {
            let get: VkEnumerateDeviceExtensionProperties =
                self.instance_proc("vkEnumerateDeviceExtensionProperties")?;
            let mut count: u32 = 0;
            let r = get(device, ptr::null(), &mut count, ptr::null_mut());
            if r != VK_SUCCESS && r != VK_INCOMPLETE {
                return Err(r);
            }
            let cap = (count as usize).min(MAX_EXTENSIONS);
            if cap == 0 {
                return Ok(Vec::new());
            }
            let bytes = cap * EXTENSION_PROPERTIES_SIZE;
            let mut words = vec![0u64; bytes.div_ceil(8)];
            let mut written = cap as u32;
            let r = get(
                device,
                ptr::null(),
                &mut written,
                words.as_mut_ptr() as *mut c_void,
            );
            if r != VK_SUCCESS && r != VK_INCOMPLETE {
                return Err(r);
            }
            let len = (written as usize).min(cap) * EXTENSION_PROPERTIES_SIZE;
            Ok(words_to_vec(&words, len))
        }
    }

    fn physical_device_format_properties(
        &mut self,
        pd: u64,
        format: u32,
    ) -> Result<[u8; 12], i32> {
        let device = self.physical_device(pd)?;
        unsafe {
            let get: VkGetPhysicalDeviceFormatProperties =
                self.instance_proc("vkGetPhysicalDeviceFormatProperties")?;
            let mut out = [0u8; 12];
            get(device, format, out.as_mut_ptr() as *mut c_void);
            Ok(out)
        }
    }

    fn physical_device_image_format_properties(
        &mut self,
        pd: u64,
        format: u32,
        image_type: u32,
        tiling: u32,
        usage: u32,
        flags: u32,
    ) -> Result<[u8; 32], i32> {
        let device = self.physical_device(pd)?;
        unsafe {
            let get: VkGetPhysicalDeviceImageFormatProperties =
                self.instance_proc("vkGetPhysicalDeviceImageFormatProperties")?;
            let mut out = [0u8; 32];
            let r = get(
                device,
                format,
                image_type,
                tiling,
                usage,
                flags,
                out.as_mut_ptr() as *mut c_void,
            );
            if r != VK_SUCCESS {
                return Err(r);
            }
            Ok(out)
        }
    }

    fn instance_extensions(&mut self) -> Result<Vec<u8>, i32> {
        unsafe { enumerate_instance_extensions(self.gipa) }
    }

    fn device_create(
        &mut self,
        req: &DeviceCreateRequest,
    ) -> Result<(u64, Vec<ChainEntry>), i32> {
        let pd = self.physical_device(req.pd)?;
        let instance = self.latest_instance.ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
        // api_version is carried for 1.1+ clients; VkDeviceCreateInfo has no
        // apiVersion field, the device inherits the instance's version.
        if vk_debug() {
            let pd_api = self
                .physical_device_properties(req.pd)
                .map(|p| u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
                .unwrap_or(0);
            eprintln!(
                "vk-daemon: DeviceCreate api={}.{}.{} pd_api={}.{}.{} extensions={:?}",
                (req.api_version >> 22) & 0x7f,
                (req.api_version >> 12) & 0x3ff,
                req.api_version & 0xfff,
                (pd_api >> 22) & 0x7f,
                (pd_api >> 12) & 0x3ff,
                pd_api & 0xfff,
                req.extensions
            );
        }
        let host_extensions = self.physical_device_extensions(req.pd).unwrap_or_default();
        let (forwarded, dropped) = filter_device_extensions(&req.extensions, &host_extensions);
        if vk_log() || vk_debug() {
            for name in &dropped {
                eprintln!(
                    "host: dropping unsupported device extension {}",
                    String::from_utf8_lossy(name)
                );
            }
        }
        let extensions: Vec<CString> = forwarded
            .iter()
            .map(|e| CString::new(e.clone()))
            .collect::<Result<_, _>>()
            .map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
        let features = filter_feature_chain(&chain_known(&req.features), &forwarded);
        let robustness2_forwarded = forwarded
            .iter()
            .any(|e| e.as_slice() == VK_EXT_ROBUSTNESS_2_EXTENSION_NAME);
        // Ask the host which of the requested features it supports, using the
        // same chain we are about to enable, then create with the subset.
        let mut query_nodes = build_chain(&features)?;
        let supported = if query_nodes.is_empty() {
            Vec::new()
        } else {
            unsafe {
                let get: VkGetPhysicalDeviceFeatures2 =
                    self.instance_proc("vkGetPhysicalDeviceFeatures2")?;
                // vkGetPhysicalDeviceFeatures2 needs a VkPhysicalDeviceFeatures2
                // head; synthesize one when the app chained bare feature structs.
                // 240 bytes on LP64: sType(4) pad(4) pNext(8) + 55 bools (220).
                let mut head = [0u64; 30];
                head[0] = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2 as u64;
                let query_ptr =
                    if features[0].s_type == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2 {
                        query_nodes[0].as_mut_ptr() as *mut c_void
                    } else {
                        head[1] = query_nodes[0].as_mut_ptr() as u64;
                        head.as_mut_ptr() as *mut c_void
                    };
                get(pd, query_ptr);
            }
            chain_collect(&query_nodes, &features)
        };
        let subset = intersect_feature_chain(&features, &supported);
        let mut feature_nodes = build_chain(&subset)?;
        let device = unsafe {
            create_device_raw(
                self.gipa,
                instance,
                pd,
                &req.queues,
                &extensions,
                &mut feature_nodes,
            )?
        };
        let first = req.queues.first().ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
        let queue = unsafe {
            let get_queue: VkGetDeviceQueue = match self.instance_proc("vkGetDeviceQueue") {
                Ok(f) => f,
                Err(e) => {
                    if let Ok(destroy) = self.instance_proc::<VkDestroyDevice>("vkDestroyDevice") {
                        destroy(device, ptr::null());
                    }
                    return Err(e);
                }
            };
            let mut queue: VkQueue = ptr::null_mut();
            get_queue(device, first.family_index, 0, &mut queue);
            queue
        };
        if queue.is_null() {
            unsafe {
                if let Ok(destroy) = self.instance_proc::<VkDestroyDevice>("vkDestroyDevice") {
                    destroy(device, ptr::null());
                }
            }
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        Ok((
            self.handles.insert(Obj::Device(DeviceObj {
                device,
                pd: req.pd,
                queue,
                queue_family_index: first.family_index,
                null_emulation: !robustness2_forwarded,
            })),
            subset,
        ))
    }

    fn device_destroy(&mut self, device: u64) -> i32 {
        if self.handles.get(device).is_none() {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        // Vulkan requires children to be destroyed before the device; the
        // guest normally does, but clean up anything still registered while
        // the device handle is still resolvable.
        let (buffers, memories) = self.handles.children_of(device);
        for buffer in buffers {
            self.buffer_destroy(buffer);
        }
        for memory in memories {
            self.memory_free(memory);
        }
        // Remaining M2b children are freed by vkDestroyDevice itself.
        self.handles.remove_children(device);
        let dev = match self.handles.remove(device) {
            Some(Obj::Device(d)) => d,
            _ => return VK_ERROR_INITIALIZATION_FAILED,
        };
        if let Some(objects) = self.null_descriptors.remove(&device) {
            unsafe { self.destroy_null_descriptor_objects(dev.device, &objects) };
        }
        unsafe {
            match self.instance_proc::<VkDestroyDevice>("vkDestroyDevice") {
                Ok(destroy) => {
                    destroy(dev.device, ptr::null());
                    VK_SUCCESS
                }
                Err(e) => e,
            }
        }
    }

    fn memory_allocate(&mut self, req: &MemoryAllocateRequest) -> Result<u64, i32> {
        let dev = self.device_obj(req.device)?;
        if req.size == 0 {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        let props = self.physical_device_memory(dev.pd)?;
        let (type_index, memory_type) =
            choose_memory_type(&props, req.memory_type_index)
                .ok_or(VK_ERROR_FEATURE_NOT_PRESENT)?;
        unsafe {
            let allocate: VkAllocateMemory = self.instance_proc("vkAllocateMemory")?;
            let info = VkMemoryAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                p_next: ptr::null(),
                allocation_size: req.size,
                memory_type_index: type_index,
            };
            let mut memory: VkDeviceMemory = ptr::null_mut();
            let r = allocate(dev.device, &info, ptr::null(), &mut memory);
            if r != VK_SUCCESS {
                return Err(r);
            }
            if memory.is_null() {
                return Err(VK_ERROR_OUT_OF_DEVICE_MEMORY);
            }
            Ok(self.handles.insert(Obj::Memory(MemoryObj {
                device: req.device,
                memory,
                size: req.size,
                type_index,
                host_visible: memory_type.property_flags
                    & VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT
                    != 0,
                mapping: ptr::null_mut(),
            })))
        }
    }

    fn memory_free(&mut self, memory: u64) -> i32 {
        match self.handles.remove(memory) {
            Some(Obj::Memory(m)) => {
                let dev = match self.device_obj(m.device) {
                    Ok(d) => d,
                    Err(e) => return e,
                };
                unsafe {
                    if !m.mapping.is_null() {
                        if let Ok(unmap) = self.instance_proc::<VkUnmapMemory>("vkUnmapMemory") {
                            unmap(dev.device, m.memory);
                        }
                    }
                    match self.instance_proc::<VkFreeMemory>("vkFreeMemory") {
                        Ok(free) => {
                            free(dev.device, m.memory, ptr::null());
                            VK_SUCCESS
                        }
                        Err(e) => e,
                    }
                }
            }
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn memory_query(&mut self, memory: u64) -> Result<MemoryInfo, i32> {
        let m = self.memory_obj(memory)?;
        Ok(MemoryInfo {
            size: m.size,
            memory_type_index: m.type_index,
            // The daemon maps the whole allocation, so a buffer at offset 0
            // of that mapping corresponds to allocation offset 0.
            map_offset: 0,
        })
    }

    fn buffer_create(&mut self, req: &BufferCreateRequest) -> Result<u64, i32> {
        let dev = self.device_obj(req.device)?;
        let mem = self.memory_obj(req.memory)?;
        if req.size == 0 {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        let end = req
            .offset
            .checked_add(req.size)
            .ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
        if end > mem.size {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        unsafe {
            let create: VkCreateBuffer = self.instance_proc("vkCreateBuffer")?;
            let info = VkBufferCreateInfo {
                s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                size: req.size,
                usage: req.usage,
                sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
                queue_family_index_count: 0,
                p_queue_family_indices: ptr::null(),
            };
            let mut buffer: VkBuffer = ptr::null_mut();
            let r = create(dev.device, &info, ptr::null(), &mut buffer);
            if r != VK_SUCCESS {
                return Err(r);
            }
            let destroy: VkDestroyBuffer = self.instance_proc("vkDestroyBuffer")?;
            let get_requirements: VkGetBufferMemoryRequirements =
                match self.instance_proc("vkGetBufferMemoryRequirements") {
                    Ok(f) => f,
                    Err(e) => {
                        destroy(dev.device, buffer, ptr::null());
                        return Err(e);
                    }
                };
            let mut requirements = VkMemoryRequirements::default();
            get_requirements(dev.device, buffer, &mut requirements);
            if req.offset % requirements.alignment != 0
                || req
                    .offset
                    .checked_add(requirements.size)
                    .map_or(true, |need| need > mem.size)
            {
                destroy(dev.device, buffer, ptr::null());
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let bind: VkBindBufferMemory = match self.instance_proc("vkBindBufferMemory") {
                Ok(f) => f,
                Err(e) => {
                    destroy(dev.device, buffer, ptr::null());
                    return Err(e);
                }
            };
            let r = bind(dev.device, buffer, mem.memory, req.offset);
            if r != VK_SUCCESS {
                destroy(dev.device, buffer, ptr::null());
                return Err(r);
            }
            Ok(self.handles.insert(Obj::Buffer(BufferObj {
                device: req.device,
                buffer,
                memory: req.memory,
                offset: req.offset,
                size: req.size,
                usage: req.usage,
            })))
        }
    }

    fn buffer_destroy(&mut self, buffer: u64) -> i32 {
        match self.handles.remove(buffer) {
            Some(Obj::Buffer(b)) => unsafe {
                let dev = match self.device_obj(b.device) {
                    Ok(d) => d,
                    Err(e) => return e,
                };
                match self.instance_proc::<VkDestroyBuffer>("vkDestroyBuffer") {
                    Ok(destroy) => {
                        destroy(dev.device, b.buffer, ptr::null());
                        VK_SUCCESS
                    }
                    Err(e) => e,
                }
            },
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn buffer_write(&mut self, buffer: u64, offset: u64, data: &[u8]) -> i32 {
        let b = match self.buffer_obj(buffer) {
            Ok(b) => b,
            Err(e) => return e,
        };
        if offset
            .checked_add(data.len() as u64)
            .map_or(true, |end| end > b.size)
        {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        if data.is_empty() {
            return VK_SUCCESS;
        }
        if vk_debug() && data.len() >= 16 {
            let f: &[f32] = unsafe {
                std::slice::from_raw_parts(data.as_ptr().cast::<f32>(), 4)
            };
            eprintln!(
                "vk-daemon: buffer_write buffer={buffer} offset={offset} len={} first={:?}",
                data.len(),
                f
            );
        }
        match unsafe { self.map_memory(b.memory) } {
            Ok(mapped) => {
                unsafe {
                    ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        (mapped as *mut u8).add((b.offset + offset) as usize),
                        data.len(),
                    );
                }
                VK_SUCCESS
            }
            Err(e) => e,
        }
    }

    fn buffer_read(&mut self, buffer: u64, offset: u64, len: u32) -> Result<Vec<u8>, i32> {
        let b = self.buffer_obj(buffer)?;
        if offset
            .checked_add(len as u64)
            .map_or(true, |end| end > b.size)
        {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        let mapped = unsafe { self.map_memory(b.memory)? };
        let mut out = vec![0u8; len as usize];
        if len != 0 {
            unsafe {
                ptr::copy_nonoverlapping(
                    (mapped as *const u8).add((b.offset + offset) as usize),
                    out.as_mut_ptr(),
                    len as usize,
                );
            }
        }
        Ok(out)
    }

    fn fill_and_wait(&mut self, buffer: u64, offset: u64, size: u64, pattern: u32) -> i32 {
        let b = match self.buffer_obj(buffer) {
            Ok(b) => b,
            Err(e) => return e,
        };
        if offset % 4 != 0
            || size % 4 != 0
            || offset
                .checked_add(size)
                .map_or(true, |end| end > b.size)
        {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        let dev = match self.device_obj(b.device) {
            Ok(d) => d,
            Err(e) => return e,
        };
        unsafe {
            let create_pool: VkCreateCommandPool =
                match self.instance_proc("vkCreateCommandPool") {
                    Ok(f) => f,
                    Err(e) => return e,
                };
            let pool_info = VkCommandPoolCreateInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                queue_family_index: dev.queue_family_index,
            };
            let mut pool: VkCommandPool = ptr::null_mut();
            let r = create_pool(dev.device, &pool_info, ptr::null(), &mut pool);
            if r != VK_SUCCESS {
                return r;
            }
            let destroy_pool: VkDestroyCommandPool =
                match self.instance_proc("vkDestroyCommandPool") {
                    Ok(f) => f,
                    Err(e) => return e,
                };
            let result = (|| -> i32 {
                let allocate: VkAllocateCommandBuffers =
                    match self.instance_proc("vkAllocateCommandBuffers") {
                        Ok(f) => f,
                        Err(e) => return e,
                    };
                let alloc_info = VkCommandBufferAllocateInfo {
                    s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
                    p_next: ptr::null(),
                    command_pool: pool,
                    level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
                    command_buffer_count: 1,
                };
                let mut cmd: VkCommandBuffer = ptr::null_mut();
                let r = allocate(dev.device, &alloc_info, &mut cmd);
                if r != VK_SUCCESS {
                    return r;
                }
                let free: VkFreeCommandBuffers =
                    match self.instance_proc("vkFreeCommandBuffers") {
                        Ok(f) => f,
                        Err(e) => return e,
                    };
                let begin: VkBeginCommandBuffer =
                    match self.instance_proc("vkBeginCommandBuffer") {
                        Ok(f) => f,
                        Err(e) => return e,
                    };
                let begin_info = VkCommandBufferBeginInfo {
                    s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                    p_next: ptr::null(),
                    flags: 0,
                    p_inheritance_info: ptr::null(),
                };
                let mut result = begin(cmd, &begin_info);
                if result == VK_SUCCESS {
                    if let Ok(fill) = self.instance_proc::<VkCmdFillBuffer>("vkCmdFillBuffer") {
                        fill(cmd, b.buffer, offset, size, pattern);
                    } else {
                        result = VK_ERROR_INITIALIZATION_FAILED;
                    }
                }
                let end: VkEndCommandBuffer =
                    match self.instance_proc("vkEndCommandBuffer") {
                        Ok(f) => f,
                        Err(e) => return e,
                    };
                if result == VK_SUCCESS {
                    result = end(cmd);
                }
                if result == VK_SUCCESS {
                    let submit: VkQueueSubmit =
                        match self.instance_proc("vkQueueSubmit") {
                            Ok(f) => f,
                            Err(e) => return e,
                        };
                    let submit_info = VkSubmitInfo {
                        s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                        p_next: ptr::null(),
                        wait_semaphore_count: 0,
                        p_wait_semaphores: ptr::null(),
                        p_wait_dst_stage_mask: ptr::null(),
                        command_buffer_count: 1,
                        p_command_buffers: &cmd,
                        signal_semaphore_count: 0,
                        p_signal_semaphores: ptr::null(),
                    };
                    result = submit(dev.queue, 1, &submit_info, ptr::null_mut());
                }
                if result == VK_SUCCESS {
                    let wait: VkQueueWaitIdle =
                        match self.instance_proc("vkQueueWaitIdle") {
                            Ok(f) => f,
                            Err(e) => return e,
                        };
                    result = wait(dev.queue);
                }
                free(dev.device, pool, 1, &cmd);
                result
            })();
            destroy_pool(dev.device, pool, ptr::null());
            result
        }
    }

    fn image_read(&mut self, image: u64, buffer: u64, width: u32, height: u32) -> i32 {
        // Reuse the recorded command stream: one image-to-buffer copy on the
        // queue, then wait for it to finish (cmd_execute does both).
        let img = match self.image_obj(image) {
            Ok(i) => i,
            Err(e) => return e,
        };
        let buf = match self.buffer_obj(buffer) {
            Ok(b) => b,
            Err(e) => return e,
        };
        if width == 0 || height == 0 || width > img.width || height > img.height {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        // 4 bytes per pixel: the WSI swapchain formats are 32-bit.
        if (width as u64)
            .saturating_mul(height as u64)
            .saturating_mul(4)
            > buf.size
        {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        self.cmd_execute(
            img.device,
            0,
            &[CmdRecord::CopyImageToBuffer {
                image,
                buffer,
                buffer_offset: 0,
                image_x: 0,
                image_y: 0,
                width,
                height,
                mip: 0,
                layer: 0,
                layout: VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
            }],
        )
    }

    fn image_create(&mut self, req: &ImageCreateRequest) -> Result<(u64, ImageInfo), i32> {
        let dev = self.device_obj(req.device)?;
        if req.width == 0 || req.height == 0 || req.mip_levels == 0 || req.array_layers == 0 {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        unsafe {
            let create: VkCreateImage = self.instance_proc("vkCreateImage")?;
            let info = VkImageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                image_type: req.image_type,
                format: req.format,
                extent: VkExtent3D {
                    width: req.width,
                    height: req.height,
                    depth: 1,
                },
                mip_levels: req.mip_levels,
                array_layers: req.array_layers,
                samples: req.samples,
                tiling: req.tiling,
                usage: req.usage,
                sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
                queue_family_index_count: 0,
                p_queue_family_indices: ptr::null(),
                initial_layout: VK_IMAGE_LAYOUT_UNDEFINED,
            };
            let mut image: VkImage = ptr::null_mut();
            let r = create(dev.device, &info, ptr::null(), &mut image);
            if r != VK_SUCCESS {
                return Err(r);
            }
            let destroy: VkDestroyImage = match self.instance_proc("vkDestroyImage") {
                Ok(f) => f,
                Err(e) => {
                    // Best effort: leave the image to vkDestroyDevice.
                    return Err(e);
                }
            };
            let get_requirements: VkGetImageMemoryRequirements =
                match self.instance_proc("vkGetImageMemoryRequirements") {
                    Ok(f) => f,
                    Err(e) => {
                        destroy(dev.device, image, ptr::null());
                        return Err(e);
                    }
                };
            let mut requirements = VkMemoryRequirements::default();
            get_requirements(dev.device, image, &mut requirements);
            let handle = self.handles.insert(Obj::Image(ImageObj {
                device: req.device,
                image,
                memory: 0,
                offset: 0,
                size: requirements.size,
                alignment: requirements.alignment,
                memory_type_bits: requirements.memory_type_bits,
                width: req.width,
                height: req.height,
                format: req.format,
                usage: req.usage,
            }));
            Ok((
                handle,
                ImageInfo {
                    size: requirements.size,
                    alignment: requirements.alignment,
                    memory_type_bits: requirements.memory_type_bits,
                },
            ))
        }
    }

    fn image_destroy(&mut self, image: u64) -> i32 {
        match self.handles.remove(image) {
            Some(Obj::Image(i)) => unsafe {
                let dev = match self.device_obj(i.device) {
                    Ok(d) => d,
                    Err(e) => return e,
                };
                match self.instance_proc::<VkDestroyImage>("vkDestroyImage") {
                    Ok(destroy) => {
                        destroy(dev.device, i.image, ptr::null());
                        VK_SUCCESS
                    }
                    Err(e) => e,
                }
            },
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn image_bind(&mut self, image: u64, memory: u64, offset: u64) -> i32 {
        let img = match self.image_obj(image) {
            Ok(i) => i,
            Err(e) => return e,
        };
        let mem = match self.memory_obj(memory) {
            Ok(m) => m,
            Err(e) => return e,
        };
        if img.memory != 0 || img.device != mem.device {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        if img.alignment != 0 && offset % img.alignment != 0 {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        if offset
            .checked_add(img.size)
            .map_or(true, |end| end > mem.size)
        {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        let dev = match self.device_obj(img.device) {
            Ok(d) => d,
            Err(e) => return e,
        };
        unsafe {
            let bind: VkBindImageMemory = match self.instance_proc("vkBindImageMemory") {
                Ok(f) => f,
                Err(e) => return e,
            };
            let r = bind(dev.device, img.image, mem.memory, offset);
            if r != VK_SUCCESS {
                return r;
            }
        }
        if let Some(Obj::Image(slot)) = self.handles.get_mut(image) {
            slot.memory = memory;
            slot.offset = offset;
        }
        VK_SUCCESS
    }

    fn image_view_create(&mut self, req: &ImageViewCreateRequest) -> Result<u64, i32> {
        let img = self.image_obj(req.image)?;
        if img.memory == 0 {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        let dev = self.device_obj(img.device)?;
        unsafe {
            let create: VkCreateImageView = self.instance_proc("vkCreateImageView")?;
            let info = VkImageViewCreateInfo {
                s_type: VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                image: img.image,
                view_type: req.view_type,
                format: req.format,
                components: VkComponentMapping::default(),
                subresource_range: VkImageSubresourceRange {
                    aspect_mask: req.aspect,
                    base_mip_level: req.base_mip,
                    level_count: req.level_count,
                    base_array_layer: req.base_layer,
                    layer_count: req.layer_count,
                },
            };
            let mut view: VkImageView = ptr::null_mut();
            let r = create(dev.device, &info, ptr::null(), &mut view);
            if r != VK_SUCCESS {
                return Err(r);
            }
            Ok(self.handles.insert(Obj::ImageView(ImageViewObj {
                device: img.device,
                view,
                image: req.image,
            })))
        }
    }

    fn image_view_destroy(&mut self, view: u64) -> i32 {
        match self.handles.remove(view) {
            Some(Obj::ImageView(v)) => unsafe {
                let dev = match self.device_obj(v.device) {
                    Ok(d) => d,
                    Err(e) => return e,
                };
                match self.instance_proc::<VkDestroyImageView>("vkDestroyImageView") {
                    Ok(destroy) => {
                        destroy(dev.device, v.view, ptr::null());
                        VK_SUCCESS
                    }
                    Err(e) => e,
                }
            },
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn render_pass_create(&mut self, req: &RenderPassCreateRequest) -> Result<u64, i32> {
        let dev = self.device_obj(req.device)?;
        if req.attachments.is_empty() || req.attachments.len() > MAX_RENDER_PASS_ATTACHMENTS {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        if let Some(depth) = req.depth_attachment {
            if depth as usize >= req.attachments.len() {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
        }
        let color_count = req.attachments.len() - if req.depth_attachment.is_some() { 1 } else { 0 };
        if color_count == 0 || color_count > MAX_RENDER_ATTACHMENTS {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        unsafe {
            let create: VkCreateRenderPass = self.instance_proc("vkCreateRenderPass")?;
            let attachments: Vec<VkAttachmentDescription> = req
                .attachments
                .iter()
                .map(|a| VkAttachmentDescription {
                    flags: 0,
                    format: a.format,
                    samples: a.samples,
                    load_op: a.load_op,
                    store_op: a.store_op,
                    stencil_load_op: a.stencil_load_op,
                    stencil_store_op: a.stencil_store_op,
                    initial_layout: a.initial_layout,
                    final_layout: a.final_layout,
                })
                .collect();
            let color_count = attachments.len() as u32
                - if req.depth_attachment.is_some() { 1 } else { 0 };
            let references: Vec<VkAttachmentReference> = (0..color_count)
                .map(|i| VkAttachmentReference {
                    attachment: i,
                    layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                })
                .collect();
            let depth_reference = VkAttachmentReference {
                attachment: req.depth_attachment.unwrap_or(0),
                layout: req.depth_layout,
            };
            let subpass = VkSubpassDescription {
                flags: 0,
                pipeline_bind_point: VK_PIPELINE_BIND_POINT_GRAPHICS,
                input_attachment_count: 0,
                p_input_attachments: ptr::null(),
                color_attachment_count: references.len() as u32,
                p_color_attachments: references.as_ptr(),
                p_resolve_attachments: ptr::null(),
                p_depth_stencil_attachment: if req.depth_attachment.is_some() {
                    &depth_reference
                } else {
                    ptr::null()
                },
                preserve_attachment_count: 0,
                p_preserve_attachments: ptr::null(),
            };
            let info = VkRenderPassCreateInfo {
                s_type: VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                attachment_count: attachments.len() as u32,
                p_attachments: attachments.as_ptr(),
                subpass_count: 1,
                p_subpasses: &subpass,
                dependency_count: 0,
                p_dependencies: ptr::null(),
            };
            let mut render_pass: VkRenderPass = ptr::null_mut();
            let r = create(dev.device, &info, ptr::null(), &mut render_pass);
            if r != VK_SUCCESS {
                return Err(r);
            }
            Ok(self
                .handles
                .insert(Obj::RenderPass(RenderPassObj {
                    device: req.device,
                    render_pass,
                })))
        }
    }

    fn render_pass_destroy(&mut self, render_pass: u64) -> i32 {
        match self.handles.remove(render_pass) {
            Some(Obj::RenderPass(r)) => unsafe {
                let dev = match self.device_obj(r.device) {
                    Ok(d) => d,
                    Err(e) => return e,
                };
                match self.instance_proc::<VkDestroyRenderPass>("vkDestroyRenderPass") {
                    Ok(destroy) => {
                        destroy(dev.device, r.render_pass, ptr::null());
                        VK_SUCCESS
                    }
                    Err(e) => e,
                }
            },
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn framebuffer_create(&mut self, req: &FramebufferCreateRequest) -> Result<u64, i32> {
        let dev = self.device_obj(req.device)?;
        let render_pass = self.render_pass_obj(req.render_pass)?;
        if render_pass.device != req.device {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        if req.views.is_empty()
            || req.views.len() > MAX_RENDER_PASS_ATTACHMENTS
            || req.width == 0
            || req.height == 0
            || req.layers == 0
        {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        let mut attachments: Vec<VkImageView> = Vec::with_capacity(req.views.len());
        for &id in &req.views {
            let view = self.image_view_obj(id)?;
            if view.device != req.device {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            attachments.push(view.view);
        }
        unsafe {
            let create: VkCreateFramebuffer = self.instance_proc("vkCreateFramebuffer")?;
            let info = VkFramebufferCreateInfo {
                s_type: VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                render_pass: render_pass.render_pass,
                attachment_count: attachments.len() as u32,
                p_attachments: attachments.as_ptr(),
                width: req.width,
                height: req.height,
                layers: req.layers,
            };
            let mut framebuffer: VkFramebuffer = ptr::null_mut();
            let r = create(dev.device, &info, ptr::null(), &mut framebuffer);
            if r != VK_SUCCESS {
                return Err(r);
            }
            Ok(self
                .handles
                .insert(Obj::Framebuffer(FramebufferObj {
                    device: req.device,
                    framebuffer,
                })))
        }
    }

    fn framebuffer_destroy(&mut self, framebuffer: u64) -> i32 {
        match self.handles.remove(framebuffer) {
            Some(Obj::Framebuffer(f)) => unsafe {
                let dev = match self.device_obj(f.device) {
                    Ok(d) => d,
                    Err(e) => return e,
                };
                match self.instance_proc::<VkDestroyFramebuffer>("vkDestroyFramebuffer") {
                    Ok(destroy) => {
                        destroy(dev.device, f.framebuffer, ptr::null());
                        VK_SUCCESS
                    }
                    Err(e) => e,
                }
            },
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn shader_create(&mut self, device: u64, code: &[u8]) -> Result<u64, i32> {
        let dev = self.device_obj(device)?;
        if code.is_empty() || code.len() % 4 != 0 {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        let words: Vec<u32> = code
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        unsafe {
            let create: VkCreateShaderModule = self.instance_proc("vkCreateShaderModule")?;
            let info = VkShaderModuleCreateInfo {
                s_type: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                code_size: code.len(),
                p_code: words.as_ptr(),
            };
            let mut shader: VkShaderModule = ptr::null_mut();
            let r = create(dev.device, &info, ptr::null(), &mut shader);
            if r != VK_SUCCESS {
                return Err(r);
            }
            Ok(self.handles.insert(Obj::Shader(ShaderObj { device, shader })))
        }
    }

    fn shader_destroy(&mut self, shader: u64) -> i32 {
        match self.handles.remove(shader) {
            Some(Obj::Shader(s)) => unsafe {
                let dev = match self.device_obj(s.device) {
                    Ok(d) => d,
                    Err(e) => return e,
                };
                match self.instance_proc::<VkDestroyShaderModule>("vkDestroyShaderModule") {
                    Ok(destroy) => {
                        destroy(dev.device, s.shader, ptr::null());
                        VK_SUCCESS
                    }
                    Err(e) => e,
                }
            },
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn pipeline_layout_create(&mut self, req: &PipelineLayoutCreateRequest) -> Result<u64, i32> {
        let dev = self.device_obj(req.device)?;
        if req.set_layouts.len() > 32 || req.push_constant_ranges.len() > 32 {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        let mut set_layouts: Vec<VkDescriptorSetLayout> = Vec::with_capacity(req.set_layouts.len());
        for &id in &req.set_layouts {
            let obj = self
                .handles
                .descriptor_set_layout(id)
                .ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
            if obj.device != req.device {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            set_layouts.push(obj.layout);
        }
        let ranges: Vec<VkPushConstantRange> = req
            .push_constant_ranges
            .iter()
            .map(|&(stage_flags, offset, size)| VkPushConstantRange {
                stage_flags,
                offset,
                size,
            })
            .collect();
        unsafe {
            let create: VkCreatePipelineLayout =
                self.instance_proc("vkCreatePipelineLayout")?;
            let info = VkPipelineLayoutCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                set_layout_count: set_layouts.len() as u32,
                p_set_layouts: if set_layouts.is_empty() {
                    ptr::null()
                } else {
                    set_layouts.as_ptr().cast()
                },
                push_constant_range_count: ranges.len() as u32,
                p_push_constant_ranges: if ranges.is_empty() {
                    ptr::null()
                } else {
                    ranges.as_ptr().cast()
                },
            };
            let mut layout: VkPipelineLayout = ptr::null_mut();
            let r = create(dev.device, &info, ptr::null(), &mut layout);
            if r != VK_SUCCESS {
                return Err(r);
            }
            Ok(self
                .handles
                .insert(Obj::PipelineLayout(PipelineLayoutObj { device: req.device, layout })))
        }
    }

    fn pipeline_layout_destroy(&mut self, layout: u64) -> i32 {
        match self.handles.remove(layout) {
            Some(Obj::PipelineLayout(l)) => unsafe {
                let dev = match self.device_obj(l.device) {
                    Ok(d) => d,
                    Err(e) => return e,
                };
                match self.instance_proc::<VkDestroyPipelineLayout>("vkDestroyPipelineLayout")
                {
                    Ok(destroy) => {
                        destroy(dev.device, l.layout, ptr::null());
                        VK_SUCCESS
                    }
                    Err(e) => e,
                }
            },
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn pipeline_create(&mut self, req: &PipelineCreateRequest) -> Result<u64, i32> {
        let dev = self.device_obj(req.device)?;
        let layout = self.pipeline_layout_obj(req.layout)?;
        let render_pass = if req.render_pass != 0 {
            Some(self.render_pass_obj(req.render_pass)?)
        } else {
            None
        };
        let vert = self.shader_obj(req.vert)?;
        let frag = if req.frag != 0 {
            Some(self.shader_obj(req.frag)?)
        } else {
            None
        };
        let geom = if req.geom != 0 {
            Some(self.shader_obj(req.geom)?)
        } else {
            None
        };
        if layout.device != req.device
            || render_pass.map_or(false, |r| r.device != req.device)
            || vert.device != req.device
            || frag.map_or(false, |f| f.device != req.device)
            || geom.map_or(false, |g| g.device != req.device)
        {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        if req.blends.is_empty()
            || req.blends.len() > MAX_RENDER_ATTACHMENTS
            || req.vertex_bindings.len() > 32
            || req.vertex_attributes.len() > 32
            || req.dynamic_states.len() > 64
        {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        if render_pass.is_none() && req.color_formats.len() != req.blends.len() {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        unsafe {
            let create: VkCreateGraphicsPipelines =
                self.instance_proc("vkCreateGraphicsPipelines")?;
            let entry = CString::new("main").unwrap();
            // Specialization entries and info must stay alive until the
            // vkCreateGraphicsPipelines call below.
            let spec_entries: Vec<Vec<VkSpecializationMapEntry>> = req
                .spec
                .iter()
                .map(|stage| {
                    stage
                        .entries
                        .iter()
                        .map(|&(id, offset, size)| VkSpecializationMapEntry {
                            constant_id: id,
                            offset,
                            size: size as usize,
                        })
                        .collect()
                })
                .collect();
            let spec_infos: Vec<VkSpecializationInfo> = req
                .spec
                .iter()
                .enumerate()
                .map(|(i, stage)| VkSpecializationInfo {
                    map_entry_count: stage.entries.len() as u32,
                    p_map_entries: spec_entries[i].as_ptr(),
                    data_size: stage.data.len(),
                    p_data: if stage.data.is_empty() {
                        ptr::null()
                    } else {
                        stage.data.as_ptr().cast()
                    },
                })
                .collect();
            let spec_ptr = |i: usize| -> *const VkSpecializationInfo {
                if req.spec[i].entries.is_empty() && req.spec[i].data.is_empty() {
                    ptr::null()
                } else {
                    &spec_infos[i]
                }
            };
            let mut stages = vec![VkPipelineShaderStageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                stage: VK_SHADER_STAGE_VERTEX_BIT,
                module: vert.shader,
                p_name: entry.as_ptr(),
                p_specialization_info: spec_ptr(0).cast(),
            }];
            if let Some(f) = frag {
                stages.push(VkPipelineShaderStageCreateInfo {
                    s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                    p_next: ptr::null(),
                    flags: 0,
                    stage: VK_SHADER_STAGE_FRAGMENT_BIT,
                    module: f.shader,
                    p_name: entry.as_ptr(),
                    p_specialization_info: spec_ptr(1).cast(),
                });
            }
            if let Some(g) = geom {
                stages.push(VkPipelineShaderStageCreateInfo {
                    s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                    p_next: ptr::null(),
                    flags: 0,
                    stage: VK_SHADER_STAGE_GEOMETRY_BIT,
                    module: g.shader,
                    p_name: entry.as_ptr(),
                    p_specialization_info: spec_ptr(2).cast(),
                });
            }
            let vertex_bindings: Vec<VkVertexInputBindingDescription> = req
                .vertex_bindings
                .iter()
                .map(|&(binding, stride, input_rate)| VkVertexInputBindingDescription {
                    binding,
                    stride,
                    input_rate,
                })
                .collect();
            let vertex_attributes: Vec<VkVertexInputAttributeDescription> = req
                .vertex_attributes
                .iter()
                .map(|&(location, binding, format, offset)| {
                    VkVertexInputAttributeDescription {
                        location,
                        binding,
                        format,
                        offset,
                    }
                })
                .collect();
            let vertex_input = VkPipelineVertexInputStateCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                vertex_binding_description_count: vertex_bindings.len() as u32,
                p_vertex_binding_descriptions: vertex_bindings.as_ptr(),
                vertex_attribute_description_count: vertex_attributes.len() as u32,
                p_vertex_attribute_descriptions: vertex_attributes.as_ptr(),
            };
            let input_assembly = VkPipelineInputAssemblyStateCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                topology: req.topology,
                primitive_restart_enable: 0,
            };
            // Static viewport/scissor from the pipeline, or a dummy 1x1 when
            // both are dynamic (drivers expect valid pointers then).
            let mut viewports: Vec<VkViewport> = req
                .viewports
                .iter()
                .map(|&(x, y, w, h, min_d, max_d)| VkViewport {
                    x: f32::from_bits(x),
                    y: f32::from_bits(y),
                    width: f32::from_bits(w),
                    height: f32::from_bits(h),
                    min_depth: f32::from_bits(min_d),
                    max_depth: f32::from_bits(max_d),
                })
                .collect();
            let mut scissors: Vec<VkRect2D> = req
                .scissors
                .iter()
                .map(|&(x, y, w, h)| VkRect2D {
                    offset: VkOffset2D { x, y },
                    extent: VkExtent2D {
                        width: w,
                        height: h,
                    },
                })
                .collect();
            if viewports.is_empty() {
                viewports.push(VkViewport {
                    x: 0.0,
                    y: 0.0,
                    width: 1.0,
                    height: 1.0,
                    min_depth: 0.0,
                    max_depth: 1.0,
                });
            }
            if scissors.is_empty() {
                scissors.push(VkRect2D::default());
            }
            let viewport_state = VkPipelineViewportStateCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                viewport_count: viewports.len() as u32,
                p_viewports: viewports.as_ptr(),
                scissor_count: scissors.len() as u32,
                p_scissors: scissors.as_ptr(),
            };
            let rasterization = VkPipelineRasterizationStateCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                depth_clamp_enable: 0,
                rasterizer_discard_enable: 0,
                polygon_mode: req.polygon_mode,
                cull_mode: req.cull_mode,
                front_face: req.front_face,
                depth_bias_enable: req.depth_bias_enable,
                depth_bias_constant_factor: req.depth_bias_constant_factor,
                depth_bias_clamp: req.depth_bias_clamp,
                depth_bias_slope_factor: req.depth_bias_slope_factor,
                line_width: 1.0,
            };
            let multisample = VkPipelineMultisampleStateCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                rasterization_samples: req.samples,
                sample_shading_enable: 0,
                min_sample_shading: 0.0,
                p_sample_mask: ptr::null(),
                alpha_to_coverage_enable: 0,
                alpha_to_one_enable: 0,
            };
            let blend_attachments: Vec<VkPipelineColorBlendAttachmentState> = req
                .blends
                .iter()
                .map(|b| VkPipelineColorBlendAttachmentState {
                    blend_enable: b.blend_enable,
                    src_color_blend_factor: b.src_color,
                    dst_color_blend_factor: b.dst_color,
                    color_blend_op: b.color_op,
                    src_alpha_blend_factor: b.src_alpha,
                    dst_alpha_blend_factor: b.dst_alpha,
                    alpha_blend_op: b.alpha_op,
                    color_write_mask: b.write_mask,
                })
                .collect();
            let color_blend = VkPipelineColorBlendStateCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                logic_op_enable: 0,
                logic_op: 0,
                attachment_count: blend_attachments.len() as u32,
                p_attachments: blend_attachments.as_ptr(),
                blend_constants: [0.0; 4],
            };
            let dynamic_states: Vec<u32> = req
                .dynamic_states
                .iter()
                .filter_map(|&state| host_dynamic_state(state))
                .collect();
            let dynamic = VkPipelineDynamicStateCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                dynamic_state_count: dynamic_states.len() as u32,
                p_dynamic_states: dynamic_states.as_ptr(),
            };
            let ds = &req.depth_stencil;
            let depth_stencil = VkPipelineDepthStencilStateCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                depth_test_enable: ds.depth_test_enable,
                depth_write_enable: ds.depth_write_enable,
                depth_compare_op: ds.depth_compare_op,
                depth_bounds_test_enable: ds.depth_bounds_test_enable,
                stencil_test_enable: ds.stencil_test_enable,
                front: VkStencilOpState {
                    fail_op: ds.front[0],
                    pass_op: ds.front[1],
                    depth_fail_op: ds.front[2],
                    compare_op: ds.front[3],
                    compare_mask: ds.front[4],
                    write_mask: ds.front[5],
                    reference: ds.front[6],
                },
                back: VkStencilOpState {
                    fail_op: ds.back[0],
                    pass_op: ds.back[1],
                    depth_fail_op: ds.back[2],
                    compare_op: ds.back[3],
                    compare_mask: ds.back[4],
                    write_mask: ds.back[5],
                    reference: ds.back[6],
                },
                min_depth_bounds: ds.min_depth_bounds,
                max_depth_bounds: ds.max_depth_bounds,
            };
            let color_formats: Vec<u32> = req.color_formats.clone();
            let rendering = VkPipelineRenderingCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO,
                p_next: ptr::null(),
                view_mask: req.view_mask,
                color_attachment_count: color_formats.len() as u32,
                p_color_attachment_formats: color_formats.as_ptr(),
                depth_attachment_format: req.depth_format,
                stencil_attachment_format: req.stencil_format,
            };
            let has_depth_stencil = req.depth_format != 0
                || req.stencil_format != 0
                || req.depth_stencil != DepthStencilState::default();
            let info = VkGraphicsPipelineCreateInfo {
                s_type: VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO,
                p_next: if render_pass.is_none() {
                    &rendering as *const _ as *const c_void
                } else {
                    ptr::null()
                },
                flags: 0,
                stage_count: stages.len() as u32,
                p_stages: stages.as_ptr(),
                p_vertex_input_state: &vertex_input,
                p_input_assembly_state: &input_assembly,
                p_tessellation_state: ptr::null(),
                p_viewport_state: &viewport_state,
                p_rasterization_state: &rasterization,
                p_multisample_state: &multisample,
                p_depth_stencil_state: if has_depth_stencil {
                    &depth_stencil as *const _ as *const c_void
                } else {
                    ptr::null()
                },
                p_color_blend_state: &color_blend,
                p_dynamic_state: &dynamic,
                layout: layout.layout,
                render_pass: render_pass.map_or(ptr::null_mut(), |r| r.render_pass),
                subpass: req.subpass,
                base_pipeline_handle: ptr::null_mut(),
                base_pipeline_index: -1,
            };
            let mut pipeline: VkPipeline = ptr::null_mut();
            let r = create(
                dev.device,
                ptr::null_mut(),
                1,
                &info,
                ptr::null(),
                &mut pipeline,
            );
            if r != VK_SUCCESS {
                return Err(r);
            }
            Ok(self
                .handles
                .insert(Obj::Pipeline(PipelineObj {
                    device: req.device,
                    pipeline,
                })))
        }
    }

    fn pipeline_destroy(&mut self, pipeline: u64) -> i32 {
        match self.handles.remove(pipeline) {
            Some(Obj::Pipeline(p)) => unsafe {
                let dev = match self.device_obj(p.device) {
                    Ok(d) => d,
                    Err(e) => return e,
                };
                match self.instance_proc::<VkDestroyPipeline>("vkDestroyPipeline") {
                    Ok(destroy) => {
                        destroy(dev.device, p.pipeline, ptr::null());
                        VK_SUCCESS
                    }
                    Err(e) => e,
                }
            },
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn fence_create(&mut self, device: u64, flags: u32) -> Result<u64, i32> {
        let dev = self.device_obj(device)?;
        unsafe {
            let create: VkCreateFence = self.instance_proc("vkCreateFence")?;
            let info = VkFenceCreateInfo {
                s_type: VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
                p_next: ptr::null(),
                flags,
            };
            let mut fence: VkFence = ptr::null_mut();
            let r = create(dev.device, &info, ptr::null(), &mut fence);
            if r != VK_SUCCESS {
                return Err(r);
            }
            Ok(self.handles.insert(Obj::Fence(FenceObj { device, fence })))
        }
    }

    fn fence_destroy(&mut self, fence: u64) -> i32 {
        match self.handles.remove(fence) {
            Some(Obj::Fence(f)) => unsafe {
                let dev = match self.device_obj(f.device) {
                    Ok(d) => d,
                    Err(e) => return e,
                };
                match self.instance_proc::<VkDestroyFence>("vkDestroyFence") {
                    Ok(destroy) => {
                        destroy(dev.device, f.fence, ptr::null());
                        VK_SUCCESS
                    }
                    Err(e) => e,
                }
            },
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn fence_wait(&mut self, fence: u64, timeout: u64) -> i32 {
        let f = match self.fence_obj(fence) {
            Ok(f) => f,
            Err(e) => return e,
        };
        let dev = match self.device_obj(f.device) {
            Ok(d) => d,
            Err(e) => return e,
        };
        unsafe {
            match self.instance_proc::<VkWaitForFences>("vkWaitForFences") {
                Ok(wait) => wait(dev.device, 1, &f.fence, 1, timeout),
                Err(e) => e,
            }
        }
    }

    fn fence_reset(&mut self, fence: u64) -> i32 {
        let f = match self.fence_obj(fence) {
            Ok(f) => f,
            Err(e) => return e,
        };
        let dev = match self.device_obj(f.device) {
            Ok(d) => d,
            Err(e) => return e,
        };
        unsafe {
            match self.instance_proc::<VkResetFences>("vkResetFences") {
                Ok(reset) => reset(dev.device, 1, &f.fence),
                Err(e) => e,
            }
        }
    }

    fn descriptor_set_layout_create(
        &mut self,
        req: &DescriptorSetLayoutCreateRequest,
    ) -> Result<u64, i32> {
        let dev = self.device_obj(req.device)?;
        if req.bindings.len() > 64 {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        let mut immutable: Vec<Vec<VkSampler>> = Vec::with_capacity(req.bindings.len());
        for b in &req.bindings {
            if b.immutable_samplers.len() > b.descriptor_count as usize {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let mut samplers = Vec::with_capacity(b.immutable_samplers.len());
            for &id in &b.immutable_samplers {
                let s = self
                    .handles
                    .sampler(id)
                    .ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
                if s.device != req.device {
                    return Err(VK_ERROR_INITIALIZATION_FAILED);
                }
                samplers.push(s.sampler);
            }
            immutable.push(samplers);
        }
        let bindings: Vec<VkDescriptorSetLayoutBinding> = req
            .bindings
            .iter()
            .zip(&immutable)
            .map(|(b, samplers)| VkDescriptorSetLayoutBinding {
                binding: b.binding,
                descriptor_type: b.descriptor_type,
                descriptor_count: b.descriptor_count,
                stage_flags: b.stage_flags,
                p_immutable_samplers: if samplers.is_empty() {
                    ptr::null()
                } else {
                    samplers.as_ptr()
                },
            })
            .collect();
        unsafe {
            let create: VkCreateDescriptorSetLayout =
                self.instance_proc("vkCreateDescriptorSetLayout")?;
            let info = VkDescriptorSetLayoutCreateInfo {
                s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
                p_next: ptr::null(),
                flags: req.flags,
                binding_count: bindings.len() as u32,
                p_bindings: if bindings.is_empty() {
                    ptr::null()
                } else {
                    bindings.as_ptr()
                },
            };
            let mut layout: VkDescriptorSetLayout = ptr::null_mut();
            let r = create(dev.device, &info, ptr::null(), &mut layout);
            if r != VK_SUCCESS {
                return Err(r);
            }
            Ok(self
                .handles
                .insert(Obj::DescriptorSetLayout(DescriptorSetLayoutObj {
                    device: req.device,
                    layout,
                })))
        }
    }

    fn descriptor_set_layout_destroy(&mut self, layout: u64) -> i32 {
        match self.handles.remove(layout) {
            Some(Obj::DescriptorSetLayout(l)) => unsafe {
                let dev = match self.device_obj(l.device) {
                    Ok(d) => d,
                    Err(e) => return e,
                };
                match self
                    .instance_proc::<VkDestroyDescriptorSetLayout>("vkDestroyDescriptorSetLayout")
                {
                    Ok(destroy) => {
                        destroy(dev.device, l.layout, ptr::null());
                        VK_SUCCESS
                    }
                    Err(e) => e,
                }
            },
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn descriptor_pool_create(&mut self, req: &DescriptorPoolCreateRequest) -> Result<u64, i32> {
        let dev = self.device_obj(req.device)?;
        if req.sizes.len() > 64 {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        let sizes: Vec<VkDescriptorPoolSize> = req
            .sizes
            .iter()
            .map(|s| VkDescriptorPoolSize {
                descriptor_type: s.descriptor_type,
                descriptor_count: s.descriptor_count,
            })
            .collect();
        unsafe {
            let create: VkCreateDescriptorPool = self.instance_proc("vkCreateDescriptorPool")?;
            let info = VkDescriptorPoolCreateInfo {
                s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
                p_next: ptr::null(),
                flags: req.flags,
                max_sets: req.max_sets,
                pool_size_count: sizes.len() as u32,
                p_pool_sizes: if sizes.is_empty() {
                    ptr::null()
                } else {
                    sizes.as_ptr()
                },
            };
            let mut pool: VkDescriptorPool = ptr::null_mut();
            let r = create(dev.device, &info, ptr::null(), &mut pool);
            if r != VK_SUCCESS {
                return Err(r);
            }
            Ok(self
                .handles
                .insert(Obj::DescriptorPool(DescriptorPoolObj {
                    device: req.device,
                    pool,
                })))
        }
    }

    fn descriptor_pool_destroy(&mut self, pool: u64) -> i32 {
        match self.handles.remove(pool) {
            Some(Obj::DescriptorPool(p)) => {
                self.handles
                    .map
                    .retain(|_, obj| !matches!(obj, Obj::DescriptorSet(s) if s.pool == pool));
                unsafe {
                    let dev = match self.device_obj(p.device) {
                        Ok(d) => d,
                        Err(e) => return e,
                    };
                    match self.instance_proc::<VkDestroyDescriptorPool>("vkDestroyDescriptorPool") {
                        Ok(destroy) => {
                            destroy(dev.device, p.pool, ptr::null());
                            VK_SUCCESS
                        }
                        Err(e) => e,
                    }
                }
            }
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn descriptor_pool_reset(&mut self, pool: u64, flags: u32) -> i32 {
        let p = match self.handles.descriptor_pool(pool) {
            Some(p) => p,
            None => return VK_ERROR_INITIALIZATION_FAILED,
        };
        let dev = match self.device_obj(p.device) {
            Ok(d) => d,
            Err(e) => return e,
        };
        unsafe {
            match self.instance_proc::<VkResetDescriptorPool>("vkResetDescriptorPool") {
                Ok(reset) => {
                    let r = reset(dev.device, p.pool, flags);
                    if r == VK_SUCCESS {
                        self.handles.map.retain(|_, obj| {
                            !matches!(obj, Obj::DescriptorSet(s) if s.pool == pool)
                        });
                    }
                    r
                }
                Err(e) => e,
            }
        }
    }

    fn descriptor_set_allocate(
        &mut self,
        req: &DescriptorSetAllocateRequest,
    ) -> Result<Vec<u64>, i32> {
        let dev = self.device_obj(req.device)?;
        let pool = self
            .handles
            .descriptor_pool(req.pool)
            .ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
        if pool.device != req.device || req.layouts.is_empty() || req.layouts.len() > 64 {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        let mut layouts: Vec<VkDescriptorSetLayout> = Vec::with_capacity(req.layouts.len());
        for &id in &req.layouts {
            let l = self
                .handles
                .descriptor_set_layout(id)
                .ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
            if l.device != req.device {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            layouts.push(l.layout);
        }
        let mut sets: Vec<VkDescriptorSet> = vec![ptr::null_mut(); layouts.len()];
        unsafe {
            let allocate: VkAllocateDescriptorSets =
                self.instance_proc("vkAllocateDescriptorSets")?;
            let info = VkDescriptorSetAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
                p_next: ptr::null(),
                descriptor_pool: pool.pool,
                descriptor_set_count: layouts.len() as u32,
                p_set_layouts: layouts.as_ptr(),
            };
            let r = allocate(dev.device, &info, sets.as_mut_ptr());
            if r != VK_SUCCESS {
                return Err(r);
            }
        }
        Ok(sets
            .into_iter()
            .map(|set| {
                self.handles.insert(Obj::DescriptorSet(DescriptorSetObj {
                    device: req.device,
                    pool: req.pool,
                    set,
                }))
            })
            .collect())
    }

    fn descriptor_set_free(&mut self, device: u64, pool: u64, sets: &[u64]) -> i32 {
        let dev = match self.device_obj(device) {
            Ok(d) => d,
            Err(e) => return e,
        };
        let pool_obj = match self.handles.descriptor_pool(pool) {
            Some(p) => p,
            None => return VK_ERROR_INITIALIZATION_FAILED,
        };
        let mut handles = Vec::with_capacity(sets.len());
        for &id in sets {
            match self.handles.remove(id) {
                Some(Obj::DescriptorSet(s)) if s.pool == pool && s.device == device => {
                    handles.push(s.set)
                }
                _ => return VK_ERROR_INITIALIZATION_FAILED,
            }
        }
        unsafe {
            match self.instance_proc::<VkFreeDescriptorSets>("vkFreeDescriptorSets") {
                Ok(free) => free(
                    dev.device,
                    pool_obj.pool,
                    handles.len() as u32,
                    handles.as_ptr(),
                ),
                Err(e) => e,
            }
        }
    }

    fn descriptor_set_update(&mut self, req: &DescriptorSetUpdateRequest) -> i32 {
        let dev = match self.device_obj(req.device) {
            Ok(d) => d,
            Err(e) => return e,
        };
        let update: VkUpdateDescriptorSets =
            match unsafe { self.instance_proc("vkUpdateDescriptorSets") } {
                Ok(f) => f,
                Err(e) => return e,
            };
        // Null descriptors are legal for the guest (VK_EXT_robustness2
        // nullDescriptor is advertised and emulated) but crash the Mali
        // driver: bind small dummy resources instead.
        let needs_dummies = dev.null_emulation
            && req.writes.iter().any(|write| {
                write
                    .items
                    .iter()
                    .any(|item| descriptor_null_mask(write.descriptor_type, *item) != 0)
            });
        let dummies = if needs_dummies {
            match unsafe { self.ensure_null_descriptor_objects(req.device) } {
                Ok(d) => Some(d),
                Err(e) => return e,
            }
        } else {
            None
        };
        for write in &req.writes {
            let dst = match self.handles.descriptor_set(write.dst_set) {
                Some(s) if s.device == req.device => s.set,
                _ => return VK_ERROR_INITIALIZATION_FAILED,
            };
            let mut image_infos: Vec<VkDescriptorImageInfo> = Vec::new();
            let mut buffer_infos: Vec<VkDescriptorBufferInfo> = Vec::new();
            let mut views: Vec<VkImageView> = Vec::new();
            for item in &write.items {
                if descriptor_is_image(write.descriptor_type) {
                    let mask = descriptor_null_mask(write.descriptor_type, *item);
                    let sampler = if item[0] == 0 {
                        match dummies {
                            Some(d) if mask & 1 != 0 => d.sampler,
                            _ => ptr::null_mut(),
                        }
                    } else {
                        match self.handles.sampler(item[0]) {
                            Some(s) if s.device == req.device => s.sampler,
                            _ => return VK_ERROR_INITIALIZATION_FAILED,
                        }
                    };
                    let view = if item[1] == 0 {
                        match dummies {
                            Some(d) if mask & 2 != 0 => d.view,
                            _ => ptr::null_mut(),
                        }
                    } else {
                        match self.handles.image_view(item[1]) {
                            Some(v) if v.device == req.device => v.view,
                            _ => return VK_ERROR_INITIALIZATION_FAILED,
                        }
                    };
                    image_infos.push(VkDescriptorImageInfo {
                        sampler,
                        image_view: view,
                        image_layout: item[2] as u32,
                    });
                } else if descriptor_is_buffer(write.descriptor_type) {
                    let mask = descriptor_null_mask(write.descriptor_type, *item);
                    let (buffer, offset, range) = if item[0] == 0 && mask & 4 != 0 {
                        // A null buffer descriptor (zink writes unused
                        // bindings that way): keep the range sane for the
                        // dummy and never forward a null handle.
                        let d = match dummies {
                            Some(d) => d,
                            None => return VK_ERROR_FEATURE_NOT_PRESENT,
                        };
                        let range = if item[2] == 0 || item[2] == u64::MAX {
                            u64::MAX
                        } else {
                            item[2].min(NULL_DESCRIPTOR_BUFFER_SIZE)
                        };
                        (d.buffer, 0, range)
                    } else {
                        let buffer = match self.handles.get(item[0]) {
                            Some(Obj::Buffer(b)) if b.device == req.device => b.buffer,
                            _ => return VK_ERROR_INITIALIZATION_FAILED,
                        };
                        (buffer, item[1], item[2])
                    };
                    buffer_infos.push(VkDescriptorBufferInfo {
                        buffer,
                        offset,
                        range,
                    });
                } else if descriptor_is_texel_buffer(write.descriptor_type) {
                    let mask = descriptor_null_mask(write.descriptor_type, *item);
                    if item[0] == 0 && mask & 2 != 0 {
                        match dummies {
                            Some(d) => views.push(d.buffer_view),
                            None => return VK_ERROR_FEATURE_NOT_PRESENT,
                        }
                    } else {
                        match self.handles.image_view(item[0]) {
                            Some(v) if v.device == req.device => views.push(v.view),
                            _ => return VK_ERROR_INITIALIZATION_FAILED,
                        }
                    }
                } else {
                    // Inline uniform blocks and anything else are not forwarded.
                    return VK_ERROR_FEATURE_NOT_PRESENT;
                }
            }
            let set = VkWriteDescriptorSet {
                s_type: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                p_next: ptr::null(),
                dst_set: dst,
                dst_binding: write.dst_binding,
                dst_array_element: write.dst_array_element,
                descriptor_count: write.items.len() as u32,
                descriptor_type: write.descriptor_type,
                p_image_info: if image_infos.is_empty() {
                    ptr::null()
                } else {
                    image_infos.as_ptr()
                },
                p_buffer_info: if buffer_infos.is_empty() {
                    ptr::null()
                } else {
                    buffer_infos.as_ptr()
                },
                p_texel_buffer_view: if views.is_empty() {
                    ptr::null()
                } else {
                    views.as_ptr()
                },
            };
            unsafe { update(dev.device, 1, &set, 0, ptr::null()) };
        }
        if !req.copies.is_empty() {
            let mut copies: Vec<VkCopyDescriptorSet> = Vec::with_capacity(req.copies.len());
            for copy in &req.copies {
                let src = match self.handles.descriptor_set(copy.src_set) {
                    Some(s) if s.device == req.device => s.set,
                    _ => return VK_ERROR_INITIALIZATION_FAILED,
                };
                let dst = match self.handles.descriptor_set(copy.dst_set) {
                    Some(s) if s.device == req.device => s.set,
                    _ => return VK_ERROR_INITIALIZATION_FAILED,
                };
                copies.push(VkCopyDescriptorSet {
                    s_type: VK_STRUCTURE_TYPE_COPY_DESCRIPTOR_SET,
                    p_next: ptr::null(),
                    src_set: src,
                    src_binding: copy.src_binding,
                    src_array_element: copy.src_array_element,
                    dst_set: dst,
                    dst_binding: copy.dst_binding,
                    dst_array_element: copy.dst_array_element,
                    descriptor_count: copy.count,
                });
            }
            unsafe { update(dev.device, 0, ptr::null(), copies.len() as u32, copies.as_ptr()) };
        }
        VK_SUCCESS
    }

    fn sampler_create(&mut self, req: &SamplerCreateRequest) -> Result<u64, i32> {
        let dev = self.device_obj(req.device)?;
        unsafe {
            let create: VkCreateSampler = self.instance_proc("vkCreateSampler")?;
            let info = VkSamplerCreateInfo {
                s_type: VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
                p_next: ptr::null(),
                flags: req.flags,
                mag_filter: req.mag_filter,
                min_filter: req.min_filter,
                mipmap_mode: req.mipmap_mode,
                address_mode_u: req.address_mode_u,
                address_mode_v: req.address_mode_v,
                address_mode_w: req.address_mode_w,
                mip_lod_bias: req.mip_lod_bias,
                anisotropy_enable: req.anisotropy_enable,
                max_anisotropy: req.max_anisotropy,
                compare_enable: req.compare_enable,
                compare_op: req.compare_op,
                min_lod: req.min_lod,
                max_lod: req.max_lod,
                border_color: req.border_color,
                unnormalized_coordinates: req.unnormalized_coordinates,
            };
            let mut sampler: VkSampler = ptr::null_mut();
            let r = create(dev.device, &info, ptr::null(), &mut sampler);
            if r != VK_SUCCESS {
                return Err(r);
            }
            Ok(self
                .handles
                .insert(Obj::Sampler(SamplerObj { device: req.device, sampler })))
        }
    }

    fn sampler_destroy(&mut self, sampler: u64) -> i32 {
        match self.handles.remove(sampler) {
            Some(Obj::Sampler(s)) => unsafe {
                let dev = match self.device_obj(s.device) {
                    Ok(d) => d,
                    Err(e) => return e,
                };
                match self.instance_proc::<VkDestroySampler>("vkDestroySampler") {
                    Ok(destroy) => {
                        destroy(dev.device, s.sampler, ptr::null());
                        VK_SUCCESS
                    }
                    Err(e) => e,
                }
            },
            _ => VK_ERROR_INITIALIZATION_FAILED,
        }
    }

    fn cmd_execute(&mut self, device: u64, fence: u64, records: &[CmdRecord]) -> i32 {
        let dev = match self.device_obj(device) {
            Ok(d) => d,
            Err(e) => return e,
        };
        let fence_handle = if fence == 0 {
            ptr::null_mut()
        } else {
            match self.fence_obj(fence) {
                Ok(f) => f.fence,
                Err(e) => return e,
            }
        };
        unsafe {
            let create_pool: VkCreateCommandPool = match self.instance_proc("vkCreateCommandPool")
            {
                Ok(f) => f,
                Err(e) => return e,
            };
            let destroy_pool: VkDestroyCommandPool =
                match self.instance_proc("vkDestroyCommandPool") {
                    Ok(f) => f,
                    Err(e) => return e,
                };
            let pool_info = VkCommandPoolCreateInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                queue_family_index: dev.queue_family_index,
            };
            let mut pool: VkCommandPool = ptr::null_mut();
            let r = create_pool(dev.device, &pool_info, ptr::null(), &mut pool);
            if r != VK_SUCCESS {
                return r;
            }
            let result = (|| -> i32 {
                let allocate: VkAllocateCommandBuffers =
                    match self.instance_proc("vkAllocateCommandBuffers") {
                        Ok(f) => f,
                        Err(e) => return e,
                    };
                let alloc_info = VkCommandBufferAllocateInfo {
                    s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
                    p_next: ptr::null(),
                    command_pool: pool,
                    level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
                    command_buffer_count: 1,
                };
                let mut cmd: VkCommandBuffer = ptr::null_mut();
                let r = allocate(dev.device, &alloc_info, &mut cmd);
                if r != VK_SUCCESS {
                    return r;
                }
                let free: VkFreeCommandBuffers =
                    match self.instance_proc("vkFreeCommandBuffers") {
                        Ok(f) => f,
                        Err(e) => return e,
                    };
                let begin: VkBeginCommandBuffer =
                    match self.instance_proc("vkBeginCommandBuffer") {
                        Ok(f) => f,
                        Err(e) => return e,
                    };
                let begin_info = VkCommandBufferBeginInfo {
                    s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                    p_next: ptr::null(),
                    flags: 0,
                    p_inheritance_info: ptr::null(),
                };
                let mut result = begin(cmd, &begin_info);
                if result == VK_SUCCESS {
                    let begin_pass: VkCmdBeginRenderPass =
                        match self.instance_proc("vkCmdBeginRenderPass") {
                            Ok(f) => f,
                            Err(e) => return e,
                        };
                    let end_pass: VkCmdEndRenderPass =
                        match self.instance_proc("vkCmdEndRenderPass") {
                            Ok(f) => f,
                            Err(e) => return e,
                        };
                    let bind_pipeline: VkCmdBindPipeline =
                        match self.instance_proc("vkCmdBindPipeline") {
                            Ok(f) => f,
                            Err(e) => return e,
                        };
                    let set_viewport: VkCmdSetViewport =
                        match self.instance_proc("vkCmdSetViewport") {
                            Ok(f) => f,
                            Err(e) => return e,
                        };
                    let set_scissor: VkCmdSetScissor =
                        match self.instance_proc("vkCmdSetScissor") {
                            Ok(f) => f,
                            Err(e) => return e,
                        };
                    let draw: VkCmdDraw = match self.instance_proc("vkCmdDraw") {
                        Ok(f) => f,
                        Err(e) => return e,
                    };
                    let copy: VkCmdCopyImageToBuffer =
                        match self.instance_proc("vkCmdCopyImageToBuffer") {
                            Ok(f) => f,
                            Err(e) => return e,
                        };
                    let barrier: VkCmdPipelineBarrier =
                        match self.instance_proc("vkCmdPipelineBarrier") {
                            Ok(f) => f,
                            Err(e) => return e,
                        };
                    let mut in_rendering = false;
                    for record in records {
                        if vk_debug() {
                            eprintln!("vk-daemon: replay {record:?}");
                        }
                        match record {
                            CmdRecord::BeginRenderPass {
                                render_pass,
                                framebuffer,
                                x,
                                y,
                                width,
                                height,
                                clears,
                            } => {
                                let rp = match self.render_pass_obj(*render_pass) {
                                    Ok(r) => r,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let fb = match self.framebuffer_obj(*framebuffer) {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let clear_values: Vec<VkClearValue> = clears
                                    .iter()
                                    .map(|words| VkClearValue { words: *words })
                                    .collect();
                                let info = VkRenderPassBeginInfo {
                                    s_type: VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO,
                                    p_next: ptr::null(),
                                    render_pass: rp.render_pass,
                                    framebuffer: fb.framebuffer,
                                    render_area: VkRect2D {
                                        offset: VkOffset2D { x: *x, y: *y },
                                        extent: VkExtent2D {
                                            width: *width,
                                            height: *height,
                                        },
                                    },
                                    clear_value_count: clear_values.len() as u32,
                                    p_clear_values: clear_values.as_ptr().cast(),
                                };
                                begin_pass(cmd, &info, VK_SUBPASS_CONTENTS_INLINE);
                                in_rendering = true;
                            }
                            CmdRecord::EndRenderPass => {
                                end_pass(cmd);
                                in_rendering = false;
                            }
                            CmdRecord::BindPipeline { pipeline } => {
                                let p = match self.pipeline_obj(*pipeline) {
                                    Ok(p) => p,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                bind_pipeline(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, p.pipeline);
                            }
                            CmdRecord::SetViewport {
                                x,
                                y,
                                width,
                                height,
                                min_depth,
                                max_depth,
                            } => {
                                let viewport = VkViewport {
                                    x: *x,
                                    y: *y,
                                    width: *width,
                                    height: *height,
                                    min_depth: *min_depth,
                                    max_depth: *max_depth,
                                };
                                set_viewport(cmd, 0, 1, &viewport);
                            }
                            CmdRecord::SetScissor {
                                x,
                                y,
                                width,
                                height,
                            } => {
                                let scissor = VkRect2D {
                                    offset: VkOffset2D { x: *x, y: *y },
                                    extent: VkExtent2D {
                                        width: *width,
                                        height: *height,
                                    },
                                };
                                set_scissor(cmd, 0, 1, &scissor);
                            }
                            CmdRecord::Draw {
                                vertex_count,
                                instance_count,
                                first_vertex,
                                first_instance,
                            } => {
                                draw(
                                    cmd,
                                    *vertex_count,
                                    *instance_count,
                                    *first_vertex,
                                    *first_instance,
                                );
                            }
                            CmdRecord::BindDescriptorSets {
                                bind_point,
                                layout,
                                first_set,
                                sets,
                                dynamic_offsets,
                            } => {
                                let bind: VkCmdBindDescriptorSets = match self
                                    .instance_proc("vkCmdBindDescriptorSets")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let l = match self.pipeline_layout_obj(*layout) {
                                    Ok(l) => l,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let mut handles: Vec<VkDescriptorSet> =
                                    Vec::with_capacity(sets.len());
                                let mut ok = true;
                                for &id in sets {
                                    match self.handles.descriptor_set(id) {
                                        Some(s) => handles.push(s.set),
                                        None => {
                                            result = VK_ERROR_INITIALIZATION_FAILED;
                                            ok = false;
                                            break;
                                        }
                                    }
                                }
                                if ok {
                                    bind(
                                        cmd,
                                        *bind_point,
                                        l.layout,
                                        *first_set,
                                        handles.len() as u32,
                                        handles.as_ptr(),
                                        dynamic_offsets.len() as u32,
                                        dynamic_offsets.as_ptr(),
                                    );
                                }
                            }
                            CmdRecord::PushConstants {
                                layout,
                                stage_flags,
                                offset,
                                data,
                            } => {
                                let push: VkCmdPushConstants = match self
                                    .instance_proc("vkCmdPushConstants")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let l = match self.pipeline_layout_obj(*layout) {
                                    Ok(l) => l,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                push(
                                    cmd,
                                    l.layout,
                                    *stage_flags,
                                    *offset,
                                    data.len() as u32,
                                    data.as_ptr().cast(),
                                );
                            }
                            CmdRecord::BindVertexBuffers {
                                first_binding,
                                buffers,
                                offsets,
                            } => {
                                let bind: VkCmdBindVertexBuffers = match self
                                    .instance_proc("vkCmdBindVertexBuffers")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let mut handles: Vec<VkBuffer> =
                                    Vec::with_capacity(buffers.len());
                                let mut ok = true;
                                for &id in buffers {
                                    match self.buffer_obj(id) {
                                        Ok(b) => handles.push(b.buffer),
                                        Err(e) => {
                                            result = e;
                                            ok = false;
                                            break;
                                        }
                                    }
                                }
                                if ok {
                                    bind(
                                        cmd,
                                        *first_binding,
                                        handles.len() as u32,
                                        handles.as_ptr(),
                                        offsets.as_ptr(),
                                    );
                                }
                            }
                            CmdRecord::BindIndexBuffer {
                                buffer,
                                offset,
                                index_type,
                            } => {
                                let bind: VkCmdBindIndexBuffer = match self
                                    .instance_proc("vkCmdBindIndexBuffer")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let b = match self.buffer_obj(*buffer) {
                                    Ok(b) => b,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                bind(cmd, b.buffer, *offset, *index_type);
                            }
                            CmdRecord::DrawIndexed {
                                index_count,
                                instance_count,
                                first_index,
                                vertex_offset,
                                first_instance,
                            } => {
                                let draw_indexed: VkCmdDrawIndexed = match self
                                    .instance_proc("vkCmdDrawIndexed")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                draw_indexed(
                                    cmd,
                                    *index_count,
                                    *instance_count,
                                    *first_index,
                                    *vertex_offset,
                                    *first_instance,
                                );
                            }
                            CmdRecord::DrawIndirect {
                                buffer,
                                offset,
                                draw_count,
                                stride,
                            } => {
                                let draw_indirect: VkCmdDrawIndirect = match self
                                    .instance_proc("vkCmdDrawIndirect")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let buf = match self.buffer_obj(*buffer) {
                                    Ok(b) => b,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                draw_indirect(cmd, buf.buffer, *offset, *draw_count, *stride);
                            }
                            CmdRecord::BeginRendering {
                                x,
                                y,
                                width,
                                height,
                                color_attachments,
                                depth_attachment,
                            } => {
                                let begin_rendering: VkCmdBeginRendering = match self
                                    .device_proc(dev.device, "vkCmdBeginRendering")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let mut attachments: Vec<VkRenderingAttachmentInfo> =
                                    Vec::with_capacity(color_attachments.len());
                                let mut ok = true;
                                for att in color_attachments {
                                    match self.handles.image_view(att.view) {
                                        Some(v) => attachments.push(VkRenderingAttachmentInfo {
                                            s_type: VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
                                            p_next: ptr::null(),
                                            image_view: v.view,
                                            image_layout: att.layout,
                                            resolve_mode: 0,
                                            resolve_image_view: ptr::null_mut(),
                                            resolve_image_layout: 0,
                                            load_op: att.load_op,
                                            store_op: att.store_op,
                                            clear_value: att.clear,
                                        }),
                                        None => {
                                            result = VK_ERROR_INITIALIZATION_FAILED;
                                            ok = false;
                                            break;
                                        }
                                    }
                                }
                                let mut depth = VkRenderingAttachmentInfo {
                                    s_type: VK_STRUCTURE_TYPE_RENDERING_ATTACHMENT_INFO,
                                    p_next: ptr::null(),
                                    image_view: ptr::null_mut(),
                                    image_layout: 0,
                                    resolve_mode: 0,
                                    resolve_image_view: ptr::null_mut(),
                                    resolve_image_layout: 0,
                                    load_op: 0,
                                    store_op: 0,
                                    clear_value: [0; 4],
                                };
                                let mut has_depth = false;
                                if ok {
                                    if let Some(att) = depth_attachment {
                                        match self.handles.image_view(att.view) {
                                            Some(v) => {
                                                depth.image_view = v.view;
                                                depth.image_layout = att.layout;
                                                depth.load_op = att.load_op;
                                                depth.store_op = att.store_op;
                                                depth.clear_value = att.clear;
                                                has_depth = true;
                                            }
                                            None => {
                                                result = VK_ERROR_INITIALIZATION_FAILED;
                                                ok = false;
                                            }
                                        }
                                    }
                                }
                                if ok {
                                    if vk_debug() {
                                        for (i, att) in color_attachments.iter().enumerate() {
                                            let host = &attachments[i];
                                            eprintln!(
                                                "vk-daemon: BeginRendering {}x{}+{}+{} color[{i}] \
                                                 view={:?} image={} layout={} load={} clear={:08x?}",
                                                width,
                                                height,
                                                x,
                                                y,
                                                host.image_view,
                                                self.handles
                                                    .image_view(att.view)
                                                    .map(|v| v.image)
                                                    .unwrap_or(0),
                                                host.image_layout,
                                                host.load_op,
                                                host.clear_value
                                            );
                                        }
                                    }
                                    let info = VkRenderingInfo {
                                        s_type: VK_STRUCTURE_TYPE_RENDERING_INFO,
                                        p_next: ptr::null(),
                                        flags: 0,
                                        render_area: VkRect2D {
                                            offset: VkOffset2D { x: *x, y: *y },
                                            extent: VkExtent2D {
                                                width: *width,
                                                height: *height,
                                            },
                                        },
                                        layer_count: 1,
                                        view_mask: 0,
                                        color_attachment_count: attachments.len() as u32,
                                        p_color_attachments: attachments.as_ptr(),
                                        p_depth_attachment: if has_depth {
                                            &depth
                                        } else {
                                            ptr::null()
                                        },
                                        p_stencil_attachment: ptr::null(),
                                    };
                                    begin_rendering(cmd, &info);
                                    in_rendering = true;
                                }
                            }
                            CmdRecord::EndRendering => {
                                in_rendering = false;
                                let end_rendering: VkCmdEndRendering = match self
                                    .device_proc(dev.device, "vkCmdEndRendering")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                end_rendering(cmd);
                            }
                            CmdRecord::SetDepthTestEnable { enable } => {
                                let set: VkCmdSetDepthTestEnable = match self
                                    .instance_proc("vkCmdSetDepthTestEnable")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                set(cmd, *enable);
                            }
                            CmdRecord::SetDepthWriteEnable { enable } => {
                                let set: VkCmdSetDepthWriteEnable = match self
                                    .instance_proc("vkCmdSetDepthWriteEnable")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                set(cmd, *enable);
                            }
                            CmdRecord::SetCullMode { cull_mode } => {
                                let set: VkCmdSetCullMode =
                                    match self.instance_proc("vkCmdSetCullMode") {
                                        Ok(f) => f,
                                        Err(e) => {
                                            result = e;
                                            break;
                                        }
                                    };
                                set(cmd, *cull_mode);
                            }
                            CmdRecord::SetFrontFace { front_face } => {
                                let set: VkCmdSetFrontFace =
                                    match self.instance_proc("vkCmdSetFrontFace") {
                                        Ok(f) => f,
                                        Err(e) => {
                                            result = e;
                                            break;
                                        }
                                    };
                                set(cmd, *front_face);
                            }
                            CmdRecord::SetPrimitiveTopology { topology } => {
                                let set: VkCmdSetPrimitiveTopology = match self
                                    .instance_proc("vkCmdSetPrimitiveTopology")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                set(cmd, *topology);
                            }
                            CmdRecord::SetDepthBounds { min, max } => {
                                let set: VkCmdSetDepthBounds =
                                    match self.instance_proc("vkCmdSetDepthBounds") {
                                        Ok(f) => f,
                                        Err(e) => {
                                            result = e;
                                            break;
                                        }
                                    };
                                set(cmd, *min, *max);
                            }
                            CmdRecord::SetStencilOp {
                                face_mask,
                                fail_op,
                                pass_op,
                                depth_fail_op,
                                compare_op,
                            } => {
                                let set: VkCmdSetStencilOp =
                                    match self.instance_proc("vkCmdSetStencilOp") {
                                        Ok(f) => f,
                                        Err(e) => {
                                            result = e;
                                            break;
                                        }
                                    };
                                set(cmd, *face_mask, *fail_op, *pass_op, *depth_fail_op,
                                    *compare_op);
                            }
                            CmdRecord::SetBlendConstants { constants } => {
                                let set: VkCmdSetBlendConstants = match self
                                    .instance_proc("vkCmdSetBlendConstants")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                set(cmd, constants.as_ptr());
                            }
                            CmdRecord::SetLineWidth { line_width } => {
                                let set: VkCmdSetLineWidth =
                                    match self.instance_proc("vkCmdSetLineWidth") {
                                        Ok(f) => f,
                                        Err(e) => {
                                            result = e;
                                            break;
                                        }
                                    };
                                set(cmd, *line_width);
                            }
                            CmdRecord::SetDepthBias {
                                constant_factor,
                                clamp,
                                slope_factor,
                            } => {
                                let set: VkCmdSetDepthBias =
                                    match self.instance_proc("vkCmdSetDepthBias") {
                                        Ok(f) => f,
                                        Err(e) => {
                                            result = e;
                                            break;
                                        }
                                    };
                                set(cmd, *constant_factor, *clamp, *slope_factor);
                            }
                            CmdRecord::SetStencilCompareMask {
                                face_mask,
                                compare_mask,
                            } => {
                                let set: VkCmdSetStencilCompareMask = match self
                                    .instance_proc("vkCmdSetStencilCompareMask")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                set(cmd, *face_mask, *compare_mask);
                            }
                            CmdRecord::SetStencilWriteMask {
                                face_mask,
                                write_mask,
                            } => {
                                let set: VkCmdSetStencilWriteMask = match self
                                    .instance_proc("vkCmdSetStencilWriteMask")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                set(cmd, *face_mask, *write_mask);
                            }
                            CmdRecord::SetStencilReference {
                                face_mask,
                                reference,
                            } => {
                                let set: VkCmdSetStencilReference = match self
                                    .instance_proc("vkCmdSetStencilReference")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                set(cmd, *face_mask, *reference);
                            }
                            CmdRecord::SetDepthCompareOp { compare_op } => {
                                let set: VkCmdSetDepthCompareOp = match self
                                    .instance_proc("vkCmdSetDepthCompareOp")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                set(cmd, *compare_op);
                            }
                            CmdRecord::SetDepthBoundsTestEnable { enable } => {
                                let set: VkCmdSetDepthBoundsTestEnable = match self
                                    .instance_proc("vkCmdSetDepthBoundsTestEnable")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                set(cmd, *enable);
                            }
                            CmdRecord::SetDepthBiasEnable { enable } => {
                                let set: VkCmdSetDepthBiasEnable = match self
                                    .instance_proc("vkCmdSetDepthBiasEnable")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                set(cmd, *enable);
                            }
                            CmdRecord::SetStencilTestEnable { enable } => {
                                let set: VkCmdSetStencilTestEnable = match self
                                    .instance_proc("vkCmdSetStencilTestEnable")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                set(cmd, *enable);
                            }
                            CmdRecord::BindVertexBuffers2 {
                                first_binding,
                                buffers,
                                offsets,
                                sizes,
                                strides,
                            } => {
                                let bind: VkCmdBindVertexBuffers2 = match self
                                    .instance_proc("vkCmdBindVertexBuffers2")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let mut handles: Vec<VkBuffer> =
                                    Vec::with_capacity(buffers.len());
                                let mut ok = true;
                                for &id in buffers {
                                    match self.buffer_obj(id) {
                                        Ok(b) => handles.push(b.buffer),
                                        Err(e) => {
                                            result = e;
                                            ok = false;
                                            break;
                                        }
                                    }
                                }
                                if ok {
                                    bind(
                                        cmd,
                                        *first_binding,
                                        handles.len() as u32,
                                        handles.as_ptr(),
                                        offsets.as_ptr(),
                                        sizes.as_ptr(),
                                        strides.as_ptr(),
                                    );
                                }
                            }
                            CmdRecord::ClearAttachments {
                                attachments,
                                rects,
                            } => {
                                let clear: VkCmdClearAttachments = match self
                                    .instance_proc("vkCmdClearAttachments")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let clear_attachments: Vec<VkClearAttachment> = attachments
                                    .iter()
                                    .map(|a| VkClearAttachment {
                                        aspect_mask: a.aspect_mask,
                                        color_attachment: a.color_attachment,
                                        clear_value: a.clear,
                                    })
                                    .collect();
                                let clear_rects: Vec<VkClearRect> = rects
                                    .iter()
                                    .map(|r| VkClearRect {
                                        rect: VkRect2D {
                                            offset: VkOffset2D { x: r.x, y: r.y },
                                            extent: VkExtent2D {
                                                width: r.width,
                                                height: r.height,
                                            },
                                        },
                                        base_array_layer: r.base_array_layer,
                                        layer_count: r.layer_count,
                                    })
                                    .collect();
                                clear(
                                    cmd,
                                    clear_attachments.len() as u32,
                                    clear_attachments.as_ptr(),
                                    clear_rects.len() as u32,
                                    clear_rects.as_ptr(),
                                );
                            }
                            CmdRecord::ClearColorImage {
                                image,
                                layout,
                                clear,
                                ranges,
                            } => {
                                let clear_image: VkCmdClearColorImage = match self
                                    .instance_proc("vkCmdClearColorImage")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let img = match self.image_obj(*image) {
                                    Ok(i) => i,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let value = VkClearValue { words: *clear };
                                let ranges: Vec<VkImageSubresourceRange> = ranges
                                    .iter()
                                    .map(|r| VkImageSubresourceRange {
                                        aspect_mask: r.aspect_mask,
                                        base_mip_level: r.base_mip,
                                        level_count: r.level_count,
                                        base_array_layer: r.base_layer,
                                        layer_count: r.layer_count,
                                    })
                                    .collect();
                                clear_image(
                                    cmd,
                                    img.image,
                                    *layout,
                                    &value,
                                    ranges.len() as u32,
                                    ranges.as_ptr(),
                                );
                            }
                            CmdRecord::ClearDepthStencilImage {
                                image,
                                layout,
                                depth,
                                stencil,
                                ranges,
                            } => {
                                let clear_image: VkCmdClearDepthStencilImage = match self
                                    .instance_proc("vkCmdClearDepthStencilImage")
                                {
                                    Ok(f) => f,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let img = match self.image_obj(*image) {
                                    Ok(i) => i,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let value = VkClearDepthStencilValue {
                                    depth: *depth,
                                    stencil: *stencil,
                                };
                                let ranges: Vec<VkImageSubresourceRange> = ranges
                                    .iter()
                                    .map(|r| VkImageSubresourceRange {
                                        aspect_mask: r.aspect_mask,
                                        base_mip_level: r.base_mip,
                                        level_count: r.level_count,
                                        base_array_layer: r.base_layer,
                                        layer_count: r.layer_count,
                                    })
                                    .collect();
                                clear_image(
                                    cmd,
                                    img.image,
                                    *layout,
                                    &value,
                                    ranges.len() as u32,
                                    ranges.as_ptr(),
                                );
                            }
                            CmdRecord::CopyImageToBuffer {
                                image,
                                buffer,
                                buffer_offset,
                                image_x,
                                image_y,
                                width,
                                height,
                                mip,
                                layer,
                                layout,
                            } => {
                                let img = match self.image_obj(*image) {
                                    Ok(i) => i,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let buf = match self.buffer_obj(*buffer) {
                                    Ok(b) => b,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let memory_barrier = VkMemoryBarrier {
                                    s_type: 46, // VK_STRUCTURE_TYPE_MEMORY_BARRIER
                                    p_next: ptr::null(),
                                    src_access_mask: VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT
                                        | VK_ACCESS_TRANSFER_WRITE_BIT,
                                    dst_access_mask: VK_ACCESS_TRANSFER_READ_BIT
                                        | VK_ACCESS_HOST_READ_BIT,
                                };
                                barrier(
                                    cmd,
                                    VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT
                                        | VK_PIPELINE_STAGE_TRANSFER_BIT,
                                    VK_PIPELINE_STAGE_TRANSFER_BIT
                                        | VK_PIPELINE_STAGE_HOST_BIT,
                                    0,
                                    1,
                                    &memory_barrier,
                                    0,
                                    ptr::null(),
                                    0,
                                    ptr::null(),
                                );
                                if vk_debug() {
                                    eprintln!(
                                        "vk-daemon: CopyImageToBuffer image={image} buffer={buffer}                                          offset={buffer_offset} {width}x{height} at {image_x},{image_y}                                          mip={mip} layer={layer} layout={layout}"
                                    );
                                }
                                let region = VkBufferImageCopy {
                                    buffer_offset: *buffer_offset,
                                    buffer_row_length: 0,
                                    buffer_image_height: 0,
                                    image_subresource: VkImageSubresourceLayers {
                                        aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                                        mip_level: *mip,
                                        base_array_layer: *layer,
                                        layer_count: 1,
                                    },
                                    image_offset: VkOffset3D {
                                        x: *image_x,
                                        y: *image_y,
                                        z: 0,
                                    },
                                    image_extent: VkExtent3D {
                                        width: *width,
                                        height: *height,
                                        depth: 1,
                                    },
                                };
                                copy(cmd, img.image, *layout, buf.buffer, 1, &region);
                            }
                            CmdRecord::UpdateBuffer {
                                buffer,
                                offset,
                                data,
                            } => {
                                let update: VkCmdUpdateBuffer =
                                    match self.instance_proc("vkCmdUpdateBuffer") {
                                        Ok(f) => f,
                                        Err(e) => {
                                            result = e;
                                            break;
                                        }
                                    };
                                let buf = match self.buffer_obj(*buffer) {
                                    Ok(b) => b,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                if *offset > buf.size
                                    || data.len() as u64 > buf.size - *offset
                                {
                                    result = VK_ERROR_INITIALIZATION_FAILED;
                                    break;
                                }
                                update(
                                    cmd,
                                    buf.buffer,
                                    *offset,
                                    data.len() as u64,
                                    data.as_ptr().cast(),
                                );
                            }
                            CmdRecord::CopyBuffer { src, dst, regions } => {
                                let copy_buffer: VkCmdCopyBuffer =
                                    match self.instance_proc("vkCmdCopyBuffer") {
                                        Ok(f) => f,
                                        Err(e) => {
                                            result = e;
                                            break;
                                        }
                                    };
                                let src = match self.buffer_obj(*src) {
                                    Ok(b) => b,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let dst = match self.buffer_obj(*dst) {
                                    Ok(b) => b,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let mut ok = true;
                                for region in regions {
                                    if region.src_offset > src.size
                                        || region.size > src.size - region.src_offset
                                        || region.dst_offset > dst.size
                                        || region.size > dst.size - region.dst_offset
                                    {
                                        ok = false;
                                        break;
                                    }
                                }
                                if !ok {
                                    result = VK_ERROR_INITIALIZATION_FAILED;
                                    break;
                                }
                                let regions: Vec<VkBufferCopy> = regions
                                    .iter()
                                    .map(|region| VkBufferCopy {
                                        src_offset: region.src_offset,
                                        dst_offset: region.dst_offset,
                                        size: region.size,
                                    })
                                    .collect();
                                copy_buffer(
                                    cmd,
                                    src.buffer,
                                    dst.buffer,
                                    regions.len() as u32,
                                    regions.as_ptr(),
                                );
                            }
                            CmdRecord::CopyBufferToImage {
                                buffer,
                                image,
                                layout,
                                regions,
                            } => {
                                let copy: VkCmdCopyBufferToImage =
                                    match self.instance_proc("vkCmdCopyBufferToImage") {
                                        Ok(f) => f,
                                        Err(e) => {
                                            result = e;
                                            break;
                                        }
                                    };
                                let buf = match self.buffer_obj(*buffer) {
                                    Ok(b) => b,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let img = match self.image_obj(*image) {
                                    Ok(i) => i,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let mut ok = true;
                                for region in regions {
                                    if region.buffer_offset > buf.size
                                        || region.x < 0
                                        || region.y < 0
                                        || region.width == 0
                                        || region.height == 0
                                        || region.x as u64 + region.width as u64
                                            > img.width as u64
                                        || region.y as u64 + region.height as u64
                                            > img.height as u64
                                    {
                                        ok = false;
                                        break;
                                    }
                                }
                                if !ok {
                                    result = VK_ERROR_INITIALIZATION_FAILED;
                                    break;
                                }
                                let regions: Vec<VkBufferImageCopy> = regions
                                    .iter()
                                    .map(|region| VkBufferImageCopy {
                                        buffer_offset: region.buffer_offset,
                                        buffer_row_length: region.buffer_row_length,
                                        buffer_image_height: region.buffer_image_height,
                                        image_subresource: VkImageSubresourceLayers {
                                            aspect_mask: region.aspect,
                                            mip_level: region.mip,
                                            base_array_layer: region.base_layer,
                                            layer_count: region.layer_count,
                                        },
                                        image_offset: VkOffset3D {
                                            x: region.x,
                                            y: region.y,
                                            z: region.z,
                                        },
                                        image_extent: VkExtent3D {
                                            width: region.width,
                                            height: region.height,
                                            depth: region.depth,
                                        },
                                    })
                                    .collect();
                                copy(
                                    cmd,
                                    buf.buffer,
                                    img.image,
                                    *layout,
                                    regions.len() as u32,
                                    regions.as_ptr(),
                                );
                            }
                            CmdRecord::CopyImage {
                                src,
                                dst,
                                src_layout,
                                dst_layout,
                                regions,
                            } => {
                                let copy_image: VkCmdCopyImage =
                                    match self.instance_proc("vkCmdCopyImage") {
                                        Ok(f) => f,
                                        Err(e) => {
                                            result = e;
                                            break;
                                        }
                                    };
                                let src = match self.image_obj(*src) {
                                    Ok(i) => i,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let dst = match self.image_obj(*dst) {
                                    Ok(i) => i,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let mut ok = true;
                                for region in regions {
                                    if region.width == 0
                                        || region.height == 0
                                        || region.src_x < 0
                                        || region.src_y < 0
                                        || region.dst_x < 0
                                        || region.dst_y < 0
                                        || region.src_x as u64 + region.width as u64
                                            > src.width as u64
                                        || region.src_y as u64 + region.height as u64
                                            > src.height as u64
                                        || region.dst_x as u64 + region.width as u64
                                            > dst.width as u64
                                        || region.dst_y as u64 + region.height as u64
                                            > dst.height as u64
                                    {
                                        ok = false;
                                        break;
                                    }
                                }
                                if !ok {
                                    result = VK_ERROR_INITIALIZATION_FAILED;
                                    break;
                                }
                                let regions: Vec<VkImageCopy> = regions
                                    .iter()
                                    .map(|region| VkImageCopy {
                                        src_subresource: VkImageSubresourceLayers {
                                            aspect_mask: region.src_aspect,
                                            mip_level: region.src_mip,
                                            base_array_layer: region.src_layer,
                                            layer_count: 1,
                                        },
                                        src_offset: VkOffset3D {
                                            x: region.src_x,
                                            y: region.src_y,
                                            z: region.src_z,
                                        },
                                        dst_subresource: VkImageSubresourceLayers {
                                            aspect_mask: region.dst_aspect,
                                            mip_level: region.dst_mip,
                                            base_array_layer: region.dst_layer,
                                            layer_count: 1,
                                        },
                                        dst_offset: VkOffset3D {
                                            x: region.dst_x,
                                            y: region.dst_y,
                                            z: region.dst_z,
                                        },
                                        extent: VkExtent3D {
                                            width: region.width,
                                            height: region.height,
                                            depth: region.depth,
                                        },
                                    })
                                    .collect();
                                copy_image(
                                    cmd,
                                    src.image,
                                    *src_layout,
                                    dst.image,
                                    *dst_layout,
                                    regions.len() as u32,
                                    regions.as_ptr(),
                                );
                            }
                            CmdRecord::BlitImage {
                                src,
                                dst,
                                src_layout,
                                dst_layout,
                                filter,
                                regions,
                            } => {
                                let blit: VkCmdBlitImage =
                                    match self.instance_proc("vkCmdBlitImage") {
                                        Ok(f) => f,
                                        Err(e) => {
                                            result = e;
                                            break;
                                        }
                                    };
                                let src = match self.image_obj(*src) {
                                    Ok(i) => i,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let dst = match self.image_obj(*dst) {
                                    Ok(i) => i,
                                    Err(e) => {
                                        result = e;
                                        break;
                                    }
                                };
                                let mut ok = true;
                                for region in regions {
                                    if region.src_x0 < 0
                                        || region.src_y0 < 0
                                        || region.src_x1 < 0
                                        || region.src_y1 < 0
                                        || region.dst_x0 < 0
                                        || region.dst_y0 < 0
                                        || region.dst_x1 < 0
                                        || region.dst_y1 < 0
                                        || region.src_x1 as u64 > src.width as u64
                                        || region.src_y1 as u64 > src.height as u64
                                        || region.dst_x1 as u64 > dst.width as u64
                                        || region.dst_y1 as u64 > dst.height as u64
                                    {
                                        ok = false;
                                        break;
                                    }
                                }
                                if !ok {
                                    result = VK_ERROR_INITIALIZATION_FAILED;
                                    break;
                                }
                                let regions: Vec<VkImageBlit> = regions
                                    .iter()
                                    .map(|region| VkImageBlit {
                                        src_subresource: VkImageSubresourceLayers {
                                            aspect_mask: region.src_aspect,
                                            mip_level: region.src_mip,
                                            base_array_layer: region.src_layer,
                                            layer_count: 1,
                                        },
                                        src_offsets: [
                                            VkOffset3D {
                                                x: region.src_x0,
                                                y: region.src_y0,
                                                z: region.src_z0,
                                            },
                                            VkOffset3D {
                                                x: region.src_x1,
                                                y: region.src_y1,
                                                z: region.src_z1,
                                            },
                                        ],
                                        dst_subresource: VkImageSubresourceLayers {
                                            aspect_mask: region.dst_aspect,
                                            mip_level: region.dst_mip,
                                            base_array_layer: region.dst_layer,
                                            layer_count: 1,
                                        },
                                        dst_offsets: [
                                            VkOffset3D {
                                                x: region.dst_x0,
                                                y: region.dst_y0,
                                                z: region.dst_z0,
                                            },
                                            VkOffset3D {
                                                x: region.dst_x1,
                                                y: region.dst_y1,
                                                z: region.dst_z1,
                                            },
                                        ],
                                    })
                                    .collect();
                                blit(
                                    cmd,
                                    src.image,
                                    *src_layout,
                                    dst.image,
                                    *dst_layout,
                                    regions.len() as u32,
                                    regions.as_ptr(),
                                    *filter,
                                );
                            }
                            CmdRecord::PipelineBarrier {
                                src_stage,
                                dst_stage,
                                flags,
                                memory,
                                images,
                            } => {
                                let mut host_images = Vec::with_capacity(images.len());
                                for image in images {
                                    let img = match self.image_obj(image.image) {
                                        Ok(i) => i,
                                        Err(e) => {
                                            result = e;
                                            break;
                                        }
                                    };
                                    host_images.push(VkImageMemoryBarrier {
                                        s_type: 72, // VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER
                                        p_next: ptr::null(),
                                        src_access_mask: image.src_access,
                                        dst_access_mask: image.dst_access,
                                        old_layout: image.old_layout,
                                        new_layout: image.new_layout,
                                        // One queue family end to end: an
                                        // ownership transfer would deadlock.
                                        src_queue_family_index: VK_QUEUE_FAMILY_IGNORED,
                                        dst_queue_family_index: VK_QUEUE_FAMILY_IGNORED,
                                        image: img.image,
                                        subresource_range: VkImageSubresourceRange {
                                            aspect_mask: image.aspect,
                                            base_mip_level: image.base_mip,
                                            level_count: image.level_count,
                                            base_array_layer: image.base_layer,
                                            layer_count: image.layer_count,
                                        },
                                    });
                                }
                                if result != VK_SUCCESS {
                                    break;
                                }
                                let host_memory: Vec<VkMemoryBarrier> = memory
                                    .iter()
                                    .map(|m| VkMemoryBarrier {
                                        s_type: 46, // VK_STRUCTURE_TYPE_MEMORY_BARRIER
                                        p_next: ptr::null(),
                                        src_access_mask: m.src_access,
                                        dst_access_mask: m.dst_access,
                                    })
                                    .collect();
                                // Layout transitions of active attachments
                                // are illegal inside a render pass (and can
                                // deadlock the host driver); only the memory
                                // barrier is replayed there.
                                let image_count = if in_rendering {
                                    0
                                } else {
                                    host_images.len() as u32
                                };
                                // Stage and access masks are 64-bit in
                                // VkDependencyInfo; the host replay uses the
                                // 1.0 barrier with the low 32 bits (the
                                // synchronous shim only needs the layouts).
                                barrier(
                                    cmd,
                                    *src_stage as u32,
                                    *dst_stage as u32,
                                    *flags,
                                    host_memory.len() as u32,
                                    host_memory.as_ptr(),
                                    0,
                                    ptr::null(),
                                    image_count,
                                    host_images.as_ptr().cast(),
                                );
                            }
                        }
                    }
                }
                let end: VkEndCommandBuffer = match self.instance_proc("vkEndCommandBuffer") {
                    Ok(f) => f,
                    Err(e) => return e,
                };
                if result == VK_SUCCESS {
                    result = end(cmd);
                }
                if result == VK_SUCCESS {
                    let submit: VkQueueSubmit = match self.instance_proc("vkQueueSubmit") {
                        Ok(f) => f,
                        Err(e) => return e,
                    };
                    let submit_info = VkSubmitInfo {
                        s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                        p_next: ptr::null(),
                        wait_semaphore_count: 0,
                        p_wait_semaphores: ptr::null(),
                        p_wait_dst_stage_mask: ptr::null(),
                        command_buffer_count: 1,
                        p_command_buffers: &cmd,
                        signal_semaphore_count: 0,
                        p_signal_semaphores: ptr::null(),
                    };
                    result = submit(dev.queue, 1, &submit_info, fence_handle);
                }
                if result == VK_SUCCESS {
                    if fence_handle.is_null() {
                        let wait: VkQueueWaitIdle =
                            match self.instance_proc("vkQueueWaitIdle") {
                                Ok(f) => f,
                                Err(e) => return e,
                            };
                        result = wait(dev.queue);
                    } else {
                        let wait: VkWaitForFences =
                            match self.instance_proc("vkWaitForFences") {
                                Ok(f) => f,
                                Err(e) => return e,
                            };
                        result = wait(dev.device, 1, &fence_handle, 1, u64::MAX);
                    }
                }
                free(dev.device, pool, 1, &cmd);
                result
            })();
            destroy_pool(dev.device, pool, ptr::null());
            result
        }
    }
}

// ---------------------------------------------------------------------------
// request dispatch
// ---------------------------------------------------------------------------

struct Session {
    id: u64,
    authed: bool,
}

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_session_id() -> u64 {
    SESSION_COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn parse_instance_create(payload: &[u8]) -> Option<InstanceCreateRequest> {
    let mut r = Reader::new(payload);
    let api_version = r.u32()?;
    let app_version = r.u32()?;
    let engine_version = r.u32()?;
    let app_name = r.string()?;
    let engine_name = r.string()?;
    let ext_count = r.u32()? as usize;
    let mut extensions = Vec::with_capacity(ext_count.min(r.remaining() / 4));
    for _ in 0..ext_count {
        extensions.push(r.string()?);
    }
    Some(InstanceCreateRequest {
        api_version,
        app_version,
        engine_version,
        app_name,
        engine_name,
        extensions,
    })
}

fn parse_device_create(payload: &[u8]) -> Option<DeviceCreateRequest> {
    let mut r = Reader::new(payload);
    let pd = r.u64()?;
    let queue_count = r.u32()? as usize;
    if queue_count == 0 || queue_count > MAX_QUEUE_CREATE_INFOS {
        return None;
    }
    let mut queues = Vec::with_capacity(queue_count);
    for _ in 0..queue_count {
        let family_index = r.u32()?;
        let count = r.u32()?;
        if count > MAX_QUEUES_PER_CREATE_INFO {
            return None;
        }
        let mut priorities = Vec::with_capacity(count as usize);
        for _ in 0..count {
            priorities.push(r.u32()?);
        }
        queues.push(QueueCreateInfo {
            family_index,
            queue_count: count,
            priorities,
        });
    }
    let api_version = r.u32()?;
    let ext_count = r.u32()? as usize;
    if ext_count > MAX_EXTENSIONS {
        return None;
    }
    let mut extensions = Vec::with_capacity(ext_count);
    for _ in 0..ext_count {
        extensions.push(r.string()?);
    }
    let features = r.chain()?;
    Some(DeviceCreateRequest {
        pd,
        queues,
        api_version,
        extensions,
        features,
    })
}

/// `queueCount` of one `VkQueueFamilyProperties` record, or None when the
/// family index is out of range.
fn queue_family_max_queues(families: &[u8], family: u32) -> Option<u32> {
    let offset = family as usize * QUEUE_FAMILY_PROPERTIES_SIZE;
    let record = families.get(offset..offset + QUEUE_FAMILY_PROPERTIES_SIZE)?;
    Some(u32::from_le_bytes(record[4..8].try_into().ok()?))
}

/// Validate the queue array against the host's queue families: an unknown
/// family is an error, and each count is clamped to [1, family queueCount].
/// Priorities are clamped to the Vulkan-valid [0, 1] range.
fn normalize_queue_infos(
    families: &[u8],
    requested: &[QueueCreateInfo],
) -> Result<Vec<QueueCreateInfo>, i32> {
    if requested.is_empty() || requested.len() > MAX_QUEUE_CREATE_INFOS {
        return Err(VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut out = Vec::with_capacity(requested.len());
    for info in requested {
        let max = queue_family_max_queues(families, info.family_index)
            .ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
        if max == 0 {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        let count = info.queue_count.max(1).min(max);
        let mut priorities = Vec::with_capacity(count as usize);
        for i in 0..count as usize {
            let p = f32::from_bits(info.priorities.get(i).copied().unwrap_or(1.0f32.to_bits()));
            let p = if p.is_nan() { 1.0 } else { p.clamp(0.0, 1.0) };
            priorities.push(p.to_bits());
        }
        out.push(QueueCreateInfo {
            family_index: info.family_index,
            queue_count: count,
            priorities,
        });
    }
    Ok(out)
}

fn parse_cmd_records(r: &mut Reader) -> Option<Vec<CmdRecord>> {
    let count = r.u32()? as usize;
    let mut records = Vec::with_capacity(count.min(r.remaining() / 4));
    for _ in 0..count {
        let record = match r.u32()? {
            REC_BEGIN_RENDER_PASS => {
                let render_pass = r.u64()?;
                let framebuffer = r.u64()?;
                let x = r.u32()? as i32;
                let y = r.u32()? as i32;
                let width = r.u32()?;
                let height = r.u32()?;
                let clear_count = r.u32()? as usize;
                if clear_count > MAX_CLEAR_VALUES {
                    return None;
                }
                let mut clears = Vec::with_capacity(clear_count);
                for _ in 0..clear_count {
                    clears.push([r.u32()?, r.u32()?, r.u32()?, r.u32()?]);
                }
                CmdRecord::BeginRenderPass {
                    render_pass,
                    framebuffer,
                    x,
                    y,
                    width,
                    height,
                    clears,
                }
            }
            REC_END_RENDER_PASS => CmdRecord::EndRenderPass,
            REC_BIND_PIPELINE => CmdRecord::BindPipeline {
                pipeline: r.u64()?,
            },
            REC_SET_VIEWPORT => CmdRecord::SetViewport {
                x: f32::from_bits(r.u32()?),
                y: f32::from_bits(r.u32()?),
                width: f32::from_bits(r.u32()?),
                height: f32::from_bits(r.u32()?),
                min_depth: f32::from_bits(r.u32()?),
                max_depth: f32::from_bits(r.u32()?),
            },
            REC_SET_SCISSOR => CmdRecord::SetScissor {
                x: r.u32()? as i32,
                y: r.u32()? as i32,
                width: r.u32()?,
                height: r.u32()?,
            },
            REC_DRAW => CmdRecord::Draw {
                vertex_count: r.u32()?,
                instance_count: r.u32()?,
                first_vertex: r.u32()?,
                first_instance: r.u32()?,
            },
            REC_COPY_IMAGE_TO_BUFFER => CmdRecord::CopyImageToBuffer {
                image: r.u64()?,
                buffer: r.u64()?,
                buffer_offset: r.u64()?,
                image_x: r.u32()? as i32,
                image_y: r.u32()? as i32,
                width: r.u32()?,
                height: r.u32()?,
                mip: r.u32()?,
                layer: r.u32()?,
                layout: r.u32()?,
            },
            REC_BIND_DESCRIPTOR_SETS => {
                let bind_point = r.u32()?;
                let layout = r.u64()?;
                let first_set = r.u32()?;
                let set_count = r.u32()? as usize;
                if set_count > 32 {
                    return None;
                }
                let mut sets = Vec::with_capacity(set_count);
                for _ in 0..set_count {
                    sets.push(r.u64()?);
                }
                let dynamic_count = r.u32()? as usize;
                if dynamic_count > 32 {
                    return None;
                }
                let mut dynamic_offsets = Vec::with_capacity(dynamic_count);
                for _ in 0..dynamic_count {
                    dynamic_offsets.push(r.u32()?);
                }
                CmdRecord::BindDescriptorSets {
                    bind_point,
                    layout,
                    first_set,
                    sets,
                    dynamic_offsets,
                }
            }
            REC_PUSH_CONSTANTS => {
                let layout = r.u64()?;
                let stage_flags = r.u32()?;
                let offset = r.u32()?;
                let size = r.u32()? as usize;
                if size > 256 {
                    return None;
                }
                CmdRecord::PushConstants {
                    layout,
                    stage_flags,
                    offset,
                    data: r.bytes(size)?.to_vec(),
                }
            }
            REC_BIND_VERTEX_BUFFERS => {
                let first_binding = r.u32()?;
                let count = r.u32()? as usize;
                if count > 32 {
                    return None;
                }
                let mut buffers = Vec::with_capacity(count);
                let mut offsets = Vec::with_capacity(count);
                for _ in 0..count {
                    buffers.push(r.u64()?);
                    offsets.push(r.u64()?);
                }
                CmdRecord::BindVertexBuffers {
                    first_binding,
                    buffers,
                    offsets,
                }
            }
            REC_BIND_INDEX_BUFFER => CmdRecord::BindIndexBuffer {
                buffer: r.u64()?,
                offset: r.u64()?,
                index_type: r.u32()?,
            },
            REC_DRAW_INDEXED => CmdRecord::DrawIndexed {
                index_count: r.u32()?,
                instance_count: r.u32()?,
                first_index: r.u32()?,
                vertex_offset: r.u32()? as i32,
                first_instance: r.u32()?,
            },
            REC_DRAW_INDIRECT => CmdRecord::DrawIndirect {
                buffer: r.u64()?,
                offset: r.u64()?,
                draw_count: r.u32()?,
                stride: r.u32()?,
            },
            REC_BEGIN_RENDERING => {
                let x = r.u32()? as i32;
                let y = r.u32()? as i32;
                let width = r.u32()?;
                let height = r.u32()?;
                let color_count = r.u32()? as usize;
                if color_count > MAX_RENDER_ATTACHMENTS {
                    return None;
                }
                let mut color_attachments = Vec::with_capacity(color_count);
                for _ in 0..color_count {
                    let view = r.u64()?;
                    let layout = r.u32()?;
                    let load_op = r.u32()?;
                    let store_op = r.u32()?;
                    let mut clear = [0u32; 4];
                    for word in &mut clear {
                        *word = r.u32()?;
                    }
                    color_attachments.push(RenderingAttachment {
                        view,
                        layout,
                        load_op,
                        store_op,
                        clear,
                    });
                }
                let depth_view = r.u64()?;
                let depth_layout = r.u32()?;
                let depth_load_op = r.u32()?;
                let depth_store_op = r.u32()?;
                let depth_clear = r.u32()?;
                let depth_attachment = if depth_view != 0 {
                    Some(RenderingAttachment {
                        view: depth_view,
                        layout: depth_layout,
                        load_op: depth_load_op,
                        store_op: depth_store_op,
                        clear: [depth_clear, 0, 0, 0],
                    })
                } else {
                    None
                };
                CmdRecord::BeginRendering {
                    x,
                    y,
                    width,
                    height,
                    color_attachments,
                    depth_attachment,
                }
            }
            REC_END_RENDERING => CmdRecord::EndRendering,
            REC_SET_DEPTH_TEST_ENABLE => CmdRecord::SetDepthTestEnable { enable: r.u32()? },
            REC_SET_DEPTH_WRITE_ENABLE => CmdRecord::SetDepthWriteEnable { enable: r.u32()? },
            REC_SET_CULL_MODE => CmdRecord::SetCullMode {
                cull_mode: r.u32()?,
            },
            REC_SET_FRONT_FACE => CmdRecord::SetFrontFace {
                front_face: r.u32()?,
            },
            REC_SET_PRIMITIVE_TOPOLOGY => CmdRecord::SetPrimitiveTopology {
                topology: r.u32()?,
            },
            REC_SET_DEPTH_BOUNDS => CmdRecord::SetDepthBounds {
                min: f32::from_bits(r.u32()?),
                max: f32::from_bits(r.u32()?),
            },
            REC_SET_STENCIL_OP => CmdRecord::SetStencilOp {
                face_mask: r.u32()?,
                fail_op: r.u32()?,
                pass_op: r.u32()?,
                depth_fail_op: r.u32()?,
                compare_op: r.u32()?,
            },
            REC_SET_BLEND_CONSTANTS => CmdRecord::SetBlendConstants {
                constants: [
                    f32::from_bits(r.u32()?),
                    f32::from_bits(r.u32()?),
                    f32::from_bits(r.u32()?),
                    f32::from_bits(r.u32()?),
                ],
            },
            REC_SET_LINE_WIDTH => CmdRecord::SetLineWidth {
                line_width: f32::from_bits(r.u32()?),
            },
            REC_SET_DEPTH_BIAS => CmdRecord::SetDepthBias {
                constant_factor: f32::from_bits(r.u32()?),
                clamp: f32::from_bits(r.u32()?),
                slope_factor: f32::from_bits(r.u32()?),
            },
            REC_SET_STENCIL_COMPARE_MASK => CmdRecord::SetStencilCompareMask {
                face_mask: r.u32()?,
                compare_mask: r.u32()?,
            },
            REC_SET_STENCIL_WRITE_MASK => CmdRecord::SetStencilWriteMask {
                face_mask: r.u32()?,
                write_mask: r.u32()?,
            },
            REC_SET_STENCIL_REFERENCE => CmdRecord::SetStencilReference {
                face_mask: r.u32()?,
                reference: r.u32()?,
            },
            REC_SET_DEPTH_COMPARE_OP => CmdRecord::SetDepthCompareOp {
                compare_op: r.u32()?,
            },
            REC_SET_DEPTH_BOUNDS_TEST_ENABLE => CmdRecord::SetDepthBoundsTestEnable {
                enable: r.u32()?,
            },
            REC_SET_DEPTH_BIAS_ENABLE => CmdRecord::SetDepthBiasEnable { enable: r.u32()? },
            REC_SET_STENCIL_TEST_ENABLE => CmdRecord::SetStencilTestEnable { enable: r.u32()? },
            REC_BIND_VERTEX_BUFFERS2 => {
                let first_binding = r.u32()?;
                let count = r.u32()? as usize;
                if count > 32 {
                    return None;
                }
                let mut buffers = Vec::with_capacity(count);
                let mut offsets = Vec::with_capacity(count);
                let mut sizes = Vec::with_capacity(count);
                let mut strides = Vec::with_capacity(count);
                for _ in 0..count {
                    buffers.push(r.u64()?);
                    offsets.push(r.u64()?);
                    sizes.push(r.u64()?);
                    strides.push(r.u64()?);
                }
                CmdRecord::BindVertexBuffers2 {
                    first_binding,
                    buffers,
                    offsets,
                    sizes,
                    strides,
                }
            }
            REC_CLEAR_ATTACHMENTS => {
                let attachment_count = r.u32()? as usize;
                if attachment_count > MAX_CLEAR_ATTACHMENTS {
                    return None;
                }
                let mut attachments = Vec::with_capacity(attachment_count);
                for _ in 0..attachment_count {
                    attachments.push(ClearAttachment {
                        aspect_mask: r.u32()?,
                        color_attachment: r.u32()?,
                        clear: [r.u32()?, r.u32()?, r.u32()?, r.u32()?],
                    });
                }
                let rect_count = r.u32()? as usize;
                if rect_count > MAX_CLEAR_RECTS {
                    return None;
                }
                let mut rects = Vec::with_capacity(rect_count);
                for _ in 0..rect_count {
                    rects.push(ClearRect {
                        x: r.u32()? as i32,
                        y: r.u32()? as i32,
                        width: r.u32()?,
                        height: r.u32()?,
                        base_array_layer: r.u32()?,
                        layer_count: r.u32()?,
                    });
                }
                CmdRecord::ClearAttachments {
                    attachments,
                    rects,
                }
            }
            REC_CLEAR_COLOR_IMAGE => {
                let image = r.u64()?;
                let layout = r.u32()?;
                let clear = [r.u32()?, r.u32()?, r.u32()?, r.u32()?];
                let range_count = r.u32()? as usize;
                if range_count > MAX_IMAGE_RANGES {
                    return None;
                }
                let mut ranges = Vec::with_capacity(range_count);
                for _ in 0..range_count {
                    ranges.push(ImageSubresourceRange {
                        aspect_mask: r.u32()?,
                        base_mip: r.u32()?,
                        level_count: r.u32()?,
                        base_layer: r.u32()?,
                        layer_count: r.u32()?,
                    });
                }
                CmdRecord::ClearColorImage {
                    image,
                    layout,
                    clear,
                    ranges,
                }
            }
            REC_CLEAR_DEPTH_STENCIL_IMAGE => {
                let image = r.u64()?;
                let layout = r.u32()?;
                let depth = f32::from_bits(r.u32()?);
                let stencil = r.u32()?;
                let range_count = r.u32()? as usize;
                if range_count > MAX_IMAGE_RANGES {
                    return None;
                }
                let mut ranges = Vec::with_capacity(range_count);
                for _ in 0..range_count {
                    ranges.push(ImageSubresourceRange {
                        aspect_mask: r.u32()?,
                        base_mip: r.u32()?,
                        level_count: r.u32()?,
                        base_layer: r.u32()?,
                        layer_count: r.u32()?,
                    });
                }
                CmdRecord::ClearDepthStencilImage {
                    image,
                    layout,
                    depth,
                    stencil,
                    ranges,
                }
            }
            REC_UPDATE_BUFFER => {
                let buffer = r.u64()?;
                let offset = r.u64()?;
                let size = r.u32()? as usize;
                if size == 0 || size > 65536 {
                    return None;
                }
                let data = r.bytes(size)?.to_vec();
                CmdRecord::UpdateBuffer {
                    buffer,
                    offset,
                    data,
                }
            }
            REC_COPY_BUFFER => {
                let src = r.u64()?;
                let dst = r.u64()?;
                let count = r.u32()? as usize;
                if count == 0 || count > MAX_IMAGE_RANGES {
                    return None;
                }
                let mut regions = Vec::with_capacity(count);
                for _ in 0..count {
                    regions.push(BufferCopyRegion {
                        src_offset: r.u64()?,
                        dst_offset: r.u64()?,
                        size: r.u64()?,
                    });
                }
                CmdRecord::CopyBuffer { src, dst, regions }
            }
            REC_COPY_BUFFER_TO_IMAGE => {
                let buffer = r.u64()?;
                let image = r.u64()?;
                let layout = r.u32()?;
                let count = r.u32()? as usize;
                if count == 0 || count > MAX_IMAGE_RANGES {
                    return None;
                }
                let mut regions = Vec::with_capacity(count);
                for _ in 0..count {
                    regions.push(BufferImageRegion {
                        buffer_offset: r.u64()?,
                        buffer_row_length: r.u32()?,
                        buffer_image_height: r.u32()?,
                        x: r.u32()? as i32,
                        y: r.u32()? as i32,
                        z: r.u32()? as i32,
                        width: r.u32()?,
                        height: r.u32()?,
                        depth: r.u32()?,
                        mip: r.u32()?,
                        base_layer: r.u32()?,
                        layer_count: r.u32()?,
                        aspect: r.u32()?,
                    });
                }
                CmdRecord::CopyBufferToImage {
                    buffer,
                    image,
                    layout,
                    regions,
                }
            }
            REC_COPY_IMAGE => {
                let src = r.u64()?;
                let dst = r.u64()?;
                let src_layout = r.u32()?;
                let dst_layout = r.u32()?;
                let count = r.u32()? as usize;
                if count == 0 || count > MAX_IMAGE_RANGES {
                    return None;
                }
                let mut regions = Vec::with_capacity(count);
                for _ in 0..count {
                    regions.push(ImageCopyRegion {
                        src_x: r.u32()? as i32,
                        src_y: r.u32()? as i32,
                        src_z: r.u32()? as i32,
                        dst_x: r.u32()? as i32,
                        dst_y: r.u32()? as i32,
                        dst_z: r.u32()? as i32,
                        width: r.u32()?,
                        height: r.u32()?,
                        depth: r.u32()?,
                        src_mip: r.u32()?,
                        src_layer: r.u32()?,
                        src_aspect: r.u32()?,
                        dst_mip: r.u32()?,
                        dst_layer: r.u32()?,
                        dst_aspect: r.u32()?,
                    });
                }
                CmdRecord::CopyImage {
                    src,
                    dst,
                    src_layout,
                    dst_layout,
                    regions,
                }
            }
            REC_BLIT_IMAGE => {
                let src = r.u64()?;
                let dst = r.u64()?;
                let src_layout = r.u32()?;
                let dst_layout = r.u32()?;
                let filter = r.u32()?;
                let count = r.u32()? as usize;
                if count == 0 || count > MAX_IMAGE_RANGES {
                    return None;
                }
                let mut regions = Vec::with_capacity(count);
                for _ in 0..count {
                    regions.push(ImageBlitRegion {
                        src_x0: r.u32()? as i32,
                        src_y0: r.u32()? as i32,
                        src_z0: r.u32()? as i32,
                        src_x1: r.u32()? as i32,
                        src_y1: r.u32()? as i32,
                        src_z1: r.u32()? as i32,
                        dst_x0: r.u32()? as i32,
                        dst_y0: r.u32()? as i32,
                        dst_z0: r.u32()? as i32,
                        dst_x1: r.u32()? as i32,
                        dst_y1: r.u32()? as i32,
                        dst_z1: r.u32()? as i32,
                        src_mip: r.u32()?,
                        src_layer: r.u32()?,
                        src_aspect: r.u32()?,
                        dst_mip: r.u32()?,
                        dst_layer: r.u32()?,
                        dst_aspect: r.u32()?,
                    });
                }
                CmdRecord::BlitImage {
                    src,
                    dst,
                    src_layout,
                    dst_layout,
                    filter,
                    regions,
                }
            }
            REC_PIPELINE_BARRIER => {
                let src_stage = r.u64()?;
                let dst_stage = r.u64()?;
                let flags = r.u32()?;
                let memory_count = r.u32()? as usize;
                if memory_count > 4 {
                    return None;
                }
                let mut memory = Vec::with_capacity(memory_count);
                for _ in 0..memory_count {
                    memory.push(MemoryBarrierRecord {
                        src_access: r.u32()?,
                        dst_access: r.u32()?,
                    });
                }
                let image_count = r.u32()? as usize;
                if image_count > MAX_IMAGE_RANGES {
                    return None;
                }
                let mut images = Vec::with_capacity(image_count);
                for _ in 0..image_count {
                    images.push(ImageBarrierRecord {
                        image: r.u64()?,
                        old_layout: r.u32()?,
                        new_layout: r.u32()?,
                        src_family: r.u32()?,
                        dst_family: r.u32()?,
                        src_access: r.u32()?,
                        dst_access: r.u32()?,
                        aspect: r.u32()?,
                        base_mip: r.u32()?,
                        level_count: r.u32()?,
                        base_layer: r.u32()?,
                        layer_count: r.u32()?,
                    });
                }
                CmdRecord::PipelineBarrier {
                    src_stage,
                    dst_stage,
                    flags,
                    memory,
                    images,
                }
            }
            _ => return None,
        };
        records.push(record);
    }
    Some(records)
}

fn parse_descriptor_update(payload: &[u8]) -> Option<DescriptorSetUpdateRequest> {
    let mut r = Reader::new(payload);
    let device = r.u64()?;
    let write_count = r.u32()? as usize;
    if write_count > 64 {
        return None;
    }
    let mut writes = Vec::with_capacity(write_count);
    for _ in 0..write_count {
        let dst_set = r.u64()?;
        let dst_binding = r.u32()?;
        let dst_array_element = r.u32()?;
        let descriptor_type = r.u32()?;
        let count = r.u32()? as usize;
        if count > 1024 {
            return None;
        }
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            items.push([r.u64()?, r.u64()?, r.u64()?]);
        }
        writes.push(DescriptorWrite {
            dst_set,
            dst_binding,
            dst_array_element,
            descriptor_type,
            items,
        });
    }
    let copy_count = r.u32()? as usize;
    if copy_count > 64 {
        return None;
    }
    let mut copies = Vec::with_capacity(copy_count);
    for _ in 0..copy_count {
        copies.push(DescriptorCopy {
            src_set: r.u64()?,
            dst_set: r.u64()?,
            src_binding: r.u32()?,
            dst_binding: r.u32()?,
            src_array_element: r.u32()?,
            dst_array_element: r.u32()?,
            count: r.u32()?,
        });
    }
    Some(DescriptorSetUpdateRequest {
        device,
        writes,
        copies,
    })
}

fn ok_reply(opcode: u16, request_id: u32) -> Outcome {
    Outcome::reply(Reply::new(opcode, request_id, VK_SUCCESS))
}

fn handle_reply(opcode: u16, request_id: u32, handle: u64) -> Outcome {
    let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
    reply.u64(handle);
    Outcome::reply(reply)
}

fn hello(token: &str, session: &mut Session, request_id: u32, payload: &[u8]) -> Outcome {
    let mut r = Reader::new(payload);
    let parsed = (|| Some((r.u16()?, r.u16()?, r.string()?)))();
    let Some((min_version, max_version, client_token)) = parsed else {
        return Outcome::malformed(OP_HELLO, request_id);
    };
    let version_ok = min_version <= PROTOCOL_VERSION && max_version >= PROTOCOL_VERSION;
    let token_ok = ct_eq(&client_token, token.as_bytes());
    if version_ok && token_ok {
        session.authed = true;
        let mut reply = Reply::new(OP_HELLO, request_id, VK_SUCCESS);
        reply.u16(PROTOCOL_VERSION);
        reply.u64(session.id);
        Outcome::reply(reply)
    } else {
        session.authed = false;
        let mut reply = Reply::new(
            OP_HELLO,
            request_id,
            if token_ok {
                VK_ERROR_INCOMPATIBLE_DRIVER
            } else {
                VK_ERROR_INITIALIZATION_FAILED
            },
        );
        reply.u16(0);
        reply.u64(0);
        // A failed handshake cannot make progress; drop the connection.
        Outcome {
            reply: reply.encode(),
            close: true,
        }
    }
}

fn dispatch<H: VkHost + ?Sized>(
    host: &mut H,
    token: &str,
    session: &mut Session,
    opcode: u16,
    request_id: u32,
    payload: &[u8],
) -> Outcome {
    if opcode == OP_HELLO {
        return hello(token, session, request_id, payload);
    }
    if !session.authed {
        return Outcome::error(opcode, request_id, VK_ERROR_INITIALIZATION_FAILED);
    }
    match opcode {
        OP_INSTANCE_CREATE => match parse_instance_create(payload) {
            Some(req) => match host.instance_create(&req) {
                Ok(handle) => {
                    let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                    reply.u64(handle);
                    Outcome::reply(reply)
                }
                Err(e) => Outcome::error(opcode, request_id, e),
            },
            None => Outcome::malformed(opcode, request_id),
        },
        OP_INSTANCE_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(instance) => {
                    let result = host.instance_destroy(instance);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_ENUM_PHYSICAL_DEVICES => match host.enumerate_physical_devices() {
            Ok(devices) => {
                let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                reply.u32(devices.len() as u32);
                for device in devices {
                    reply.u64(device);
                }
                Outcome::reply(reply)
            }
            Err(e) => Outcome::error(opcode, request_id, e),
        },
        OP_PD_PROPERTIES | OP_PD_FEATURES | OP_PD_QUEUE_FAMILIES | OP_PD_MEMORY
        | OP_PD_EXTENSIONS => {
            let mut r = Reader::new(payload);
            let Some(pd) = r.u64() else {
                return Outcome::malformed(opcode, request_id);
            };
            let result: Result<Vec<u8>, i32> = match opcode {
                OP_PD_PROPERTIES => host
                    .physical_device_properties(pd)
                    .map(|b| b.to_vec()),
                OP_PD_FEATURES => host.physical_device_features(pd).map(|b| b.to_vec()),
                OP_PD_QUEUE_FAMILIES => host.physical_device_queue_families(pd),
                OP_PD_MEMORY => host.physical_device_memory(pd).map(|b| b.to_vec()),
                _ => host.physical_device_extensions(pd),
            };
            match result {
                Ok(bytes) => {
                    let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                    if matches!(opcode, OP_PD_QUEUE_FAMILIES | OP_PD_EXTENSIONS) {
                        let item = if opcode == OP_PD_QUEUE_FAMILIES {
                            QUEUE_FAMILY_PROPERTIES_SIZE
                        } else {
                            EXTENSION_PROPERTIES_SIZE
                        };
                        reply.u32((bytes.len() / item) as u32);
                    }
                    reply.raw(&bytes);
                    Outcome::reply(reply)
                }
                Err(e) => Outcome::error(opcode, request_id, e),
            }
        }
        OP_PD_FEATURES2 | OP_PD_PROPERTIES2 => {
            let mut r = Reader::new(payload);
            let parsed = (|| Some((r.u64()?, r.chain()?)))();
            match parsed {
                Some((pd, chain)) => {
                    let result = if opcode == OP_PD_FEATURES2 {
                        host.physical_device_features2(pd, &chain)
                    } else {
                        host.physical_device_properties2(pd, &chain)
                    };
                    match result {
                        Ok(chain) => {
                            let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                            reply.chain(&chain);
                            Outcome::reply(reply)
                        }
                        Err(e) => Outcome::error(opcode, request_id, e),
                    }
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_PD_FORMAT_PROPERTIES => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u32()) {
                (Some(pd), Some(format)) => match host.physical_device_format_properties(pd, format)
                {
                    Ok(bytes) => {
                        let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                        reply.raw(&bytes);
                        Outcome::reply(reply)
                    }
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_PD_IMAGE_FORMAT_PROPERTIES => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u32(), r.u32(), r.u32(), r.u32(), r.u32()) {
                (Some(pd), Some(format), Some(image_type), Some(tiling), Some(usage), Some(flags)) => {
                    match host.physical_device_image_format_properties(
                        pd, format, image_type, tiling, usage, flags,
                    ) {
                        Ok(bytes) => {
                            let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                            reply.raw(&bytes);
                            Outcome::reply(reply)
                        }
                        Err(e) => Outcome::error(opcode, request_id, e),
                    }
                }
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_INSTANCE_EXTENSIONS => match host.instance_extensions() {
            Ok(bytes) => {
                let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                reply.u32((bytes.len() / EXTENSION_PROPERTIES_SIZE) as u32);
                reply.raw(&bytes);
                Outcome::reply(reply)
            }
            Err(e) => Outcome::error(opcode, request_id, e),
        },
        OP_DEVICE_CREATE => match parse_device_create(payload) {
            Some(mut req) => {
                // Clamp the queue array to the host's families before the
                // device is created; an unknown family is a client error.
                let normalized = host
                    .physical_device_queue_families(req.pd)
                    .and_then(|families| normalize_queue_infos(&families, &req.queues));
                match normalized {
                    Ok(queues) => {
                        req.queues = queues;
                        match host.device_create(&req) {
                            Ok((device, features)) => {
                                let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                                reply.u64(device);
                                reply.chain(&features);
                                Outcome::reply(reply)
                            }
                            Err(e) => Outcome::error(opcode, request_id, e),
                        }
                    }
                    Err(e) => Outcome::error(opcode, request_id, e),
                }
            }
            None => Outcome::malformed(opcode, request_id),
        },
        OP_DEVICE_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(device) => {
                    let result = host.device_destroy(device);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_MEMORY_ALLOCATE => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u64(), r.u32()) {
                (Some(device), Some(size), Some(memory_type_index)) => {
                    let req = MemoryAllocateRequest {
                        device,
                        size,
                        memory_type_index,
                    };
                    match host.memory_allocate(&req) {
                        Ok(memory) => {
                            let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                            reply.u64(memory);
                            Outcome::reply(reply)
                        }
                        Err(e) => Outcome::error(opcode, request_id, e),
                    }
                }
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_MEMORY_FREE => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(memory) => {
                    let result = host.memory_free(memory);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_MEMORY_QUERY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(memory) => match host.memory_query(memory) {
                    Ok(info) => {
                        let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                        reply.u64(info.size);
                        reply.u32(info.memory_type_index);
                        reply.u32(info.map_offset);
                        Outcome::reply(reply)
                    }
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_BUFFER_CREATE => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u64(), r.u64(), r.u64(), r.u32()) {
                (Some(device), Some(memory), Some(offset), Some(size), Some(usage)) => {
                    let req = BufferCreateRequest {
                        device,
                        memory,
                        offset,
                        size,
                        usage,
                    };
                    match host.buffer_create(&req) {
                        Ok(buffer) => {
                            let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                            reply.u64(buffer);
                            Outcome::reply(reply)
                        }
                        Err(e) => Outcome::error(opcode, request_id, e),
                    }
                }
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_BUFFER_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(buffer) => {
                    let result = host.buffer_destroy(buffer);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_BUFFER_WRITE => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u64(), r.u32()) {
                (Some(buffer), Some(offset), Some(len)) => match r.bytes(len as usize) {
                    Some(data) => {
                        let result = host.buffer_write(buffer, offset, data);
                        Outcome::reply(Reply::new(opcode, request_id, result))
                    }
                    None => Outcome::malformed(opcode, request_id),
                },
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_BUFFER_READ => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u64(), r.u32()) {
                (Some(buffer), Some(offset), Some(len)) => match host.buffer_read(buffer, offset, len)
                {
                    Ok(bytes) => {
                        let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                        reply.raw(&bytes);
                        Outcome::reply(reply)
                    }
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_FILL_AND_WAIT => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u64(), r.u64(), r.u32()) {
                (Some(buffer), Some(offset), Some(size), Some(pattern)) => {
                    let result = host.fill_and_wait(buffer, offset, size, pattern);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_IMAGE_READ => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u64(), r.u32(), r.u32()) {
                (Some(image), Some(buffer), Some(width), Some(height)) => {
                    let result = host.image_read(image, buffer, width, height);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_IMAGE_CREATE => {
            let mut r = Reader::new(payload);
            let parsed = (|| {
                Some(ImageCreateRequest {
                    device: r.u64()?,
                    width: r.u32()?,
                    height: r.u32()?,
                    format: r.u32()?,
                    usage: r.u32()?,
                    tiling: r.u32()?,
                    image_type: r.u32()?,
                    mip_levels: r.u32()?,
                    array_layers: r.u32()?,
                    samples: r.u32()?,
                })
            })();
            match parsed {
                Some(req) => match host.image_create(&req) {
                    Ok((image, info)) => {
                        let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                        reply.u64(image);
                        reply.u64(info.size);
                        reply.u64(info.alignment);
                        reply.u32(info.memory_type_bits);
                        Outcome::reply(reply)
                    }
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_IMAGE_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(image) => {
                    let result = host.image_destroy(image);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_IMAGE_BIND => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u64(), r.u64()) {
                (Some(image), Some(memory), Some(offset)) => {
                    let result = host.image_bind(image, memory, offset);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_IMAGE_VIEW_CREATE => {
            let mut r = Reader::new(payload);
            let parsed = (|| {
                Some(ImageViewCreateRequest {
                    image: r.u64()?,
                    view_type: r.u32()?,
                    format: r.u32()?,
                    aspect: r.u32()?,
                    base_mip: r.u32()?,
                    level_count: r.u32()?,
                    base_layer: r.u32()?,
                    layer_count: r.u32()?,
                })
            })();
            match parsed {
                Some(req) => match host.image_view_create(&req) {
                    Ok(view) => handle_reply(opcode, request_id, view),
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_IMAGE_VIEW_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(view) => {
                    let result = host.image_view_destroy(view);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_RENDER_PASS_CREATE => {
            let mut r = Reader::new(payload);
            let parsed = (|| {
                let device = r.u64()?;
                let count = r.u32()? as usize;
                if count == 0 || count > MAX_RENDER_PASS_ATTACHMENTS {
                    return None;
                }
                let mut attachments = Vec::with_capacity(count);
                for _ in 0..count {
                    attachments.push(RenderPassAttachment {
                        format: r.u32()?,
                        samples: r.u32()?,
                        load_op: r.u32()?,
                        store_op: r.u32()?,
                        stencil_load_op: r.u32()?,
                        stencil_store_op: r.u32()?,
                        initial_layout: r.u32()?,
                        final_layout: r.u32()?,
                    });
                }
                let depth = r.u32()?;
                let depth_attachment = if depth == u32::MAX {
                    None
                } else if (depth as usize) < count {
                    Some(depth)
                } else {
                    return None;
                };
                let depth_layout = r.u32()?;
                Some(RenderPassCreateRequest {
                    device,
                    attachments,
                    depth_attachment,
                    depth_layout,
                })
            })();
            match parsed {
                Some(req) => match host.render_pass_create(&req) {
                    Ok(render_pass) => handle_reply(opcode, request_id, render_pass),
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_RENDER_PASS_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(render_pass) => {
                    let result = host.render_pass_destroy(render_pass);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_FRAMEBUFFER_CREATE => {
            let mut r = Reader::new(payload);
            let parsed = (|| {
                let device = r.u64()?;
                let render_pass = r.u64()?;
                let count = r.u32()? as usize;
                if count == 0 || count > MAX_RENDER_ATTACHMENTS {
                    return None;
                }
                let width = r.u32()?;
                let height = r.u32()?;
                let layers = r.u32()?;
                let mut views = Vec::with_capacity(count);
                for _ in 0..count {
                    views.push(r.u64()?);
                }
                Some(FramebufferCreateRequest {
                    device,
                    render_pass,
                    views,
                    width,
                    height,
                    layers,
                })
            })();
            match parsed {
                Some(req) => match host.framebuffer_create(&req) {
                    Ok(framebuffer) => handle_reply(opcode, request_id, framebuffer),
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_FRAMEBUFFER_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(framebuffer) => {
                    let result = host.framebuffer_destroy(framebuffer);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_SHADER_CREATE => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u32()) {
                (Some(device), Some(len)) => match r.bytes(len as usize) {
                    Some(code) => match host.shader_create(device, code) {
                        Ok(shader) => handle_reply(opcode, request_id, shader),
                        Err(e) => Outcome::error(opcode, request_id, e),
                    },
                    None => Outcome::malformed(opcode, request_id),
                },
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_SHADER_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(shader) => {
                    let result = host.shader_destroy(shader);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_PIPELINE_LAYOUT_CREATE => {
            let mut r = Reader::new(payload);
            let parsed = (|| {
                let device = r.u64()?;
                let set_count = r.u32()? as usize;
                if set_count > 32 {
                    return None;
                }
                let mut set_layouts = Vec::with_capacity(set_count);
                for _ in 0..set_count {
                    set_layouts.push(r.u64()?);
                }
                let range_count = r.u32()? as usize;
                if range_count > 32 {
                    return None;
                }
                let mut push_constant_ranges = Vec::with_capacity(range_count);
                for _ in 0..range_count {
                    push_constant_ranges.push((r.u32()?, r.u32()?, r.u32()?));
                }
                Some(PipelineLayoutCreateRequest {
                    device,
                    set_layouts,
                    push_constant_ranges,
                })
            })();
            match parsed {
                Some(req) => match host.pipeline_layout_create(&req) {
                    Ok(layout) => handle_reply(opcode, request_id, layout),
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_PIPELINE_LAYOUT_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(layout) => {
                    let result = host.pipeline_layout_destroy(layout);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_PIPELINE_CREATE => {
            let mut r = Reader::new(payload);
            let parsed = (|| {
                let device = r.u64()?;
                let layout = r.u64()?;
                let render_pass = r.u64()?;
                let vert = r.u64()?;
                let frag = r.u64()?;
                let geom = r.u64()?;
                let subpass = r.u32()?;
                let topology = r.u32()?;
                let polygon_mode = r.u32()?;
                let cull_mode = r.u32()?;
                let front_face = r.u32()?;
                let samples = r.u32()?;
                let blend_count = r.u32()? as usize;
                if blend_count == 0 || blend_count > MAX_RENDER_ATTACHMENTS {
                    return None;
                }
                let mut blends = Vec::with_capacity(blend_count);
                for _ in 0..blend_count {
                    blends.push(BlendAttachment {
                        blend_enable: r.u32()?,
                        src_color: r.u32()?,
                        dst_color: r.u32()?,
                        color_op: r.u32()?,
                        src_alpha: r.u32()?,
                        dst_alpha: r.u32()?,
                        alpha_op: r.u32()?,
                        write_mask: r.u32()?,
                    });
                }
                let depth_bias_enable = r.u32()?;
                let depth_bias_constant_factor = f32::from_bits(r.u32()?);
                let depth_bias_clamp = f32::from_bits(r.u32()?);
                let depth_bias_slope_factor = f32::from_bits(r.u32()?);
                let view_mask = r.u32()?;
                let color_count = r.u32()? as usize;
                if color_count == 0 || color_count > MAX_RENDER_ATTACHMENTS {
                    return None;
                }
                let mut color_formats = Vec::with_capacity(color_count);
                for _ in 0..color_count {
                    color_formats.push(r.u32()?);
                }
                let depth_format = r.u32()?;
                let stencil_format = r.u32()?;
                let dynamic_count = r.u32()? as usize;
                if dynamic_count > 64 {
                    return None;
                }
                let mut dynamic_states = Vec::with_capacity(dynamic_count);
                for _ in 0..dynamic_count {
                    dynamic_states.push(r.u32()?);
                }
                let depth_test_enable = r.u32()?;
                let depth_write_enable = r.u32()?;
                let depth_compare_op = r.u32()?;
                let depth_bounds_test_enable = r.u32()?;
                let stencil_test_enable = r.u32()?;
                let min_depth_bounds = f32::from_bits(r.u32()?);
                let max_depth_bounds = f32::from_bits(r.u32()?);
                let mut front = [0u32; 7];
                for word in &mut front {
                    *word = r.u32()?;
                }
                let mut back = [0u32; 7];
                for word in &mut back {
                    *word = r.u32()?;
                }
                let binding_count = r.u32()? as usize;
                if binding_count > 32 {
                    return None;
                }
                let mut vertex_bindings = Vec::with_capacity(binding_count);
                for _ in 0..binding_count {
                    vertex_bindings.push((r.u32()?, r.u32()?, r.u32()?));
                }
                let attribute_count = r.u32()? as usize;
                if attribute_count > 32 {
                    return None;
                }
                let mut vertex_attributes = Vec::with_capacity(attribute_count);
                for _ in 0..attribute_count {
                    vertex_attributes.push((r.u32()?, r.u32()?, r.u32()?, r.u32()?));
                }
                let mut spec = [StageSpec::default(), StageSpec::default(), StageSpec::default()];
                for stage in &mut spec {
                    let entry_count = r.u32()? as usize;
                    if entry_count > 32 {
                        return None;
                    }
                    for _ in 0..entry_count {
                        stage.entries.push((r.u32()?, r.u32()?, r.u32()?));
                    }
                    let data_size = r.u32()? as usize;
                    if data_size > 256 {
                        return None;
                    }
                    stage.data = r.bytes(data_size)?.to_vec();
                }
                let viewport_count = r.u32()? as usize;
                if viewport_count > MAX_VIEWPORTS {
                    return None;
                }
                let mut viewports = Vec::with_capacity(viewport_count);
                for _ in 0..viewport_count {
                    viewports.push((
                        r.u32()?,
                        r.u32()?,
                        r.u32()?,
                        r.u32()?,
                        r.u32()?,
                        r.u32()?,
                    ));
                }
                let scissor_count = r.u32()? as usize;
                if scissor_count > MAX_VIEWPORTS {
                    return None;
                }
                let mut scissors = Vec::with_capacity(scissor_count);
                for _ in 0..scissor_count {
                    scissors.push((
                        r.u32()? as i32,
                        r.u32()? as i32,
                        r.u32()?,
                        r.u32()?,
                    ));
                }
                Some(PipelineCreateRequest {
                    device,
                    layout,
                    render_pass,
                    vert,
                    frag,
                    geom,
                    subpass,
                    topology,
                    polygon_mode,
                    cull_mode,
                    front_face,
                    samples,
                    blends,
                    depth_bias_enable,
                    depth_bias_constant_factor,
                    depth_bias_clamp,
                    depth_bias_slope_factor,
                    view_mask,
                    color_formats,
                    depth_format,
                    stencil_format,
                    dynamic_states,
                    depth_stencil: DepthStencilState {
                        depth_test_enable,
                        depth_write_enable,
                        depth_compare_op,
                        depth_bounds_test_enable,
                        stencil_test_enable,
                        min_depth_bounds,
                        max_depth_bounds,
                        front,
                        back,
                    },
                    vertex_bindings,
                    vertex_attributes,
                    spec,
                    viewports,
                    scissors,
                })
            })();
            match parsed {
                Some(req) => match host.pipeline_create(&req) {
                    Ok(pipeline) => handle_reply(opcode, request_id, pipeline),
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_PIPELINE_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(pipeline) => {
                    let result = host.pipeline_destroy(pipeline);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_FENCE_CREATE => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u32()) {
                (Some(device), Some(flags)) => match host.fence_create(device, flags) {
                    Ok(fence) => handle_reply(opcode, request_id, fence),
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_FENCE_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(fence) => {
                    let result = host.fence_destroy(fence);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_FENCE_WAIT => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u64()) {
                (Some(fence), Some(timeout)) => {
                    let result = host.fence_wait(fence, timeout);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_FENCE_RESET => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(fence) => {
                    let result = host.fence_reset(fence);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_CMD_EXECUTE => {
            let mut r = Reader::new(payload);
            let parsed = (|| Some((r.u64()?, r.u64()?, parse_cmd_records(&mut r)?)))();
            match parsed {
                Some((device, fence, records)) => {
                    let result = host.cmd_execute(device, fence, &records);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_DESCRIPTOR_SET_LAYOUT_CREATE => {
            let mut r = Reader::new(payload);
            let parsed = (|| {
                let device = r.u64()?;
                let flags = r.u32()?;
                let count = r.u32()? as usize;
                if count > 64 {
                    return None;
                }
                let mut bindings = Vec::with_capacity(count);
                for _ in 0..count {
                    let binding = r.u32()?;
                    let descriptor_type = r.u32()?;
                    let descriptor_count = r.u32()?;
                    let stage_flags = r.u32()?;
                    let immutable_count = r.u32()? as usize;
                    if immutable_count > descriptor_count as usize || immutable_count > 64 {
                        return None;
                    }
                    let mut immutable_samplers = Vec::with_capacity(immutable_count);
                    for _ in 0..immutable_count {
                        immutable_samplers.push(r.u64()?);
                    }
                    bindings.push(DescriptorBinding {
                        binding,
                        descriptor_type,
                        descriptor_count,
                        stage_flags,
                        immutable_samplers,
                    });
                }
                Some(DescriptorSetLayoutCreateRequest {
                    device,
                    flags,
                    bindings,
                })
            })();
            match parsed {
                Some(req) => match host.descriptor_set_layout_create(&req) {
                    Ok(layout) => handle_reply(opcode, request_id, layout),
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_DESCRIPTOR_SET_LAYOUT_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(layout) => {
                    let result = host.descriptor_set_layout_destroy(layout);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_DESCRIPTOR_POOL_CREATE => {
            let mut r = Reader::new(payload);
            let parsed = (|| {
                let device = r.u64()?;
                let flags = r.u32()?;
                let max_sets = r.u32()?;
                let size_count = r.u32()? as usize;
                if size_count > 64 {
                    return None;
                }
                let mut sizes = Vec::with_capacity(size_count);
                for _ in 0..size_count {
                    sizes.push(DescriptorPoolSize {
                        descriptor_type: r.u32()?,
                        descriptor_count: r.u32()?,
                    });
                }
                Some(DescriptorPoolCreateRequest {
                    device,
                    flags,
                    max_sets,
                    sizes,
                })
            })();
            match parsed {
                Some(req) => match host.descriptor_pool_create(&req) {
                    Ok(pool) => handle_reply(opcode, request_id, pool),
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_DESCRIPTOR_POOL_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(pool) => {
                    let result = host.descriptor_pool_destroy(pool);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_DESCRIPTOR_POOL_RESET => {
            let mut r = Reader::new(payload);
            match (r.u64(), r.u32()) {
                (Some(pool), Some(flags)) => {
                    let result = host.descriptor_pool_reset(pool, flags);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                _ => Outcome::malformed(opcode, request_id),
            }
        }
        OP_DESCRIPTOR_SET_ALLOCATE => {
            let mut r = Reader::new(payload);
            let parsed = (|| {
                let device = r.u64()?;
                let pool = r.u64()?;
                let count = r.u32()? as usize;
                if count == 0 || count > 64 {
                    return None;
                }
                let mut layouts = Vec::with_capacity(count);
                for _ in 0..count {
                    layouts.push(r.u64()?);
                }
                Some(DescriptorSetAllocateRequest {
                    device,
                    pool,
                    layouts,
                })
            })();
            match parsed {
                Some(req) => match host.descriptor_set_allocate(&req) {
                    Ok(sets) => {
                        let mut reply = Reply::new(opcode, request_id, VK_SUCCESS);
                        reply.u32(sets.len() as u32);
                        for set in sets {
                            reply.u64(set);
                        }
                        Outcome::reply(reply)
                    }
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_DESCRIPTOR_SET_FREE => {
            let mut r = Reader::new(payload);
            let parsed = (|| {
                let device = r.u64()?;
                let pool = r.u64()?;
                let count = r.u32()? as usize;
                if count > 64 {
                    return None;
                }
                let mut sets = Vec::with_capacity(count);
                for _ in 0..count {
                    sets.push(r.u64()?);
                }
                Some((device, pool, sets))
            })();
            match parsed {
                Some((device, pool, sets)) => {
                    let result = host.descriptor_set_free(device, pool, &sets);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_DESCRIPTOR_SET_UPDATE => match parse_descriptor_update(payload) {
            Some(req) => {
                let result = host.descriptor_set_update(&req);
                Outcome::reply(Reply::new(opcode, request_id, result))
            }
            None => Outcome::malformed(opcode, request_id),
        },
        OP_SAMPLER_CREATE => {
            let mut r = Reader::new(payload);
            let parsed = (|| {
                Some(SamplerCreateRequest {
                    device: r.u64()?,
                    flags: r.u32()?,
                    mag_filter: r.u32()?,
                    min_filter: r.u32()?,
                    mipmap_mode: r.u32()?,
                    address_mode_u: r.u32()?,
                    address_mode_v: r.u32()?,
                    address_mode_w: r.u32()?,
                    mip_lod_bias: f32::from_bits(r.u32()?),
                    anisotropy_enable: r.u32()?,
                    max_anisotropy: f32::from_bits(r.u32()?),
                    compare_enable: r.u32()?,
                    compare_op: r.u32()?,
                    min_lod: f32::from_bits(r.u32()?),
                    max_lod: f32::from_bits(r.u32()?),
                    border_color: r.u32()?,
                    unnormalized_coordinates: r.u32()?,
                })
            })();
            match parsed {
                Some(req) => match host.sampler_create(&req) {
                    Ok(sampler) => handle_reply(opcode, request_id, sampler),
                    Err(e) => Outcome::error(opcode, request_id, e),
                },
                None => Outcome::malformed(opcode, request_id),
            }
        }
        OP_SAMPLER_DESTROY => {
            let mut r = Reader::new(payload);
            match r.u64() {
                Some(sampler) => {
                    let result = host.sampler_destroy(sampler);
                    Outcome::reply(Reply::new(opcode, request_id, result))
                }
                None => Outcome::malformed(opcode, request_id),
            }
        }
        _ => Outcome::error(opcode, request_id, VK_ERROR_FEATURE_NOT_PRESENT),
    }
}

// ---------------------------------------------------------------------------
// TCP daemon
// ---------------------------------------------------------------------------

fn read_exact_or_eof(stream: &mut TcpStream, buf: &mut [u8]) -> io::Result<bool> {
    let mut read = 0;
    while read < buf.len() {
        match stream.read(&mut buf[read..]) {
            Ok(0) => return Ok(false),
            Ok(n) => read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn log_request(log: &mut Option<File>, request_id: u32, opcode: u16, result: i32, bytes: usize) {
    if let Some(file) = log {
        let _ = writeln!(
            file,
            "rid={request_id} op={opcode} result={result} bytes={bytes}"
        );
        let _ = file.flush();
    }
}

fn serve_connection<H: VkHost + ?Sized>(
    stream: &mut TcpStream,
    host: &mut H,
    token: &str,
    log: &mut Option<File>,
) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let mut session = Session {
        id: next_session_id(),
        authed: false,
    };
    loop {
        let mut header_bytes = [0u8; HEADER_LEN];
        if !read_exact_or_eof(stream, &mut header_bytes)? {
            return Ok(());
        }
        let Some(header) = Header::parse(&header_bytes) else {
            return Ok(());
        };
        if header.magic != PROTOCOL_MAGIC {
            return Ok(());
        }
        if header.version != PROTOCOL_VERSION {
            let outcome = Outcome::error(header.opcode, header.request_id, VK_ERROR_FEATURE_NOT_PRESENT);
            stream.write_all(&outcome.reply)?;
            return Ok(());
        }
        if header.payload_len as usize > MAX_PAYLOAD {
            let outcome = Outcome::error(header.opcode, header.request_id, VK_ERROR_FEATURE_NOT_PRESENT);
            stream.write_all(&outcome.reply)?;
            return Ok(());
        }
        let mut payload = vec![0u8; header.payload_len as usize];
        if !read_exact_or_eof(stream, &mut payload)? {
            return Ok(());
        }
        let outcome = dispatch(
            host,
            token,
            &mut session,
            header.opcode,
            header.request_id,
            &payload,
        );
        stream.write_all(&outcome.reply)?;
        log_request(
            log,
            header.request_id,
            header.opcode,
            outcome.result(),
            payload.len(),
        );
        if outcome.close {
            return Ok(());
        }
    }
}

fn udp_ping_loop(socket: UdpSocket, stop: Arc<AtomicBool>) {
    let _ = socket.set_read_timeout(Some(Duration::from_millis(100)));
    let mut buf = [0u8; 64];
    while !stop.load(Ordering::Relaxed) {
        if let Ok((n, from)) = socket.recv_from(&mut buf) {
            if n >= PING_REQUEST.len() && &buf[..PING_REQUEST.len()] == PING_REQUEST {
                let _ = socket.send_to(PING_REPLY, from);
            }
        }
    }
}

/// Accept and serve connections one at a time, forever or once.
fn serve_loop<H: VkHost + ?Sized>(
    listener: TcpListener,
    udp: UdpSocket,
    host: &mut H,
    token: &str,
    once: bool,
    log: Option<File>,
) -> io::Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let udp_stop = Arc::clone(&stop);
    let udp_thread = std::thread::spawn(move || udp_ping_loop(udp, udp_stop));
    let mut log = log;
    let result = (|| -> io::Result<()> {
        for conn in listener.incoming() {
            let mut stream = match conn {
                Ok(s) => s,
                Err(e) => return Err(e),
            };
            let _ = serve_connection(&mut stream, host, token, &mut log);
            if once {
                break;
            }
        }
        Ok(())
    })();
    stop.store(true, Ordering::Relaxed);
    let _ = udp_thread.join();
    result
}

/// Bind `addr` (TCP + UDP) and serve the Vulkan-RPC protocol.
pub fn listener_loop(
    host: &mut dyn VkHost,
    addr: SocketAddr,
    token: &str,
    once: bool,
    log: Option<File>,
) -> io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    let udp = UdpSocket::bind(addr)?;
    serve_loop(listener, udp, host, token, once, log)
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub selftest: bool,
    pub loader: Option<String>,
    pub port: Option<u16>,
    pub token: Option<String>,
    pub bind: Option<String>,
    pub log: Option<String>,
    pub once: bool,
}

pub fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut opts = Options::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--selftest" => opts.selftest = true,
            "--once" => opts.once = true,
            "--loader" => {
                i += 1;
                let path = args
                    .get(i)
                    .ok_or_else(|| "--loader needs a path".to_string())?;
                opts.loader = Some(path.clone());
            }
            "--port" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| "--port needs a value".to_string())?;
                opts.port = Some(
                    value
                        .parse()
                        .map_err(|_| format!("invalid port: {value}"))?,
                );
            }
            "--token" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| "--token needs a value".to_string())?;
                opts.token = Some(value.clone());
            }
            "--bind" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| "--bind needs an address".to_string())?;
                opts.bind = Some(value.clone());
            }
            "--log" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| "--log needs a path".to_string())?;
                opts.log = Some(value.clone());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }
    Ok(opts)
}

/// `__vk-daemon --selftest` or `__vk-daemon --port .. --token ..`.
pub fn vk_daemon_main(args: &[String]) -> i32 {
    let opts = match parse_args(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            eprintln!("{USAGE}");
            return 2;
        }
    };
    if opts.selftest {
        let loader = opts.loader.as_deref().unwrap_or(DEFAULT_LOADER);
        return match selftest(loader) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("vk-daemon: {e}");
                1
            }
        };
    }
    let Some(port) = opts.port else {
        eprintln!("--port is required");
        eprintln!("{USAGE}");
        return 2;
    };
    let Some(token) = opts.token.as_deref() else {
        eprintln!("--token is required");
        eprintln!("{USAGE}");
        return 2;
    };
    let bind = opts.bind.as_deref().unwrap_or("127.0.0.1");
    let ip: IpAddr = match bind.parse() {
        Ok(ip) => ip,
        Err(_) => {
            eprintln!("invalid bind address: {bind}");
            return 2;
        }
    };
    if !ip.is_loopback() {
        eprintln!("--bind must be a loopback address, got {ip}");
        return 2;
    }
    let loader = opts.loader.as_deref().unwrap_or(DEFAULT_LOADER);
    let mut host = match RealHost::new(loader) {
        Ok(host) => host,
        Err(e) => {
            eprintln!("vk-daemon: {e}");
            return 1;
        }
    };
    let log = match opts.log.as_deref() {
        Some(path) => match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            Ok(file) => Some(file),
            Err(e) => {
                eprintln!("cannot open log file {path}: {e}");
                return 1;
            }
        },
        None => None,
    };
    let addr = SocketAddr::new(ip, port);
    match listener_loop(&mut host, addr, token, opts.once, log) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("vk-daemon: {e}");
            1
        }
    }
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn put_u32_at(buf: &mut [u8], offset: usize, value: u32) {
        buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    // ---- M0 ------------------------------------------------------------

    #[test]
    fn packs_and_formats_versions() {
        assert_eq!(pack_version(1, 3, 0), 0x0040_3000);
        assert_eq!(pack_version(1, 3, 247), (1 << 22) | (3 << 12) | 247);
        assert_eq!(VK_API_VERSION_1_3, pack_version(1, 3, 0));
        assert_eq!(format_version(VK_API_VERSION_1_3), "1.3.0");
        assert_eq!(format_version(pack_version(1, 3, 247)), "1.3.247");
        assert_eq!(format_version(pack_version(4, 2, 1)), "4.2.1");
        assert_eq!(format_version(0), "0.0.0");
    }

    /// Raw `VkExtensionProperties` records as the loader returns them.
    fn extension_blob(names: &[&[u8]]) -> Vec<u8> {
        let mut blob = vec![0u8; names.len() * EXTENSION_PROPERTIES_SIZE];
        for (i, name) in names.iter().enumerate() {
            let start = i * EXTENSION_PROPERTIES_SIZE;
            blob[start..start + name.len()].copy_from_slice(name);
        }
        blob
    }

    #[test]
    fn filter_instance_extensions_intersects_with_host() {
        // Host advertises {surface, xlib, debug_utils}; the guest asks for the
        // same: the two surface extensions stay guest-local, debug_utils is
        // forwarded because the host supports it.
        let host = extension_blob(&[
            b"VK_KHR_surface",
            b"VK_KHR_xlib_surface",
            b"VK_EXT_debug_utils",
        ]);
        let requested = vec![
            b"VK_KHR_surface".to_vec(),
            b"VK_KHR_xlib_surface".to_vec(),
            b"VK_EXT_debug_utils".to_vec(),
        ];
        let (forwarded, dropped) = filter_instance_extensions(&requested, &host);
        assert_eq!(forwarded, vec![b"VK_EXT_debug_utils".to_vec()]);
        assert_eq!(
            dropped,
            vec![
                b"VK_KHR_surface".to_vec(),
                b"VK_KHR_xlib_surface".to_vec()
            ]
        );
    }

    #[test]
    fn filter_instance_extensions_drops_unsupported() {
        // debug_utils is not advertised by the host in this scenario, so it is
        // dropped too: the Android loader rejects unknown extensions.
        let host = extension_blob(&[b"VK_KHR_surface", b"VK_KHR_xlib_surface"]);
        let requested = vec![
            b"VK_KHR_surface".to_vec(),
            b"VK_KHR_xlib_surface".to_vec(),
            b"VK_EXT_debug_utils".to_vec(),
        ];
        let (forwarded, dropped) = filter_instance_extensions(&requested, &host);
        assert!(forwarded.is_empty());
        assert_eq!(dropped, requested);
    }

    #[test]
    fn filter_instance_extensions_never_forwards_surface() {
        // Every guest-local surface extension is dropped even when the host
        // loader advertises it.
        let host = extension_blob(&[
            b"VK_KHR_surface",
            b"VK_KHR_xlib_surface",
            b"VK_KHR_xcb_surface",
            b"VK_KHR_wayland_surface",
            b"VK_KHR_android_surface",
            b"VK_EXT_surface_maintenance1",
            b"VK_KHR_display",
            b"VK_EXT_display_surface_counter",
            b"VK_EXT_debug_utils",
        ]);
        let requested: Vec<Vec<u8>> = GUEST_LOCAL_INSTANCE_EXTENSIONS
            .iter()
            .map(|e| e.to_vec())
            .chain(std::iter::once(b"VK_EXT_debug_utils".to_vec()))
            .collect();
        let (forwarded, dropped) = filter_instance_extensions(&requested, &host);
        assert_eq!(forwarded, vec![b"VK_EXT_debug_utils".to_vec()]);
        assert_eq!(dropped.len(), GUEST_LOCAL_INSTANCE_EXTENSIONS.len());
    }

    #[test]
    fn filter_device_extensions_drops_host_unsupported() {
        // Mali has no maintenance5/robustness2: the ICD still advertises them,
        // but the daemon must not pass them to vkCreateDevice.
        let host = extension_blob(&[b"VK_KHR_swapchain", b"VK_KHR_dynamic_rendering"]);
        let requested = vec![
            b"VK_KHR_swapchain".to_vec(),
            b"VK_KHR_maintenance5".to_vec(),
            b"VK_EXT_robustness2".to_vec(),
            b"VK_KHR_dynamic_rendering".to_vec(),
        ];
        let (forwarded, dropped) = filter_device_extensions(&requested, &host);
        assert_eq!(
            forwarded,
            vec![
                b"VK_KHR_swapchain".to_vec(),
                b"VK_KHR_dynamic_rendering".to_vec()
            ]
        );
        assert_eq!(
            dropped,
            vec![
                b"VK_KHR_maintenance5".to_vec(),
                b"VK_EXT_robustness2".to_vec()
            ]
        );
    }

    #[test]
    fn filter_feature_chain_drops_unforwarded_extensions() {
        let chain = vec![
            ChainEntry {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
                data: vec![0u8; 32],
            },
            ChainEntry {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ROBUSTNESS_2_FEATURES_EXT,
                data: vec![0u8; 32],
            },
            ChainEntry {
                s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MAINTENANCE_5_FEATURES_KHR,
                data: vec![0u8; 24],
            },
        ];
        // Only maintenance5 reached the host: robustness2 is emulated.
        let kept = filter_feature_chain(&chain, &[b"VK_KHR_maintenance5".to_vec()]);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].s_type, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2);
        assert_eq!(
            kept[1].s_type,
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MAINTENANCE_5_FEATURES_KHR
        );
        // Neither is host-supported: both extension structs are dropped.
        let kept = filter_feature_chain(&chain, &[]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].s_type, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2);
    }

    #[test]
    fn descriptor_null_mask_flags_null_handles() {
        // Buffer descriptors: bit 2 when the buffer id is 0.
        assert_eq!(
            descriptor_null_mask(VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, [0, 7, 64]),
            4
        );
        assert_eq!(
            descriptor_null_mask(VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, [9, 7, 64]),
            0
        );
        // Combined image sampler: sampler and view bits.
        assert_eq!(
            descriptor_null_mask(VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, [0, 0, 2]),
            3
        );
        assert_eq!(
            descriptor_null_mask(VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, [5, 6, 2]),
            0
        );
        // Sampled image: only the view matters.
        assert_eq!(descriptor_null_mask(VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE, [0, 0, 2]), 2);
        // Sampler: only the sampler.
        assert_eq!(descriptor_null_mask(VK_DESCRIPTOR_TYPE_SAMPLER, [0, 0, 0]), 1);
        // Texel buffer: the view is stored in item[0].
        assert_eq!(
            descriptor_null_mask(VK_DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER, [0, 0, 0]),
            2
        );
    }

    #[test]
    fn choose_memory_type_for_respects_bits_and_preference() {
        let mut props = [0u8; PD_MEMORY_SIZE];
        put_u32_at(&mut props, 0, 3);
        put_u32_at(&mut props, 4, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        put_u32_at(&mut props, 12, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT);
        put_u32_at(
            &mut props,
            20,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT,
        );
        assert_eq!(
            choose_memory_type_for(&props, 0b111, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT),
            Some(1)
        );
        assert_eq!(
            choose_memory_type_for(&props, 0b110, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT),
            Some(2)
        );
        // No type matches the preference: any type allowed by the bits.
        assert_eq!(
            choose_memory_type_for(&props, 0b010, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT),
            Some(1)
        );
        assert_eq!(choose_memory_type_for(&props, 0b1000, 0), None);
    }

    #[test]
    fn ffi_struct_sizes_match_lp64() {
        assert_eq!(std::mem::size_of::<VkApplicationInfo>(), 48);
        assert_eq!(std::mem::size_of::<VkInstanceCreateInfo>(), 64);
        assert_eq!(std::mem::size_of::<VkDeviceQueueCreateInfo>(), 40);
        assert_eq!(std::mem::size_of::<VkDeviceCreateInfo>(), 72);
        assert_eq!(std::mem::size_of::<VkMemoryAllocateInfo>(), 32);
        assert_eq!(std::mem::size_of::<VkMemoryRequirements>(), 24);
        assert_eq!(std::mem::size_of::<VkBufferCreateInfo>(), 56);
        assert_eq!(std::mem::size_of::<VkCommandPoolCreateInfo>(), 24);
        assert_eq!(std::mem::size_of::<VkCommandBufferAllocateInfo>(), 32);
        assert_eq!(std::mem::size_of::<VkCommandBufferBeginInfo>(), 32);
        assert_eq!(std::mem::size_of::<VkSubmitInfo>(), 72);
        assert_eq!(std::mem::size_of::<VkPhysicalDeviceProperties>(), 824);
        assert_eq!(
            std::mem::align_of::<VkPhysicalDeviceProperties>(),
            std::mem::align_of::<u64>()
        );
        // M2b structs (offsets verified against the Khronos headers).
        assert_eq!(std::mem::size_of::<VkImageCreateInfo>(), 88);
        assert_eq!(std::mem::size_of::<VkImageViewCreateInfo>(), 80);
        assert_eq!(std::mem::size_of::<VkBufferViewCreateInfo>(), 56);
        assert_eq!(std::mem::size_of::<VkAttachmentDescription>(), 36);
        assert_eq!(std::mem::size_of::<VkSubpassDescription>(), 72);
        assert_eq!(std::mem::size_of::<VkRenderPassCreateInfo>(), 64);
        assert_eq!(std::mem::size_of::<VkFramebufferCreateInfo>(), 64);
        assert_eq!(std::mem::size_of::<VkShaderModuleCreateInfo>(), 40);
        assert_eq!(std::mem::size_of::<VkPipelineLayoutCreateInfo>(), 48);
        assert_eq!(std::mem::size_of::<VkPipelineShaderStageCreateInfo>(), 48);
        assert_eq!(
            std::mem::size_of::<VkPipelineVertexInputStateCreateInfo>(),
            48
        );
        assert_eq!(
            std::mem::size_of::<VkPipelineInputAssemblyStateCreateInfo>(),
            32
        );
        assert_eq!(std::mem::size_of::<VkPipelineViewportStateCreateInfo>(), 48);
        assert_eq!(
            std::mem::size_of::<VkPipelineRasterizationStateCreateInfo>(),
            64
        );
        assert_eq!(
            std::mem::size_of::<VkPipelineMultisampleStateCreateInfo>(),
            48
        );
        assert_eq!(
            std::mem::size_of::<VkPipelineColorBlendStateCreateInfo>(),
            56
        );
        assert_eq!(std::mem::size_of::<VkPipelineDynamicStateCreateInfo>(), 32);
        assert_eq!(std::mem::size_of::<VkGraphicsPipelineCreateInfo>(), 144);
        assert_eq!(std::mem::size_of::<VkFenceCreateInfo>(), 24);
        assert_eq!(std::mem::size_of::<VkRenderPassBeginInfo>(), 64);
        assert_eq!(std::mem::size_of::<VkBufferImageCopy>(), 56);
        assert_eq!(std::mem::size_of::<VkImageMemoryBarrier>(), 72);
        assert_eq!(std::mem::size_of::<VkMemoryBarrier>(), 24);
        assert_eq!(std::mem::size_of::<VkViewport>(), 24);
        assert_eq!(std::mem::size_of::<VkRect2D>(), 16);
        // Dynamic rendering structs. VkRenderingInfo has a `flags` field
        // between pNext and renderArea; a missing field shifts every later
        // member and lavapipe then reads colorAttachmentCount from the depth
        // attachment slot (the black-zink bug).
        assert_eq!(std::mem::size_of::<VkRenderingInfo>(), 72);
        assert_eq!(std::mem::offset_of!(VkRenderingInfo, flags), 16);
        assert_eq!(std::mem::offset_of!(VkRenderingInfo, render_area), 20);
        assert_eq!(std::mem::offset_of!(VkRenderingInfo, layer_count), 36);
        assert_eq!(std::mem::offset_of!(VkRenderingInfo, view_mask), 40);
        assert_eq!(
            std::mem::offset_of!(VkRenderingInfo, color_attachment_count),
            44
        );
        assert_eq!(
            std::mem::offset_of!(VkRenderingInfo, p_color_attachments),
            48
        );
        assert_eq!(std::mem::offset_of!(VkRenderingInfo, p_depth_attachment), 56);
        assert_eq!(std::mem::size_of::<VkRenderingAttachmentInfo>(), 72);
        assert_eq!(
            std::mem::offset_of!(VkRenderingAttachmentInfo, clear_value),
            52
        );
    }

    #[test]
    fn parses_arguments() {
        assert_eq!(parse_args(&args(&[])).unwrap(), Options::default());
        assert_eq!(
            parse_args(&args(&["--selftest"])).unwrap(),
            Options {
                selftest: true,
                ..Options::default()
            }
        );
        assert_eq!(
            parse_args(&args(&["--selftest", "--loader", "/system/lib64/libvulkan.so"])).unwrap(),
            Options {
                selftest: true,
                loader: Some("/system/lib64/libvulkan.so".to_string()),
                ..Options::default()
            }
        );
        assert_eq!(
            parse_args(&args(&["--loader", "custom.so"])).unwrap(),
            Options {
                loader: Some("custom.so".to_string()),
                ..Options::default()
            }
        );
        let daemon = parse_args(&args(&[
            "--port",
            "9510",
            "--token",
            "dev",
            "--bind",
            "127.0.0.1",
            "--log",
            "/tmp/vk.log",
            "--once",
        ]))
        .unwrap();
        assert_eq!(daemon.port, Some(9510));
        assert_eq!(daemon.token.as_deref(), Some("dev"));
        assert_eq!(daemon.bind.as_deref(), Some("127.0.0.1"));
        assert_eq!(daemon.log.as_deref(), Some("/tmp/vk.log"));
        assert!(daemon.once);
        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert!(parse_args(&args(&["--loader"])).is_err());
        assert!(parse_args(&args(&["--port"])).is_err());
        assert!(parse_args(&args(&["--port", "70000"])).is_err());
        assert!(parse_args(&args(&["--token"])).is_err());
    }

    // ---- protocol ------------------------------------------------------

    #[test]
    fn protocol_constants_match_spec() {
        assert_eq!(PROTOCOL_MAGIC.to_le_bytes(), *b"U4VK");
        assert_eq!(PROTOCOL_VERSION, 1);
        assert_eq!(HEADER_LEN, 16);
        assert_eq!(MAX_PAYLOAD, 1 << 20);
        assert_eq!(REPLY_FLAG, 0x8000);
        assert_eq!(
            [
                OP_HELLO,
                OP_INSTANCE_CREATE,
                OP_INSTANCE_DESTROY,
                OP_ENUM_PHYSICAL_DEVICES,
                OP_PD_PROPERTIES,
                OP_PD_FEATURES,
                OP_PD_QUEUE_FAMILIES,
                OP_PD_MEMORY,
                OP_PD_EXTENSIONS,
                OP_INSTANCE_EXTENSIONS,
                OP_DEVICE_CREATE,
                OP_DEVICE_DESTROY,
                OP_MEMORY_ALLOCATE,
                OP_MEMORY_FREE,
                OP_BUFFER_CREATE,
                OP_BUFFER_DESTROY,
                OP_BUFFER_WRITE,
                OP_BUFFER_READ,
                OP_FILL_AND_WAIT,
                OP_MEMORY_QUERY,
                OP_IMAGE_READ,
                OP_IMAGE_CREATE,
                OP_IMAGE_DESTROY,
                OP_IMAGE_BIND,
                OP_IMAGE_VIEW_CREATE,
                OP_IMAGE_VIEW_DESTROY,
                OP_RENDER_PASS_CREATE,
                OP_RENDER_PASS_DESTROY,
                OP_FRAMEBUFFER_CREATE,
                OP_FRAMEBUFFER_DESTROY,
                OP_SHADER_CREATE,
                OP_SHADER_DESTROY,
                OP_PIPELINE_LAYOUT_CREATE,
                OP_PIPELINE_LAYOUT_DESTROY,
                OP_PIPELINE_CREATE,
                OP_PIPELINE_DESTROY,
                OP_FENCE_CREATE,
                OP_FENCE_DESTROY,
                OP_FENCE_WAIT,
                OP_FENCE_RESET,
                OP_CMD_EXECUTE,
                OP_DESCRIPTOR_SET_LAYOUT_CREATE,
                OP_DESCRIPTOR_SET_LAYOUT_DESTROY,
                OP_DESCRIPTOR_POOL_CREATE,
                OP_DESCRIPTOR_POOL_DESTROY,
                OP_DESCRIPTOR_POOL_RESET,
                OP_DESCRIPTOR_SET_ALLOCATE,
                OP_DESCRIPTOR_SET_FREE,
                OP_DESCRIPTOR_SET_UPDATE,
                OP_SAMPLER_CREATE,
                OP_SAMPLER_DESTROY,
            ],
            [
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 20, 21, 30, 31, 32, 33, 34, 35, 36, 37, 38, 40, 41,
                42, 43, 44, 50, 51, 52, 53, 60, 61, 62, 63, 64, 65, 70, 71, 72, 73, 80, 90, 91,
                92, 93, 94, 95, 96, 97, 98, 99
            ]
        );
        assert_eq!(PD_PROPERTIES_SIZE, 824);
        assert_eq!(PD_FEATURES_SIZE, 220);
        assert_eq!(QUEUE_FAMILY_PROPERTIES_SIZE, 24);
        assert_eq!(PD_MEMORY_SIZE, 520);
        assert_eq!(EXTENSION_PROPERTIES_SIZE, 260);
        assert_eq!((MAX_PHYSICAL_DEVICES, MAX_QUEUE_FAMILIES, MAX_EXTENSIONS), (16, 64, 1024));
    }

    #[test]
    fn header_roundtrip_is_little_endian() {
        let header = Header {
            magic: PROTOCOL_MAGIC,
            version: PROTOCOL_VERSION,
            opcode: OP_INSTANCE_CREATE,
            request_id: 0x1122_3344,
            payload_len: 1234,
        };
        let bytes = header.encode();
        assert_eq!(&bytes[..4], &[0x55, 0x34, 0x56, 0x4b]);
        assert_eq!(&bytes[6..8], &[2, 0]);
        assert_eq!(Header::parse(&bytes), Some(header));
        assert_eq!(Header::parse(&bytes[..15]), None);
    }

    #[test]
    fn reader_writer_roundtrip() {
        let mut w = Writer::default();
        w.u16(0x1234);
        w.u32(0x8765_4321);
        w.u64(0x0102_0304_0506_0708);
        w.string(b"hello");
        w.string(b"");
        let mut r = Reader::new(&w.buf);
        assert_eq!(r.u16(), Some(0x1234));
        assert_eq!(r.u32(), Some(0x8765_4321));
        assert_eq!(r.u64(), Some(0x0102_0304_0506_0708));
        assert_eq!(r.string(), Some(b"hello".to_vec()));
        assert_eq!(r.string(), Some(Vec::new()));
        assert_eq!(r.remaining(), 0);
        assert_eq!(r.u16(), None);
        // Truncated length prefix.
        let truncated = [5, 0, 0, 0, b'a'];
        let mut r = Reader::new(&truncated);
        assert_eq!(r.string(), None);
    }

    #[test]
    fn handle_table_tags_types() {
        let mut table = HandleTable::default();
        let instance = 0x1000 as VkInstance;
        let physical = 0x2000 as VkPhysicalDevice;
        let logical = DeviceObj {
            device: 0x3000 as VkDevice,
            pd: 0x2000,
            queue: 0x4000 as VkQueue,
            queue_family_index: 0,
            null_emulation: false,
        };
        let memory = MemoryObj {
            device: 1,
            memory: 0x5000 as VkDeviceMemory,
            size: 64,
            type_index: 0,
            host_visible: true,
            mapping: ptr::null_mut(),
        };
        let buffer = BufferObj {
            device: 1,
            buffer: 0x6000 as VkBuffer,
            memory: 1,
            offset: 0,
            size: 64,
            usage: 0x23,
        };
        let i = table.insert(Obj::Instance(instance));
        let d = table.insert(Obj::PhysicalDevice(physical));
        let l = table.insert(Obj::Device(logical));
        let m = table.insert(Obj::Memory(memory));
        let b = table.insert(Obj::Buffer(buffer));
        assert_eq!(table.get(i).unwrap().type_tag(), 1);
        assert_eq!(table.get(d).unwrap().type_tag(), 2);
        assert_eq!(table.get(l).unwrap().type_tag(), 3);
        assert_eq!(table.get(m).unwrap().type_tag(), 5);
        assert_eq!(table.get(b).unwrap().type_tag(), 6);
        assert_eq!(table.instance(i), Some(instance));
        assert_eq!(table.instance(d), None);
        assert_eq!(table.physical_device(d), Some(physical));
        assert_eq!(table.physical_device(i), None);
        assert_eq!(table.device(l), Some(logical.device));
        assert_eq!(table.device(i), None);
        assert_eq!(table.children_of(1), (vec![b], vec![m]));
        assert_eq!(table.len(), 5);
        table.remove_physical_devices();
        assert_eq!(table.len(), 4);
        table.remove_devices();
        // Everything except the instance dies with the instance.
        assert_eq!(table.len(), 1);
        assert_eq!(table.remove(i), Some(Obj::Instance(instance)));
        assert_eq!(table.remove(d), None);
        assert_eq!(table.remove(l), None);
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"secret", b"secret2"));
        assert!(ct_eq(b"", b""));
        assert!(!ct_eq(b"", b"x"));
    }

    // ---- mock host -----------------------------------------------------

    struct MockMemory {
        size: u64,
        type_index: u32,
        data: Vec<u8>,
    }

    struct MockBuffer {
        memory: u64,
        offset: u64,
        size: u64,
        usage: u32,
    }

    struct MockImage {
        memory: u64,
        size: u64,
    }

    #[derive(Default)]
    struct MockHost {
        next_instance: u64,
        instances: Vec<u64>,
        destroyed: Vec<u64>,
        last_create: Option<InstanceCreateRequest>,
        next_device: u64,
        devices: Vec<u64>,
        destroyed_devices: Vec<u64>,
        last_device_create: Option<DeviceCreateRequest>,
        /// Features the mock host reports as supported (see
        /// `intersect_feature_chain`).
        supported_features: Vec<ChainEntry>,
        next_memory: u64,
        next_buffer: u64,
        memories: HashMap<u64, MockMemory>,
        buffers: HashMap<u64, MockBuffer>,
        // M2b
        next_image: u64,
        next_view: u64,
        next_render_pass: u64,
        next_framebuffer: u64,
        next_shader: u64,
        next_layout: u64,
        next_pipeline: u64,
        next_fence: u64,
        images: HashMap<u64, MockImage>,
        views: HashMap<u64, u64>,
        render_passes: Vec<u64>,
        framebuffers: Vec<u64>,
        shaders: Vec<u64>,
        layouts: Vec<u64>,
        pipelines: Vec<u64>,
        fences: Vec<u64>,
        last_render_pass_create: Option<RenderPassCreateRequest>,
        last_pipeline_create: Option<PipelineCreateRequest>,
        last_cmd_execute: Option<(u64, u64, Vec<CmdRecord>)>,
        last_image_read: Option<(u64, u64, u32, u32)>,
        // M4b
        next_descriptor_layout: u64,
        next_descriptor_pool: u64,
        next_descriptor_set: u64,
        next_sampler: u64,
        descriptor_layouts: Vec<u64>,
        descriptor_pools: Vec<u64>,
        descriptor_sets: HashMap<u64, u64>,
        samplers: Vec<u64>,
        last_pipeline_layout: Option<PipelineLayoutCreateRequest>,
        last_descriptor_update: Option<DescriptorSetUpdateRequest>,
    }

    impl MockHost {
        fn new() -> MockHost {
            MockHost {
                next_instance: 1,
                next_device: 1,
                next_memory: 1,
                next_buffer: 1,
                next_image: 1,
                next_view: 1,
                next_render_pass: 1,
                next_framebuffer: 1,
                next_shader: 1,
                next_layout: 1,
                next_pipeline: 1,
                next_fence: 1,
                next_descriptor_layout: 1,
                next_descriptor_pool: 1,
                next_descriptor_set: 1,
                next_sampler: 1,
                ..MockHost::default()
            }
        }

        fn register_device(&mut self, id: u64) {
            self.devices.push(id);
        }
    }

    impl VkHost for MockHost {
        fn instance_create(&mut self, req: &InstanceCreateRequest) -> Result<u64, i32> {
            self.last_create = Some(req.clone());
            let id = self.next_instance;
            self.next_instance += 1;
            self.instances.push(id);
            Ok(id)
        }

        fn instance_destroy(&mut self, instance: u64) -> i32 {
            self.destroyed.push(instance);
            VK_SUCCESS
        }

        fn enumerate_physical_devices(&mut self) -> Result<Vec<u64>, i32> {
            if self.instances.is_empty() {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            Ok(vec![100, 101])
        }

        fn physical_device_properties(&mut self, pd: u64) -> Result<[u8; PD_PROPERTIES_SIZE], i32> {
            if pd != 100 && pd != 101 {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let mut out = [0u8; PD_PROPERTIES_SIZE];
            put_u32_at(&mut out, 0, pack_version(1, 3, 247));
            put_u32_at(&mut out, 4, 0x1234_5678);
            put_u32_at(&mut out, 8, 0x13b5);
            put_u32_at(&mut out, 12, 0x7a01);
            put_u32_at(&mut out, 16, 2);
            let name = b"Mock Vulkan Device";
            out[20..20 + name.len()].copy_from_slice(name);
            Ok(out)
        }

        fn physical_device_features(&mut self, _pd: u64) -> Result<[u8; PD_FEATURES_SIZE], i32> {
            let mut out = [0u8; PD_FEATURES_SIZE];
            out[0] = 1; // robustBufferAccess = VK_TRUE
            Ok(out)
        }

        fn physical_device_features2(
            &mut self,
            pd: u64,
            chain: &[ChainEntry],
        ) -> Result<Vec<ChainEntry>, i32> {
            if pd != 100 && pd != 101 {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            if chain.first().map(|e| e.s_type)
                != Some(VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2)
            {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            // Echo the chain back with a marker byte set in every struct.
            Ok(chain
                .iter()
                .map(|entry| {
                    let mut data = entry.data.clone();
                    if data.len() > 16 {
                        data[16] = 1;
                    }
                    ChainEntry {
                        s_type: entry.s_type,
                        data,
                    }
                })
                .collect())
        }

        fn physical_device_properties2(
            &mut self,
            pd: u64,
            chain: &[ChainEntry],
        ) -> Result<Vec<ChainEntry>, i32> {
            if pd != 100 && pd != 101 {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            if chain.first().map(|e| e.s_type)
                != Some(VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2)
            {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            Ok(chain
                .iter()
                .map(|entry| {
                    let mut data = entry.data.clone();
                    if data.len() > 16 {
                        data[16] = 7;
                    }
                    ChainEntry {
                        s_type: entry.s_type,
                        data,
                    }
                })
                .collect())
        }

        fn physical_device_queue_families(&mut self, _pd: u64) -> Result<Vec<u8>, i32> {
            let mut out = vec![0u8; 2 * QUEUE_FAMILY_PROPERTIES_SIZE];
            put_u32_at(&mut out, 0, 0x7);
            put_u32_at(&mut out, 4, 1);
            put_u32_at(&mut out, 8, 64);
            put_u32_at(&mut out, QUEUE_FAMILY_PROPERTIES_SIZE, 0x2);
            put_u32_at(&mut out, QUEUE_FAMILY_PROPERTIES_SIZE + 4, 1);
            Ok(out)
        }

        fn physical_device_memory(&mut self, _pd: u64) -> Result<[u8; PD_MEMORY_SIZE], i32> {
            let mut out = [0u8; PD_MEMORY_SIZE];
            put_u32_at(&mut out, 0, 1);
            put_u32_at(&mut out, 260, 1);
            Ok(out)
        }

        fn physical_device_extensions(&mut self, _pd: u64) -> Result<Vec<u8>, i32> {
            let mut out = vec![0u8; 2 * EXTENSION_PROPERTIES_SIZE];
            let name = b"VK_MOCK_extension";
            out[..name.len()].copy_from_slice(name);
            put_u32_at(&mut out, 256, 1);
            let second = EXTENSION_PROPERTIES_SIZE;
            let name2 = b"VK_MOCK_other";
            out[second..second + name2.len()].copy_from_slice(name2);
            put_u32_at(&mut out, second + 256, 2);
            Ok(out)
        }

        fn instance_extensions(&mut self) -> Result<Vec<u8>, i32> {
            let mut out = vec![0u8; EXTENSION_PROPERTIES_SIZE];
            let name = b"VK_MOCK_instance";
            out[..name.len()].copy_from_slice(name);
            Ok(out)
        }

        fn physical_device_format_properties(
            &mut self,
            pd: u64,
            _format: u32,
        ) -> Result<[u8; 12], i32> {
            if pd != 100 && pd != 101 {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let mut out = [0u8; 12];
            put_u32_at(&mut out, 0, 0x1); // linear tiling: transfer src
            put_u32_at(&mut out, 4, 0x1f); // optimal tiling: sampled+color+...
            put_u32_at(&mut out, 8, 0x3); // buffer features
            Ok(out)
        }

        fn physical_device_image_format_properties(
            &mut self,
            pd: u64,
            _format: u32,
            _image_type: u32,
            _tiling: u32,
            _usage: u32,
            _flags: u32,
        ) -> Result<[u8; 32], i32> {
            if pd != 100 && pd != 101 {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let mut out = [0u8; 32];
            put_u32_at(&mut out, 0, 4096); // maxExtent.width
            put_u32_at(&mut out, 4, 4096); // maxExtent.height
            put_u32_at(&mut out, 8, 1); // maxExtent.depth
            put_u32_at(&mut out, 12, 1); // maxMipLevels
            put_u32_at(&mut out, 16, 1); // maxArrayLayers
            put_u32_at(&mut out, 20, 1); // sampleCounts
            put_u32_at(&mut out, 24, 1u64 as u32); // maxResourceSize (low)
            put_u32_at(&mut out, 28, 0); // maxResourceSize (high)
            Ok(out)
        }

        fn device_create(
            &mut self,
            req: &DeviceCreateRequest,
        ) -> Result<(u64, Vec<ChainEntry>), i32> {
            if req.pd != 100 && req.pd != 101 {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            self.last_device_create = Some(req.clone());
            let id = self.next_device;
            self.next_device += 1;
            self.devices.push(id);
            let features = intersect_feature_chain(&req.features, &self.supported_features);
            Ok((id, features))
        }

        fn device_destroy(&mut self, device: u64) -> i32 {
            match self.devices.iter().position(|d| *d == device) {
                Some(pos) => {
                    self.devices.remove(pos);
                    self.destroyed_devices.push(device);
                    VK_SUCCESS
                }
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn memory_allocate(&mut self, req: &MemoryAllocateRequest) -> Result<u64, i32> {
            if !self.devices.contains(&req.device) {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            // The mock exposes a single memory type, index 0.
            if req.memory_type_index != 0 {
                return Err(VK_ERROR_FEATURE_NOT_PRESENT);
            }
            if req.size == 0 || req.size > MAX_PAYLOAD as u64 {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let id = self.next_memory;
            self.next_memory += 1;
            self.memories.insert(
                id,
                MockMemory {
                    size: req.size,
                    type_index: 0,
                    data: vec![0u8; req.size as usize],
                },
            );
            Ok(id)
        }

        fn memory_free(&mut self, memory: u64) -> i32 {
            match self.memories.remove(&memory) {
                Some(_) => VK_SUCCESS,
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn memory_query(&mut self, memory: u64) -> Result<MemoryInfo, i32> {
            let mem = self
                .memories
                .get(&memory)
                .ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
            Ok(MemoryInfo {
                size: mem.size,
                memory_type_index: mem.type_index,
                map_offset: 0,
            })
        }

        fn buffer_create(&mut self, req: &BufferCreateRequest) -> Result<u64, i32> {
            if !self.devices.contains(&req.device) {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let mem = self
                .memories
                .get(&req.memory)
                .ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
            if req.size == 0
                || req
                    .offset
                    .checked_add(req.size)
                    .map_or(true, |end| end > mem.size)
            {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let id = self.next_buffer;
            self.next_buffer += 1;
            self.buffers.insert(
                id,
                MockBuffer {
                    memory: req.memory,
                    offset: req.offset,
                    size: req.size,
                    usage: req.usage,
                },
            );
            Ok(id)
        }

        fn buffer_destroy(&mut self, buffer: u64) -> i32 {
            match self.buffers.remove(&buffer) {
                Some(_) => VK_SUCCESS,
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn buffer_write(&mut self, buffer: u64, offset: u64, data: &[u8]) -> i32 {
            let (memory, base) = match self.buffers.get(&buffer) {
                Some(b) => (b.memory, b.offset),
                None => return VK_ERROR_INITIALIZATION_FAILED,
            };
            let mem = match self.memories.get_mut(&memory) {
                Some(m) => m,
                None => return VK_ERROR_INITIALIZATION_FAILED,
            };
            let start = base + offset;
            if start
                .checked_add(data.len() as u64)
                .map_or(true, |end| end > mem.size)
            {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            mem.data[start as usize..start as usize + data.len()].copy_from_slice(data);
            VK_SUCCESS
        }

        fn buffer_read(&mut self, buffer: u64, offset: u64, len: u32) -> Result<Vec<u8>, i32> {
            let (memory, base) = match self.buffers.get(&buffer) {
                Some(b) => (b.memory, b.offset),
                None => return Err(VK_ERROR_INITIALIZATION_FAILED),
            };
            let mem = self
                .memories
                .get(&memory)
                .ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
            let start = base + offset;
            if start
                .checked_add(len as u64)
                .map_or(true, |end| end > mem.size)
            {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            Ok(mem.data[start as usize..start as usize + len as usize].to_vec())
        }

        fn fill_and_wait(&mut self, buffer: u64, offset: u64, size: u64, pattern: u32) -> i32 {
            let (memory, base) = match self.buffers.get(&buffer) {
                Some(b) => (b.memory, b.offset),
                None => return VK_ERROR_INITIALIZATION_FAILED,
            };
            if offset % 4 != 0 || size % 4 != 0 {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            let mem = match self.memories.get_mut(&memory) {
                Some(m) => m,
                None => return VK_ERROR_INITIALIZATION_FAILED,
            };
            let start = base + offset;
            if start
                .checked_add(size)
                .map_or(true, |end| end > mem.size)
            {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            let bytes = pattern.to_le_bytes();
            for i in 0..size as usize {
                mem.data[start as usize + i] = bytes[i % 4];
            }
            VK_SUCCESS
        }

        fn image_read(&mut self, image: u64, buffer: u64, width: u32, height: u32) -> i32 {
            let img = match self.images.get(&image) {
                Some(i) => i,
                None => return VK_ERROR_INITIALIZATION_FAILED,
            };
            let buf = match self.buffers.get(&buffer) {
                Some(b) => b,
                None => return VK_ERROR_INITIALIZATION_FAILED,
            };
            if img.memory == 0
                || width == 0
                || height == 0
                || width as u64 * height as u64 * 4 > buf.size
            {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            self.last_image_read = Some((image, buffer, width, height));
            VK_SUCCESS
        }

        fn image_create(&mut self, req: &ImageCreateRequest) -> Result<(u64, ImageInfo), i32> {
            if !self.devices.contains(&req.device) {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            if req.width == 0 || req.height == 0 {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let id = self.next_image;
            self.next_image += 1;
            let size = req.width as u64 * req.height as u64 * 4;
            self.images.insert(
                id,
                MockImage { memory: 0, size },
            );
            Ok((
                id,
                ImageInfo {
                    size,
                    alignment: 64,
                    memory_type_bits: 1,
                },
            ))
        }

        fn image_destroy(&mut self, image: u64) -> i32 {
            match self.images.remove(&image) {
                Some(_) => VK_SUCCESS,
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn image_bind(&mut self, image: u64, memory: u64, offset: u64) -> i32 {
            let mem = match self.memories.get(&memory) {
                Some(m) => m,
                None => return VK_ERROR_INITIALIZATION_FAILED,
            };
            let img = match self.images.get_mut(&image) {
                Some(i) => i,
                None => return VK_ERROR_INITIALIZATION_FAILED,
            };
            if img.memory != 0
                || offset % 64 != 0
                || offset.checked_add(img.size).map_or(true, |end| end > mem.size)
            {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            img.memory = memory;
            VK_SUCCESS
        }

        fn image_view_create(&mut self, req: &ImageViewCreateRequest) -> Result<u64, i32> {
            let img = self
                .images
                .get(&req.image)
                .ok_or(VK_ERROR_INITIALIZATION_FAILED)?;
            if img.memory == 0 {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let id = self.next_view;
            self.next_view += 1;
            self.views.insert(id, req.image);
            Ok(id)
        }

        fn image_view_destroy(&mut self, view: u64) -> i32 {
            match self.views.remove(&view) {
                Some(_) => VK_SUCCESS,
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn render_pass_create(&mut self, req: &RenderPassCreateRequest) -> Result<u64, i32> {
            if !self.devices.contains(&req.device) {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            self.last_render_pass_create = Some(req.clone());
            let id = self.next_render_pass;
            self.next_render_pass += 1;
            self.render_passes.push(id);
            Ok(id)
        }

        fn render_pass_destroy(&mut self, render_pass: u64) -> i32 {
            match self.render_passes.iter().position(|r| *r == render_pass) {
                Some(pos) => {
                    self.render_passes.remove(pos);
                    VK_SUCCESS
                }
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn framebuffer_create(&mut self, req: &FramebufferCreateRequest) -> Result<u64, i32> {
            if !self.render_passes.contains(&req.render_pass)
                || req.views.is_empty()
                || req.views.iter().any(|v| !self.views.contains_key(v))
                || req.width == 0
                || req.height == 0
                || req.layers == 0
            {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let id = self.next_framebuffer;
            self.next_framebuffer += 1;
            self.framebuffers.push(id);
            Ok(id)
        }

        fn framebuffer_destroy(&mut self, framebuffer: u64) -> i32 {
            match self.framebuffers.iter().position(|f| *f == framebuffer) {
                Some(pos) => {
                    self.framebuffers.remove(pos);
                    VK_SUCCESS
                }
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn shader_create(&mut self, device: u64, code: &[u8]) -> Result<u64, i32> {
            if !self.devices.contains(&device) || code.is_empty() || code.len() % 4 != 0 {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let id = self.next_shader;
            self.next_shader += 1;
            self.shaders.push(id);
            Ok(id)
        }

        fn shader_destroy(&mut self, shader: u64) -> i32 {
            match self.shaders.iter().position(|s| *s == shader) {
                Some(pos) => {
                    self.shaders.remove(pos);
                    VK_SUCCESS
                }
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn pipeline_layout_create(
            &mut self,
            req: &PipelineLayoutCreateRequest,
        ) -> Result<u64, i32> {
            if !self.devices.contains(&req.device) {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            if req
                .set_layouts
                .iter()
                .any(|l| !self.descriptor_layouts.contains(l))
            {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            self.last_pipeline_layout = Some(req.clone());
            let id = self.next_layout;
            self.next_layout += 1;
            self.layouts.push(id);
            Ok(id)
        }

        fn pipeline_layout_destroy(&mut self, layout: u64) -> i32 {
            match self.layouts.iter().position(|l| *l == layout) {
                Some(pos) => {
                    self.layouts.remove(pos);
                    VK_SUCCESS
                }
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn pipeline_create(&mut self, req: &PipelineCreateRequest) -> Result<u64, i32> {
            if !self.layouts.contains(&req.layout)
                || (req.render_pass != 0 && !self.render_passes.contains(&req.render_pass))
                || !self.shaders.contains(&req.vert)
                || (req.frag != 0 && !self.shaders.contains(&req.frag))
                || (req.geom != 0 && !self.shaders.contains(&req.geom))
            {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            self.last_pipeline_create = Some(req.clone());
            let id = self.next_pipeline;
            self.next_pipeline += 1;
            self.pipelines.push(id);
            Ok(id)
        }

        fn pipeline_destroy(&mut self, pipeline: u64) -> i32 {
            match self.pipelines.iter().position(|p| *p == pipeline) {
                Some(pos) => {
                    self.pipelines.remove(pos);
                    VK_SUCCESS
                }
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn fence_create(&mut self, device: u64, _flags: u32) -> Result<u64, i32> {
            if !self.devices.contains(&device) {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let id = self.next_fence;
            self.next_fence += 1;
            self.fences.push(id);
            Ok(id)
        }

        fn fence_destroy(&mut self, fence: u64) -> i32 {
            match self.fences.iter().position(|f| *f == fence) {
                Some(pos) => {
                    self.fences.remove(pos);
                    VK_SUCCESS
                }
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn fence_wait(&mut self, fence: u64, _timeout: u64) -> i32 {
            if self.fences.contains(&fence) {
                VK_SUCCESS
            } else {
                VK_ERROR_INITIALIZATION_FAILED
            }
        }

        fn fence_reset(&mut self, fence: u64) -> i32 {
            if self.fences.contains(&fence) {
                VK_SUCCESS
            } else {
                VK_ERROR_INITIALIZATION_FAILED
            }
        }

        fn descriptor_set_layout_create(
            &mut self,
            req: &DescriptorSetLayoutCreateRequest,
        ) -> Result<u64, i32> {
            if !self.devices.contains(&req.device) {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            for b in &req.bindings {
                if b.immutable_samplers.len() > b.descriptor_count as usize
                    || b
                        .immutable_samplers
                        .iter()
                        .any(|s| !self.samplers.contains(s))
                {
                    return Err(VK_ERROR_INITIALIZATION_FAILED);
                }
            }
            let id = self.next_descriptor_layout;
            self.next_descriptor_layout += 1;
            self.descriptor_layouts.push(id);
            Ok(id)
        }

        fn descriptor_set_layout_destroy(&mut self, layout: u64) -> i32 {
            match self
                .descriptor_layouts
                .iter()
                .position(|l| *l == layout)
            {
                Some(pos) => {
                    self.descriptor_layouts.remove(pos);
                    VK_SUCCESS
                }
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn descriptor_pool_create(
            &mut self,
            req: &DescriptorPoolCreateRequest,
        ) -> Result<u64, i32> {
            if !self.devices.contains(&req.device) || req.max_sets == 0 {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let id = self.next_descriptor_pool;
            self.next_descriptor_pool += 1;
            self.descriptor_pools.push(id);
            Ok(id)
        }

        fn descriptor_pool_destroy(&mut self, pool: u64) -> i32 {
            match self.descriptor_pools.iter().position(|p| *p == pool) {
                Some(pos) => {
                    self.descriptor_pools.remove(pos);
                    self.descriptor_sets.retain(|_, p| *p != pool);
                    VK_SUCCESS
                }
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn descriptor_pool_reset(&mut self, pool: u64, _flags: u32) -> i32 {
            if !self.descriptor_pools.contains(&pool) {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            self.descriptor_sets.retain(|_, p| *p != pool);
            VK_SUCCESS
        }

        fn descriptor_set_allocate(
            &mut self,
            req: &DescriptorSetAllocateRequest,
        ) -> Result<Vec<u64>, i32> {
            if !self.devices.contains(&req.device)
                || !self.descriptor_pools.contains(&req.pool)
                || req.layouts.is_empty()
                || req
                    .layouts
                    .iter()
                    .any(|l| !self.descriptor_layouts.contains(l))
            {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let mut out = Vec::with_capacity(req.layouts.len());
            for _ in &req.layouts {
                let id = self.next_descriptor_set;
                self.next_descriptor_set += 1;
                self.descriptor_sets.insert(id, req.pool);
                out.push(id);
            }
            Ok(out)
        }

        fn descriptor_set_free(&mut self, device: u64, pool: u64, sets: &[u64]) -> i32 {
            if !self.devices.contains(&device) || !self.descriptor_pools.contains(&pool) {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            for set in sets {
                match self.descriptor_sets.get(set) {
                    Some(p) if *p == pool => {
                        self.descriptor_sets.remove(set);
                    }
                    _ => return VK_ERROR_INITIALIZATION_FAILED,
                }
            }
            VK_SUCCESS
        }

        fn descriptor_set_update(&mut self, req: &DescriptorSetUpdateRequest) -> i32 {
            if !self.devices.contains(&req.device) {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            for write in &req.writes {
                if !self.descriptor_sets.contains_key(&write.dst_set) {
                    return VK_ERROR_INITIALIZATION_FAILED;
                }
                for item in &write.items {
                    if descriptor_is_buffer(write.descriptor_type)
                        && item[0] != 0
                        && !self.buffers.contains_key(&item[0])
                    {
                        return VK_ERROR_INITIALIZATION_FAILED;
                    }
                    if descriptor_is_texel_buffer(write.descriptor_type)
                        && !self.views.contains_key(&item[0])
                    {
                        return VK_ERROR_INITIALIZATION_FAILED;
                    }
                    if descriptor_is_image(write.descriptor_type) {
                        if item[0] != 0 && !self.samplers.contains(&item[0]) {
                            return VK_ERROR_INITIALIZATION_FAILED;
                        }
                        if item[1] != 0 && !self.views.contains_key(&item[1]) {
                            return VK_ERROR_INITIALIZATION_FAILED;
                        }
                    }
                }
            }
            for copy in &req.copies {
                if !self.descriptor_sets.contains_key(&copy.src_set)
                    || !self.descriptor_sets.contains_key(&copy.dst_set)
                {
                    return VK_ERROR_INITIALIZATION_FAILED;
                }
            }
            self.last_descriptor_update = Some(req.clone());
            VK_SUCCESS
        }

        fn sampler_create(&mut self, req: &SamplerCreateRequest) -> Result<u64, i32> {
            if !self.devices.contains(&req.device) {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let id = self.next_sampler;
            self.next_sampler += 1;
            self.samplers.push(id);
            Ok(id)
        }

        fn sampler_destroy(&mut self, sampler: u64) -> i32 {
            match self.samplers.iter().position(|s| *s == sampler) {
                Some(pos) => {
                    self.samplers.remove(pos);
                    VK_SUCCESS
                }
                None => VK_ERROR_INITIALIZATION_FAILED,
            }
        }

        fn cmd_execute(&mut self, device: u64, fence: u64, records: &[CmdRecord]) -> i32 {
            if !self.devices.contains(&device) {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            if fence != 0 && !self.fences.contains(&fence) {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            for record in records {
                if let CmdRecord::BeginRenderPass {
                    render_pass,
                    framebuffer,
                    ..
                } = record
                {
                    if !self.render_passes.contains(render_pass)
                        || !self.framebuffers.contains(framebuffer)
                    {
                        return VK_ERROR_INITIALIZATION_FAILED;
                    }
                }
            }
            self.last_cmd_execute = Some((device, fence, records.to_vec()));
            VK_SUCCESS
        }
    }

    fn session() -> Session {
        Session { id: 7, authed: false }
    }

    fn hello_payload(token: &str) -> Vec<u8> {
        hello_payload_versions(1, 1, token)
    }

    fn hello_payload_versions(min: u16, max: u16, token: &str) -> Vec<u8> {
        let mut w = Writer::default();
        w.u16(min);
        w.u16(max);
        w.string(token.as_bytes());
        w.buf
    }

    fn instance_create_payload() -> Vec<u8> {
        let mut w = Writer::default();
        w.u32(pack_version(1, 3, 0));
        w.u32(pack_version(1, 0, 0));
        w.u32(pack_version(1, 0, 0));
        w.string(b"test-app");
        w.string(b"test-engine");
        w.u32(1);
        w.string(b"VK_KHR_surface");
        w.buf
    }

    fn device_create_payload(pd: u64, family: u32, count: u32, api: u32) -> Vec<u8> {
        device_create_payload_queues(pd, &[(family, count)], api)
    }

    fn device_create_payload_queues(pd: u64, queues: &[(u32, u32)], api: u32) -> Vec<u8> {
        device_create_payload_features(pd, queues, api, &[])
    }

    fn device_create_payload_features(
        pd: u64,
        queues: &[(u32, u32)],
        api: u32,
        features: &[ChainEntry],
    ) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(pd);
        w.u32(queues.len() as u32);
        for &(family, count) in queues {
            w.u32(family);
            w.u32(count);
            for _ in 0..count {
                w.u32(1.0f32.to_bits());
            }
        }
        w.u32(api);
        w.u32(0); // enabled extensions
        w.u32(features.len() as u32);
        for feature in features {
            w.u32(feature.s_type);
            w.u32(feature.data.len() as u32);
            w.raw(&feature.data);
        }
        w.buf
    }

    /// Queue family blob shaped like `VkQueueFamilyProperties` records.
    fn queue_families_blob(families: &[(u32, u32)]) -> Vec<u8> {
        let mut out = vec![0u8; families.len() * QUEUE_FAMILY_PROPERTIES_SIZE];
        for (i, &(flags, count)) in families.iter().enumerate() {
            put_u32_at(&mut out, i * QUEUE_FAMILY_PROPERTIES_SIZE, flags);
            put_u32_at(&mut out, i * QUEUE_FAMILY_PROPERTIES_SIZE + 4, count);
        }
        out
    }

    fn feature_entry(s_type: u32, words: &[u32]) -> ChainEntry {
        let mut data = vec![0u8; 16];
        for word in words {
            data.extend_from_slice(&word.to_le_bytes());
        }
        ChainEntry { s_type, data }
    }

    fn memory_allocate_payload(device: u64, size: u64, type_index: u32) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(device);
        w.u64(size);
        w.u32(type_index);
        w.buf
    }

    fn buffer_create_payload(
        device: u64,
        memory: u64,
        offset: u64,
        size: u64,
        usage: u32,
    ) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(device);
        w.u64(memory);
        w.u64(offset);
        w.u64(size);
        w.u32(usage);
        w.buf
    }

    fn buffer_write_payload(buffer: u64, offset: u64, data: &[u8]) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(buffer);
        w.u64(offset);
        w.u32(data.len() as u32);
        w.raw(data);
        w.buf
    }

    fn buffer_read_payload(buffer: u64, offset: u64, len: u32) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(buffer);
        w.u64(offset);
        w.u32(len);
        w.buf
    }

    fn fill_payload(buffer: u64, offset: u64, size: u64, pattern: u32) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(buffer);
        w.u64(offset);
        w.u64(size);
        w.u32(pattern);
        w.buf
    }

    fn u64_payload(value: u64) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(value);
        w.buf
    }

    fn image_create_payload(device: u64) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(device);
        w.u32(64); // width
        w.u32(64); // height
        w.u32(37); // VK_FORMAT_R8G8B8A8_UNORM
        w.u32(0x11); // COLOR_ATTACHMENT | TRANSFER_SRC
        w.u32(0); // VK_IMAGE_TILING_OPTIMAL
        w.u32(1); // VK_IMAGE_TYPE_2D
        w.u32(1); // mip levels
        w.u32(1); // array layers
        w.u32(1); // samples
        w.buf
    }

    fn image_view_create_payload(image: u64) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(image);
        w.u32(1); // VK_IMAGE_VIEW_TYPE_2D
        w.u32(37); // format
        w.u32(1); // color aspect
        w.u32(0); // base mip
        w.u32(1); // level count
        w.u32(0); // base layer
        w.u32(1); // layer count
        w.buf
    }

    fn render_pass_create_payload(device: u64) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(device);
        w.u32(1); // attachment count
        w.u32(37); // format
        w.u32(1); // samples
        w.u32(1); // load op CLEAR
        w.u32(0); // store op STORE
        w.u32(0); // stencil load op DONT_CARE
        w.u32(0); // stencil store op DONT_CARE
        w.u32(0); // initial layout UNDEFINED
        w.u32(6); // final layout TRANSFER_SRC_OPTIMAL
        w.u32(u32::MAX); // no depth attachment
        w.u32(0); // depth layout
        w.buf
    }

    fn framebuffer_create_payload(
        device: u64,
        render_pass: u64,
        view: u64,
    ) -> Vec<u8> {
        framebuffer_create_payload_n(device, render_pass, &[view])
    }

    /// Mock image view handle registered directly in the mock's view table.
    fn mock_view(host: &mut MockHost) -> u64 {
        let id = host.next_view;
        host.next_view += 1;
        host.views.insert(id, id);
        id
    }

    fn render_pass_create_payload_n(device: u64, count: usize) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(device);
        w.u32(count as u32);
        for i in 0..count {
            w.u32(37 + i as u32); // format
            w.u32(1); // samples
            w.u32(1); // load op CLEAR
            w.u32(0); // store op STORE
            w.u32(0); // stencil load op DONT_CARE
            w.u32(0); // stencil store op DONT_CARE
            w.u32(0); // initial layout UNDEFINED
            w.u32(6); // final layout TRANSFER_SRC_OPTIMAL
        }
        w.u32(u32::MAX); // no depth attachment
        w.u32(0); // depth layout
        w.buf
    }

    /// One color attachment + a depth attachment (index 1).
    fn render_pass_create_payload_depth(device: u64) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(device);
        w.u32(2); // attachment count
        for (format, load) in [(37u32, 1u32), (126, 1)] {
            w.u32(format);
            w.u32(1); // samples
            w.u32(load); // load op CLEAR
            w.u32(1); // store op STORE
            w.u32(0); // stencil load op DONT_CARE
            w.u32(0); // stencil store op DONT_CARE
            w.u32(0); // initial layout UNDEFINED
            w.u32(2); // final layout ATTACHMENT_OPTIMAL
        }
        w.u32(1); // depth attachment index
        w.u32(3); // depth layout DEPTH_STENCIL_ATTACHMENT_OPTIMAL
        w.buf
    }

    fn framebuffer_create_payload_n(device: u64, render_pass: u64, views: &[u64]) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(device);
        w.u64(render_pass);
        w.u32(views.len() as u32);
        w.u32(64); // width
        w.u32(64); // height
        w.u32(1); // layers
        for view in views {
            w.u64(*view);
        }
        w.buf
    }

    fn pipeline_create_payload(
        device: u64,
        layout: u64,
        render_pass: u64,
        shader: u64,
    ) -> Vec<u8> {
        pipeline_create_payload_vp(device, layout, render_pass, shader, &[], &[])
    }

    fn pipeline_create_payload_vp(
        device: u64,
        layout: u64,
        render_pass: u64,
        shader: u64,
        viewports: &[(u32, u32, u32, u32, u32, u32)],
        scissors: &[(i32, i32, u32, u32)],
    ) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(device);
        w.u64(layout);
        w.u64(render_pass);
        w.u64(shader); // vertex
        w.u64(shader); // fragment
        w.u64(0); // geometry
        w.u32(0); // subpass
        w.u32(3); // triangle list
        w.u32(0); // fill
        w.u32(0); // cull none
        w.u32(0); // counter-clockwise
        w.u32(1); // one sample
        w.u32(1); // blend attachment count
        w.u32(0); // blend disabled
        w.u32(0); // src color
        w.u32(0); // dst color
        w.u32(0); // color op add
        w.u32(0); // src alpha
        w.u32(0); // dst alpha
        w.u32(0); // alpha op add
        w.u32(0xf); // RGBA write mask
        w.u32(0); // depth bias enable
        w.u32(0); // depth bias constant factor
        w.u32(0); // depth bias clamp
        w.u32(0); // depth bias slope factor
        w.u32(0); // view mask
        w.u32(1); // color format count
        w.u32(37); // color format
        w.u32(0); // depth format
        w.u32(0); // stencil format
        w.u32(2); // dynamic state count
        w.u32(0); // VK_DYNAMIC_STATE_VIEWPORT
        w.u32(1); // VK_DYNAMIC_STATE_SCISSOR
        w.u32(0); // depth test enable
        w.u32(0); // depth write enable
        w.u32(0); // depth compare op
        w.u32(0); // depth bounds test enable
        w.u32(0); // stencil test enable
        w.u32(0.0f32.to_bits()); // min depth bounds
        w.u32(1.0f32.to_bits()); // max depth bounds
        for _ in 0..14 {
            w.u32(0); // front/back stencil state
        }
        w.u32(0); // vertex binding count
        w.u32(0); // vertex attribute count
        for _ in 0..3 {
            w.u32(0); // specialization entry count
            w.u32(0); // specialization data size
        }
        w.u32(viewports.len() as u32);
        for &(x, y, width, height, min_depth, max_depth) in viewports {
            for value in [x, y, width, height, min_depth, max_depth] {
                w.u32(value);
            }
        }
        w.u32(scissors.len() as u32);
        for &(x, y, width, height) in scissors {
            w.u32(x as u32);
            w.u32(y as u32);
            w.u32(width);
            w.u32(height);
        }
        w.buf
    }

    fn fence_create_payload(device: u64) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(device);
        w.u32(0);
        w.buf
    }

    fn sampler_create_payload(device: u64) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(device);
        // flags, mag/min filter, mipmap mode, address modes u/v/w
        for v in [0u32, 0, 0, 0, 0, 0, 0] {
            w.u32(v);
        }
        w.u32(0); // mipLodBias
        w.u32(0); // anisotropyEnable
        w.u32(1.0f32.to_bits()); // maxAnisotropy
        w.u32(0); // compareEnable
        w.u32(0); // compareOp
        w.u32(0); // minLod
        w.u32(0); // maxLod
        w.u32(0); // borderColor
        w.u32(0); // unnormalizedCoordinates
        w.buf
    }

    /// One sampler binding with one immutable sampler.
    fn descriptor_set_layout_payload(device: u64, sampler: u64) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(device);
        w.u32(0); // flags
        w.u32(1); // binding count
        w.u32(0); // binding
        w.u32(0); // descriptor type: sampler
        w.u32(1); // descriptor count
        w.u32(0x10); // fragment stage
        w.u32(1); // immutable sampler count
        w.u64(sampler);
        w.buf
    }

    fn descriptor_pool_payload(device: u64) -> Vec<u8> {
        let mut w = Writer::default();
        w.u64(device);
        w.u32(0); // flags
        w.u32(4); // max sets
        w.u32(1); // pool size count
        w.u32(0); // descriptor type: sampler
        w.u32(4); // descriptor count
        w.buf
    }

    /// Serialize one command record exactly like the guest ICD does.
    fn write_record(w: &mut Writer, record: &CmdRecord) {
        match record {
            CmdRecord::BeginRenderPass {
                render_pass,
                framebuffer,
                x,
                y,
                width,
                height,
                clears,
            } => {
                w.u32(REC_BEGIN_RENDER_PASS);
                w.u64(*render_pass);
                w.u64(*framebuffer);
                w.u32(*x as u32);
                w.u32(*y as u32);
                w.u32(*width);
                w.u32(*height);
                w.u32(clears.len() as u32);
                for clear in clears {
                    for word in clear {
                        w.u32(*word);
                    }
                }
            }
            CmdRecord::EndRenderPass => w.u32(REC_END_RENDER_PASS),
            CmdRecord::BindPipeline { pipeline } => {
                w.u32(REC_BIND_PIPELINE);
                w.u64(*pipeline);
            }
            CmdRecord::SetViewport {
                x,
                y,
                width,
                height,
                min_depth,
                max_depth,
            } => {
                w.u32(REC_SET_VIEWPORT);
                for f in [x, y, width, height, min_depth, max_depth] {
                    w.u32(f.to_bits());
                }
            }
            CmdRecord::SetScissor {
                x,
                y,
                width,
                height,
            } => {
                w.u32(REC_SET_SCISSOR);
                w.u32(*x as u32);
                w.u32(*y as u32);
                w.u32(*width);
                w.u32(*height);
            }
            CmdRecord::Draw {
                vertex_count,
                instance_count,
                first_vertex,
                first_instance,
            } => {
                w.u32(REC_DRAW);
                w.u32(*vertex_count);
                w.u32(*instance_count);
                w.u32(*first_vertex);
                w.u32(*first_instance);
            }
            CmdRecord::CopyImageToBuffer {
                image,
                buffer,
                buffer_offset,
                image_x,
                image_y,
                width,
                height,
                mip,
                layer,
                layout,
            } => {
                w.u32(REC_COPY_IMAGE_TO_BUFFER);
                w.u64(*image);
                w.u64(*buffer);
                w.u64(*buffer_offset);
                w.u32(*image_x as u32);
                w.u32(*image_y as u32);
                w.u32(*width);
                w.u32(*height);
                w.u32(*mip);
                w.u32(*layer);
                w.u32(*layout);
            }
            CmdRecord::BindDescriptorSets {
                bind_point,
                layout,
                first_set,
                sets,
                dynamic_offsets,
            } => {
                w.u32(REC_BIND_DESCRIPTOR_SETS);
                w.u32(*bind_point);
                w.u64(*layout);
                w.u32(*first_set);
                w.u32(sets.len() as u32);
                for set in sets {
                    w.u64(*set);
                }
                w.u32(dynamic_offsets.len() as u32);
                for offset in dynamic_offsets {
                    w.u32(*offset);
                }
            }
            CmdRecord::PushConstants {
                layout,
                stage_flags,
                offset,
                data,
            } => {
                w.u32(REC_PUSH_CONSTANTS);
                w.u64(*layout);
                w.u32(*stage_flags);
                w.u32(*offset);
                w.u32(data.len() as u32);
                w.raw(data);
            }
            CmdRecord::BindVertexBuffers {
                first_binding,
                buffers,
                offsets,
            } => {
                w.u32(REC_BIND_VERTEX_BUFFERS);
                w.u32(*first_binding);
                w.u32(buffers.len() as u32);
                for (buffer, offset) in buffers.iter().zip(offsets) {
                    w.u64(*buffer);
                    w.u64(*offset);
                }
            }
            CmdRecord::BindIndexBuffer {
                buffer,
                offset,
                index_type,
            } => {
                w.u32(REC_BIND_INDEX_BUFFER);
                w.u64(*buffer);
                w.u64(*offset);
                w.u32(*index_type);
            }
            CmdRecord::DrawIndexed {
                index_count,
                instance_count,
                first_index,
                vertex_offset,
                first_instance,
            } => {
                w.u32(REC_DRAW_INDEXED);
                w.u32(*index_count);
                w.u32(*instance_count);
                w.u32(*first_index);
                w.u32(*vertex_offset as u32);
                w.u32(*first_instance);
            }
            CmdRecord::DrawIndirect {
                buffer,
                offset,
                draw_count,
                stride,
            } => {
                w.u32(REC_DRAW_INDIRECT);
                w.u64(*buffer);
                w.u64(*offset);
                w.u32(*draw_count);
                w.u32(*stride);
            }
            CmdRecord::BeginRendering {
                x,
                y,
                width,
                height,
                color_attachments,
                depth_attachment,
            } => {
                w.u32(REC_BEGIN_RENDERING);
                w.u32(*x as u32);
                w.u32(*y as u32);
                w.u32(*width);
                w.u32(*height);
                w.u32(color_attachments.len() as u32);
                for att in color_attachments {
                    w.u64(att.view);
                    w.u32(att.layout);
                    w.u32(att.load_op);
                    w.u32(att.store_op);
                    for word in att.clear {
                        w.u32(word);
                    }
                }
                match depth_attachment {
                    Some(att) => {
                        w.u64(att.view);
                        w.u32(att.layout);
                        w.u32(att.load_op);
                        w.u32(att.store_op);
                        w.u32(att.clear[0]);
                    }
                    None => {
                        w.u64(0);
                        w.u32(0);
                        w.u32(0);
                        w.u32(0);
                        w.u32(0);
                    }
                }
            }
            CmdRecord::EndRendering => w.u32(REC_END_RENDERING),
            CmdRecord::SetDepthTestEnable { enable } => {
                w.u32(REC_SET_DEPTH_TEST_ENABLE);
                w.u32(*enable);
            }
            CmdRecord::SetDepthWriteEnable { enable } => {
                w.u32(REC_SET_DEPTH_WRITE_ENABLE);
                w.u32(*enable);
            }
            CmdRecord::SetCullMode { cull_mode } => {
                w.u32(REC_SET_CULL_MODE);
                w.u32(*cull_mode);
            }
            CmdRecord::SetFrontFace { front_face } => {
                w.u32(REC_SET_FRONT_FACE);
                w.u32(*front_face);
            }
            CmdRecord::SetPrimitiveTopology { topology } => {
                w.u32(REC_SET_PRIMITIVE_TOPOLOGY);
                w.u32(*topology);
            }
            CmdRecord::SetDepthBounds { min, max } => {
                w.u32(REC_SET_DEPTH_BOUNDS);
                w.u32(min.to_bits());
                w.u32(max.to_bits());
            }
            CmdRecord::SetStencilOp {
                face_mask,
                fail_op,
                pass_op,
                depth_fail_op,
                compare_op,
            } => {
                w.u32(REC_SET_STENCIL_OP);
                w.u32(*face_mask);
                w.u32(*fail_op);
                w.u32(*pass_op);
                w.u32(*depth_fail_op);
                w.u32(*compare_op);
            }
            CmdRecord::SetBlendConstants { constants } => {
                w.u32(REC_SET_BLEND_CONSTANTS);
                for c in constants {
                    w.u32(c.to_bits());
                }
            }
            CmdRecord::SetLineWidth { line_width } => {
                w.u32(REC_SET_LINE_WIDTH);
                w.u32(line_width.to_bits());
            }
            CmdRecord::SetDepthBias {
                constant_factor,
                clamp,
                slope_factor,
            } => {
                w.u32(REC_SET_DEPTH_BIAS);
                w.u32(constant_factor.to_bits());
                w.u32(clamp.to_bits());
                w.u32(slope_factor.to_bits());
            }
            CmdRecord::SetStencilCompareMask {
                face_mask,
                compare_mask,
            } => {
                w.u32(REC_SET_STENCIL_COMPARE_MASK);
                w.u32(*face_mask);
                w.u32(*compare_mask);
            }
            CmdRecord::SetStencilWriteMask {
                face_mask,
                write_mask,
            } => {
                w.u32(REC_SET_STENCIL_WRITE_MASK);
                w.u32(*face_mask);
                w.u32(*write_mask);
            }
            CmdRecord::SetStencilReference {
                face_mask,
                reference,
            } => {
                w.u32(REC_SET_STENCIL_REFERENCE);
                w.u32(*face_mask);
                w.u32(*reference);
            }
            CmdRecord::SetDepthCompareOp { compare_op } => {
                w.u32(REC_SET_DEPTH_COMPARE_OP);
                w.u32(*compare_op);
            }
            CmdRecord::SetDepthBoundsTestEnable { enable } => {
                w.u32(REC_SET_DEPTH_BOUNDS_TEST_ENABLE);
                w.u32(*enable);
            }
            CmdRecord::SetDepthBiasEnable { enable } => {
                w.u32(REC_SET_DEPTH_BIAS_ENABLE);
                w.u32(*enable);
            }
            CmdRecord::SetStencilTestEnable { enable } => {
                w.u32(REC_SET_STENCIL_TEST_ENABLE);
                w.u32(*enable);
            }
            CmdRecord::BindVertexBuffers2 {
                first_binding,
                buffers,
                offsets,
                sizes,
                strides,
            } => {
                w.u32(REC_BIND_VERTEX_BUFFERS2);
                w.u32(*first_binding);
                w.u32(buffers.len() as u32);
                for i in 0..buffers.len() {
                    w.u64(buffers[i]);
                    w.u64(offsets[i]);
                    w.u64(sizes[i]);
                    w.u64(strides[i]);
                }
            }
            CmdRecord::ClearAttachments {
                attachments,
                rects,
            } => {
                w.u32(REC_CLEAR_ATTACHMENTS);
                w.u32(attachments.len() as u32);
                for att in attachments {
                    w.u32(att.aspect_mask);
                    w.u32(att.color_attachment);
                    for word in att.clear {
                        w.u32(word);
                    }
                }
                w.u32(rects.len() as u32);
                for rect in rects {
                    w.u32(rect.x as u32);
                    w.u32(rect.y as u32);
                    w.u32(rect.width);
                    w.u32(rect.height);
                    w.u32(rect.base_array_layer);
                    w.u32(rect.layer_count);
                }
            }
            CmdRecord::ClearColorImage {
                image,
                layout,
                clear,
                ranges,
            } => {
                w.u32(REC_CLEAR_COLOR_IMAGE);
                w.u64(*image);
                w.u32(*layout);
                for word in clear {
                    w.u32(*word);
                }
                w.u32(ranges.len() as u32);
                for range in ranges {
                    w.u32(range.aspect_mask);
                    w.u32(range.base_mip);
                    w.u32(range.level_count);
                    w.u32(range.base_layer);
                    w.u32(range.layer_count);
                }
            }
            CmdRecord::ClearDepthStencilImage {
                image,
                layout,
                depth,
                stencil,
                ranges,
            } => {
                w.u32(REC_CLEAR_DEPTH_STENCIL_IMAGE);
                w.u64(*image);
                w.u32(*layout);
                w.u32(depth.to_bits());
                w.u32(*stencil);
                w.u32(ranges.len() as u32);
                for range in ranges {
                    w.u32(range.aspect_mask);
                    w.u32(range.base_mip);
                    w.u32(range.level_count);
                    w.u32(range.base_layer);
                    w.u32(range.layer_count);
                }
            }
            CmdRecord::UpdateBuffer {
                buffer,
                offset,
                data,
            } => {
                w.u32(REC_UPDATE_BUFFER);
                w.u64(*buffer);
                w.u64(*offset);
                w.u32(data.len() as u32);
                w.raw(data);
            }
            CmdRecord::CopyBuffer { src, dst, regions } => {
                w.u32(REC_COPY_BUFFER);
                w.u64(*src);
                w.u64(*dst);
                w.u32(regions.len() as u32);
                for region in regions {
                    w.u64(region.src_offset);
                    w.u64(region.dst_offset);
                    w.u64(region.size);
                }
            }
            CmdRecord::CopyBufferToImage {
                buffer,
                image,
                layout,
                regions,
            } => {
                w.u32(REC_COPY_BUFFER_TO_IMAGE);
                w.u64(*buffer);
                w.u64(*image);
                w.u32(*layout);
                w.u32(regions.len() as u32);
                for region in regions {
                    w.u64(region.buffer_offset);
                    w.u32(region.buffer_row_length);
                    w.u32(region.buffer_image_height);
                    w.u32(region.x as u32);
                    w.u32(region.y as u32);
                    w.u32(region.z as u32);
                    w.u32(region.width);
                    w.u32(region.height);
                    w.u32(region.depth);
                    w.u32(region.mip);
                    w.u32(region.base_layer);
                    w.u32(region.layer_count);
                    w.u32(region.aspect);
                }
            }
            CmdRecord::CopyImage {
                src,
                dst,
                src_layout,
                dst_layout,
                regions,
            } => {
                w.u32(REC_COPY_IMAGE);
                w.u64(*src);
                w.u64(*dst);
                w.u32(*src_layout);
                w.u32(*dst_layout);
                w.u32(regions.len() as u32);
                for region in regions {
                    w.u32(region.src_x as u32);
                    w.u32(region.src_y as u32);
                    w.u32(region.src_z as u32);
                    w.u32(region.dst_x as u32);
                    w.u32(region.dst_y as u32);
                    w.u32(region.dst_z as u32);
                    w.u32(region.width);
                    w.u32(region.height);
                    w.u32(region.depth);
                    w.u32(region.src_mip);
                    w.u32(region.src_layer);
                    w.u32(region.src_aspect);
                    w.u32(region.dst_mip);
                    w.u32(region.dst_layer);
                    w.u32(region.dst_aspect);
                }
            }
            CmdRecord::BlitImage {
                src,
                dst,
                src_layout,
                dst_layout,
                filter,
                regions,
            } => {
                w.u32(REC_BLIT_IMAGE);
                w.u64(*src);
                w.u64(*dst);
                w.u32(*src_layout);
                w.u32(*dst_layout);
                w.u32(*filter);
                w.u32(regions.len() as u32);
                for region in regions {
                    w.u32(region.src_x0 as u32);
                    w.u32(region.src_y0 as u32);
                    w.u32(region.src_z0 as u32);
                    w.u32(region.src_x1 as u32);
                    w.u32(region.src_y1 as u32);
                    w.u32(region.src_z1 as u32);
                    w.u32(region.dst_x0 as u32);
                    w.u32(region.dst_y0 as u32);
                    w.u32(region.dst_z0 as u32);
                    w.u32(region.dst_x1 as u32);
                    w.u32(region.dst_y1 as u32);
                    w.u32(region.dst_z1 as u32);
                    w.u32(region.src_mip);
                    w.u32(region.src_layer);
                    w.u32(region.src_aspect);
                    w.u32(region.dst_mip);
                    w.u32(region.dst_layer);
                    w.u32(region.dst_aspect);
                }
            }
            CmdRecord::PipelineBarrier {
                src_stage,
                dst_stage,
                flags,
                memory,
                images,
            } => {
                w.u32(REC_PIPELINE_BARRIER);
                w.u64(*src_stage);
                w.u64(*dst_stage);
                w.u32(*flags);
                w.u32(memory.len() as u32);
                for m in memory {
                    w.u32(m.src_access);
                    w.u32(m.dst_access);
                }
                w.u32(images.len() as u32);
                for image in images {
                    w.u64(image.image);
                    w.u32(image.old_layout);
                    w.u32(image.new_layout);
                    w.u32(image.src_family);
                    w.u32(image.dst_family);
                    w.u32(image.src_access);
                    w.u32(image.dst_access);
                    w.u32(image.aspect);
                    w.u32(image.base_mip);
                    w.u32(image.level_count);
                    w.u32(image.base_layer);
                    w.u32(image.layer_count);
                }
            }
        }
    }

    fn decode_reply(bytes: &[u8]) -> (u16, u32, i32, Vec<u8>) {
        let header = Header::parse(bytes).unwrap();
        assert_eq!(header.magic, PROTOCOL_MAGIC);
        assert_eq!(header.version, PROTOCOL_VERSION);
        assert_eq!(header.payload_len as usize, bytes.len() - HEADER_LEN);
        let payload = &bytes[HEADER_LEN..];
        let result = i32::from_le_bytes(payload[..4].try_into().unwrap());
        (
            header.opcode & !REPLY_FLAG,
            header.request_id,
            result,
            payload[4..].to_vec(),
        )
    }

    fn authed_session() -> Session {
        Session { id: 7, authed: true }
    }

    #[test]
    fn dispatch_hello_negotiates_version_and_token() {
        let mut host = MockHost::new();
        let mut s = session();
        let outcome = dispatch(&mut host, "secret", &mut s, OP_HELLO, 1, &hello_payload("secret"));
        assert!(!outcome.close);
        let (op, rid, result, payload) = decode_reply(&outcome.reply);
        assert_eq!((op, rid, result), (OP_HELLO, 1, VK_SUCCESS));
        let mut r = Reader::new(&payload);
        assert_eq!(r.u16(), Some(PROTOCOL_VERSION));
        assert_eq!(r.u64(), Some(7));
        assert!(s.authed);
    }

    #[test]
    fn dispatch_hello_rejects_bad_token() {
        let mut host = MockHost::new();
        let mut s = session();
        let outcome = dispatch(&mut host, "secret", &mut s, OP_HELLO, 2, &hello_payload("wrong"));
        assert!(outcome.close);
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_ERROR_INITIALIZATION_FAILED);
        let mut r = Reader::new(&payload);
        assert_eq!(r.u16(), Some(0));
        assert_eq!(r.u64(), Some(0));
        assert!(!s.authed);
    }

    #[test]
    fn dispatch_hello_rejects_bad_version() {
        let mut host = MockHost::new();
        let mut s = session();
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_HELLO,
            3,
            &hello_payload_versions(2, 3, "secret"),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_ERROR_INCOMPATIBLE_DRIVER);
        assert_eq!(Reader::new(&payload).u16(), Some(0));
        assert!(!s.authed);
    }

    #[test]
    fn dispatch_requires_hello() {
        let mut host = MockHost::new();
        let mut s = session();
        let outcome = dispatch(&mut host, "secret", &mut s, OP_ENUM_PHYSICAL_DEVICES, 4, &[]);
        let (op, _, result, _) = decode_reply(&outcome.reply);
        assert_eq!((op, result), (OP_ENUM_PHYSICAL_DEVICES, VK_ERROR_INITIALIZATION_FAILED));
    }

    #[test]
    fn dispatch_instance_and_enumeration() {
        let mut host = MockHost::new();
        let mut s = authed_session();
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_INSTANCE_CREATE,
            5,
            &instance_create_payload(),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(u64::from_le_bytes(payload[..8].try_into().unwrap()), 1);
        let create = host.last_create.as_ref().unwrap();
        assert_eq!(create.api_version, pack_version(1, 3, 0));
        assert_eq!(create.app_name, b"test-app");
        assert_eq!(create.extensions, vec![b"VK_KHR_surface".to_vec()]);

        let outcome = dispatch(&mut host, "secret", &mut s, OP_ENUM_PHYSICAL_DEVICES, 6, &[]);
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let count = u32::from_le_bytes(payload[..4].try_into().unwrap());
        assert_eq!(count, 2);
        assert_eq!(u64::from_le_bytes(payload[4..12].try_into().unwrap()), 100);
        assert_eq!(u64::from_le_bytes(payload[12..20].try_into().unwrap()), 101);

        let outcome = dispatch(&mut host, "secret", &mut s, OP_INSTANCE_DESTROY, 7, &{
            let mut w = Writer::default();
            w.u64(1);
            w.buf
        });
        let (_, _, result, _) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(host.destroyed, vec![1]);
    }

    #[test]
    fn dispatch_pd_queries() {
        let mut host = MockHost::new();
        let mut s = authed_session();
        let pd_payload = {
            let mut w = Writer::default();
            w.u64(100);
            w.buf
        };
        let cases: [(u16, usize); 4] = [
            (OP_PD_PROPERTIES, PD_PROPERTIES_SIZE),
            (OP_PD_FEATURES, PD_FEATURES_SIZE),
            (OP_PD_MEMORY, PD_MEMORY_SIZE),
            (OP_PD_QUEUE_FAMILIES, 2 * QUEUE_FAMILY_PROPERTIES_SIZE),
        ];
        for (opcode, expected) in cases {
            let outcome = dispatch(&mut host, "secret", &mut s, opcode, 8, &pd_payload);
            let (op, _, result, payload) = decode_reply(&outcome.reply);
            assert_eq!((op, result), (opcode, VK_SUCCESS));
            if opcode == OP_PD_QUEUE_FAMILIES {
                let count = u32::from_le_bytes(payload[..4].try_into().unwrap());
                assert_eq!(count, 2);
                assert_eq!(payload.len() - 4, expected);
            } else {
                assert_eq!(payload.len(), expected);
            }
        }
        // Device name lives at offset 20 of VkPhysicalDeviceProperties.
        let outcome = dispatch(&mut host, "secret", &mut s, OP_PD_PROPERTIES, 9, &pd_payload);
        let (_, _, _, payload) = decode_reply(&outcome.reply);
        assert_eq!(&payload[20..38], b"Mock Vulkan Device");

        let outcome = dispatch(&mut host, "secret", &mut s, OP_PD_EXTENSIONS, 10, &pd_payload);
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(u32::from_le_bytes(payload[..4].try_into().unwrap()), 2);
        assert_eq!(&payload[4..21], b"VK_MOCK_extension");

        let outcome = dispatch(&mut host, "secret", &mut s, OP_INSTANCE_EXTENSIONS, 11, &[]);
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(u32::from_le_bytes(payload[..4].try_into().unwrap()), 1);
        assert_eq!(&payload[4..20], b"VK_MOCK_instance");
    }

    #[test]
    fn device_opcode_payloads_roundtrip() {
        let payload = device_create_payload(7, 2, 1, pack_version(1, 3, 0));
        let mut r = Reader::new(&payload);
        assert_eq!(r.u64(), Some(7));
        assert_eq!(r.u32(), Some(1)); // queue create infos
        assert_eq!(r.u32(), Some(2)); // family
        assert_eq!(r.u32(), Some(1)); // queue count
        assert_eq!(r.u32(), Some(1.0f32.to_bits())); // priority
        assert_eq!(r.u32(), Some(pack_version(1, 3, 0)));
        assert_eq!(r.u32(), Some(0)); // enabled extensions
        assert_eq!(r.u32(), Some(0)); // feature chain
        assert_eq!(r.remaining(), 0);
        assert_eq!(r.u64(), None);

        let mut w = Writer::default();
        w.u64(0xdead_beef);
        assert_eq!(Reader::new(&w.buf).u64(), Some(0xdead_beef));
    }

    #[test]
    fn dispatch_device_create_and_destroy() {
        let mut host = MockHost::new();
        let mut s = authed_session();

        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_DEVICE_CREATE,
            20,
            &device_create_payload(100, 0, 1, pack_version(1, 3, 0)),
        );
        let (op, rid, result, payload) = decode_reply(&outcome.reply);
        assert_eq!((op, rid, result), (OP_DEVICE_CREATE, 20, VK_SUCCESS));
        assert_eq!(u64::from_le_bytes(payload[..8].try_into().unwrap()), 1);
        let req = host.last_device_create.as_ref().unwrap();
        assert_eq!(
            req,
            &DeviceCreateRequest {
                pd: 100,
                queues: vec![QueueCreateInfo {
                    family_index: 0,
                    queue_count: 1,
                    priorities: vec![1.0f32.to_bits()],
                }],
                api_version: pack_version(1, 3, 0),
                extensions: Vec::new(),
                features: Vec::new(),
            }
        );

        // Unknown physical device: host error, connection stays open.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_DEVICE_CREATE,
            21,
            &device_create_payload(999, 0, 1, 0),
        );
        let (_, _, result, _) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_ERROR_INITIALIZATION_FAILED);
        assert!(!outcome.close);

        // More queues than the host family provides are clamped, not rejected.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_DEVICE_CREATE,
            22,
            &device_create_payload_queues(100, &[(0, 5), (1, 2)], 0),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let clamped_device = u64::from_le_bytes(payload[..8].try_into().unwrap());
        let req = host.last_device_create.as_ref().unwrap();
        assert_eq!(req.queues.len(), 2);
        // Mock family 0 and 1 both expose a single queue.
        assert_eq!(req.queues[0].queue_count, 1);
        assert_eq!(req.queues[1].queue_count, 1);
        assert_eq!(req.queues[0].priorities, vec![1.0f32.to_bits()]);
        let mut w = Writer::default();
        w.u64(clamped_device);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_DEVICE_DESTROY, 23, &w.buf);
        let (_, _, result, _) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);

        // Unknown queue family: rejected before the host is asked.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_DEVICE_CREATE,
            24,
            &device_create_payload(100, 2, 1, 0),
        );
        let (_, _, result, _) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_ERROR_INITIALIZATION_FAILED);

        // Truncated payload: error reply, then the connection closes.
        let outcome = dispatch(&mut host, "secret", &mut s, OP_DEVICE_CREATE, 25, &[1, 2, 3]);
        assert!(outcome.close);

        let mut w = Writer::default();
        w.u64(1);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_DEVICE_DESTROY, 26, &w.buf);
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        assert!(payload.is_empty());
        assert!(host.devices.is_empty());
        assert_eq!(host.destroyed_devices, vec![2, 1]);

        // Destroying an unknown handle fails.
        let outcome = dispatch(&mut host, "secret", &mut s, OP_DEVICE_DESTROY, 27, &w.buf);
        let (_, _, result, _) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_ERROR_INITIALIZATION_FAILED);

        let outcome = dispatch(&mut host, "secret", &mut s, OP_DEVICE_DESTROY, 28, &[0]);
        assert!(outcome.close);
    }

    #[test]
    fn device_create_parses_multiple_queue_infos() {
        let payload = device_create_payload_queues(9, &[(0, 2), (3, 1)], pack_version(1, 3, 0));
        let req = parse_device_create(&payload).unwrap();
        assert_eq!(req.pd, 9);
        assert_eq!(req.queues.len(), 2);
        assert_eq!(
            req.queues[0],
            QueueCreateInfo {
                family_index: 0,
                queue_count: 2,
                priorities: vec![1.0f32.to_bits(); 2],
            }
        );
        assert_eq!(
            req.queues[1],
            QueueCreateInfo {
                family_index: 3,
                queue_count: 1,
                priorities: vec![1.0f32.to_bits()],
            }
        );
        // More create infos than the protocol cap are rejected.
        let many: Vec<(u32, u32)> = (0..=MAX_QUEUE_CREATE_INFOS as u32).map(|i| (i, 1)).collect();
        assert!(parse_device_create(&device_create_payload_queues(9, &many, 0)).is_none());
    }

    #[test]
    fn normalize_queue_infos_clamps_to_family_queue_count() {
        let families = queue_families_blob(&[(0x7, 4), (0x2, 1)]);
        let requested = [
            QueueCreateInfo {
                family_index: 0,
                queue_count: 9,
                priorities: vec![0.5f32.to_bits(); 9],
            },
            QueueCreateInfo {
                family_index: 1,
                queue_count: 0,
                priorities: vec![],
            },
        ];
        let out = normalize_queue_infos(&families, &requested).unwrap();
        assert_eq!(out[0].queue_count, 4);
        assert_eq!(out[0].priorities.len(), 4);
        // A zero count is treated as one, with the default priority.
        assert_eq!(out[1].queue_count, 1);
        assert_eq!(out[1].priorities, vec![1.0f32.to_bits()]);

        // Priorities outside [0, 1] are clamped.
        let req = [QueueCreateInfo {
            family_index: 0,
            queue_count: 1,
            priorities: vec![5.0f32.to_bits()],
        }];
        assert_eq!(
            normalize_queue_infos(&families, &req).unwrap()[0].priorities,
            vec![1.0f32.to_bits()]
        );

        // Unknown family index is an error.
        let bad = [QueueCreateInfo {
            family_index: 2,
            queue_count: 1,
            priorities: vec![0],
        }];
        assert_eq!(
            normalize_queue_infos(&families, &bad),
            Err(VK_ERROR_INITIALIZATION_FAILED)
        );
    }

    #[test]
    fn intersect_feature_chain_keeps_only_supported_bits() {
        let requested = feature_entry(VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, &[1, 1, 64]);
        let supported = feature_entry(VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, &[1, 0, 32]);
        let out = intersect_feature_chain(&[requested], &[supported]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].s_type, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2);
        let words: Vec<u32> = out[0].data[16..]
            .chunks_exact(4)
            .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
            .collect();
        // Supported boolean kept, unsupported one cleared, numeric limit
        // reduced to what the host offers.
        assert_eq!(words, vec![1, 0, 32]);

        // Without a supported entry every feature bit is cleared.
        let requested = feature_entry(VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, &[1, 1]);
        let out = intersect_feature_chain(&[requested], &[]);
        assert_eq!(&out[0].data[16..], &[0u8; 8]);
    }

    #[test]
    fn dispatch_device_create_returns_supported_features() {
        let mut host = MockHost::new();
        let mut s = authed_session();
        host.supported_features = vec![feature_entry(
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
            &[1, 0, 32],
        )];
        let requested = feature_entry(VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, &[1, 1, 64]);
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_DEVICE_CREATE,
            1,
            &device_create_payload_features(100, &[(0, 1)], 0, &[requested]),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let mut r = Reader::new(&payload);
        assert_eq!(r.u64(), Some(1));
        let chain = r.chain().unwrap();
        assert_eq!(chain.len(), 1);
        let words: Vec<u32> = chain[0].data[16..]
            .chunks_exact(4)
            .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
            .collect();
        assert_eq!(words, vec![1, 0, 32]);
    }

    #[test]
    fn memory_and_buffer_opcode_payloads_roundtrip() {
        let payload = memory_allocate_payload(0x11, 0x2222_3333, 5);
        let mut r = Reader::new(&payload);
        assert_eq!(r.u64(), Some(0x11));
        assert_eq!(r.u64(), Some(0x2222_3333));
        assert_eq!(r.u32(), Some(5));
        assert_eq!(r.remaining(), 0);

        let payload = u64_payload(0x1234_5678_9abc_def0);
        let mut r = Reader::new(&payload);
        assert_eq!(r.u64(), Some(0x1234_5678_9abc_def0));
        assert_eq!(r.remaining(), 0);

        let payload = buffer_create_payload(1, 2, 0x1000, 0x2000, 0x23);
        let mut r = Reader::new(&payload);
        assert_eq!(r.u64(), Some(1));
        assert_eq!(r.u64(), Some(2));
        assert_eq!(r.u64(), Some(0x1000));
        assert_eq!(r.u64(), Some(0x2000));
        assert_eq!(r.u32(), Some(0x23));
        assert_eq!(r.remaining(), 0);

        let payload = buffer_write_payload(7, 16, b"abcd");
        let mut r = Reader::new(&payload);
        assert_eq!(r.u64(), Some(7));
        assert_eq!(r.u64(), Some(16));
        assert_eq!(r.u32(), Some(4));
        assert_eq!(r.bytes(4), Some(&b"abcd"[..]));
        assert_eq!(r.remaining(), 0);

        let payload = buffer_read_payload(7, 16, 4);
        let mut r = Reader::new(&payload);
        assert_eq!(r.u64(), Some(7));
        assert_eq!(r.u64(), Some(16));
        assert_eq!(r.u32(), Some(4));
        assert_eq!(r.remaining(), 0);

        let payload = fill_payload(9, 32, 64, 0xaabb_ccdd);
        let mut r = Reader::new(&payload);
        assert_eq!(r.u64(), Some(9));
        assert_eq!(r.u64(), Some(32));
        assert_eq!(r.u64(), Some(64));
        assert_eq!(r.u32(), Some(0xaabb_ccdd));
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn dispatch_memory_and_buffer_lifecycle() {
        let mut host = MockHost::new();
        host.register_device(1);
        let mut s = authed_session();

        // MEMORY_ALLOCATE -> handle.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_MEMORY_ALLOCATE,
            30,
            &memory_allocate_payload(1, 4096, 0),
        );
        let (op, rid, result, payload) = decode_reply(&outcome.reply);
        assert_eq!((op, rid, result), (OP_MEMORY_ALLOCATE, 30, VK_SUCCESS));
        let memory = u64::from_le_bytes(payload[..8].try_into().unwrap());
        assert_eq!(memory, 1);

        // MEMORY_QUERY reports size/type/map offset.
        let outcome = dispatch(&mut host, "secret", &mut s, OP_MEMORY_QUERY, 31, &u64_payload(memory));
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(u64::from_le_bytes(payload[..8].try_into().unwrap()), 4096);
        assert_eq!(u32::from_le_bytes(payload[8..12].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(payload[12..16].try_into().unwrap()), 0);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_MEMORY_QUERY, 32, &u64_payload(99));
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);

        // Unknown memory type / unknown device / truncated payload.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_MEMORY_ALLOCATE,
            33,
            &memory_allocate_payload(1, 4096, 7),
        );
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_FEATURE_NOT_PRESENT);
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_MEMORY_ALLOCATE,
            34,
            &memory_allocate_payload(9, 4096, 0),
        );
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_MEMORY_ALLOCATE, 35, &[0u8; 19]);
        assert!(outcome.close);

        // BUFFER_CREATE -> handle.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_BUFFER_CREATE,
            36,
            &buffer_create_payload(1, memory, 0, 4096, 0x23),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let buffer = u64::from_le_bytes(payload[..8].try_into().unwrap());
        assert_eq!(buffer, 1);

        // Out-of-bounds and unknown-memory creates fail.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_BUFFER_CREATE,
            37,
            &buffer_create_payload(1, memory, 4096, 4096, 0x23),
        );
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_BUFFER_CREATE,
            38,
            &buffer_create_payload(1, 99, 0, 16, 0x23),
        );
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);

        // BUFFER_WRITE / BUFFER_READ roundtrip.
        let data = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_BUFFER_WRITE,
            39,
            &buffer_write_payload(buffer, 64, &data),
        );
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_BUFFER_READ,
            40,
            &buffer_read_payload(buffer, 64, 8),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(payload, data);

        // Bounds error and a length that overruns the frame.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_BUFFER_WRITE,
            41,
            &buffer_write_payload(buffer, 4092, &data),
        );
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);
        let mut w = Writer::default();
        w.u64(buffer);
        w.u64(0);
        w.u32(8);
        w.raw(&[1, 2]);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_BUFFER_WRITE, 42, &w.buf);
        assert!(outcome.close);

        // FILL_AND_WAIT then read the pattern back.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_FILL_AND_WAIT,
            43,
            &fill_payload(buffer, 0, 4096, 0x1122_3344),
        );
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_BUFFER_READ,
            44,
            &buffer_read_payload(buffer, 0, 8),
        );
        let (_, _, _, payload) = decode_reply(&outcome.reply);
        assert_eq!(payload, [0x44, 0x33, 0x22, 0x11, 0x44, 0x33, 0x22, 0x11]);

        // Unaligned / out-of-bounds fills fail.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_FILL_AND_WAIT,
            45,
            &fill_payload(buffer, 2, 4, 0),
        );
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_FILL_AND_WAIT,
            46,
            &fill_payload(buffer, 4096, 4096, 0),
        );
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);

        // Destroy lifecycle.
        let outcome = dispatch(&mut host, "secret", &mut s, OP_BUFFER_DESTROY, 47, &u64_payload(buffer));
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_BUFFER_DESTROY, 48, &u64_payload(buffer));
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_MEMORY_FREE, 49, &u64_payload(memory));
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_MEMORY_FREE, 50, &u64_payload(memory));
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);
    }

    #[test]
    fn cmd_record_stream_roundtrips() {
        let records = vec![
            CmdRecord::BeginRenderPass {
                render_pass: 3,
                framebuffer: 4,
                x: 1,
                y: 2,
                width: 64,
                height: 48,
                clears: vec![[0x3e80_0000, 0x3f00_0000, 0x3f40_0000, 0x3f80_0000]],
            },
            CmdRecord::BindPipeline { pipeline: 5 },
            CmdRecord::SetViewport {
                x: 0.5,
                y: 1.5,
                width: 64.0,
                height: 64.0,
                min_depth: 0.0,
                max_depth: 1.0,
            },
            CmdRecord::SetScissor {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            CmdRecord::Draw {
                vertex_count: 3,
                instance_count: 1,
                first_vertex: 0,
                first_instance: 0,
            },
            CmdRecord::CopyImageToBuffer {
                image: 1,
                buffer: 2,
                buffer_offset: 16,
                image_x: 0,
                image_y: 0,
                width: 64,
                height: 64,
                mip: 0,
                layer: 0,
                layout: 6,
            },
            CmdRecord::SetDepthTestEnable { enable: 1 },
            CmdRecord::SetDepthWriteEnable { enable: 0 },
            CmdRecord::SetCullMode { cull_mode: 2 },
            CmdRecord::SetFrontFace { front_face: 1 },
            CmdRecord::SetPrimitiveTopology { topology: 4 },
            CmdRecord::SetDepthBounds {
                min: 0.25,
                max: 0.75,
            },
            CmdRecord::SetStencilOp {
                face_mask: 3,
                fail_op: 1,
                pass_op: 2,
                depth_fail_op: 3,
                compare_op: 4,
            },
            CmdRecord::SetBlendConstants {
                constants: [0.5, 0.25, 0.125, 1.0],
            },
            CmdRecord::SetLineWidth { line_width: 3.0 },
            CmdRecord::SetDepthBias {
                constant_factor: 1.5,
                clamp: 0.25,
                slope_factor: 2.0,
            },
            CmdRecord::SetStencilCompareMask {
                face_mask: 3,
                compare_mask: 0xff,
            },
            CmdRecord::SetStencilWriteMask {
                face_mask: 3,
                write_mask: 0x7f,
            },
            CmdRecord::SetStencilReference {
                face_mask: 3,
                reference: 9,
            },
            CmdRecord::SetDepthCompareOp { compare_op: 1 },
            CmdRecord::SetDepthBoundsTestEnable { enable: 1 },
            CmdRecord::SetDepthBiasEnable { enable: 1 },
            CmdRecord::SetStencilTestEnable { enable: 1 },
            CmdRecord::BindVertexBuffers2 {
                first_binding: 1,
                buffers: vec![7, 8],
                offsets: vec![0, 16],
                sizes: vec![64, 32],
                strides: vec![32, 16],
            },
            CmdRecord::ClearAttachments {
                attachments: vec![ClearAttachment {
                    aspect_mask: 2,
                    color_attachment: 0,
                    clear: [0x3f80_0000, 0, 0, 0],
                }],
                rects: vec![ClearRect {
                    x: 1,
                    y: 2,
                    width: 32,
                    height: 24,
                    base_array_layer: 0,
                    layer_count: 1,
                }],
            },
            CmdRecord::ClearColorImage {
                image: 3,
                layout: 2,
                clear: [0, 0x3f80_0000, 0, 0x3f80_0000],
                ranges: vec![ImageSubresourceRange {
                    aspect_mask: 1,
                    base_mip: 0,
                    level_count: 1,
                    base_layer: 0,
                    layer_count: 1,
                }],
            },
            CmdRecord::ClearDepthStencilImage {
                image: 4,
                layout: 2,
                depth: 1.0,
                stencil: 3,
                ranges: vec![ImageSubresourceRange {
                    aspect_mask: 2,
                    base_mip: 0,
                    level_count: 1,
                    base_layer: 0,
                    layer_count: 1,
                }],
            },
            CmdRecord::EndRenderPass,
        ];
        let mut w = Writer::default();
        w.u32(records.len() as u32);
        for record in &records {
            write_record(&mut w, record);
        }
        let mut r = Reader::new(&w.buf);
        assert_eq!(parse_cmd_records(&mut r), Some(records));
        assert_eq!(r.remaining(), 0);

        // Unknown record type.
        let mut w = Writer::default();
        w.u32(1);
        w.u32(99);
        assert_eq!(parse_cmd_records(&mut Reader::new(&w.buf)), None);

        // Truncated record body.
        let mut w = Writer::default();
        w.u32(1);
        w.u32(REC_DRAW);
        w.u32(3);
        assert_eq!(parse_cmd_records(&mut Reader::new(&w.buf)), None);
    }

    #[test]
    fn cmd_records_transfer_roundtrip() {
        let records = vec![
            CmdRecord::UpdateBuffer {
                buffer: 6,
                offset: 16,
                data: vec![1, 2, 3, 4, 5, 6, 7, 8],
            },
            CmdRecord::CopyBuffer {
                src: 1,
                dst: 2,
                regions: vec![
                    BufferCopyRegion {
                        src_offset: 0,
                        dst_offset: 8,
                        size: 16,
                    },
                    BufferCopyRegion {
                        src_offset: 32,
                        dst_offset: 40,
                        size: 8,
                    },
                ],
            },
            CmdRecord::CopyBufferToImage {
                buffer: 3,
                image: 4,
                layout: 7,
                regions: vec![BufferImageRegion {
                    buffer_offset: 0,
                    buffer_row_length: 64,
                    buffer_image_height: 0,
                    x: 1,
                    y: 2,
                    z: 0,
                    width: 32,
                    height: 24,
                    depth: 1,
                    mip: 0,
                    base_layer: 0,
                    layer_count: 1,
                    aspect: 1,
                }],
            },
            CmdRecord::CopyImage {
                src: 4,
                dst: 5,
                src_layout: 6,
                dst_layout: 2,
                regions: vec![ImageCopyRegion {
                    src_x: 0,
                    src_y: 0,
                    src_z: 0,
                    dst_x: 3,
                    dst_y: 4,
                    dst_z: 0,
                    width: 16,
                    height: 8,
                    depth: 1,
                    src_mip: 0,
                    src_layer: 0,
                    src_aspect: 1,
                    dst_mip: 0,
                    dst_layer: 1,
                    dst_aspect: 1,
                }],
            },
            CmdRecord::PipelineBarrier {
                src_stage: 0x1000,
                dst_stage: 0x400,
                flags: 0,
                memory: vec![MemoryBarrierRecord {
                    src_access: 0x100,
                    dst_access: 0x800,
                }],
                images: vec![ImageBarrierRecord {
                    image: 4,
                    old_layout: 1,
                    new_layout: 6,
                    src_family: 0,
                    dst_family: 0,
                    src_access: 0x100,
                    dst_access: 0x800,
                    aspect: 1,
                    base_mip: 0,
                    level_count: 1,
                    base_layer: 0,
                    layer_count: 1,
                }],
            },
            CmdRecord::BlitImage {
                src: 4,
                dst: 5,
                src_layout: 2,
                dst_layout: 6,
                filter: 1,
                regions: vec![ImageBlitRegion {
                    src_x0: 0,
                    src_y0: 0,
                    src_z0: 0,
                    src_x1: 32,
                    src_y1: 32,
                    src_z1: 1,
                    dst_x0: 5,
                    dst_y0: 6,
                    dst_z0: 0,
                    dst_x1: 64,
                    dst_y1: 64,
                    dst_z1: 1,
                    src_mip: 0,
                    src_layer: 0,
                    src_aspect: 1,
                    dst_mip: 0,
                    dst_layer: 0,
                    dst_aspect: 1,
                }],
            },
        ];
        let mut w = Writer::default();
        w.u32(records.len() as u32);
        for record in &records {
            write_record(&mut w, record);
        }
        let mut r = Reader::new(&w.buf);
        assert_eq!(parse_cmd_records(&mut r), Some(records));
        assert_eq!(r.remaining(), 0);

        // A zero-sized update-buffer record is malformed.
        let mut w = Writer::default();
        w.u32(1);
        w.u32(REC_UPDATE_BUFFER);
        w.u64(6);
        w.u64(0);
        w.u32(0);
        assert_eq!(parse_cmd_records(&mut Reader::new(&w.buf)), None);
    }

    #[test]
    fn dispatch_m2b_render_objects_and_submit() {
        let mut host = MockHost::new();
        host.register_device(1);
        let mut s = authed_session();

        // Memory for the image and the readback buffer.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_MEMORY_ALLOCATE,
            60,
            &memory_allocate_payload(1, 64 * 64 * 4, 0),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let memory = u64::from_le_bytes(payload[..8].try_into().unwrap());

        // Image create reports the host requirements.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_IMAGE_CREATE,
            61,
            &image_create_payload(1),
        );
        let (op, rid, result, payload) = decode_reply(&outcome.reply);
        assert_eq!((op, rid, result), (OP_IMAGE_CREATE, 61, VK_SUCCESS));
        assert_eq!(payload.len(), 8 + 8 + 8 + 4);
        let image = u64::from_le_bytes(payload[..8].try_into().unwrap());
        assert_eq!(u64::from_le_bytes(payload[8..16].try_into().unwrap()), 64 * 64 * 4);
        assert_eq!(u64::from_le_bytes(payload[16..24].try_into().unwrap()), 64);
        assert_eq!(u32::from_le_bytes(payload[24..28].try_into().unwrap()), 1);

        // Bad device / truncated payload.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_IMAGE_CREATE,
            62,
            &image_create_payload(9),
        );
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_IMAGE_CREATE, 63, &[0u8; 7]);
        assert!(outcome.close);

        // Bind to memory, then a duplicate bind fails.
        let mut w = Writer::default();
        w.u64(image);
        w.u64(memory);
        w.u64(0);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_IMAGE_BIND, 64, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_IMAGE_BIND, 65, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);

        // Image view.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_IMAGE_VIEW_CREATE,
            66,
            &image_view_create_payload(image),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let view = u64::from_le_bytes(payload[..8].try_into().unwrap());

        // Render pass, framebuffer.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_RENDER_PASS_CREATE,
            67,
            &render_pass_create_payload(1),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let render_pass = u64::from_le_bytes(payload[..8].try_into().unwrap());
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_FRAMEBUFFER_CREATE,
            68,
            &framebuffer_create_payload(1, render_pass, view),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let framebuffer = u64::from_le_bytes(payload[..8].try_into().unwrap());

        // Shader module (8 SPIR-V words), layout, pipeline.
        let code: [u32; 8] = [0x0723_0203, 0x0001_0000, 0, 9, 0, 0x0001_0011, 1, 0];
        let mut w = Writer::default();
        w.u64(1);
        w.u32((code.len() * 4) as u32);
        for word in code {
            w.u32(word);
        }
        let outcome = dispatch(&mut host, "secret", &mut s, OP_SHADER_CREATE, 69, &w.buf);
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let shader = u64::from_le_bytes(payload[..8].try_into().unwrap());
        // Code length must be a multiple of 4.
        let mut w = Writer::default();
        w.u64(1);
        w.u32(3);
        w.raw(&[1, 2, 3]);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_SHADER_CREATE, 70, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);

        // Pipeline layout: device, no set layouts, no push-constant ranges.
        let mut w = Writer::default();
        w.u64(1);
        w.u32(0);
        w.u32(0);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_PIPELINE_LAYOUT_CREATE, 71, &w.buf);
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let layout = u64::from_le_bytes(payload[..8].try_into().unwrap());

        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_PIPELINE_CREATE,
            72,
            &pipeline_create_payload(1, layout, render_pass, shader),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let pipeline = u64::from_le_bytes(payload[..8].try_into().unwrap());
        let create = host.last_pipeline_create.clone().unwrap();
        assert_eq!(create.topology, 3);
        assert_eq!(create.blends[0].write_mask, 0xf);
        assert_eq!(create.samples, 1);

        // Fence, then one submit carrying a full command stream.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_FENCE_CREATE,
            73,
            &fence_create_payload(1),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let fence = u64::from_le_bytes(payload[..8].try_into().unwrap());

        let records = vec![
            CmdRecord::BeginRenderPass {
                render_pass,
                framebuffer,
                x: 0,
                y: 0,
                width: 64,
                height: 64,
                clears: vec![[0, 0, 0, 0x3f80_0000]],
            },
            CmdRecord::BindPipeline { pipeline },
            CmdRecord::SetViewport {
                x: 0.0,
                y: 0.0,
                width: 64.0,
                height: 64.0,
                min_depth: 0.0,
                max_depth: 1.0,
            },
            CmdRecord::SetScissor {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            CmdRecord::Draw {
                vertex_count: 3,
                instance_count: 1,
                first_vertex: 0,
                first_instance: 0,
            },
            CmdRecord::EndRenderPass,
            CmdRecord::CopyImageToBuffer {
                image,
                buffer: 0,
                buffer_offset: 0,
                image_x: 0,
                image_y: 0,
                width: 64,
                height: 64,
                mip: 0,
                layer: 0,
                layout: 6,
            },
        ];
        let mut stream = Writer::default();
        stream.u32(records.len() as u32);
        for record in &records {
            write_record(&mut stream, record);
        }
        let mut w = Writer::default();
        w.u64(1);
        w.u64(fence);
        w.raw(&stream.buf);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_CMD_EXECUTE, 74, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        assert_eq!(host.last_cmd_execute, Some((1, fence, records)));

        // Truncated command stream: error reply, then the connection closes.
        let mut w = Writer::default();
        w.u64(1);
        w.u64(fence);
        w.u32(1);
        w.u32(REC_DRAW);
        w.u32(3);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_CMD_EXECUTE, 75, &w.buf);
        assert!(outcome.close);

        // Fence wait/reset, then destroy everything in reverse order.
        let mut w = Writer::default();
        w.u64(fence);
        w.u64(u64::MAX);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_FENCE_WAIT, 76, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_FENCE_RESET, 77, &u64_payload(fence));
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);

        for (id, opcode, payload) in [
            (78, OP_PIPELINE_DESTROY, u64_payload(pipeline)),
            (79, OP_PIPELINE_LAYOUT_DESTROY, u64_payload(layout)),
            (80, OP_SHADER_DESTROY, u64_payload(shader)),
            (81, OP_FENCE_DESTROY, u64_payload(fence)),
            (82, OP_FRAMEBUFFER_DESTROY, u64_payload(framebuffer)),
            (83, OP_IMAGE_VIEW_DESTROY, u64_payload(view)),
            (84, OP_RENDER_PASS_DESTROY, u64_payload(render_pass)),
            (85, OP_IMAGE_DESTROY, u64_payload(image)),
            (86, OP_MEMORY_FREE, u64_payload(memory)),
        ] {
            let outcome = dispatch(&mut host, "secret", &mut s, opcode, id, &payload);
            assert_eq!(
                decode_reply(&outcome.reply).2,
                VK_SUCCESS,
                "opcode {opcode} failed"
            );
        }
        // Destroying the same handles again fails cleanly.
        let outcome = dispatch(&mut host, "secret", &mut s, OP_IMAGE_DESTROY, 87, &u64_payload(image));
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);
    }

    /// M4 daemon side: 1..4 attachment render passes/framebuffers and the
    /// dynamic-state records of the command stream.
    #[test]
    fn dispatch_m4_multi_attachment_and_dynamic_state() {
        let mut host = MockHost::new();
        host.register_device(1);
        let mut s = authed_session();

        let view0 = mock_view(&mut host);
        let view1 = mock_view(&mut host);

        // Two-attachment render pass.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_RENDER_PASS_CREATE,
            90,
            &render_pass_create_payload_n(1, 2),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let render_pass = u64::from_le_bytes(payload[..8].try_into().unwrap());

        // Two-attachment framebuffer.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_FRAMEBUFFER_CREATE,
            91,
            &framebuffer_create_payload_n(1, render_pass, &[view0, view1]),
        );
        let (_, _, result, _) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);

        // Unknown attachment view is rejected.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_FRAMEBUFFER_CREATE,
            92,
            &framebuffer_create_payload_n(1, render_pass, &[view0, 999]),
        );
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);

        // More than five attachments (4 color + depth) is rejected by the
        // daemon at the protocol boundary.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_RENDER_PASS_CREATE,
            93,
            &render_pass_create_payload_n(1, 6),
        );
        assert!(outcome.close);

        // Every new record survives the wire roundtrip and reaches the host.
        let records = vec![
            CmdRecord::SetDepthTestEnable { enable: 1 },
            CmdRecord::SetDepthWriteEnable { enable: 0 },
            CmdRecord::SetCullMode { cull_mode: 2 },
            CmdRecord::SetFrontFace { front_face: 1 },
            CmdRecord::SetPrimitiveTopology { topology: 4 },
            CmdRecord::SetDepthBounds {
                min: 0.25,
                max: 0.75,
            },
            CmdRecord::SetStencilOp {
                face_mask: 3,
                fail_op: 1,
                pass_op: 2,
                depth_fail_op: 3,
                compare_op: 4,
            },
            CmdRecord::SetBlendConstants {
                constants: [0.1, 0.2, 0.3, 0.4],
            },
            CmdRecord::SetLineWidth { line_width: 2.5 },
            CmdRecord::SetDepthBias {
                constant_factor: 1.25,
                clamp: 0.5,
                slope_factor: 1.75,
            },
            CmdRecord::SetStencilCompareMask {
                face_mask: 3,
                compare_mask: 0xff,
            },
            CmdRecord::SetStencilWriteMask {
                face_mask: 3,
                write_mask: 0x7f,
            },
            CmdRecord::SetStencilReference {
                face_mask: 3,
                reference: 42,
            },
            CmdRecord::SetDepthCompareOp { compare_op: 1 },
            CmdRecord::SetDepthBoundsTestEnable { enable: 1 },
            CmdRecord::SetDepthBiasEnable { enable: 1 },
            CmdRecord::SetStencilTestEnable { enable: 1 },
            CmdRecord::BindVertexBuffers2 {
                first_binding: 1,
                buffers: vec![7, 8],
                offsets: vec![0, 16],
                sizes: vec![64, 32],
                strides: vec![32, 16],
            },
            CmdRecord::ClearAttachments {
                attachments: vec![ClearAttachment {
                    aspect_mask: 1,
                    color_attachment: 0,
                    clear: [0, 0, 0, 0x3f80_0000],
                }],
                rects: vec![ClearRect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64,
                    base_array_layer: 0,
                    layer_count: 1,
                }],
            },
            CmdRecord::ClearColorImage {
                image: 7,
                layout: 6,
                clear: [0x3f80_0000, 0, 0, 0x3f80_0000],
                ranges: vec![ImageSubresourceRange {
                    aspect_mask: 1,
                    base_mip: 0,
                    level_count: 1,
                    base_layer: 0,
                    layer_count: 1,
                }],
            },
            CmdRecord::ClearDepthStencilImage {
                image: 8,
                layout: 6,
                depth: 0.5,
                stencil: 0,
                ranges: vec![ImageSubresourceRange {
                    aspect_mask: 2,
                    base_mip: 0,
                    level_count: 1,
                    base_layer: 0,
                    layer_count: 1,
                }],
            },
        ];
        let mut stream = Writer::default();
        stream.u32(records.len() as u32);
        for record in &records {
            write_record(&mut stream, record);
        }
        let mut w = Writer::default();
        w.u64(1);
        w.u64(0);
        w.raw(&stream.buf);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_CMD_EXECUTE, 94, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        assert_eq!(host.last_cmd_execute, Some((1, 0, records)));

        // A truncated BindVertexBuffers2 body closes the connection.
        let mut w = Writer::default();
        w.u64(1);
        w.u64(0);
        w.u32(1);
        w.u32(REC_BIND_VERTEX_BUFFERS2);
        w.u32(0);
        w.u32(1);
        w.u64(7);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_CMD_EXECUTE, 95, &w.buf);
        assert!(outcome.close);
    }

    /// M4 pipeline create against a dynamic rendering target (renderPass 0).
    #[test]
    fn dispatch_m4_dynamic_rendering_pipeline() {
        let mut host = MockHost::new();
        host.register_device(1);
        let mut s = authed_session();

        let code: [u32; 8] = [0x0723_0203, 0x0001_0000, 0, 9, 0, 0x0001_0011, 1, 0];
        let mut w = Writer::default();
        w.u64(1);
        w.u32((code.len() * 4) as u32);
        for word in code {
            w.u32(word);
        }
        let outcome = dispatch(&mut host, "secret", &mut s, OP_SHADER_CREATE, 96, &w.buf);
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let shader = u64::from_le_bytes(payload[..8].try_into().unwrap());

        let mut w = Writer::default();
        w.u64(1);
        w.u32(0);
        w.u32(0);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_PIPELINE_LAYOUT_CREATE, 97, &w.buf);
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let layout = u64::from_le_bytes(payload[..8].try_into().unwrap());

        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_PIPELINE_CREATE,
            98,
            &pipeline_create_payload(1, layout, 0, shader),
        );
        let (_, _, result, _) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let create = host.last_pipeline_create.clone().unwrap();
        assert_eq!(create.render_pass, 0);
        assert_eq!(create.color_formats, vec![37]);
        assert_eq!(create.geom, 0);
        assert_eq!(create.dynamic_states, vec![0, 1]);

        // Same pipeline with a specialization constant on the vertex stage.
        let mut payload = pipeline_create_payload(1, layout, 0, shader);
        // drop the three empty spec stages and the empty viewport/scissor
        payload.truncate(payload.len() - 32);
        let mut w = Writer::default();
        w.raw(&payload);
        w.u32(1); // vertex map entry count
        w.u32(7); // constant id
        w.u32(0); // offset
        w.u32(4); // size
        w.u32(4); // data size
        w.u32(0x3f80_0000);
        w.u32(0); // fragment entries
        w.u32(0); // fragment data
        w.u32(0); // geometry entries
        w.u32(0); // geometry data
        w.u32(0); // viewport count
        w.u32(0); // scissor count
        let outcome = dispatch(&mut host, "secret", &mut s, OP_PIPELINE_CREATE, 99, &w.buf);
        let (_, _, result, _) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let create = host.last_pipeline_create.clone().unwrap();
        assert_eq!(create.spec[0].entries, vec![(7, 0, 4)]);
        assert_eq!(create.spec[0].data, 0x3f80_0000u32.to_le_bytes().to_vec());
        assert!(create.spec[1].entries.is_empty());
        assert!(create.spec[2].data.is_empty());

        // Static viewport/scissor rectangles travel with the pipeline.
        let viewport = (
            0.0f32.to_bits(),
            0.0f32.to_bits(),
            320.0f32.to_bits(),
            240.0f32.to_bits(),
            0.0f32.to_bits(),
            1.0f32.to_bits(),
        );
        let scissor = (0, 0, 320, 240);
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_PIPELINE_CREATE,
            100,
            &pipeline_create_payload_vp(1, layout, 0, shader, &[viewport], &[scissor]),
        );
        let (_, _, result, _) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let create = host.last_pipeline_create.clone().unwrap();
        assert_eq!(create.viewports, vec![viewport]);
        assert_eq!(create.scissors, vec![scissor]);
    }

    /// Classic render pass with a depth attachment: the subpass gets a depth
    /// reference and the attachment keeps its stencil ops.
    #[test]
    fn dispatch_render_pass_with_depth_attachment() {
        let mut host = MockHost::new();
        host.register_device(1);
        let mut s = authed_session();

        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_RENDER_PASS_CREATE,
            200,
            &render_pass_create_payload_depth(1),
        );
        let (_, _, result, _) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let create = host.last_render_pass_create.clone().unwrap();
        assert_eq!(create.attachments.len(), 2);
        assert_eq!(create.attachments[0].format, 37);
        assert_eq!(create.attachments[1].format, 126);
        assert_eq!(create.attachments[1].final_layout, 2);
        assert_eq!(create.depth_attachment, Some(1));
        assert_eq!(create.depth_layout, 3);

        // A depth index outside the attachment list is malformed.
        let mut payload = render_pass_create_payload_depth(1);
        let len = payload.len();
        payload[len - 8..len - 4].copy_from_slice(&7u32.to_le_bytes());
        let outcome = dispatch(&mut host, "secret", &mut s, OP_RENDER_PASS_CREATE, 201, &payload);
        assert!(outcome.close);
    }

    /// M4b daemon side: descriptor layouts/pools/sets, updates and samplers.
    #[test]
    fn dispatch_m4b_descriptors_and_samplers() {        let mut host = MockHost::new();
        host.register_device(1);
        let mut s = authed_session();

        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_SAMPLER_CREATE,
            100,
            &sampler_create_payload(1),
        );
        let (op, rid, result, payload) = decode_reply(&outcome.reply);
        assert_eq!((op, rid, result), (OP_SAMPLER_CREATE, 100, VK_SUCCESS));
        let sampler = u64::from_le_bytes(payload[..8].try_into().unwrap());
        assert_eq!(host.samplers, vec![sampler]);

        // A layout that references the sampler as an immutable sampler.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_DESCRIPTOR_SET_LAYOUT_CREATE,
            101,
            &descriptor_set_layout_payload(1, sampler),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let layout = u64::from_le_bytes(payload[..8].try_into().unwrap());
        assert!(host.descriptor_layouts.contains(&layout));

        // Unknown immutable sampler in the layout is rejected.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_DESCRIPTOR_SET_LAYOUT_CREATE,
            102,
            &descriptor_set_layout_payload(1, 999),
        );
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);

        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_DESCRIPTOR_POOL_CREATE,
            103,
            &descriptor_pool_payload(1),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let pool = u64::from_le_bytes(payload[..8].try_into().unwrap());

        // Allocate two sets from the pool.
        let mut w = Writer::default();
        w.u64(1);
        w.u64(pool);
        w.u32(2);
        w.u64(layout);
        w.u64(layout);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_DESCRIPTOR_SET_ALLOCATE, 104, &w.buf);
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(u32::from_le_bytes(payload[..4].try_into().unwrap()), 2);
        let set0 = u64::from_le_bytes(payload[4..12].try_into().unwrap());
        let set1 = u64::from_le_bytes(payload[12..20].try_into().unwrap());
        assert_ne!(set0, set1);

        // One sampler write into set0 and one set0 -> set1 copy.
        let mut w = Writer::default();
        w.u64(1);
        w.u32(1); // write count
        w.u64(set0);
        w.u32(0); // binding
        w.u32(0); // array element
        w.u32(0); // type: sampler
        w.u32(1); // count
        w.u64(sampler);
        w.u64(0);
        w.u64(0);
        w.u32(1); // copy count
        w.u64(set0);
        w.u64(set1);
        w.u32(0);
        w.u32(0);
        w.u32(0);
        w.u32(0);
        w.u32(1);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_DESCRIPTOR_SET_UPDATE, 105, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        let update = host.last_descriptor_update.clone().unwrap();
        assert_eq!(update.writes.len(), 1);
        assert_eq!(update.writes[0].items, vec![[sampler, 0, 0]]);
        assert_eq!(update.copies.len(), 1);
        assert_eq!((update.copies[0].src_set, update.copies[0].dst_set), (set0, set1));

        // Free set1, reset the pool (drops set0), destroy the pool.
        let mut w = Writer::default();
        w.u64(1);
        w.u64(pool);
        w.u32(1);
        w.u64(set1);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_DESCRIPTOR_SET_FREE, 106, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        let mut w = Writer::default();
        w.u64(pool);
        w.u32(0);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_DESCRIPTOR_POOL_RESET, 107, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        assert!(host.descriptor_sets.is_empty());
        let outcome = dispatch(&mut host, "secret", &mut s, OP_DESCRIPTOR_POOL_DESTROY, 108, &u64_payload(pool));
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_DESCRIPTOR_SET_LAYOUT_DESTROY, 109, &u64_payload(layout));
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_SAMPLER_DESTROY, 110, &u64_payload(sampler));
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);

        // Malformed layout payload: truncated binding.
        let mut w = Writer::default();
        w.u64(1);
        w.u32(0);
        w.u32(1);
        w.u32(0);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_DESCRIPTOR_SET_LAYOUT_CREATE, 111, &w.buf);
        assert!(outcome.close);
    }

    /// Null buffer descriptors (unused bindings) are accepted instead of
    /// failing the whole update; zink writes them next to real uniforms.
    #[test]
    fn descriptor_update_accepts_null_buffer() {
        let mut host = MockHost::new();
        host.register_device(1);
        host.descriptor_sets.insert(5, 5);
        let mut s = authed_session();
        let mut w = Writer::default();
        w.u64(1); // device
        w.u32(1); // write count
        w.u64(5); // destination set
        w.u32(0); // binding
        w.u32(0); // array element
        w.u32(6); // VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER
        w.u32(1); // descriptor count
        w.u64(0); // null buffer handle
        w.u64(0); // offset
        w.u64(64); // range
        w.u32(0); // copy count
        let outcome = dispatch(&mut host, "secret", &mut s, OP_DESCRIPTOR_SET_UPDATE, 120, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        let update = host.last_descriptor_update.clone().unwrap();
        assert_eq!(update.writes.len(), 1);
        assert_eq!(update.writes[0].items, vec![[0, 0, 64]]);
    }

    /// M4b command records: the guest encoding round-trips through the daemon
    /// parser and reaches the host unchanged.
    #[test]
    fn dispatch_cmd_execute_m4b_records() {
        let mut host = MockHost::new();
        host.register_device(1);
        let mut s = authed_session();
        let records = vec![
            CmdRecord::BindDescriptorSets {
                bind_point: 0,
                layout: 10,
                first_set: 0,
                sets: vec![11, 12],
                dynamic_offsets: vec![8],
            },
            CmdRecord::PushConstants {
                layout: 10,
                stage_flags: 0x10,
                offset: 4,
                data: vec![1, 2, 3, 4],
            },
            CmdRecord::BindVertexBuffers {
                first_binding: 0,
                buffers: vec![20],
                offsets: vec![64],
            },
            CmdRecord::BindIndexBuffer {
                buffer: 20,
                offset: 128,
                index_type: 0,
            },
            CmdRecord::DrawIndexed {
                index_count: 3,
                instance_count: 1,
                first_index: 0,
                vertex_offset: -1,
                first_instance: 0,
            },
            CmdRecord::DrawIndirect {
                buffer: 20,
                offset: 0,
                draw_count: 1,
                stride: 16,
            },
            CmdRecord::BeginRendering {
                x: 0,
                y: 0,
                width: 320,
                height: 240,
                color_attachments: vec![RenderingAttachment {
                    view: 30,
                    layout: 2,
                    load_op: 1,
                    store_op: 0,
                    clear: [0, 0, 0, 0x3f80_0000],
                }],
                depth_attachment: Some(RenderingAttachment {
                    view: 31,
                    layout: 3,
                    load_op: 1,
                    store_op: 0,
                    clear: [0x3f80_0000, 0, 0, 0],
                }),
            },
            CmdRecord::EndRendering,
        ];
        let mut stream = Writer::default();
        stream.u32(records.len() as u32);
        for record in &records {
            write_record(&mut stream, record);
        }
        let mut w = Writer::default();
        w.u64(1);
        w.u64(0);
        w.raw(&stream.buf);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_CMD_EXECUTE, 120, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);
        assert_eq!(host.last_cmd_execute, Some((1, 0, records)));
    }

    /// M3a daemon side: the swapchain present path copies a rendered image
    /// into a host-visible buffer through `OP_IMAGE_READ`.
    #[test]
    fn dispatch_image_read() {
        let mut host = MockHost::new();
        host.register_device(1);
        let mut s = authed_session();

        // Image plus its memory.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_MEMORY_ALLOCATE,
            400,
            &memory_allocate_payload(1, 64 * 64 * 4, 0),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let image_memory = u64::from_le_bytes(payload[..8].try_into().unwrap());
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_IMAGE_CREATE,
            401,
            &image_create_payload(1),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let image = u64::from_le_bytes(payload[..8].try_into().unwrap());
        let mut w = Writer::default();
        w.u64(image);
        w.u64(image_memory);
        w.u64(0);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_IMAGE_BIND, 402, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS);

        // Host-visible readback buffer.
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_MEMORY_ALLOCATE,
            403,
            &memory_allocate_payload(1, 64 * 64 * 4, 0),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let buffer_memory = u64::from_le_bytes(payload[..8].try_into().unwrap());
        let outcome = dispatch(
            &mut host,
            "secret",
            &mut s,
            OP_BUFFER_CREATE,
            404,
            &buffer_create_payload(1, buffer_memory, 0, 64 * 64 * 4, BUFFER_USAGE_TRANSFER_DST),
        );
        let (_, _, result, payload) = decode_reply(&outcome.reply);
        assert_eq!(result, VK_SUCCESS);
        let buffer = u64::from_le_bytes(payload[..8].try_into().unwrap());

        // The readback itself.
        let mut w = Writer::default();
        w.u64(image);
        w.u64(buffer);
        w.u32(64);
        w.u32(64);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_IMAGE_READ, 405, &w.buf);
        let (op, rid, result, _) = decode_reply(&outcome.reply);
        assert_eq!((op, rid, result), (OP_IMAGE_READ, 405, VK_SUCCESS));
        assert_eq!(host.last_image_read, Some((image, buffer, 64, 64)));

        // More pixels than the buffer holds, and an unknown image.
        let mut w = Writer::default();
        w.u64(image);
        w.u64(buffer);
        w.u32(64);
        w.u32(65);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_IMAGE_READ, 406, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);
        let mut w = Writer::default();
        w.u64(999);
        w.u64(buffer);
        w.u32(64);
        w.u32(64);
        let outcome = dispatch(&mut host, "secret", &mut s, OP_IMAGE_READ, 407, &w.buf);
        assert_eq!(decode_reply(&outcome.reply).2, VK_ERROR_INITIALIZATION_FAILED);

        // Truncated payload closes the connection.
        let outcome = dispatch(&mut host, "secret", &mut s, OP_IMAGE_READ, 408, &[0u8; 9]);
        assert!(outcome.close);

        for (id, opcode, payload) in [
            (409, OP_BUFFER_DESTROY, u64_payload(buffer)),
            (410, OP_MEMORY_FREE, u64_payload(buffer_memory)),
            (411, OP_IMAGE_DESTROY, u64_payload(image)),
            (412, OP_MEMORY_FREE, u64_payload(image_memory)),
        ] {
            let outcome = dispatch(&mut host, "secret", &mut s, opcode, id, &payload);
            assert_eq!(decode_reply(&outcome.reply).2, VK_SUCCESS, "opcode {opcode}");
        }
    }

    #[test]
    fn dispatch_unknown_opcode_and_malformed_payload() {
        let mut host = MockHost::new();
        let mut s = authed_session();
        let outcome = dispatch(&mut host, "secret", &mut s, 999, 12, &[]);
        let (op, rid, result, _) = decode_reply(&outcome.reply);
        assert_eq!((op, rid, result), (999, 12, VK_ERROR_FEATURE_NOT_PRESENT));
        assert!(!outcome.close);

        let outcome = dispatch(&mut host, "secret", &mut s, OP_PD_PROPERTIES, 13, &[1, 2, 3]);
        let (op, _, result, _) = decode_reply(&outcome.reply);
        assert_eq!((op, result), (OP_PD_PROPERTIES, VK_ERROR_INITIALIZATION_FAILED));
        assert!(outcome.close);

        let outcome = dispatch(&mut host, "secret", &mut s, OP_HELLO, 14, &[1, 0]);
        assert!(outcome.close);
    }

    // ---- socket loopback ----------------------------------------------

    fn write_request(
        stream: &mut TcpStream,
        opcode: u16,
        request_id: u32,
        payload: &[u8],
    ) -> io::Result<()> {
        let header = Header {
            magic: PROTOCOL_MAGIC,
            version: PROTOCOL_VERSION,
            opcode,
            request_id,
            payload_len: payload.len() as u32,
        };
        stream.write_all(&header.encode())?;
        stream.write_all(payload)
    }

    fn read_reply(stream: &mut TcpStream) -> io::Result<(u16, u32, i32, Vec<u8>)> {
        let mut header_bytes = [0u8; HEADER_LEN];
        stream.read_exact(&mut header_bytes)?;
        let header = Header::parse(&header_bytes).unwrap();
        assert_eq!(header.magic, PROTOCOL_MAGIC);
        let mut payload = vec![0u8; header.payload_len as usize];
        stream.read_exact(&mut payload)?;
        let result = i32::from_le_bytes(payload[..4].try_into().unwrap());
        Ok((
            header.opcode & !REPLY_FLAG,
            header.request_id,
            result,
            payload[4..].to_vec(),
        ))
    }

    fn start_mock_daemon(once: bool) -> (SocketAddr, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let udp = UdpSocket::bind(addr).unwrap();
        let handle = std::thread::spawn(move || {
            let mut host = MockHost::new();
            serve_loop(listener, udp, &mut host, "dev", once, None).unwrap();
        });
        (addr, handle)
    }

    #[test]
    fn daemon_serves_mock_host_over_tcp_and_udp() {
        let (addr, server) = start_mock_daemon(true);
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        // UDP health check.
        let ping = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        ping.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        ping.send_to(PING_REQUEST, addr).unwrap();
        let mut buf = [0u8; 8];
        let (n, _) = ping.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], PING_REPLY);

        write_request(&mut stream, OP_HELLO, 1, &hello_payload("dev")).unwrap();
        let (op, rid, result, _) = read_reply(&mut stream).unwrap();
        assert_eq!((op, rid, result), (OP_HELLO, 1, VK_SUCCESS));

        write_request(&mut stream, OP_INSTANCE_CREATE, 2, &instance_create_payload()).unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(u64::from_le_bytes(payload[..8].try_into().unwrap()), 1);

        write_request(&mut stream, OP_ENUM_PHYSICAL_DEVICES, 3, &[]).unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(u32::from_le_bytes(payload[..4].try_into().unwrap()), 2);

        drop(stream);
        server.join().unwrap();
    }

    #[test]
    fn daemon_rejects_bad_token_over_tcp() {
        let (addr, server) = start_mock_daemon(true);
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write_request(&mut stream, OP_HELLO, 1, &hello_payload("nope")).unwrap();
        let (_, _, result, _) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_ERROR_INITIALIZATION_FAILED);
        // The daemon closes after a failed handshake.
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty());
        server.join().unwrap();
    }

    /// End-to-end host test with a software Vulkan implementation. Termux:
    /// `UML4T_VK_TEST_LOADER=$PREFIX/lib/libvulkan.so cargo test lavapipe`.
    #[test]
    fn lavapipe_loopback_end_to_end() {
        let loader = match std::env::var("UML4T_VK_TEST_LOADER") {
            Ok(value) if !value.is_empty() => value,
            _ => {
                eprintln!("skipping: set UML4T_VK_TEST_LOADER to a Vulkan loader");
                return;
            }
        };
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let udp = UdpSocket::bind(addr).unwrap();
        let server = std::thread::spawn(move || {
            let mut host = RealHost::new(&loader).unwrap();
            serve_loop(listener, udp, &mut host, "dev", true, None).unwrap();
        });

        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();

        write_request(&mut stream, OP_HELLO, 1, &hello_payload("dev")).unwrap();
        let (_, _, result, _) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);

        write_request(&mut stream, OP_INSTANCE_CREATE, 2, &instance_create_payload()).unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS, "vkCreateInstance through lavapipe");
        let instance = u64::from_le_bytes(payload[..8].try_into().unwrap());

        write_request(&mut stream, OP_ENUM_PHYSICAL_DEVICES, 3, &[]).unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);
        let count = u32::from_le_bytes(payload[..4].try_into().unwrap());
        assert!(count >= 1, "lavapipe must expose at least one device");
        let pd = u64::from_le_bytes(payload[4..12].try_into().unwrap());

        let mut w = Writer::default();
        w.u64(pd);
        write_request(&mut stream, OP_PD_PROPERTIES, 4, &w.buf).unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(payload.len(), PD_PROPERTIES_SIZE);
        let name = payload[20..20 + 256]
            .split(|b| *b == 0)
            .next()
            .unwrap();
        let api = u32::from_le_bytes(payload[..4].try_into().unwrap());
        let vendor = u32::from_le_bytes(payload[8..12].try_into().unwrap());
        eprintln!(
            "lavapipe: {count} device(s), name={:?}, api={}, vendor=0x{vendor:x}",
            String::from_utf8_lossy(name),
            format_version(api)
        );

        for (opcode, expected) in [
            (OP_PD_FEATURES, PD_FEATURES_SIZE),
            (OP_PD_MEMORY, PD_MEMORY_SIZE),
        ] {
            write_request(&mut stream, opcode, 5, &w.buf).unwrap();
            let (_, _, result, payload) = read_reply(&mut stream).unwrap();
            assert_eq!(result, VK_SUCCESS);
            assert_eq!(payload.len(), expected);
        }

        write_request(&mut stream, OP_PD_QUEUE_FAMILIES, 6, &w.buf).unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);
        let families = u32::from_le_bytes(payload[..4].try_into().unwrap());
        assert!(families >= 1);
        assert_eq!(payload.len() - 4, families as usize * QUEUE_FAMILY_PROPERTIES_SIZE);

        write_request(&mut stream, OP_PD_EXTENSIONS, 7, &w.buf).unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);
        let extensions = u32::from_le_bytes(payload[..4].try_into().unwrap());
        assert_eq!(payload.len() - 4, extensions as usize * EXTENSION_PROPERTIES_SIZE);

        write_request(&mut stream, OP_INSTANCE_EXTENSIONS, 8, &[]).unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);
        let instance_extensions = u32::from_le_bytes(payload[..4].try_into().unwrap());
        assert_eq!(
            payload.len() - 4,
            instance_extensions as usize * EXTENSION_PROPERTIES_SIZE
        );
        eprintln!(
            "lavapipe: {families} queue family(ies), {extensions} device extension(s), {instance_extensions} instance extension(s)"
        );

        // M1b: create a device on queue family 0, then destroy it.
        write_request(
            &mut stream,
            OP_DEVICE_CREATE,
            9,
            &device_create_payload(pd, 0, 1, api),
        )
        .unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS, "vkCreateDevice through lavapipe");
        let device = u64::from_le_bytes(payload[..8].try_into().unwrap());
        eprintln!("lavapipe: created device handle {device}");

        let mut w = Writer::default();
        w.u64(device);
        write_request(&mut stream, OP_DEVICE_DESTROY, 10, &w.buf).unwrap();
        let (_, _, result, _) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);

        let mut w = Writer::default();
        w.u64(instance);
        write_request(&mut stream, OP_INSTANCE_DESTROY, 11, &w.buf).unwrap();
        let (_, _, result, _) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);

        drop(stream);
        server.join().unwrap();
    }

    /// Compile the Vulkan-RPC C sources against Khronos headers when they are
    /// available: `UML4T_VK_HEADERS=/path/to/Vulkan-Headers/include cargo test`.
    #[test]
    fn c_sources_compile_without_warnings() {
        let headers = match std::env::var("UML4T_VK_HEADERS") {
            Ok(value) if !value.is_empty() => value,
            _ => {
                eprintln!(
                    "skipping: set UML4T_VK_HEADERS to the Vulkan-Headers include directory"
                );
                return;
            }
        };
        for source in ["vk/icd/uml4t_icd.c", "vk/test/vk_buffer_test.c", "vk/test/vk_triangle_test.c", "vk/test/vk_wsi_test.c"] {
            let output = std::process::Command::new("clang")
                .arg("-std=c11")
                .arg("-Wall")
                .arg("-Wextra")
                .arg("-Werror")
                .arg("-fsyntax-only")
                .arg("-I")
                .arg(&headers)
                .arg("-I")
                .arg("vk/icd")
                .arg(source)
                .output()
                .unwrap_or_else(|e| panic!("cannot run clang: {e}"));
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "clang failed for {source}:\n{stderr}");
            assert!(stderr.is_empty(), "clang warned for {source}:\n{stderr}");
        }
    }

    /// M2a end-to-end: allocate memory, create/bind a buffer, fill it on the
    /// host queue, read it back through the mapping. Same skip rule as above.
    #[test]
    fn lavapipe_buffer_loopback_end_to_end() {
        let loader = match std::env::var("UML4T_VK_TEST_LOADER") {
            Ok(value) if !value.is_empty() => value,
            _ => {
                eprintln!("skipping: set UML4T_VK_TEST_LOADER to a Vulkan loader");
                return;
            }
        };
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let udp = UdpSocket::bind(addr).unwrap();
        let server = std::thread::spawn(move || {
            let mut host = RealHost::new(&loader).unwrap();
            serve_loop(listener, udp, &mut host, "dev", true, None).unwrap();
        });

        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();

        write_request(&mut stream, OP_HELLO, 1, &hello_payload("dev")).unwrap();
        assert_eq!(read_reply(&mut stream).unwrap().2, VK_SUCCESS);
        write_request(&mut stream, OP_INSTANCE_CREATE, 2, &instance_create_payload()).unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS, "vkCreateInstance through lavapipe");
        let instance = u64::from_le_bytes(payload[..8].try_into().unwrap());

        write_request(&mut stream, OP_ENUM_PHYSICAL_DEVICES, 3, &[]).unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);
        let pd = u64::from_le_bytes(payload[4..12].try_into().unwrap());

        // Physical-device properties for the api version.
        write_request(&mut stream, OP_PD_PROPERTIES, 4, &u64_payload(pd)).unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);
        let api = u32::from_le_bytes(payload[..4].try_into().unwrap());

        // Memory properties to pick a host-visible type.
        write_request(&mut stream, OP_PD_MEMORY, 5, &u64_payload(pd)).unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(payload.len(), PD_MEMORY_SIZE);
        let mut memory_props = [0u8; PD_MEMORY_SIZE];
        memory_props.copy_from_slice(&payload);
        let types = memory_types(&memory_props);
        let type_index = types
            .iter()
            .position(|t| {
                t.property_flags
                    & (VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT
                        | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)
                    == (VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT
                        | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)
            })
            .or_else(|| {
                types
                    .iter()
                    .position(|t| t.property_flags & VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT != 0)
            })
            .expect("lavapipe exposes a host-visible memory type") as u32;

        // Device on queue family 0.
        write_request(
            &mut stream,
            OP_DEVICE_CREATE,
            6,
            &device_create_payload(pd, 0, 1, api),
        )
        .unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS, "vkCreateDevice through lavapipe");
        let device = u64::from_le_bytes(payload[..8].try_into().unwrap());

        // 4096 bytes of memory, one 4096-byte storage/transfer buffer.
        write_request(
            &mut stream,
            OP_MEMORY_ALLOCATE,
            7,
            &memory_allocate_payload(device, 4096, type_index),
        )
        .unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS, "vkAllocateMemory through lavapipe");
        let memory = u64::from_le_bytes(payload[..8].try_into().unwrap());

        write_request(
            &mut stream,
            OP_BUFFER_CREATE,
            8,
            &buffer_create_payload(
                device,
                memory,
                0,
                4096,
                BUFFER_USAGE_STORAGE | BUFFER_USAGE_TRANSFER_SRC | BUFFER_USAGE_TRANSFER_DST,
            ),
        )
        .unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS, "vkCreateBuffer/vkBindBufferMemory through lavapipe");
        let buffer = u64::from_le_bytes(payload[..8].try_into().unwrap());

        // Fill on the host queue, wait for idle, read it back.
        write_request(
            &mut stream,
            OP_FILL_AND_WAIT,
            9,
            &fill_payload(buffer, 0, 4096, 0x5A5A_5A5A),
        )
        .unwrap();
        let (_, _, result, _) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS, "vkCmdFillBuffer through lavapipe");

        write_request(
            &mut stream,
            OP_BUFFER_READ,
            10,
            &buffer_read_payload(buffer, 0, 4096),
        )
        .unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(payload.len(), 4096);
        assert!(payload.iter().all(|b| *b == 0x5A), "fill pattern readback");

        // And the write path: overwrite the first bytes, read them back.
        let data = [0xde, 0xad, 0xbe, 0xef];
        write_request(
            &mut stream,
            OP_BUFFER_WRITE,
            11,
            &buffer_write_payload(buffer, 16, &data),
        )
        .unwrap();
        assert_eq!(read_reply(&mut stream).unwrap().2, VK_SUCCESS);
        write_request(
            &mut stream,
            OP_BUFFER_READ,
            12,
            &buffer_read_payload(buffer, 16, 4),
        )
        .unwrap();
        let (_, _, result, payload) = read_reply(&mut stream).unwrap();
        assert_eq!(result, VK_SUCCESS);
        assert_eq!(payload, data);

        for (id, opcode, payload) in [
            (13, OP_BUFFER_DESTROY, u64_payload(buffer)),
            (14, OP_MEMORY_FREE, u64_payload(memory)),
            (15, OP_DEVICE_DESTROY, u64_payload(device)),
            (16, OP_INSTANCE_DESTROY, u64_payload(instance)),
        ] {
            write_request(&mut stream, opcode, id, &payload).unwrap();
            assert_eq!(read_reply(&mut stream).unwrap().2, VK_SUCCESS);
        }

        drop(stream);
        server.join().unwrap();
    }
}
