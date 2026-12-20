/*
 * Vulkan-RPC protocol shared by the UML4T host daemon (`uml4t __vk-daemon`)
 * and the guest ICD (uml4t_icd.c).
 *
 * Wire format: a 16-byte little-endian header
 *
 *     u32 magic = 0x4B563455 ("U4VK" read as LE)
 *     u16 version = 1
 *     u16 opcode
 *     u32 request_id
 *     u32 payload_len            (max 1 MiB)
 *
 * followed by the payload. Replies use `opcode | 0x8000` and start their
 * payload with an i32 VkResult; protocol-level failures (unknown opcode,
 * malformed payload, failed handshake) use VkResult -3. Strings are
 * `u32 len + bytes`, arrays are `u32 count + items` and object handles are
 * opaque u64 ids (the daemon never sends host pointers).
 *
 * ENUM_PHYSICAL_DEVICES and INSTANCE_EXTENSIONS carry no payload: they apply
 * to the most recent instance created on the connection.
 *
 * DEVICE_CREATE payload: u64 physical-device handle, u32 queue create info
 * count (at most UML4T_VK_MAX_QUEUE_INFOS), then per info: u32 family index,
 * u32 queue count, queue count x u32 priority bits (f32), then u32 api version
 * (the instance's negotiated version; the daemon accepts it for Vulkan 1.1+
 * clients), u32 enabled extension count, extension strings and the feature
 * chain. The reply body is one u64 device handle followed by the feature
 * chain the host actually enabled (the requested features intersected with
 * the host's supported ones; entries whose extension was not forwarded are
 * omitted). DEVICE_DESTROY payload: u64 device handle.
 *
 * M2a adds device memory and buffers. All sizes/offsets are u64; the daemon
 * bounds-checks every range against the allocation/buffer size it stores
 * host-side, and every byte array against the frame's payload_len.
 *
 * M2b adds images, render passes, framebuffers, shader modules, pipeline
 * layouts/pipelines and fences. Command buffers record a small typed command
 * list which is serialized into one CMD_EXECUTE (submit) request; the daemon
 * replays it on a real command buffer and waits for the submission (and the
 * optional fence) before replying. Records are `u32 type` followed by the
 * fixed fields listed at the UML4T_VK_REC_* enum.
 *
 * M3a adds IMAGE_READ: copy a TRANSFER_SRC_OPTIMAL image into a bound buffer
 * and wait for completion. The guest WSI present path uses it to read a
 * swapchain image back before blitting it into the X11 window.
 *
 * M4 adds the pieces a real GL driver (Mesa zink) needs: full pNext chain
 * forwarding for the physical-device feature/property queries, device
 * creation with enabled extensions and features, semaphores, descriptor
 * sets, queries and a much richer command stream.
 *
 * pNext chains travel as `u32 count` followed by `count` entries of
 * `u32 sType, u32 size, bytes[size]`. `size` is the guest struct size
 * (Vulkan headers are identical on both sides); the daemon rebuilds the
 * chain with those exact sizes, calls the host function and sends the
 * structs back. Only bytes after the sType/pNext prefix are copied back.
 */
#ifndef UML4T_VK_RPC_H
#define UML4T_VK_RPC_H

#include <stdint.h>
#include <stddef.h>
#include <string.h>

#define UML4T_VK_RPC_MAGIC 0x4B563455u /* "U4VK" */
#define UML4T_VK_RPC_VERSION 1u
#define UML4T_VK_RPC_HEADER_SIZE 16u
#define UML4T_VK_RPC_MAX_PAYLOAD (1024u * 1024u)
#define UML4T_VK_RPC_REPLY_FLAG 0x8000u

/* Opcodes. */
enum {
    UML4T_VK_OP_HELLO = 1,
    UML4T_VK_OP_INSTANCE_CREATE = 2,
    UML4T_VK_OP_INSTANCE_DESTROY = 3, /* payload: u64 instance handle */
    UML4T_VK_OP_ENUM_PHYSICAL_DEVICES = 4,
    UML4T_VK_OP_PD_PROPERTIES = 5,
    UML4T_VK_OP_PD_FEATURES = 6,
    UML4T_VK_OP_PD_QUEUE_FAMILIES = 7,
    UML4T_VK_OP_PD_MEMORY = 8,
    UML4T_VK_OP_PD_EXTENSIONS = 9,
    UML4T_VK_OP_INSTANCE_EXTENSIONS = 10,
    UML4T_VK_OP_PD_FEATURES2 = 11,  /* u64 pd, chain -> chain */
    UML4T_VK_OP_PD_PROPERTIES2 = 12, /* u64 pd, chain -> chain */
    UML4T_VK_OP_PD_FORMAT_PROPERTIES = 13, /* u64 pd, u32 format -> 12 bytes */
    UML4T_VK_OP_PD_IMAGE_FORMAT_PROPERTIES = 14, /* u64 pd, u32 format, u32 type,
                                                    u32 tiling, u32 usage, u32 flags
                                                    -> VkResult, 32 bytes */
    /* M1b: device creation. M4 appends extensions and the feature chain. */
    UML4T_VK_OP_DEVICE_CREATE = 20,  /* u64 pd, u32 queue_info_count, per info:
                                       u32 family, u32 count, count x u32 priority
                                       bits, u32 api, u32 ext_count, ext strings,
                                       chain -> u64 device, chain */
    UML4T_VK_OP_DEVICE_DESTROY = 21, /* u64 device handle */
    /* M2a: memory, buffers, mapping and fill. */
    UML4T_VK_OP_MEMORY_ALLOCATE = 30, /* u64 device, u64 size, u32 type -> u64 memory */
    UML4T_VK_OP_MEMORY_FREE = 31,     /* u64 memory */
    UML4T_VK_OP_BUFFER_CREATE = 32,   /* u64 device, u64 memory, u64 offset, u64 size,
                                        u32 usage -> u64 buffer */
    UML4T_VK_OP_BUFFER_DESTROY = 33,  /* u64 buffer */
    UML4T_VK_OP_BUFFER_WRITE = 34,    /* u64 buffer, u64 offset, u32 len + bytes */
    UML4T_VK_OP_BUFFER_READ = 35,     /* u64 buffer, u64 offset, u32 len -> bytes */
    UML4T_VK_OP_FILL_AND_WAIT = 36,   /* u64 buffer, u64 offset, u64 size, u32 pattern */
    UML4T_VK_OP_MEMORY_QUERY = 37,    /* u64 memory -> u64 size, u32 type, u32 map_offset */
    /* M3a: swapchain present readback (image must be TRANSFER_SRC_OPTIMAL). */
    UML4T_VK_OP_IMAGE_READ = 38,      /* u64 image, u64 buffer, u32 width, u32 height
                                        -> VkResult (4 bytes/pixel, buffer offset 0) */
    /* M2b: images, render passes, pipelines, fences and submission. */
    UML4T_VK_OP_IMAGE_CREATE = 40,    /* u64 device, u32 width, u32 height, u32 format,
                                        u32 usage, u32 tiling, u32 image_type,
                                        u32 mip_levels, u32 array_layers, u32 samples
                                        -> u64 image, u64 size, u64 alignment, u32 type_bits */
    UML4T_VK_OP_IMAGE_DESTROY = 41,   /* u64 image */
    UML4T_VK_OP_IMAGE_BIND = 42,      /* u64 image, u64 memory, u64 offset */
    UML4T_VK_OP_IMAGE_VIEW_CREATE = 43, /* u64 image, u32 view_type, u32 format, u32 aspect,
                                          u32 base_mip, u32 level_count, u32 base_layer,
                                          u32 layer_count -> u64 view */
    UML4T_VK_OP_IMAGE_VIEW_DESTROY = 44, /* u64 view */
    UML4T_VK_OP_RENDER_PASS_CREATE = 50, /* u64 device, u32 attachment_count (1..5),
                                           per attachment: u32 format, u32 samples,
                                           u32 load_op, u32 store_op,
                                           u32 stencil_load_op, u32 stencil_store_op,
                                           u32 initial_layout, u32 final_layout,
                                           u32 depth_attachment (0xFFFFFFFF = none),
                                           u32 depth_layout -> u64 render_pass */
    UML4T_VK_OP_RENDER_PASS_DESTROY = 51, /* u64 render_pass */
    UML4T_VK_OP_FRAMEBUFFER_CREATE = 52, /* u64 device, u64 render_pass, u32 attachment_count
                                           (1..4), u32 width, u32 height, u32 layers,
                                           count x u64 view -> u64 framebuffer */
    UML4T_VK_OP_FRAMEBUFFER_DESTROY = 53, /* u64 framebuffer */
    UML4T_VK_OP_SHADER_CREATE = 60,   /* u64 device, u32 len + SPIR-V words -> u64 shader */
    UML4T_VK_OP_SHADER_DESTROY = 61,  /* u64 shader */
    UML4T_VK_OP_PIPELINE_LAYOUT_CREATE = 62, /* u64 device -> u64 layout */
    UML4T_VK_OP_PIPELINE_LAYOUT_DESTROY = 63, /* u64 layout */
    UML4T_VK_OP_PIPELINE_CREATE = 64, /* u64 device, u64 layout, u64 render_pass (0 = dynamic
                                        rendering), u64 vert, u64 frag, u64 geom (0 = none),
                                        u32 subpass,
                                        u32 topology, u32 polygon, u32 cull, u32 front_face,
                                        u32 samples, u32 blend_count,
                                        blend_count x [8 blend fields], u32 depth_bias_enable,
                                        u32 depth_bias_constant, u32 depth_bias_clamp,
                                        u32 depth_bias_slope, u32 view_mask,
                                        u32 color_count, color_count x u32 color_format,
                                        u32 depth_format, u32 stencil_format,
                                        u32 dynamic_count, dynamic_count x u32 state,
                                        u32 depth_test_enable, u32 depth_write_enable,
                                        u32 depth_compare_op, u32 depth_bounds_test_enable,
                                        u32 stencil_test_enable, u32 depth_bounds_min,
                                        u32 depth_bounds_max,
                                        front stencil: fail, pass, depth_fail, compare,
                                        compare_mask, write_mask, reference,
                                        back stencil: same 7 fields,
                                        u32 binding_count, per binding: u32 binding,
                                        u32 stride, u32 input_rate,
                                        u32 attribute_count, per attribute:
                                        u32 location, u32 binding, u32 format, u32 offset,
                                        per stage (vertex, fragment, geometry):
                                        u32 spec_entry_count, per entry:
                                        u32 constant_id, u32 offset, u32 size,
                                        u32 spec_data_size, bytes[size],
                                        u32 viewport_count, per viewport:
                                        u32 x, y, width, height, min_depth, max_depth
                                        (f32 bits),
                                        u32 scissor_count, per scissor:
                                        i32 x, i32 y, u32 width, u32 height
                                        -> u64 pipeline */
    UML4T_VK_OP_PIPELINE_DESTROY = 65, /* u64 pipeline */
    UML4T_VK_OP_FENCE_CREATE = 70,    /* u64 device, u32 flags -> u64 fence */
    UML4T_VK_OP_FENCE_DESTROY = 71,   /* u64 fence */
    UML4T_VK_OP_FENCE_WAIT = 72,      /* u64 fence, u64 timeout -> VkResult */
    UML4T_VK_OP_FENCE_RESET = 73,     /* u64 fence -> VkResult */
    UML4T_VK_OP_CMD_EXECUTE = 80,     /* u64 device, u64 fence, u32 count, records...
                                        -> VkResult */
    /* M4b: descriptor sets and samplers. */
    UML4T_VK_OP_DESCRIPTOR_SET_LAYOUT_CREATE = 90, /* u64 device, u32 flags, u32 count,
                                                     per binding: u32 binding, u32 type,
                                                     u32 count, u32 stages,
                                                     u32 immutable_count, u64 samplers...
                                                     -> u64 layout */
    UML4T_VK_OP_DESCRIPTOR_SET_LAYOUT_DESTROY = 91, /* u64 layout */
    UML4T_VK_OP_DESCRIPTOR_POOL_CREATE = 92, /* u64 device, u32 flags, u32 max_sets,
                                               u32 size_count, per size: u32 type,
                                               u32 count -> u64 pool */
    UML4T_VK_OP_DESCRIPTOR_POOL_DESTROY = 93, /* u64 pool */
    UML4T_VK_OP_DESCRIPTOR_POOL_RESET = 94,   /* u64 pool, u32 flags -> VkResult */
    UML4T_VK_OP_DESCRIPTOR_SET_ALLOCATE = 95, /* u64 device, u64 pool, u32 count,
                                                count x u64 layout
                                                -> u32 count, count x u64 set */
    UML4T_VK_OP_DESCRIPTOR_SET_FREE = 96,     /* u64 device, u64 pool, u32 count,
                                                count x u64 set */
    UML4T_VK_OP_DESCRIPTOR_SET_UPDATE = 97,   /* u64 device, u32 write_count, writes,
                                                u32 copy_count, copies */
    UML4T_VK_OP_SAMPLER_CREATE = 98,  /* u64 device, sampler fields -> u64 sampler */
    UML4T_VK_OP_SAMPLER_DESTROY = 99  /* u64 sampler */
};

/* Command stream record types (CMD_EXECUTE payload). */
enum {
    UML4T_VK_REC_BEGIN_RENDER_PASS = 1, /* u64 render_pass, u64 framebuffer, i32 x, i32 y,
                                          u32 width, u32 height, u32 clear_count,
                                          per clear: u32[4] raw VkClearValue */
    UML4T_VK_REC_END_RENDER_PASS = 2,
    UML4T_VK_REC_BIND_PIPELINE = 3,     /* u64 pipeline */
    UML4T_VK_REC_SET_VIEWPORT = 4,      /* f32 x, y, w, h, min_depth, max_depth */
    UML4T_VK_REC_SET_SCISSOR = 5,       /* i32 x, i32 y, u32 width, u32 height */
    UML4T_VK_REC_DRAW = 6,              /* u32 vertex_count, instance_count,
                                          first_vertex, first_instance */
    UML4T_VK_REC_COPY_IMAGE_TO_BUFFER = 7, /* u64 image, u64 buffer, u64 buffer_offset,
                                            i32 image_x, i32 image_y, u32 width, u32 height,
                                            u32 mip, u32 layer, u32 layout */
    UML4T_VK_REC_BIND_DESCRIPTOR_SETS = 8, /* u32 bind_point, u64 layout, u32 first_set,
                                             u32 set_count, set_count x u64 set,
                                             u32 dynamic_count, dynamic_count x u32 offset */
    UML4T_VK_REC_PUSH_CONSTANTS = 9,       /* u64 layout, u32 stages, u32 offset, u32 size,
                                             bytes[size] */
    UML4T_VK_REC_BIND_VERTEX_BUFFERS = 10, /* u32 first_binding, u32 count,
                                             per binding: u64 buffer, u64 offset */
    UML4T_VK_REC_BIND_INDEX_BUFFER = 11,   /* u64 buffer, u64 offset, u32 index_type */
    UML4T_VK_REC_DRAW_INDEXED = 12,        /* u32 index_count, instance_count, first_index,
                                             i32 vertex_offset, u32 first_instance */
    UML4T_VK_REC_DRAW_INDIRECT = 13,       /* u64 buffer, u64 offset, u32 draw_count,
                                             u32 stride */
    UML4T_VK_REC_BEGIN_RENDERING = 14,     /* i32 x, i32 y, u32 width, u32 height,
                                             u32 color_count, per attachment:
                                             u64 view, u32 layout, u32 load_op,
                                             u32 store_op, u32 clear[4],
                                             u64 depth_view (0 = none),
                                             u32 depth_layout, u32 depth_load_op,
                                             u32 depth_store_op, u32 depth_clear */
    UML4T_VK_REC_END_RENDERING = 15,
    /* M4 dynamic state: replayed with the matching vkCmdSet* call. */
    UML4T_VK_REC_SET_DEPTH_TEST_ENABLE = 16,  /* u32 enable */
    UML4T_VK_REC_SET_DEPTH_WRITE_ENABLE = 17, /* u32 enable */
    UML4T_VK_REC_SET_CULL_MODE = 18,          /* u32 cull_mode */
    UML4T_VK_REC_SET_FRONT_FACE = 19,         /* u32 front_face */
    UML4T_VK_REC_SET_PRIMITIVE_TOPOLOGY = 20, /* u32 topology */
    UML4T_VK_REC_SET_DEPTH_BOUNDS = 21,       /* f32 min, f32 max */
    UML4T_VK_REC_SET_STENCIL_OP = 22,         /* u32 face_mask, fail, pass, depth_fail,
                                                compare */
    UML4T_VK_REC_SET_BLEND_CONSTANTS = 23,    /* f32[4] */
    UML4T_VK_REC_SET_LINE_WIDTH = 24,         /* f32 line_width */
    UML4T_VK_REC_SET_DEPTH_BIAS = 25,         /* f32 constant, clamp, slope */
    UML4T_VK_REC_SET_STENCIL_COMPARE_MASK = 26, /* u32 face_mask, mask */
    UML4T_VK_REC_SET_STENCIL_WRITE_MASK = 27,   /* u32 face_mask, mask */
    UML4T_VK_REC_SET_STENCIL_REFERENCE = 28,    /* u32 face_mask, reference */
    UML4T_VK_REC_SET_DEPTH_COMPARE_OP = 29,     /* u32 compare_op */
    UML4T_VK_REC_SET_DEPTH_BOUNDS_TEST_ENABLE = 30, /* u32 enable */
    UML4T_VK_REC_SET_DEPTH_BIAS_ENABLE = 31,        /* u32 enable */
    UML4T_VK_REC_SET_STENCIL_TEST_ENABLE = 32,      /* u32 enable */
    UML4T_VK_REC_BIND_VERTEX_BUFFERS2 = 33, /* u32 first_binding, u32 count,
                                              per binding: u64 buffer, u64 offset,
                                              u64 size, u64 stride */
    /* M4: attachment/image clears (replayed as-is). */
    UML4T_VK_REC_CLEAR_ATTACHMENTS = 34, /* u32 attachment_count, per attachment:
                                           u32 aspect_mask, u32 color_attachment,
                                           u32 clear[4]; u32 rect_count, per rect:
                                           i32 x, i32 y, u32 width, u32 height,
                                           u32 base_array_layer, u32 layer_count */
    UML4T_VK_REC_CLEAR_COLOR_IMAGE = 35, /* u64 image, u32 layout, u32 clear[4],
                                           u32 range_count, per range:
                                           u32 aspect_mask, u32 base_mip,
                                           u32 level_count, u32 base_layer,
                                           u32 layer_count */
    UML4T_VK_REC_CLEAR_DEPTH_STENCIL_IMAGE = 36, /* u64 image, u32 layout,
                                                   u32 depth (f32), u32 stencil,
                                                   u32 range_count, per range:
                                                   u32 aspect_mask, u32 base_mip,
                                                   u32 level_count, u32 base_layer,
                                                   u32 layer_count */
    /* M4e: transfers and buffer updates zink issues from its command stream. */
    UML4T_VK_REC_UPDATE_BUFFER = 37, /* u64 buffer, u64 offset, u32 size,
                                       bytes[size] */
    UML4T_VK_REC_COPY_BUFFER = 38, /* u64 src, u64 dst, u32 region_count,
                                     per region: u64 src_offset, u64 dst_offset,
                                     u64 size */
    UML4T_VK_REC_COPY_BUFFER_TO_IMAGE = 39, /* u64 buffer, u64 image, u32 layout,
                                              u32 region_count, per region:
                                              u64 buffer_offset,
                                              u32 buffer_row_length,
                                              u32 buffer_image_height,
                                              i32 x, i32 y, i32 z,
                                              u32 width, u32 height, u32 depth,
                                              u32 mip, u32 base_layer,
                                              u32 layer_count, u32 aspect */
    UML4T_VK_REC_COPY_IMAGE = 40, /* u64 src, u64 dst, u32 src_layout,
                                    u32 dst_layout, u32 region_count,
                                    per region: i32 src_x, src_y, src_z,
                                    i32 dst_x, dst_y, dst_z,
                                    u32 width, height, depth,
                                    u32 src_mip, src_layer, src_aspect,
                                    u32 dst_mip, dst_layer, dst_aspect */
    UML4T_VK_REC_BLIT_IMAGE = 41, /* u64 src, u64 dst, u32 src_layout,
                                    u32 dst_layout, u32 filter, u32 region_count,
                                    per region: i32 src_x0, src_y0, src_z0,
                                    i32 src_x1, src_y1, src_z1,
                                    i32 dst_x0, dst_y0, dst_z0,
                                    i32 dst_x1, dst_y1, dst_z1,
                                    u32 src_mip, src_layer, src_aspect,
                                    u32 dst_mip, dst_layer, dst_aspect */
    UML4T_VK_REC_PIPELINE_BARRIER = 42 /* u32 src_stage, dst_stage,
                                          dependency_flags,
                                          u32 memory_count, per barrier:
                                          u32 src_access, dst_access,
                                          u32 image_count, per barrier:
                                          u64 image,
                                          u32 old_layout, new_layout,
                                          u32 src_family, dst_family,
                                          u32 src_access, dst_access,
                                          u32 aspect, base_mip, level_count,
                                          base_layer, layer_count */
};

/*
 * Object tags. Never sent on the wire; each side validates handles it
 * created. The daemon-side handle table and the guest-side objects use the
 * same tags so the two implementations stay easy to compare.
 */
enum {
    UML4T_VK_OBJ_INSTANCE = 1,
    UML4T_VK_OBJ_PHYSICAL_DEVICE = 2,
    UML4T_VK_OBJ_DEVICE = 3,
    UML4T_VK_OBJ_QUEUE = 4,
    UML4T_VK_OBJ_MEMORY = 5,
    UML4T_VK_OBJ_BUFFER = 6,
    UML4T_VK_OBJ_COMMAND_POOL = 7,
    UML4T_VK_OBJ_COMMAND_BUFFER = 8,
    UML4T_VK_OBJ_IMAGE = 9,
    UML4T_VK_OBJ_IMAGE_VIEW = 10,
    UML4T_VK_OBJ_RENDER_PASS = 11,
    UML4T_VK_OBJ_FRAMEBUFFER = 12,
    UML4T_VK_OBJ_SHADER = 13,
    UML4T_VK_OBJ_PIPELINE_LAYOUT = 14,
    UML4T_VK_OBJ_PIPELINE = 15,
    UML4T_VK_OBJ_FENCE = 16,
    /* M3a WSI objects are guest-local; their X11 state never crosses the wire. */
    UML4T_VK_OBJ_SURFACE = 17,
    UML4T_VK_OBJ_SWAPCHAIN = 18,
    /* M4: guest-local because submissions are synchronous end to end. */
    UML4T_VK_OBJ_SEMAPHORE = 19,
    UML4T_VK_OBJ_EVENT = 20,
    UML4T_VK_OBJ_DESCRIPTOR_SET_LAYOUT = 21,
    UML4T_VK_OBJ_DESCRIPTOR_POOL = 22,
    UML4T_VK_OBJ_DESCRIPTOR_SET = 23,
    UML4T_VK_OBJ_SAMPLER = 24,
    UML4T_VK_OBJ_QUERY_POOL = 25,
    UML4T_VK_OBJ_PIPELINE_CACHE = 26,
    /* Guest-local: updates are expanded into DESCRIPTOR_SET_UPDATE writes. */
    UML4T_VK_OBJ_DESCRIPTOR_UPDATE_TEMPLATE = 27
};

/*
 * Every ICD object reserves its first pointer-sized word for the loader
 * (vk_icd.h: the loader stores its dispatch pointer there on dispatchable
 * handles), so the ICD's own tag lives after host_id and is never touched.
 */
#define UML4T_VK_ICD_LOADER_MAGIC 0x01CDC0DEu
#define UML4T_VK_ICD_OBJECT_MAGIC 0x5534564Bu /* "U4VK" */

/* UDP health check: the ICD sends "U4VP", the daemon answers "U4VQ". */
#define UML4T_VK_PING_REQUEST "U4VP"
#define UML4T_VK_PING_REPLY "U4VQ"
#define UML4T_VK_PING_SIZE 4u

#define UML4T_VK_MAX_PDS 16u
/* Queue create infos forwarded by one vkCreateDevice. */
#define UML4T_VK_MAX_QUEUE_INFOS 8u
/* Viewport/scissor rectangles forwarded per graphics pipeline. */
#define UML4T_VK_MAX_VIEWPORTS 16u

/*
 * Every VkInstance / VkPhysicalDevice handed to the application is one of
 * these; host_id is the daemon-side handle.
 */
typedef struct {
    uintptr_t loader_magic; /* first word: reserved for the loader */
    uint32_t type;
    uint32_t pad;
    uint64_t host_id;
    uint32_t magic; /* UML4T_VK_ICD_OBJECT_MAGIC */
    uint32_t reserved;
} uml4t_vk_object;

static inline void uml4t_vk_put_u16(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
}

static inline void uml4t_vk_put_u32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
    p[2] = (uint8_t)(v >> 16);
    p[3] = (uint8_t)(v >> 24);
}

static inline void uml4t_vk_put_u64(uint8_t *p, uint64_t v) {
    for (int i = 0; i < 8; i++) {
        p[i] = (uint8_t)(v >> (8 * i));
    }
}

static inline uint16_t uml4t_vk_get_u16(const uint8_t *p) {
    return (uint16_t)(p[0] | ((uint16_t)p[1] << 8));
}

static inline uint32_t uml4t_vk_get_u32(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) |
           ((uint32_t)p[3] << 24);
}

static inline uint64_t uml4t_vk_get_u64(const uint8_t *p) {
    uint64_t v = 0;
    for (int i = 0; i < 8; i++) {
        v |= (uint64_t)p[i] << (8 * i);
    }
    return v;
}

static inline int32_t uml4t_vk_get_i32(const uint8_t *p) {
    uint32_t u = uml4t_vk_get_u32(p);
    int32_t s;
    memcpy(&s, &u, sizeof s);
    return s;
}

#endif /* UML4T_VK_RPC_H */
