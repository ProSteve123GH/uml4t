/*
 * UML4T Vulkan ICD: guest side of the Vulkan-RPC shim (M1).
 *
 * The guest (Ubuntu UML, aarch64 LP64) has no GPU; every call is forwarded
 * over TCP to the host daemon (`uml4t __vk-daemon`), which drives the Android
 * Vulkan loader. Guest and host are both aarch64 LP64, so Vulkan struct
 * layouts are copied verbatim as opaque bytes.
 *
 * Build inside the guest (needs gcc + libvulkan-dev):
 *
 *   make                 # builds libvulkan_uml4t.so with -Wl,-Bsymbolic
 *   install -Dm755 libvulkan_uml4t.so /usr/lib/aarch64-linux-gnu/
 *   install -Dm644 uml4t_icd.aarch64.json /usr/share/vulkan/icd.d/
 *
 * Environment: UML4T_VK_HOST (default 192.168.127.254), UML4T_VK_PORT
 * (default 9500), UML4T_VK_TOKEN, UML4T_VK_LOG=1 for request logging.
 *
 * M1 scope: instance + physical-device queries. M1b adds device creation and
 * the queue handles. M2a adds memory/buffers, host-coherent mapping (read on
 * map, write back on unmap) and vkCmdFillBuffer execution on submit. M2b adds
 * images, render passes, pipelines and recorded command submission. M3a adds
 * guest-local X11 WSI: the surface keeps the Display* and window, swapchain images
 * live on the daemon, and present reads the image back and blits it with
 * libX11 (dlopen'd, never linked).
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dlfcn.h>
#include <errno.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

#include <X11/Xlib.h>

#include <vulkan/vulkan.h>
#include <vulkan/vulkan_xlib.h>

#include "vk_rpc.h"

/*
 * The daemon copies these structs byte for byte, so their LP64 sizes are part
 * of the wire protocol (same values as the Rust side, src/vk.rs).
 */
_Static_assert(sizeof(VkPhysicalDeviceProperties) == 824, "Vulkan-RPC wire layout");
_Static_assert(sizeof(VkPhysicalDeviceFeatures) == 220, "Vulkan-RPC wire layout");
_Static_assert(sizeof(VkQueueFamilyProperties) == 24, "Vulkan-RPC wire layout");
_Static_assert(sizeof(VkPhysicalDeviceMemoryProperties) == 520, "Vulkan-RPC wire layout");
_Static_assert(sizeof(VkExtensionProperties) == 260, "Vulkan-RPC wire layout");
_Static_assert(sizeof(uintptr_t) == 8, "Vulkan-RPC assumes LP64");

/* ------------------------------------------------------------------------- */
/* global state                                                              */
/* ------------------------------------------------------------------------- */

static pthread_mutex_t g_lock = PTHREAD_MUTEX_INITIALIZER;

static int g_sock = -1;
static int g_hello_done = 0;
static uint32_t g_next_request_id = 1;

static int g_env_read = 0;
static int g_log_enabled = 0;
static char g_host[256];
static uint16_t g_port = 9500;
static char g_token[256];

/* Physical devices are cached so the loader sees stable handles. */
static uml4t_vk_object *g_pds[UML4T_VK_MAX_PDS];
static uint64_t g_pd_ids[UML4T_VK_MAX_PDS];
static uint32_t g_pd_count = 0;

/* Negotiated instance API version, forwarded on device creation. */
static uint32_t g_api_version = 0;

/* A device owns its queue handles (queues die with the device). */
typedef struct uml4t_vk_queue {
    uml4t_vk_object base; /* type 4: host_id = device host id, pad = queue index */
    uint32_t family;
    uint32_t index;
    void *device; /* owning uml4t_vk_device */
    struct uml4t_vk_queue *next;
} uml4t_vk_queue;

typedef struct uml4t_vk_memory uml4t_vk_memory;
typedef struct uml4t_vk_buffer uml4t_vk_buffer;
typedef struct uml4t_vk_pool uml4t_vk_pool;

/*
 * M2b objects (images, views, render passes, framebuffers, shaders, pipelines
 * and fences) are all malloc'd with `uml4t_vk_object` as their first member,
 * so a node's `obj` pointer is also the allocation to free.
 */
typedef struct uml4t_vk_node {
    uml4t_vk_object *obj;
    struct uml4t_vk_node *next;
} uml4t_vk_node;

typedef struct {
    uml4t_vk_object base; /* type 3 */
    uml4t_vk_queue *queues;
    uml4t_vk_memory *memories;
    uml4t_vk_buffer *buffers;
    uml4t_vk_pool *pools;
    uml4t_vk_node *children;
} uml4t_vk_device;

/* Device extension list, filled by the count query of the two-call idiom. */
typedef struct {
    int valid;
    uint64_t pd;
    uint32_t count;
    uint8_t *items; /* count * sizeof(VkExtensionProperties) */
} uml4t_ext_cache;

static uml4t_ext_cache g_device_ext_cache;

/* ------------------------------------------------------------------------- */
/* M2a objects: memory, buffers, mappings, command pools/buffers             */
/* ------------------------------------------------------------------------- */

#define UML4T_VK_MAX_BINDINGS 8u
#define UML4T_VK_MAX_FILLS 16u
#define UML4T_VK_MAX_RECS 256u
#define UML4T_VK_MAX_DESCRIPTOR_SETS 8u
#define UML4T_VK_MAX_DYNAMIC_OFFSETS 8u
#define UML4T_VK_MAX_VERTEX_BINDINGS 8u
#define UML4T_VK_MAX_PUSH_CONSTANTS 128u
#define UML4T_VK_MAX_RENDER_ATTACHMENTS 5u /* 4 color + depth/stencil */
#define UML4T_VK_MAX_COLOR_ATTACHMENTS 4u
#define UML4T_VK_MAX_CLEAR_VALUES 5u /* 4 color + depth/stencil */
#define UML4T_VK_MAX_VERTEX_ATTRIBUTES 16u
#define UML4T_VK_MAX_DYNAMIC_STATES 32u
#define UML4T_VK_MAX_CLEAR_ATTACHMENTS 4u
#define UML4T_VK_MAX_CLEAR_RECTS 16u
#define UML4T_VK_MAX_IMAGE_RANGES 8u
/* Largest byte range sent in one RPC frame (the protocol caps frames at 1 MiB). */
#define UML4T_VK_RPC_CHUNK (64u * 1024u)

typedef struct uml4t_vk_mapping {
    uint64_t offset;
    uint64_t size;
    void *ptr;        /* guest-side copy of the host content */
    uint8_t *shadow;  /* host content at the last write-back */
    struct uml4t_vk_mapping *next;
} uml4t_vk_mapping;

typedef struct uml4t_vk_binding {
    uint64_t buffer; /* host buffer id */
    uint64_t offset; /* offset inside the memory allocation */
    uint64_t size;
    uml4t_vk_buffer *local;
} uml4t_vk_binding;

struct uml4t_vk_memory {
    uml4t_vk_object base; /* type 5 */
    uint64_t size;
    uint32_t type_index; /* as requested by the application */
    uml4t_vk_binding bindings[UML4T_VK_MAX_BINDINGS];
    uint32_t binding_count;
    uml4t_vk_mapping *mappings;
    uml4t_vk_device *device;
    struct uml4t_vk_memory *next;
};

struct uml4t_vk_buffer {
    uml4t_vk_object base; /* type 6 */
    uint64_t memory;      /* host memory id, 0 until bound */
    uint64_t offset;
    uint64_t size;
    uint32_t usage;
    uml4t_vk_memory *memory_obj;
    uml4t_vk_device *device;
    struct uml4t_vk_buffer *next;
};

typedef struct uml4t_vk_fill {
    uint64_t buffer;
    uint64_t offset;
    uint64_t size;
    uint32_t data;
} uml4t_vk_fill;

/* One recorded render command; serialized on submit (see vk_rpc.h). */
typedef struct uml4t_vk_rec {
    uint32_t type;
    union {
        struct {
            uint64_t render_pass;
            uint64_t framebuffer;
            int32_t x, y;
            uint32_t width, height;
            uint32_t clear_count;
            uint32_t clear[UML4T_VK_MAX_CLEAR_VALUES][4];
        } begin_pass;
        struct {
            uint64_t pipeline;
        } bind_pipeline;
        struct {
            float x, y, width, height, min_depth, max_depth;
        } viewport;
        struct {
            int32_t x, y;
            uint32_t width, height;
        } scissor;
        struct {
            uint32_t vertex_count, instance_count, first_vertex, first_instance;
        } draw;
        struct {
            uint64_t image, buffer, buffer_offset;
            int32_t image_x, image_y;
            uint32_t width, height, mip, layer, layout;
        } copy;
        struct {
            uint32_t bind_point;
            uint64_t layout;
            uint32_t first_set;
            uint32_t set_count;
            uint64_t sets[UML4T_VK_MAX_DESCRIPTOR_SETS];
            uint32_t dynamic_count;
            uint32_t dynamic_offsets[UML4T_VK_MAX_DYNAMIC_OFFSETS];
        } bind_sets;
        struct {
            uint64_t layout;
            uint32_t stage_flags;
            uint32_t offset;
            uint32_t size;
            uint8_t data[UML4T_VK_MAX_PUSH_CONSTANTS];
        } push_constants;
        struct {
            uint32_t first_binding;
            uint32_t count;
            uint64_t buffers[UML4T_VK_MAX_VERTEX_BINDINGS];
            uint64_t offsets[UML4T_VK_MAX_VERTEX_BINDINGS];
        } vertex_buffers;
        struct {
            uint64_t buffer;
            uint64_t offset;
            uint32_t index_type;
        } index_buffer;
        struct {
            uint32_t index_count;
            uint32_t instance_count;
            uint32_t first_index;
            int32_t vertex_offset;
            uint32_t first_instance;
        } draw_indexed;
        struct {
            uint64_t buffer;
            uint64_t offset;
            uint32_t draw_count;
            uint32_t stride;
        } draw_indirect;
        struct {
            int32_t x, y;
            uint32_t width, height;
            uint32_t color_count;
            struct {
                uint64_t view;
                uint32_t layout;
                uint32_t load_op;
                uint32_t store_op;
                float clear[4];
            } color[UML4T_VK_MAX_RENDER_ATTACHMENTS];
            uint64_t depth_view;
            uint32_t depth_layout;
            uint32_t depth_load_op;
            uint32_t depth_store_op;
            float depth_clear;
        } begin_rendering;
        /* Dynamic state records: at most 8 raw u32 words each. */
        struct {
            uint32_t words[8];
        } state;
        struct {
            uint32_t first_binding;
            uint32_t count;
            uint64_t buffers[UML4T_VK_MAX_VERTEX_BINDINGS];
            uint64_t offsets[UML4T_VK_MAX_VERTEX_BINDINGS];
            uint64_t sizes[UML4T_VK_MAX_VERTEX_BINDINGS];
            uint64_t strides[UML4T_VK_MAX_VERTEX_BINDINGS];
        } vertex_buffers2;
        struct {
            uint32_t attachment_count;
            struct {
                uint32_t aspect_mask;
                uint32_t color_attachment;
                uint32_t clear[4];
            } attachments[UML4T_VK_MAX_CLEAR_ATTACHMENTS];
            uint32_t rect_count;
            struct {
                int32_t x, y;
                uint32_t width, height;
                uint32_t base_array_layer, layer_count;
            } rects[UML4T_VK_MAX_CLEAR_RECTS];
        } clear_attachments;
        struct {
            uint64_t image;
            uint32_t layout;
            uint32_t clear[4];
            uint32_t range_count;
            struct {
                uint32_t aspect_mask;
                uint32_t base_mip, level_count, base_layer, layer_count;
            } ranges[UML4T_VK_MAX_IMAGE_RANGES];
        } clear_image;
        struct {
            uint64_t image;
            uint32_t layout;
            uint32_t depth;
            uint32_t stencil;
            uint32_t range_count;
            struct {
                uint32_t aspect_mask;
                uint32_t base_mip, level_count, base_layer, layer_count;
            } ranges[UML4T_VK_MAX_IMAGE_RANGES];
        } clear_depth_image;
        struct {
            uint64_t buffer;
            uint64_t offset;
            uint32_t size;
            uint32_t data_offset; /* into uml4t_vk_cmd.rec_data */
        } update_buffer;
        struct {
            uint64_t src, dst;
            uint32_t region_count;
            struct {
                uint64_t src_offset, dst_offset, size;
            } regions[UML4T_VK_MAX_IMAGE_RANGES];
        } copy_buffer;
        struct {
            uint64_t buffer, image;
            uint32_t layout;
            uint32_t region_count;
            struct {
                uint64_t buffer_offset;
                uint32_t buffer_row_length, buffer_image_height;
                int32_t x, y, z;
                uint32_t width, height, depth;
                uint32_t mip, base_layer, layer_count, aspect;
            } regions[UML4T_VK_MAX_IMAGE_RANGES];
        } copy_buffer_to_image;
        struct {
            uint64_t src, dst;
            uint32_t src_layout, dst_layout;
            uint32_t region_count;
            struct {
                int32_t src_x, src_y, src_z;
                int32_t dst_x, dst_y, dst_z;
                uint32_t width, height, depth;
                uint32_t src_mip, src_layer, src_aspect;
                uint32_t dst_mip, dst_layer, dst_aspect;
            } regions[UML4T_VK_MAX_IMAGE_RANGES];
        } copy_image;
        struct {
            uint64_t src, dst;
            uint32_t src_layout, dst_layout;
            uint32_t filter;
            uint32_t region_count;
            struct {
                int32_t src_x0, src_y0, src_z0;
                int32_t src_x1, src_y1, src_z1;
                int32_t dst_x0, dst_y0, dst_z0;
                int32_t dst_x1, dst_y1, dst_z1;
                uint32_t src_mip, src_layer, src_aspect;
                uint32_t dst_mip, dst_layer, dst_aspect;
            } regions[UML4T_VK_MAX_IMAGE_RANGES];
        } blit_image;
        struct {
            uint64_t src_stage, dst_stage;
            uint32_t flags;
            uint32_t memory_count;
            struct {
                uint32_t src_access, dst_access;
            } memory[4];
            uint32_t image_count;
            struct {
                uint64_t image;
                uint32_t old_layout, new_layout;
                uint32_t src_family, dst_family;
                uint32_t src_access, dst_access;
                uint32_t aspect, base_mip, level_count, base_layer, layer_count;
            } images[UML4T_VK_MAX_IMAGE_RANGES];
        } barrier;
    } u;
} uml4t_vk_rec;

typedef struct uml4t_vk_cmd {
    uml4t_vk_object base; /* type 8 */
    int recording;
    uint32_t fill_count;
    uml4t_vk_fill fills[UML4T_VK_MAX_FILLS];
    uint32_t rec_count;
    uml4t_vk_rec recs[UML4T_VK_MAX_RECS];
    /* Variable-length record payloads (vkCmdUpdateBuffer data), reset with
     * the record list. */
    uint8_t *rec_data;
    uint32_t rec_data_len;
    uint32_t rec_data_cap;
    uml4t_vk_pool *pool;
    struct uml4t_vk_cmd *next;
} uml4t_vk_cmd;

struct uml4t_vk_pool {
    uml4t_vk_object base; /* type 7 */
    uml4t_vk_cmd *cmds;
    uml4t_vk_device *device;
    struct uml4t_vk_pool *next;
};

/* M2b objects: all start with `uml4t_vk_object base`. */
typedef struct {
    uml4t_vk_object base; /* type 9 */
    uint64_t memory;      /* host memory id, 0 until bound */
    uint64_t offset;
    uint64_t size;
    uint64_t alignment;
    uint32_t memory_type_bits;
    VkFormat format;
    uint32_t width, height;
} uml4t_vk_image;

typedef struct {
    uml4t_vk_object base; /* type 10 */
    uml4t_vk_image *image;
} uml4t_vk_image_view;

typedef struct {
    uml4t_vk_object base; /* type 11 */
} uml4t_vk_render_pass;

typedef struct {
    uml4t_vk_object base; /* type 12 */
} uml4t_vk_framebuffer;

typedef struct {
    uml4t_vk_object base; /* type 13 */
} uml4t_vk_shader;

typedef struct {
    uml4t_vk_object base; /* type 14 */
} uml4t_vk_pipeline_layout;

typedef struct {
    uml4t_vk_object base; /* type 15 */
} uml4t_vk_pipeline;

typedef struct {
    uml4t_vk_object base; /* type 16 */
} uml4t_vk_fence;

/* ------------------------------------------------------------------------- */
/* M3a WSI objects (guest-local X11; nothing here crosses the wire)          */
/* ------------------------------------------------------------------------- */

/*
 * The X11 connection belongs to the guest application: the ICD keeps the
 * Display* (or xcb_connection_t*) and Window it was handed and the daemon
 * never sees them. libX11/libxcb are loaded with dlopen so the ICD has no
 * link-time dependency on them.
 */
typedef struct {
    uml4t_vk_object base; /* type 17 */
    Display *display;     /* xlib surface */
    void *xcb_connection; /* xcb surface: the application's xcb_connection_t* */
    Window window;        /* xlib Window / xcb_window_t, same server id */
    uint32_t width, height;
} uml4t_vk_surface;

#define UML4T_VK_MAX_SWAPCHAIN_IMAGES 4u
/* What a swapchain image can do: rendered into, sampled, copied both ways and
 * read back for the X11 present. Kept in sync with the capabilities reply. */
#define UML4T_VK_SWAPCHAIN_USAGE                                              \
    (VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_SAMPLED_BIT |       \
     VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT)

typedef struct {
    uml4t_vk_object base; /* type 18 */
    uml4t_vk_device *device;
    uml4t_vk_surface *surface;
    uint32_t count;
    uint32_t width, height;
    VkFormat format;
    uml4t_vk_image *images[UML4T_VK_MAX_SWAPCHAIN_IMAGES];
    uml4t_vk_memory *image_memories[UML4T_VK_MAX_SWAPCHAIN_IMAGES];
    uml4t_vk_buffer *readback;
    uml4t_vk_memory *readback_memory;
    uint32_t next_image;
} uml4t_vk_swapchain;

static uint64_t max_u64(uint64_t a, uint64_t b) {
    return a > b ? a : b;
}

static uint64_t min_u64(uint64_t a, uint64_t b) {
    return a < b ? a : b;
}

static void log_msg(const char *fmt, ...) {
    va_list ap;

    if (!g_log_enabled) {
        return;
    }
    fputs("uml4t-vk: ", stderr);
    va_start(ap, fmt);
    vfprintf(stderr, fmt, ap);
    va_end(ap);
    fputc('\n', stderr);
}

/* TEMPORARY: proc-trap stubs for finding the next missing entry point. */
#include "trap_procs.h"

static void read_env_locked(void) {
    const char *value;

    if (g_env_read) {
        return;
    }
    g_env_read = 1;

    value = getenv("UML4T_VK_HOST");
    snprintf(g_host, sizeof g_host, "%s", (value && *value) ? value : "192.168.127.254");
    value = getenv("UML4T_VK_PORT");
    if (value && *value) {
        long port = strtol(value, NULL, 10);
        if (port > 0 && port <= 65535) {
            g_port = (uint16_t)port;
        }
    }
    value = getenv("UML4T_VK_TOKEN");
    snprintf(g_token, sizeof g_token, "%s", value ? value : "");
    value = getenv("UML4T_VK_LOG");
    g_log_enabled = value && atoi(value) != 0;
}

/* ------------------------------------------------------------------------- */
/* TCP transport                                                             */
/* ------------------------------------------------------------------------- */

static int send_all(int fd, const uint8_t *buf, size_t len) {
    ssize_t n;

    while (len) {
        n = send(fd, buf, len, MSG_NOSIGNAL);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (n == 0) {
            return -1;
        }
        buf += n;
        len -= (size_t)n;
    }
    return 0;
}

static int recv_all(int fd, uint8_t *buf, size_t len) {
    ssize_t n;

    while (len) {
        n = recv(fd, buf, len, 0);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (n == 0) {
            return -1;
        }
        buf += n;
        len -= (size_t)n;
    }
    return 0;
}

static void drop_locked(void) {
    if (g_sock >= 0) {
        close(g_sock);
        g_sock = -1;
    }
    g_hello_done = 0;
}

/* Advisory UDP health check: "U4VP" -> "U4VQ". Never fatal. */
static void udp_ping(const struct addrinfo *tcp_addr) {
    struct sockaddr_in addr;
    struct timeval tv = {0, 250000};
    char buf[16];
    ssize_t n;
    int fd;

    if (tcp_addr->ai_family != AF_INET || !tcp_addr->ai_addr) {
        return;
    }
    memset(&addr, 0, sizeof addr);
    addr.sin_family = AF_INET;
    addr.sin_port = htons(g_port);
    addr.sin_addr = ((const struct sockaddr_in *)tcp_addr->ai_addr)->sin_addr;

    fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        return;
    }
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    n = sendto(fd, UML4T_VK_PING_REQUEST, UML4T_VK_PING_SIZE, 0,
               (struct sockaddr *)&addr, sizeof addr);
    if (n == (ssize_t)UML4T_VK_PING_SIZE) {
        n = recv(fd, buf, sizeof buf, 0);
        if (n >= (ssize_t)UML4T_VK_PING_SIZE &&
            memcmp(buf, UML4T_VK_PING_REPLY, UML4T_VK_PING_SIZE) == 0) {
            log_msg("daemon answered ping");
        }
    }
    close(fd);
}

static int connect_locked(void) {
    struct addrinfo hints;
    struct addrinfo *result = NULL;
    char port[8];
    int fd = -1;
    int attempt;
    int one = 1;

    if (g_sock >= 0) {
        return 0;
    }
    read_env_locked();

    memset(&hints, 0, sizeof hints);
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    snprintf(port, sizeof port, "%u", (unsigned)g_port);
    if (getaddrinfo(g_host, port, &hints, &result) != 0 || !result) {
        log_msg("cannot resolve %s:%u", g_host, (unsigned)g_port);
        return -1;
    }

    udp_ping(result);
    for (attempt = 0; attempt < 3 && fd < 0; attempt++) {
        fd = socket(result->ai_family, result->ai_socktype, result->ai_protocol);
        if (fd >= 0 && connect(fd, result->ai_addr, result->ai_addrlen) == 0) {
            break;
        }
        if (fd >= 0) {
            close(fd);
            fd = -1;
        }
        if (attempt < 2) {
            struct timespec ts = {0, 100000000};
            nanosleep(&ts, NULL);
        }
    }
    freeaddrinfo(result);
    if (fd < 0) {
        log_msg("cannot connect to %s:%u", g_host, (unsigned)g_port);
        return -1;
    }
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
    g_sock = fd;
    g_hello_done = 0;
    return 0;
}

/*
 * One request on an established socket. Replies are malloc'd for the caller.
 */
static int raw_request_locked(uint16_t opcode, const uint8_t *payload, uint32_t len,
                              uint8_t **reply_out, uint32_t *reply_len_out) {
    uint8_t header[UML4T_VK_RPC_HEADER_SIZE];
    uint8_t rheader[UML4T_VK_RPC_HEADER_SIZE];
    uint8_t *reply;
    uint32_t rid;
    uint32_t reply_len;

    if (len > UML4T_VK_RPC_MAX_PAYLOAD) {
        return -1;
    }
    rid = g_next_request_id++;
    uml4t_vk_put_u32(header, UML4T_VK_RPC_MAGIC);
    uml4t_vk_put_u16(header + 4, UML4T_VK_RPC_VERSION);
    uml4t_vk_put_u16(header + 6, opcode);
    uml4t_vk_put_u32(header + 8, rid);
    uml4t_vk_put_u32(header + 12, len);

    if (send_all(g_sock, header, sizeof header) != 0) {
        goto fail;
    }
    if (len && send_all(g_sock, payload, len) != 0) {
        goto fail;
    }
    if (recv_all(g_sock, rheader, sizeof rheader) != 0) {
        goto fail;
    }
    if (uml4t_vk_get_u32(rheader) != UML4T_VK_RPC_MAGIC ||
        uml4t_vk_get_u16(rheader + 4) != UML4T_VK_RPC_VERSION ||
        (uml4t_vk_get_u16(rheader + 6) & ~UML4T_VK_RPC_REPLY_FLAG) != opcode ||
        uml4t_vk_get_u32(rheader + 8) != rid) {
        log_msg("bad reply header for opcode %u", (unsigned)opcode);
        goto fail;
    }
    reply_len = uml4t_vk_get_u32(rheader + 12);
    if (reply_len < 4 || reply_len > UML4T_VK_RPC_MAX_PAYLOAD) {
        goto fail;
    }
    reply = malloc(reply_len);
    if (!reply) {
        goto fail;
    }
    if (recv_all(g_sock, reply, reply_len) != 0) {
        free(reply);
        goto fail;
    }
    log_msg("rid=%u opcode=%u result=%d bytes=%u", (unsigned)rid, (unsigned)opcode,
            (int)uml4t_vk_get_i32(reply), (unsigned)reply_len);
    *reply_out = reply;
    *reply_len_out = reply_len;
    return 0;

fail:
    drop_locked();
    return -1;
}

static int handshake_locked(void) {
    uint8_t *payload;
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    size_t token_len = strlen(g_token);
    size_t len = 4 + 4 + token_len;
    int rc;

    if (g_hello_done) {
        return 0;
    }
    payload = malloc(len);
    if (!payload) {
        return -1;
    }
    uml4t_vk_put_u16(payload, UML4T_VK_RPC_VERSION);
    uml4t_vk_put_u16(payload + 2, UML4T_VK_RPC_VERSION);
    uml4t_vk_put_u32(payload + 4, (uint32_t)token_len);
    memcpy(payload + 8, g_token, token_len);

    rc = raw_request_locked(UML4T_VK_OP_HELLO, payload, (uint32_t)len, &reply, &reply_len);
    free(payload);
    if (rc != 0) {
        return -1;
    }
    if (reply_len < 4 || uml4t_vk_get_i32(reply) != VK_SUCCESS) {
        free(reply);
        drop_locked();
        return -1;
    }
    free(reply);
    g_hello_done = 1;
    return 0;
}

static int rpc_locked(uint16_t opcode, const uint8_t *payload, uint32_t len,
                      uint8_t **reply, uint32_t *reply_len) {
    if (connect_locked() != 0) {
        return -1;
    }
    if (opcode != UML4T_VK_OP_HELLO && handshake_locked() != 0) {
        return -1;
    }
    return raw_request_locked(opcode, payload, len, reply, reply_len);
}

/* Locked wrapper: returns the VkResult from the reply and hands over the payload. */
static VkResult rpc_call(uint16_t opcode, const uint8_t *payload, uint32_t len,
                         uint8_t **reply, uint32_t *reply_len) {
    uint8_t *r = NULL;
    uint32_t rl = 0;
    int rc;

    pthread_mutex_lock(&g_lock);
    rc = rpc_locked(opcode, payload, len, &r, &rl);
    pthread_mutex_unlock(&g_lock);
    if (rc != 0 || rl < 4) {
        free(r);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *reply = r;
    *reply_len = rl;
    return (VkResult)uml4t_vk_get_i32(r);
}

/* ------------------------------------------------------------------------- */
/* ICD objects                                                               */
/* ------------------------------------------------------------------------- */

static uml4t_vk_object *object_new(uint32_t type, uint64_t host_id) {
    uml4t_vk_object *obj = calloc(1, sizeof *obj);

    if (!obj) {
        return NULL;
    }
    obj->loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    obj->type = type;
    obj->host_id = host_id;
    obj->magic = UML4T_VK_ICD_OBJECT_MAGIC;
    return obj;
}

static uml4t_vk_object *as_object(uintptr_t handle, uint32_t type) {
    uml4t_vk_object *obj = (uml4t_vk_object *)handle;

    if (!obj || obj->magic != UML4T_VK_ICD_OBJECT_MAGIC || obj->type != type) {
        return NULL;
    }
    return obj;
}

static uint64_t pd_host_id(VkPhysicalDevice pd) {
    uml4t_vk_object *obj = as_object((uintptr_t)pd, UML4T_VK_OBJ_PHYSICAL_DEVICE);

    return obj ? obj->host_id : 0;
}

static VkPhysicalDevice cached_pd_locked(uint64_t host_id) {
    uml4t_vk_object *obj;
    uint32_t i;

    for (i = 0; i < g_pd_count; i++) {
        if (g_pd_ids[i] == host_id) {
            return (VkPhysicalDevice)g_pds[i];
        }
    }
    if (g_pd_count >= UML4T_VK_MAX_PDS) {
        return VK_NULL_HANDLE;
    }
    obj = object_new(UML4T_VK_OBJ_PHYSICAL_DEVICE, host_id);
    if (!obj) {
        return VK_NULL_HANDLE;
    }
    g_pd_ids[g_pd_count] = host_id;
    g_pds[g_pd_count] = obj;
    g_pd_count++;
    return (VkPhysicalDevice)obj;
}

/* Track a M2b object on its device so vkDestroyDevice can free leftovers. */
static int node_add(uml4t_vk_device *dev, uml4t_vk_object *obj) {
    uml4t_vk_node *node = calloc(1, sizeof *node);

    if (!node) {
        return -1;
    }
    node->obj = obj;
    pthread_mutex_lock(&g_lock);
    node->next = dev->children;
    dev->children = node;
    pthread_mutex_unlock(&g_lock);
    return 0;
}

static void node_remove(uml4t_vk_device *dev, uml4t_vk_object *obj) {
    uml4t_vk_node **link;

    pthread_mutex_lock(&g_lock);
    link = &dev->children;
    while (*link && (*link)->obj != obj) {
        link = &(*link)->next;
    }
    if (*link) {
        uml4t_vk_node *node = *link;

        *link = node->next;
        free(node);
    }
    pthread_mutex_unlock(&g_lock);
}

/* ------------------------------------------------------------------------- */
/* payload builder                                                           */
/* ------------------------------------------------------------------------- */

typedef struct {
    uint8_t *data;
    size_t len;
    size_t cap;
    int oom;
} uml4t_buf;

static void buf_need(uml4t_buf *b, size_t n) {
    uint8_t *data;
    size_t cap;

    if (b->oom || b->len + n <= b->cap) {
        return;
    }
    cap = b->cap ? b->cap : 128;
    while (cap < b->len + n) {
        cap *= 2;
    }
    data = realloc(b->data, cap);
    if (!data) {
        b->oom = 1;
        return;
    }
    b->data = data;
    b->cap = cap;
}

static void buf_u32(uml4t_buf *b, uint32_t v) {
    buf_need(b, 4);
    if (b->oom) {
        return;
    }
    uml4t_vk_put_u32(b->data + b->len, v);
    b->len += 4;
}

static void buf_u64(uml4t_buf *b, uint64_t v) {
    buf_need(b, 8);
    if (b->oom) {
        return;
    }
    uml4t_vk_put_u64(b->data + b->len, v);
    b->len += 8;
}

static void buf_bytes(uml4t_buf *b, const void *p, size_t n) {
    buf_need(b, n);
    if (b->oom) {
        return;
    }
    if (n) {
        memcpy(b->data + b->len, p, n);
    }
    b->len += n;
}

static void buf_str(uml4t_buf *b, const char *s) {
    size_t n = s ? strlen(s) : 0;

    buf_u32(b, (uint32_t)n);
    buf_bytes(b, s, n);
}

static void buf_free(uml4t_buf *b) {
    free(b->data);
    b->data = NULL;
    b->len = 0;
    b->cap = 0;
}

/* ------------------------------------------------------------------------- */
/* M4: pNext chain forwarding                                                */
/* ------------------------------------------------------------------------- */

#define UML4T_VK_MAX_CHAIN 32u

typedef struct {
    uint32_t s_type;
    uint32_t size;
    void *ptr;
} uml4t_vk_chain_entry;

/*
 * The guest knows the size of every struct it chains; the daemon rebuilds
 * the chain from (sType, size) pairs. Unknown sTypes are skipped (size 0) and
 * stay untouched in the guest.
 */
static size_t feature_struct_size(uint32_t s_type) {
    switch (s_type) {
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2:
        return sizeof(VkPhysicalDeviceFeatures2);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_1_FEATURES:
        return sizeof(VkPhysicalDeviceVulkan11Features);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES:
        return sizeof(VkPhysicalDeviceVulkan12Features);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES:
        return sizeof(VkPhysicalDeviceVulkan13Features);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_4_FEATURES:
        return sizeof(VkPhysicalDeviceVulkan14Features);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MULTIVIEW_FEATURES:
        return sizeof(VkPhysicalDeviceMultiviewFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_16BIT_STORAGE_FEATURES:
        return sizeof(VkPhysicalDevice16BitStorageFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_8BIT_STORAGE_FEATURES:
        return sizeof(VkPhysicalDevice8BitStorageFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_ATOMIC_INT64_FEATURES:
        return sizeof(VkPhysicalDeviceShaderAtomicInt64Features);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES:
        return sizeof(VkPhysicalDeviceShaderFloat16Int8Features);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DESCRIPTOR_INDEXING_FEATURES:
        return sizeof(VkPhysicalDeviceDescriptorIndexingFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SCALAR_BLOCK_LAYOUT_FEATURES:
        return sizeof(VkPhysicalDeviceScalarBlockLayoutFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_UNIFORM_BUFFER_STANDARD_LAYOUT_FEATURES:
        return sizeof(VkPhysicalDeviceUniformBufferStandardLayoutFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGELESS_FRAMEBUFFER_FEATURES:
        return sizeof(VkPhysicalDeviceImagelessFramebufferFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SEPARATE_DEPTH_STENCIL_LAYOUTS_FEATURES:
        return sizeof(VkPhysicalDeviceSeparateDepthStencilLayoutsFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_SUBGROUP_EXTENDED_TYPES_FEATURES:
        return sizeof(VkPhysicalDeviceShaderSubgroupExtendedTypesFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES:
        return sizeof(VkPhysicalDeviceTimelineSemaphoreFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_BUFFER_DEVICE_ADDRESS_FEATURES:
        return sizeof(VkPhysicalDeviceBufferDeviceAddressFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_HOST_QUERY_RESET_FEATURES:
        return sizeof(VkPhysicalDeviceHostQueryResetFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_DEMOTE_TO_HELPER_INVOCATION_FEATURES:
        return sizeof(VkPhysicalDeviceShaderDemoteToHelperInvocationFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SYNCHRONIZATION_2_FEATURES:
        return sizeof(VkPhysicalDeviceSynchronization2Features);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ZERO_INITIALIZE_WORKGROUP_MEMORY_FEATURES:
        return sizeof(VkPhysicalDeviceZeroInitializeWorkgroupMemoryFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_ROBUSTNESS_FEATURES:
        return sizeof(VkPhysicalDeviceImageRobustnessFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_SIZE_CONTROL_FEATURES:
        return sizeof(VkPhysicalDeviceSubgroupSizeControlFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_INLINE_UNIFORM_BLOCK_FEATURES:
        return sizeof(VkPhysicalDeviceInlineUniformBlockFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TEXTURE_COMPRESSION_ASTC_HDR_FEATURES:
        return sizeof(VkPhysicalDeviceTextureCompressionASTCHDRFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_TERMINATE_INVOCATION_FEATURES:
        return sizeof(VkPhysicalDeviceShaderTerminateInvocationFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DYNAMIC_RENDERING_FEATURES:
        return sizeof(VkPhysicalDeviceDynamicRenderingFeatures);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ROBUSTNESS_2_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceRobustness2FeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTENDED_DYNAMIC_STATE_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceExtendedDynamicStateFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTENDED_DYNAMIC_STATE_2_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceExtendedDynamicState2FeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTENDED_DYNAMIC_STATE_3_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceExtendedDynamicState3FeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TRANSFORM_FEEDBACK_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceTransformFeedbackFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_CONDITIONAL_RENDERING_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceConditionalRenderingFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_LINE_RASTERIZATION_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceLineRasterizationFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VERTEX_ATTRIBUTE_DIVISOR_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceVertexAttributeDivisorFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_INDEX_TYPE_UINT8_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceIndexTypeUint8FeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRIMITIVE_TOPOLOGY_LIST_RESTART_FEATURES_EXT:
        return sizeof(VkPhysicalDevicePrimitiveTopologyListRestartFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_CUSTOM_BORDER_COLOR_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceCustomBorderColorFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_COLOR_WRITE_ENABLE_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceColorWriteEnableFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DEPTH_CLIP_ENABLE_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceDepthClipEnableFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DEPTH_CLIP_CONTROL_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceDepthClipControlFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FRAGMENT_SHADER_INTERLOCK_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceFragmentShaderInterlockFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MULTISAMPLED_RENDER_TO_SINGLE_SAMPLED_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceMultisampledRenderToSingleSampledFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_GRAPHICS_PIPELINE_LIBRARY_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceGraphicsPipelineLibraryFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceProvokingVertexFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_NON_SEAMLESS_CUBE_MAP_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceNonSeamlessCubeMapFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_4444_FORMATS_FEATURES_EXT:
        return sizeof(VkPhysicalDevice4444FormatsFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_2D_VIEW_OF_3D_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceImage2DViewOf3DFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ATTACHMENT_FEEDBACK_LOOP_LAYOUT_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceAttachmentFeedbackLoopLayoutFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_RASTERIZATION_ORDER_ATTACHMENT_ACCESS_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceRasterizationOrderAttachmentAccessFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_LEGACY_VERTEX_ATTRIBUTES_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceLegacyVertexAttributesFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DEPTH_CLAMP_ZERO_ONE_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceDepthClampZeroOneFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MAINTENANCE_5_FEATURES_KHR:
        return sizeof(VkPhysicalDeviceMaintenance5FeaturesKHR);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MAINTENANCE_6_FEATURES_KHR:
        return sizeof(VkPhysicalDeviceMaintenance6FeaturesKHR);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MAINTENANCE_7_FEATURES_KHR:
        return sizeof(VkPhysicalDeviceMaintenance7FeaturesKHR);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DYNAMIC_RENDERING_LOCAL_READ_FEATURES_KHR:
        return sizeof(VkPhysicalDeviceDynamicRenderingLocalReadFeaturesKHR);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VERTEX_INPUT_DYNAMIC_STATE_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceVertexInputDynamicStateFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_OBJECT_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceShaderObjectFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DESCRIPTOR_BUFFER_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceDescriptorBufferFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_PRIORITY_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceMemoryPriorityFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PAGEABLE_DEVICE_LOCAL_MEMORY_FEATURES_EXT:
        return sizeof(VkPhysicalDevicePageableDeviceLocalMemoryFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MAP_MEMORY_PLACED_FEATURES_EXT:
        return sizeof(VkPhysicalDeviceMapMemoryPlacedFeaturesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRIMITIVES_GENERATED_QUERY_FEATURES_EXT:
        return sizeof(VkPhysicalDevicePrimitivesGeneratedQueryFeaturesEXT);
    default:
        return 0;
    }
}

static size_t properties_struct_size(uint32_t s_type) {
    switch (s_type) {
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2:
        return sizeof(VkPhysicalDeviceProperties2);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_1_PROPERTIES:
        return sizeof(VkPhysicalDeviceVulkan11Properties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_PROPERTIES:
        return sizeof(VkPhysicalDeviceVulkan12Properties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_PROPERTIES:
        return sizeof(VkPhysicalDeviceVulkan13Properties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_4_PROPERTIES:
        return sizeof(VkPhysicalDeviceVulkan14Properties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRIVER_PROPERTIES:
        return sizeof(VkPhysicalDeviceDriverProperties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PCI_BUS_INFO_PROPERTIES_EXT:
        return sizeof(VkPhysicalDevicePCIBusInfoPropertiesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MAINTENANCE_3_PROPERTIES:
        return sizeof(VkPhysicalDeviceMaintenance3Properties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MAINTENANCE_5_PROPERTIES_KHR:
        return sizeof(VkPhysicalDeviceMaintenance5PropertiesKHR);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ROBUSTNESS_2_PROPERTIES_EXT:
        return sizeof(VkPhysicalDeviceRobustness2PropertiesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DESCRIPTOR_INDEXING_PROPERTIES:
        return sizeof(VkPhysicalDeviceDescriptorIndexingProperties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_PROPERTIES:
        return sizeof(VkPhysicalDeviceTimelineSemaphoreProperties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MULTIVIEW_PROPERTIES:
        return sizeof(VkPhysicalDeviceMultiviewProperties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_PROPERTIES:
        return sizeof(VkPhysicalDeviceSubgroupProperties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_MEMORY_HOST_PROPERTIES_EXT:
        return sizeof(VkPhysicalDeviceExternalMemoryHostPropertiesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTENDED_DYNAMIC_STATE_3_PROPERTIES_EXT:
        return sizeof(VkPhysicalDeviceExtendedDynamicState3PropertiesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_LINE_RASTERIZATION_PROPERTIES_EXT:
        return sizeof(VkPhysicalDeviceLineRasterizationPropertiesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VERTEX_ATTRIBUTE_DIVISOR_PROPERTIES_EXT:
        return sizeof(VkPhysicalDeviceVertexAttributeDivisorPropertiesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TRANSFORM_FEEDBACK_PROPERTIES_EXT:
        return sizeof(VkPhysicalDeviceTransformFeedbackPropertiesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_CUSTOM_BORDER_COLOR_PROPERTIES_EXT:
        return sizeof(VkPhysicalDeviceCustomBorderColorPropertiesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_GRAPHICS_PIPELINE_LIBRARY_PROPERTIES_EXT:
        return sizeof(VkPhysicalDeviceGraphicsPipelineLibraryPropertiesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROVOKING_VERTEX_PROPERTIES_EXT:
        return sizeof(VkPhysicalDeviceProvokingVertexPropertiesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DEPTH_STENCIL_RESOLVE_PROPERTIES:
        return sizeof(VkPhysicalDeviceDepthStencilResolveProperties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FLOAT_CONTROLS_PROPERTIES:
        return sizeof(VkPhysicalDeviceFloatControlsProperties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_CONSERVATIVE_RASTERIZATION_PROPERTIES_EXT:
        return sizeof(VkPhysicalDeviceConservativeRasterizationPropertiesEXT);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SAMPLER_FILTER_MINMAX_PROPERTIES:
        return sizeof(VkPhysicalDeviceSamplerFilterMinmaxProperties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_INLINE_UNIFORM_BLOCK_PROPERTIES:
        return sizeof(VkPhysicalDeviceInlineUniformBlockProperties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_SIZE_CONTROL_PROPERTIES:
        return sizeof(VkPhysicalDeviceSubgroupSizeControlProperties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TEXEL_BUFFER_ALIGNMENT_PROPERTIES:
        return sizeof(VkPhysicalDeviceTexelBufferAlignmentProperties);
    case VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_PROPERTIES_2:
        return sizeof(VkPhysicalDeviceMemoryProperties2);
    default:
        return 0;
    }
}

static uint32_t chain_collect(VkBaseOutStructure *first, uml4t_vk_chain_entry *entries,
                              size_t (*size_of)(uint32_t)) {
    uint32_t n = 0;
    VkBaseOutStructure *s;

    for (s = first; s && n < UML4T_VK_MAX_CHAIN; s = s->pNext) {
        entries[n].s_type = (uint32_t)s->sType;
        entries[n].size = (uint32_t)size_of((uint32_t)s->sType);
        entries[n].ptr = s;
        if (!entries[n].size) {
            log_msg("chain: skipping unknown sType %u", (unsigned)s->sType);
        }
        n++;
    }
    return n;
}

static void chain_encode(uml4t_buf *b, const uml4t_vk_chain_entry *entries, uint32_t n) {
    uint32_t i;

    buf_u32(b, n);
    for (i = 0; i < n; i++) {
        buf_u32(b, entries[i].s_type);
        buf_u32(b, entries[i].size);
        if (entries[i].size) {
            buf_bytes(b, entries[i].ptr, entries[i].size);
        }
    }
}

/*
 * Copies the reply chain back into the guest structs. sType and pNext (the
 * first 16 bytes on LP64) are preserved; everything after is host data.
 */
static void chain_decode(const uint8_t *reply, uint32_t reply_len, uint32_t offset,
                         const uml4t_vk_chain_entry *entries, uint32_t n) {
    uint32_t count;
    uint32_t i;
    uint32_t next = 0;

    if (!reply || reply_len < offset + 4) {
        return;
    }
    count = uml4t_vk_get_u32(reply + offset);
    offset += 4;
    for (i = 0; i < count; i++) {
        uint32_t s_type;
        uint32_t size;
        uint32_t j;

        if (offset + 8 > reply_len) {
            return;
        }
        s_type = uml4t_vk_get_u32(reply + offset);
        size = uml4t_vk_get_u32(reply + offset + 4);
        offset += 8;
        if (offset + size > reply_len) {
            return;
        }
        for (j = next; j < n; j++) {
            if (entries[j].s_type == s_type) {
                if (entries[j].size && size >= 16 && entries[j].size >= 16) {
                    uint32_t copy = size < entries[j].size ? size : entries[j].size;
                    memcpy((uint8_t *)entries[j].ptr + 16, reply + offset + 16,
                           copy - 16);
                }
                next = j + 1;
                break;
            }
        }
        offset += size;
    }
}

/* ------------------------------------------------------------------------- */
/* instance                                                                  */
/* ------------------------------------------------------------------------- */

VKAPI_ATTR VkResult VKAPI_CALL vkCreateInstance(const VkInstanceCreateInfo *pCreateInfo,
                                               const VkAllocationCallbacks *pAllocator,
                                               VkInstance *pInstance) {
    const VkApplicationInfo *app;
    uml4t_buf b = {0};
    uml4t_vk_object *obj;
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    uint32_t i;
    VkResult result;

    (void)pAllocator;
    if (!pCreateInfo || !pInstance) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pInstance = VK_NULL_HANDLE;
    if (pCreateInfo->enabledExtensionCount &&
        !pCreateInfo->ppEnabledExtensionNames) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    app = pCreateInfo->pApplicationInfo;
    {
        /* The ICD supports 1.3; the instance's negotiated version is the
         * lower of the app's request and that. Forwarded on device creation. */
        uint32_t requested = app && app->apiVersion ? app->apiVersion : VK_API_VERSION_1_0;
        uint32_t supported = VK_API_VERSION_1_3;

        pthread_mutex_lock(&g_lock);
        g_api_version = requested < supported ? requested : supported;
        pthread_mutex_unlock(&g_lock);
    }
    buf_u32(&b, app ? app->apiVersion : 0);
    buf_u32(&b, app ? app->applicationVersion : 0);
    buf_u32(&b, app ? app->engineVersion : 0);
    buf_str(&b, app && app->pApplicationName ? app->pApplicationName : "");
    buf_str(&b, app && app->pEngineName ? app->pEngineName : "");
    buf_u32(&b, pCreateInfo->enabledExtensionCount);
    for (i = 0; i < pCreateInfo->enabledExtensionCount; i++) {
        buf_str(&b, pCreateInfo->ppEnabledExtensionNames[i]);
    }
    if (b.oom) {
        buf_free(&b);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }

    result = rpc_call(UML4T_VK_OP_INSTANCE_CREATE, b.data, (uint32_t)b.len,
                      &reply, &reply_len);
    buf_free(&b);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    obj = object_new(UML4T_VK_OBJ_INSTANCE, uml4t_vk_get_u64(reply + 4));
    free(reply);
    if (!obj) {
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pInstance = (VkInstance)obj;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyInstance(VkInstance instance,
                                            const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_object *obj = as_object((uintptr_t)instance, UML4T_VK_OBJ_INSTANCE);

    (void)pAllocator;
    if (!obj) {
        return;
    }
    {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, obj->host_id);
        (void)rpc_call(UML4T_VK_OP_INSTANCE_DESTROY, payload, sizeof payload,
                       &reply, &reply_len);
        free(reply);
    }

    /* Physical-device handles (and the extension cache) die with the instance. */
    pthread_mutex_lock(&g_lock);
    for (uint32_t i = 0; i < g_pd_count; i++) {
        free(g_pds[i]);
    }
    g_pd_count = 0;
    memset(g_pd_ids, 0, sizeof g_pd_ids);
    free(g_device_ext_cache.items);
    memset(&g_device_ext_cache, 0, sizeof g_device_ext_cache);
    g_api_version = 0;
    pthread_mutex_unlock(&g_lock);

    obj->loader_magic = 0;
    free(obj);
}

VKAPI_ATTR VkResult VKAPI_CALL vkEnumerateInstanceExtensionProperties(
    const char *pLayerName, uint32_t *pPropertyCount,
    VkExtensionProperties *pProperties) {
    static const VkExtensionProperties extensions[] = {
        {VK_KHR_SURFACE_EXTENSION_NAME, VK_KHR_SURFACE_SPEC_VERSION},
        {VK_KHR_XLIB_SURFACE_EXTENSION_NAME, VK_KHR_XLIB_SURFACE_SPEC_VERSION},
        {"VK_KHR_xcb_surface", 6},
    };
    const uint32_t total = (uint32_t)(sizeof extensions / sizeof extensions[0]);
    uint32_t written;

    if (pLayerName) {
        return VK_ERROR_LAYER_NOT_PRESENT;
    }
    if (!pPropertyCount) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (!pProperties) {
        *pPropertyCount = total;
        return VK_SUCCESS;
    }
    written = *pPropertyCount < total ? *pPropertyCount : total;
    memcpy(pProperties, extensions, written * sizeof extensions[0]);
    *pPropertyCount = written;
    return written < total ? VK_INCOMPLETE : VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkEnumerateInstanceVersion(uint32_t *pApiVersion) {
    if (!pApiVersion) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pApiVersion = VK_MAKE_VERSION(1, 3, 0);
    return VK_SUCCESS;
}

/* ------------------------------------------------------------------------- */
/* physical devices                                                          */
/* ------------------------------------------------------------------------- */

VKAPI_ATTR VkResult VKAPI_CALL vkEnumeratePhysicalDevices(
    VkInstance instance, uint32_t *pPhysicalDeviceCount,
    VkPhysicalDevice *pPhysicalDevices) {
    uml4t_vk_object *obj = as_object((uintptr_t)instance, UML4T_VK_OBJ_INSTANCE);
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    uint32_t count;
    uint32_t available;
    uint32_t written = 0;
    VkResult result;

    if (!obj || !pPhysicalDeviceCount) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    result = rpc_call(UML4T_VK_OP_ENUM_PHYSICAL_DEVICES, NULL, 0, &reply, &reply_len);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    count = uml4t_vk_get_u32(reply + 4);
    if (count > (reply_len - 8) / 8) {
        count = (reply_len - 8) / 8;
    }
    if (!pPhysicalDevices) {
        *pPhysicalDeviceCount = count;
        free(reply);
        return VK_SUCCESS;
    }
    available = *pPhysicalDeviceCount;
    pthread_mutex_lock(&g_lock);
    for (uint32_t i = 0; i < count && written < available; i++) {
        VkPhysicalDevice pd =
            cached_pd_locked(uml4t_vk_get_u64(reply + 8 + (size_t)i * 8));
        if (pd) {
            pPhysicalDevices[written++] = pd;
        }
    }
    pthread_mutex_unlock(&g_lock);
    free(reply);
    *pPhysicalDeviceCount = written;
    return written < count ? VK_INCOMPLETE : VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkGetPhysicalDeviceProperties(
    VkPhysicalDevice physicalDevice, VkPhysicalDeviceProperties *pProperties) {
    uint64_t id = pd_host_id(physicalDevice);
    uint8_t payload[8];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;

    if (!pProperties) {
        return;
    }
    memset(pProperties, 0, sizeof *pProperties);
    if (!id) {
        return;
    }
    uml4t_vk_put_u64(payload, id);
    if (rpc_call(UML4T_VK_OP_PD_PROPERTIES, payload, sizeof payload, &reply,
                 &reply_len) == VK_SUCCESS &&
        reply_len >= 4 + sizeof *pProperties) {
        memcpy(pProperties, reply + 4, sizeof *pProperties);
    }
    free(reply);
}

VKAPI_ATTR void VKAPI_CALL vkGetPhysicalDeviceFeatures(
    VkPhysicalDevice physicalDevice, VkPhysicalDeviceFeatures *pFeatures) {
    uint64_t id = pd_host_id(physicalDevice);
    uint8_t payload[8];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;

    if (!pFeatures) {
        return;
    }
    memset(pFeatures, 0, sizeof *pFeatures);
    if (!id) {
        return;
    }
    uml4t_vk_put_u64(payload, id);
    if (rpc_call(UML4T_VK_OP_PD_FEATURES, payload, sizeof payload, &reply,
                 &reply_len) == VK_SUCCESS &&
        reply_len >= 4 + sizeof *pFeatures) {
        memcpy(pFeatures, reply + 4, sizeof *pFeatures);
    }
    free(reply);
    /* The Mali geometry-shader compiler segfaults on zink's GS SPIR-V
     * (cmpbe_v2_compile_multiple_shaders), so report GS unsupported: zink then
     * uses its no-GS path (point sizes degrade to 1px). */
    pFeatures->geometryShader = VK_FALSE;
}

VKAPI_ATTR void VKAPI_CALL vkGetPhysicalDeviceQueueFamilyProperties(
    VkPhysicalDevice physicalDevice, uint32_t *pQueueFamilyPropertyCount,
    VkQueueFamilyProperties *pQueueFamilyProperties) {
    uint64_t id = pd_host_id(physicalDevice);
    uint8_t payload[8];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    uint32_t count;
    uint32_t written;

    if (!pQueueFamilyPropertyCount) {
        return;
    }
    if (!id) {
        *pQueueFamilyPropertyCount = 0;
        return;
    }
    uml4t_vk_put_u64(payload, id);
    if (rpc_call(UML4T_VK_OP_PD_QUEUE_FAMILIES, payload, sizeof payload, &reply,
                 &reply_len) != VK_SUCCESS ||
        reply_len < 8) {
        free(reply);
        *pQueueFamilyPropertyCount = 0;
        return;
    }
    count = uml4t_vk_get_u32(reply + 4);
    if (count > (reply_len - 8) / sizeof(VkQueueFamilyProperties)) {
        count = (uint32_t)((reply_len - 8) / sizeof(VkQueueFamilyProperties));
    }
    if (!pQueueFamilyProperties) {
        *pQueueFamilyPropertyCount = count;
        free(reply);
        return;
    }
    written = *pQueueFamilyPropertyCount < count ? *pQueueFamilyPropertyCount : count;
    if (written) {
        memcpy(pQueueFamilyProperties, reply + 8,
               (size_t)written * sizeof(VkQueueFamilyProperties));
    }
    free(reply);
    *pQueueFamilyPropertyCount = written;
}

VKAPI_ATTR void VKAPI_CALL vkGetPhysicalDeviceMemoryProperties(
    VkPhysicalDevice physicalDevice,
    VkPhysicalDeviceMemoryProperties *pMemoryProperties) {
    uint64_t id = pd_host_id(physicalDevice);
    uint8_t payload[8];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;

    if (!pMemoryProperties) {
        return;
    }
    memset(pMemoryProperties, 0, sizeof *pMemoryProperties);
    if (!id) {
        return;
    }
    uml4t_vk_put_u64(payload, id);
    if (rpc_call(UML4T_VK_OP_PD_MEMORY, payload, sizeof payload, &reply,
                 &reply_len) == VK_SUCCESS &&
        reply_len >= 4 + sizeof *pMemoryProperties) {
        memcpy(pMemoryProperties, reply + 4, sizeof *pMemoryProperties);
    }
    free(reply);
    /*
     * Mappings are a guest-side copy written back before each submission (see
     * memory_sync_device), so host-visible memory behaves coherently at
     * submission boundaries. Keep the host's HOST_COHERENT flag: apps (vkmark)
     * search for a HOST_VISIBLE|HOST_COHERENT type and give up otherwise.
     */
}

/*
 * The ICD can only forward what it implements: advertising an extension the
 * loader then cannot resolve in vk_icdGetPhysicalDeviceProcAddr aborts the
 * process ("ICD ... does not support GetPhysicalDevice..."). Keep this list
 * in sync with the entry points exported by lookup_proc.
 */
/* TEMPORARY bisect helper: comma-separated extra extension names. */
static int extra_extension(const char *name) {
    const char *list = getenv("UML4T_VK_EXTRA_EXT");
    size_t len;

    if (!list) {
        return 0;
    }
    len = strlen(name);
    for (const char *p = list; (p = strstr(p, name)); p += len) {
        if ((p == list || p[-1] == ',') && (p[len] == 0 || p[len] == ',')) {
            return 1;
        }
    }
    return 0;
}

static int supported_device_extension(const char *name) {
    if (getenv("UML4T_VK_ALL_EXT") || extra_extension(name)) {
        return 1;
    }
    static const char *const names[] = {
        "VK_KHR_timeline_semaphore",
        "VK_EXT_robustness2",
        "VK_EXT_descriptor_indexing",
        "VK_KHR_maintenance1",
        "VK_EXT_custom_border_color",
        "VK_EXT_line_rasterization",
    };

    for (size_t i = 0; i < sizeof names / sizeof names[0]; i++) {
        if (strcmp(name, names[i]) == 0) {
            return 1;
        }
    }
    return 0;
}

/* Extensions the ICD implements itself: WSI is guest-local, maintenance5 /
 * robustness2 are emulated over the core entry points and image_format_list
 * is a no-op (the ICD never forwards an image's pNext chain). Always
 * advertised, merged with the host list (never duplicated). */
static const struct {
    const char *name;
    uint32_t spec_version;
} g_emulated_device_extensions[] = {
    {VK_KHR_SWAPCHAIN_EXTENSION_NAME, VK_KHR_SWAPCHAIN_SPEC_VERSION},
    {VK_KHR_MAINTENANCE_5_EXTENSION_NAME, VK_KHR_MAINTENANCE_5_SPEC_VERSION},
    {VK_EXT_ROBUSTNESS_2_EXTENSION_NAME, VK_EXT_ROBUSTNESS_2_SPEC_VERSION},
    {VK_KHR_IMAGE_FORMAT_LIST_EXTENSION_NAME, VK_KHR_IMAGE_FORMAT_LIST_SPEC_VERSION},
};

/* Fetch the supported device extension list from the daemon (malloc'd items). */
static VkResult fetch_device_extensions(uint64_t id, uint32_t *count_out,
                                        uint8_t **items_out) {
    uint8_t payload[8];
    uint8_t *reply = NULL;
    uint8_t *items = NULL;
    uint32_t reply_len = 0;
    uint32_t count;
    VkResult result;

    uml4t_vk_put_u64(payload, id);
    result = rpc_call(UML4T_VK_OP_PD_EXTENSIONS, payload, sizeof payload,
                      &reply, &reply_len);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    count = uml4t_vk_get_u32(reply + 4);
    if (count > (reply_len - 8) / sizeof(VkExtensionProperties)) {
        count = (uint32_t)((reply_len - 8) / sizeof(VkExtensionProperties));
    }
    if (count) {
        items = malloc((size_t)count * sizeof(VkExtensionProperties));
        if (!items) {
            free(reply);
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }
        memcpy(items, reply + 8, (size_t)count * sizeof(VkExtensionProperties));
    }
    free(reply);
    /* Drop host extensions the ICD does not forward, then append the ones the
     * ICD implements itself (merged, no duplicates). */
    {
        uint32_t kept = 0;

        for (uint32_t i = 0; i < count; i++) {
            VkExtensionProperties props;

            memcpy(&props, items + (size_t)i * sizeof props, sizeof props);
            if (strcmp(props.extensionName, VK_KHR_SWAPCHAIN_EXTENSION_NAME) == 0 ||
                supported_device_extension(props.extensionName)) {
                if (kept != i) {
                    memcpy(items + (size_t)kept * sizeof props,
                           items + (size_t)i * sizeof props, sizeof props);
                }
                kept++;
            }
        }
        count = kept;
    }
    for (size_t e = 0; e < sizeof g_emulated_device_extensions /
                               sizeof g_emulated_device_extensions[0];
         e++) {
        const char *name = g_emulated_device_extensions[e].name;
        VkExtensionProperties extra;
        uint8_t *grown;
        int present = 0;

        for (uint32_t i = 0; i < count; i++) {
            memcpy(&extra, items + (size_t)i * sizeof extra, sizeof extra);
            if (strcmp(extra.extensionName, name) == 0) {
                present = 1;
                break;
            }
        }
        if (present) {
            continue;
        }
        grown = realloc(items, (size_t)(count + 1) * sizeof(VkExtensionProperties));
        if (!grown) {
            free(items);
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }
        items = grown;
        memset(&extra, 0, sizeof extra);
        memcpy(extra.extensionName, name, strlen(name));
        extra.specVersion = g_emulated_device_extensions[e].spec_version;
        memcpy(items + (size_t)count * sizeof extra, &extra, sizeof extra);
        count++;
    }
    *count_out = count;
    *items_out = items;
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkEnumerateDeviceExtensionProperties(
    VkPhysicalDevice physicalDevice, const char *pLayerName,
    uint32_t *pPropertyCount, VkExtensionProperties *pProperties) {
    uint64_t id = pd_host_id(physicalDevice);
    uint32_t count = 0;
    uint32_t written;
    uint8_t *items = NULL;
    VkResult result;

    if (pLayerName) {
        return VK_ERROR_LAYER_NOT_PRESENT;
    }
    if (!pPropertyCount || !id) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    if (!pProperties) {
        /* Count query: fetch once and cache for the second call. */
        result = fetch_device_extensions(id, &count, &items);
        if (result != VK_SUCCESS) {
            return result;
        }
        pthread_mutex_lock(&g_lock);
        free(g_device_ext_cache.items);
        g_device_ext_cache.items = items;
        g_device_ext_cache.count = count;
        g_device_ext_cache.pd = id;
        g_device_ext_cache.valid = 1;
        pthread_mutex_unlock(&g_lock);
        *pPropertyCount = count;
        return VK_SUCCESS;
    }

    pthread_mutex_lock(&g_lock);
    if (g_device_ext_cache.valid && g_device_ext_cache.pd == id) {
        count = g_device_ext_cache.count;
        written = *pPropertyCount < count ? *pPropertyCount : count;
        if (written) {
            memcpy(pProperties, g_device_ext_cache.items,
                   (size_t)written * sizeof(VkExtensionProperties));
        }
        pthread_mutex_unlock(&g_lock);
        *pPropertyCount = written;
        return written < count ? VK_INCOMPLETE : VK_SUCCESS;
    }
    pthread_mutex_unlock(&g_lock);

    /* No cached list (the loader skipped the count query): ask the daemon. */
    result = fetch_device_extensions(id, &count, &items);
    if (result != VK_SUCCESS) {
        return result;
    }
    written = *pPropertyCount < count ? *pPropertyCount : count;
    if (written) {
        memcpy(pProperties, items, (size_t)written * sizeof(VkExtensionProperties));
    }
    free(items);
    *pPropertyCount = written;
    return written < count ? VK_INCOMPLETE : VK_SUCCESS;
}

/* ------------------------------------------------------------------------- */
/* core 1.1 "*2" variants: fill the base struct, ignore pNext chains          */
/* ------------------------------------------------------------------------- */

VKAPI_ATTR void VKAPI_CALL vkGetPhysicalDeviceProperties2(
    VkPhysicalDevice physicalDevice, VkPhysicalDeviceProperties2 *pProperties) {
    uint64_t id = pd_host_id(physicalDevice);
    uml4t_vk_chain_entry entries[UML4T_VK_MAX_CHAIN];
    uint32_t count;
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;

    if (!pProperties) {
        return;
    }
    if (!id) {
        memset(&pProperties->properties, 0, sizeof pProperties->properties);
        return;
    }
    count = chain_collect((VkBaseOutStructure *)pProperties, entries,
                          properties_struct_size);
    buf_u64(&b, id);
    chain_encode(&b, entries, count);
    if (b.oom) {
        buf_free(&b);
        return;
    }
    if (rpc_call(UML4T_VK_OP_PD_PROPERTIES2, b.data, (uint32_t)b.len, &reply,
                 &reply_len) == VK_SUCCESS) {
        chain_decode(reply, reply_len, 4, entries, count);
    }
    buf_free(&b);
    free(reply);
}

/* The host may not support the extensions the ICD emulates, so the chain reply
 * can carry zeros for them: force the features the ICD really provides. */
static void override_emulated_features(uint32_t count,
                                       const uml4t_vk_chain_entry *entries) {
    for (uint32_t i = 0; i < count; i++) {
        if (!entries[i].size) {
            continue;
        }
        if (entries[i].s_type ==
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ROBUSTNESS_2_FEATURES_EXT) {
            ((VkPhysicalDeviceRobustness2FeaturesEXT *)entries[i].ptr)
                ->nullDescriptor = VK_TRUE;
        } else if (entries[i].s_type ==
                   VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MAINTENANCE_5_FEATURES_KHR) {
            ((VkPhysicalDeviceMaintenance5FeaturesKHR *)entries[i].ptr)->maintenance5 =
                VK_TRUE;
        }
    }
}

VKAPI_ATTR void VKAPI_CALL vkGetPhysicalDeviceFeatures2(
    VkPhysicalDevice physicalDevice, VkPhysicalDeviceFeatures2 *pFeatures) {
    uint64_t id = pd_host_id(physicalDevice);
    uml4t_vk_chain_entry entries[UML4T_VK_MAX_CHAIN];
    uint32_t count;
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;

    if (!pFeatures) {
        return;
    }
    if (!id) {
        memset(&pFeatures->features, 0, sizeof pFeatures->features);
        return;
    }
    count = chain_collect((VkBaseOutStructure *)pFeatures, entries,
                          feature_struct_size);
    buf_u64(&b, id);
    chain_encode(&b, entries, count);
    if (b.oom) {
        buf_free(&b);
        return;
    }
    if (rpc_call(UML4T_VK_OP_PD_FEATURES2, b.data, (uint32_t)b.len, &reply,
                 &reply_len) == VK_SUCCESS) {
        chain_decode(reply, reply_len, 4, entries, count);
    }
    buf_free(&b);
    free(reply);
    override_emulated_features(count, entries);
    /* See vkGetPhysicalDeviceFeatures: the Mali GS compiler crashes. */
    pFeatures->features.geometryShader = VK_FALSE;
}

VKAPI_ATTR void VKAPI_CALL vkGetPhysicalDeviceQueueFamilyProperties2(
    VkPhysicalDevice physicalDevice, uint32_t *pQueueFamilyPropertyCount,
    VkQueueFamilyProperties2 *pQueueFamilyProperties) {
    uint32_t capacity;
    uint32_t count;
    VkQueueFamilyProperties *base;

    if (!pQueueFamilyPropertyCount) {
        return;
    }
    if (!pQueueFamilyProperties) {
        vkGetPhysicalDeviceQueueFamilyProperties(
            physicalDevice, pQueueFamilyPropertyCount, NULL);
        return;
    }
    capacity = *pQueueFamilyPropertyCount;
    if (!capacity) {
        return;
    }
    base = malloc((size_t)capacity * sizeof *base);
    if (!base) {
        *pQueueFamilyPropertyCount = 0;
        return;
    }
    count = capacity;
    vkGetPhysicalDeviceQueueFamilyProperties(physicalDevice, &count, base);
    for (uint32_t i = 0; i < count; i++) {
        pQueueFamilyProperties[i].queueFamilyProperties = base[i];
    }
    free(base);
    *pQueueFamilyPropertyCount = count;
}

VKAPI_ATTR void VKAPI_CALL vkGetPhysicalDeviceMemoryProperties2(
    VkPhysicalDevice physicalDevice,
    VkPhysicalDeviceMemoryProperties2 *pMemoryProperties) {
    if (!pMemoryProperties) {
        return;
    }
    vkGetPhysicalDeviceMemoryProperties(physicalDevice,
                                        &pMemoryProperties->memoryProperties);
}

VKAPI_ATTR void VKAPI_CALL vkGetPhysicalDeviceFormatProperties2(
    VkPhysicalDevice physicalDevice, VkFormat format,
    VkFormatProperties2 *pFormatProperties) {
    const VkBaseInStructure *next;

    if (!pFormatProperties) {
        return;
    }
    vkGetPhysicalDeviceFormatProperties(physicalDevice, format,
                                        &pFormatProperties->formatProperties);
    /*
     * The daemon forwards the 32-bit VkFormatProperties only. Vulkan 1.3
     * clients (Mesa zink) read VkFormatProperties3 from the pNext chain, so
     * mirror the same flags into the 64-bit fields instead of leaving them
     * zero (which reads as "format unsupported").
     */
    for (next = (const VkBaseInStructure *)pFormatProperties->pNext; next;
         next = next->pNext) {
        if (next->sType == VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_3) {
            VkFormatProperties3 *props3 = (VkFormatProperties3 *)next;

            props3->linearTilingFeatures = (VkFormatFeatureFlags2)
                pFormatProperties->formatProperties.linearTilingFeatures;
            props3->optimalTilingFeatures = (VkFormatFeatureFlags2)
                pFormatProperties->formatProperties.optimalTilingFeatures;
            props3->bufferFeatures = (VkFormatFeatureFlags2)
                pFormatProperties->formatProperties.bufferFeatures;
        }
    }
}

VKAPI_ATTR VkResult VKAPI_CALL vkGetPhysicalDeviceImageFormatProperties2(
    VkPhysicalDevice physicalDevice,
    const VkPhysicalDeviceImageFormatInfo2 *pImageFormatInfo,
    VkImageFormatProperties2 *pImageFormatProperties) {
    if (!pImageFormatInfo || !pImageFormatProperties) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    memset(&pImageFormatProperties->imageFormatProperties, 0,
           sizeof pImageFormatProperties->imageFormatProperties);
    /* The daemon only answers the plain query; pNext chains (external
     * handles, DRM modifiers, format lists) are not forwarded. */
    return vkGetPhysicalDeviceImageFormatProperties(
        physicalDevice, pImageFormatInfo->format, pImageFormatInfo->type,
        pImageFormatInfo->tiling, pImageFormatInfo->usage, pImageFormatInfo->flags,
        &pImageFormatProperties->imageFormatProperties);
}

/* ------------------------------------------------------------------------- */
/* devices and queues (M1b)                                                  */
/* ------------------------------------------------------------------------- */

VKAPI_ATTR VkResult VKAPI_CALL vkCreateDevice(
    VkPhysicalDevice physicalDevice, const VkDeviceCreateInfo *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkDevice *pDevice) {
    uml4t_vk_object *pd =
        as_object((uintptr_t)physicalDevice, UML4T_VK_OBJ_PHYSICAL_DEVICE);
    VkQueueFamilyProperties *families = NULL;
    uint32_t family_count = 0;
    uint32_t granted_family[UML4T_VK_MAX_QUEUE_INFOS];
    uint32_t granted_count[UML4T_VK_MAX_QUEUE_INFOS];
    uint32_t queue_infos;
    uml4t_vk_chain_entry entries[UML4T_VK_MAX_CHAIN];
    VkPhysicalDeviceFeatures2 core;
    uml4t_vk_device *dev;
    uml4t_buf b = {0};
    uint32_t count;
    uint32_t i;
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pAllocator;
    if (!pDevice) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pDevice = VK_NULL_HANDLE;
    if (!pd || !pCreateInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    /*
     * M4f: accept the whole queue array a real client (ANGLE, zink) asks for.
     * Counts are clamped to the host family's queueCount below; the hard cap
     * keeps the wire payload bounded.
     */
    queue_infos = pCreateInfo->queueCreateInfoCount;
    if (queue_infos == 0 || queue_infos > UML4T_VK_MAX_QUEUE_INFOS ||
        !pCreateInfo->pQueueCreateInfos) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (pCreateInfo->enabledLayerCount) {
        return VK_ERROR_LAYER_NOT_PRESENT;
    }

    vkGetPhysicalDeviceQueueFamilyProperties(physicalDevice, &family_count, NULL);
    if (family_count) {
        families = calloc(family_count, sizeof *families);
        if (!families) {
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }
        vkGetPhysicalDeviceQueueFamilyProperties(physicalDevice, &family_count, families);
    }

    memset(&core, 0, sizeof core);
    core.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2;
    count = chain_collect((VkBaseOutStructure *)pCreateInfo->pNext, entries,
                          feature_struct_size);
    if (pCreateInfo->pEnabledFeatures && count < UML4T_VK_MAX_CHAIN) {
        core.features = *pCreateInfo->pEnabledFeatures;
        entries[count].s_type = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2;
        entries[count].size = sizeof core;
        entries[count].ptr = &core;
        count++;
    }

    for (i = 0; i < pCreateInfo->enabledExtensionCount; i++) {
        log_msg("device ext: %s", pCreateInfo->ppEnabledExtensionNames[i]);
    }
    for (i = 0; i < count; i++) {
        log_msg("device feature sType=%u size=%u", entries[i].s_type, entries[i].size);
    }
    buf_u64(&b, pd->host_id);
    buf_u32(&b, queue_infos);
    for (i = 0; i < queue_infos; i++) {
        const VkDeviceQueueCreateInfo *queue = &pCreateInfo->pQueueCreateInfos[i];
        uint32_t max_queues = 0;
        uint32_t requested = queue->queueCount;
        uint32_t granted;
        uint32_t j;

        if (families && queue->queueFamilyIndex < family_count) {
            max_queues = families[queue->queueFamilyIndex].queueCount;
        }
        if (max_queues == 0) {
            free(families);
            buf_free(&b);
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        granted = requested ? requested : 1;
        if (granted > max_queues) {
            granted = max_queues;
        }
        granted_family[i] = queue->queueFamilyIndex;
        granted_count[i] = granted;
        buf_u32(&b, queue->queueFamilyIndex);
        buf_u32(&b, granted);
        for (j = 0; j < granted; j++) {
            float priority = 1.0f;
            uint32_t bits;

            if (queue->pQueuePriorities && j < requested) {
                priority = queue->pQueuePriorities[j];
            }
            if (!(priority >= 0.0f)) {
                priority = 0.0f; /* also maps NaN to 0 */
            }
            if (priority > 1.0f) {
                priority = 1.0f;
            }
            memcpy(&bits, &priority, sizeof bits);
            buf_u32(&b, bits);
        }
        log_msg("device queue: family=%u requested=%u granted=%u",
                queue->queueFamilyIndex, requested, granted);
    }
    free(families);
    families = NULL;
    buf_u32(&b, g_api_version);
    buf_u32(&b, pCreateInfo->enabledExtensionCount);
    for (i = 0; i < pCreateInfo->enabledExtensionCount; i++) {
        buf_str(&b, pCreateInfo->ppEnabledExtensionNames[i]);
    }
    chain_encode(&b, entries, count);
    if (b.oom) {
        buf_free(&b);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    result = rpc_call(UML4T_VK_OP_DEVICE_CREATE, b.data, (uint32_t)b.len, &reply,
                      &reply_len);
    buf_free(&b);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    dev = calloc(1, sizeof *dev);
    if (!dev) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    dev->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    dev->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    dev->base.type = UML4T_VK_OBJ_DEVICE;
    dev->base.host_id = uml4t_vk_get_u64(reply + 4);
    /*
     * The daemon answers with the feature subset the host actually enabled;
     * copy it back into the app's structs (sType/pNext are preserved). Entries
     * it omitted were emulated guest-side and keep the requested values.
     */
    chain_decode(reply, reply_len, 12, entries, count);
    free(reply);

    /* Pre-create one queue handle per granted (family, index) pair. */
    for (i = 0; i < queue_infos; i++) {
        uint32_t j;

        for (j = 0; j < granted_count[i]; j++) {
            uml4t_vk_queue *queue = calloc(1, sizeof *queue);

            if (!queue) {
                continue;
            }
            queue->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
            queue->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
            queue->base.type = UML4T_VK_OBJ_QUEUE;
            queue->base.pad = j;
            queue->base.host_id = dev->base.host_id;
            queue->family = granted_family[i];
            queue->index = j;
            queue->device = dev;
            queue->next = dev->queues;
            dev->queues = queue;
        }
    }
    *pDevice = (VkDevice)dev;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkGetDeviceQueue(VkDevice device, uint32_t queueFamilyIndex,
                                           uint32_t queueIndex, VkQueue *pQueue) {
    uml4t_vk_device *dev;
    uml4t_vk_queue *queue;

    if (!pQueue) {
        return;
    }
    *pQueue = VK_NULL_HANDLE;
    dev = (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    if (!dev) {
        return;
    }
    pthread_mutex_lock(&g_lock);
    for (queue = dev->queues; queue; queue = queue->next) {
        if (queue->family == queueFamilyIndex && queue->index == queueIndex) {
            pthread_mutex_unlock(&g_lock);
            *pQueue = (VkQueue)queue;
            return;
        }
    }
    /* Lenient fallback for a pair the app did not request up front. */
    queue = calloc(1, sizeof *queue);
    if (queue) {
        queue->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
        queue->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
        queue->base.type = UML4T_VK_OBJ_QUEUE;
        queue->base.pad = queueIndex;
        queue->base.host_id = dev->base.host_id;
        queue->family = queueFamilyIndex;
        queue->index = queueIndex;
        queue->device = dev;
        queue->next = dev->queues;
        dev->queues = queue;
    }
    pthread_mutex_unlock(&g_lock);
    *pQueue = (VkQueue)queue;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyDevice(VkDevice device,
                                          const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_queue *queue;

    (void)pAllocator;
    if (!dev) {
        return;
    }
    {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, dev->base.host_id);
        (void)rpc_call(UML4T_VK_OP_DEVICE_DESTROY, payload, sizeof payload, &reply,
                       &reply_len);
        free(reply);
    }

    pthread_mutex_lock(&g_lock);
    queue = dev->queues;
    dev->queues = NULL;
    while (dev->pools) {
        uml4t_vk_pool *pool = dev->pools;

        dev->pools = pool->next;
        while (pool->cmds) {
            uml4t_vk_cmd *cmd = pool->cmds;

            pool->cmds = cmd->next;
            cmd->base.loader_magic = 0;
            free(cmd->rec_data);
            free(cmd);
        }
        pool->base.loader_magic = 0;
        free(pool);
    }
    while (dev->buffers) {
        uml4t_vk_buffer *buffer = dev->buffers;

        dev->buffers = buffer->next;
        buffer->base.loader_magic = 0;
        free(buffer);
    }
    while (dev->memories) {
        uml4t_vk_memory *memory = dev->memories;

        dev->memories = memory->next;
        while (memory->mappings) {
            uml4t_vk_mapping *mapping = memory->mappings;

            memory->mappings = mapping->next;
            free(mapping->ptr);
            free(mapping->shadow);
            free(mapping);
        }
        memory->base.loader_magic = 0;
        free(memory);
    }
    pthread_mutex_unlock(&g_lock);
    /* M2b children: the daemon frees them with the device, so only the
     * guest-side objects are released here. */
    pthread_mutex_lock(&g_lock);
    while (dev->children) {
        uml4t_vk_node *node = dev->children;

        dev->children = node->next;
        node->obj->loader_magic = 0;
        free(node->obj);
        free(node);
    }
    pthread_mutex_unlock(&g_lock);
    while (queue) {
        uml4t_vk_queue *next = queue->next;

        queue->base.loader_magic = 0;
        free(queue);
        queue = next;
    }
    dev->base.loader_magic = 0;
    free(dev);
}

/* ------------------------------------------------------------------------- */
/* M2a: memory, buffers, mapping (RPC opcodes 30-37)                         */
/* ------------------------------------------------------------------------- */

VKAPI_ATTR VkResult VKAPI_CALL vkAllocateMemory(
    VkDevice device, const VkMemoryAllocateInfo *pAllocateInfo,
    const VkAllocationCallbacks *pAllocator, VkDeviceMemory *pMemory) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_memory *memory;
    uint8_t payload[20];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pAllocator;
    if (!pMemory) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pMemory = VK_NULL_HANDLE;
    if (!dev || !pAllocateInfo || pAllocateInfo->allocationSize == 0) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    uml4t_vk_put_u64(payload, dev->base.host_id);
    uml4t_vk_put_u64(payload + 8, pAllocateInfo->allocationSize);
    uml4t_vk_put_u32(payload + 16, pAllocateInfo->memoryTypeIndex);
    result = rpc_call(UML4T_VK_OP_MEMORY_ALLOCATE, payload, sizeof payload, &reply,
                      &reply_len);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    memory = calloc(1, sizeof *memory);
    if (!memory) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    memory->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    memory->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    memory->base.type = UML4T_VK_OBJ_MEMORY;
    memory->base.host_id = uml4t_vk_get_u64(reply + 4);
    memory->size = pAllocateInfo->allocationSize;
    memory->type_index = pAllocateInfo->memoryTypeIndex;
    memory->device = dev;
    free(reply);

    pthread_mutex_lock(&g_lock);
    memory->next = dev->memories;
    dev->memories = memory;
    pthread_mutex_unlock(&g_lock);
    *pMemory = (VkDeviceMemory)memory;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkFreeMemory(VkDevice device, VkDeviceMemory memoryHandle,
                                       const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_memory *memory =
        (uml4t_vk_memory *)as_object((uintptr_t)memoryHandle, UML4T_VK_OBJ_MEMORY);
    uml4t_vk_device *dev;
    uint8_t payload[8];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;

    (void)device;
    (void)pAllocator;
    if (!memory) {
        return;
    }
    uml4t_vk_put_u64(payload, memory->base.host_id);
    (void)rpc_call(UML4T_VK_OP_MEMORY_FREE, payload, sizeof payload, &reply, &reply_len);
    free(reply);

    pthread_mutex_lock(&g_lock);
    dev = memory->device;
    if (dev) {
        uml4t_vk_memory **link = &dev->memories;

        while (*link && *link != memory) {
            link = &(*link)->next;
        }
        if (*link == memory) {
            *link = memory->next;
        }
    }
    for (uint32_t i = 0; i < memory->binding_count; i++) {
        if (memory->bindings[i].local) {
            memory->bindings[i].local->memory = 0;
            memory->bindings[i].local->memory_obj = NULL;
        }
    }
    while (memory->mappings) {
        uml4t_vk_mapping *mapping = memory->mappings;

        memory->mappings = mapping->next;
        free(mapping->ptr);
        free(mapping->shadow);
        free(mapping);
    }
    pthread_mutex_unlock(&g_lock);
    memory->base.loader_magic = 0;
    free(memory);
}

/* Copy [offset, offset+size) of a memory's host bindings into data. */
static VkResult memory_read_ranges(uml4t_vk_memory *memory, uint64_t offset,
                                   uint64_t size, uint8_t *data) {
    for (uint32_t i = 0; i < memory->binding_count; i++) {
        const uml4t_vk_binding *binding = &memory->bindings[i];
        uint64_t lo = max_u64(offset, binding->offset);
        uint64_t hi = min_u64(offset + size, binding->offset + binding->size);
        uint64_t done = 0;

        if (hi <= lo) {
            continue;
        }
        /* One RPC frame is capped at 1 MiB, so read the range in chunks. */
        while (done < hi - lo) {
            uint32_t len = (uint32_t)min_u64(hi - lo - done, UML4T_VK_RPC_CHUNK);
            uint8_t payload[20];
            uint8_t *reply = NULL;
            uint32_t reply_len = 0;
            VkResult result;

            uml4t_vk_put_u64(payload, binding->buffer);
            uml4t_vk_put_u64(payload + 8, lo - binding->offset + done);
            uml4t_vk_put_u32(payload + 16, len);
            result = rpc_call(UML4T_VK_OP_BUFFER_READ, payload, sizeof payload, &reply,
                              &reply_len);
            if (result != VK_SUCCESS || reply_len < 4 + len) {
                free(reply);
                return result != VK_SUCCESS ? result : VK_ERROR_MEMORY_MAP_FAILED;
            }
            memcpy(data + (lo - offset) + done, reply + 4, len);
            free(reply);
            done += len;
        }
    }
    return VK_SUCCESS;
}

/* Copy data into [offset, offset+size) of a memory's host bindings. Writes are
 * best effort, like vkUnmapMemory: there is no way to report per-range errors. */
static void memory_write_ranges(uml4t_vk_memory *memory, uint64_t offset,
                                uint64_t size, const uint8_t *data) {
    for (uint32_t i = 0; i < memory->binding_count; i++) {
        const uml4t_vk_binding *binding = &memory->bindings[i];
        uint64_t lo = max_u64(offset, binding->offset);
        uint64_t hi = min_u64(offset + size, binding->offset + binding->size);
        uint64_t done = 0;

        if (hi <= lo) {
            continue;
        }
        while (done < hi - lo) {
            uint32_t len = (uint32_t)min_u64(hi - lo - done, UML4T_VK_RPC_CHUNK);
            uml4t_buf payload = {0};
            uint8_t *reply = NULL;
            uint32_t reply_len = 0;

            buf_u64(&payload, binding->buffer);
            buf_u64(&payload, lo - binding->offset + done);
            buf_u32(&payload, len);
            buf_bytes(&payload, data + (lo - offset) + done, len);
            if (!payload.oom) {
                (void)rpc_call(UML4T_VK_OP_BUFFER_WRITE, payload.data,
                               (uint32_t)payload.len, &reply, &reply_len);
            }
            buf_free(&payload);
            free(reply);
            done += len;
        }
    }
}

/*
 * Write back the pages of one mapping that differ from the last synced host
 * content. The mapping is a guest-side copy, so without this every write an
 * application makes through a persistent mapping (zink never flushes) would
 * stay invisible to the daemon. Contiguous changed pages are coalesced into
 * one RPC up to the frame chunk size.
 */
static void mapping_sync_range(uml4t_vk_memory *memory, uml4t_vk_mapping *m,
                               uint64_t lo, uint64_t hi) {
    const uint64_t page = 4096;
    uint64_t begin, end, run_start = 0, run_end = 0;
    uint8_t *local = m->ptr;

    if (!memory || !m || !local || !m->shadow || hi <= lo) {
        return;
    }
    begin = max_u64(lo, m->offset);
    end = min_u64(hi, m->offset + m->size);
    if (end <= begin) {
        return;
    }
    for (uint64_t pos = begin; pos < end; pos += page) {
        uint64_t chunk = min_u64(page, end - pos);
        uint64_t rel = pos - m->offset;

        if (memcmp(local + rel, m->shadow + rel, chunk) != 0) {
            if (run_end == pos &&
                pos + chunk - run_start <= UML4T_VK_RPC_CHUNK) {
                run_end = pos + chunk;
            } else {
                if (run_end > run_start) {
                    memory_write_ranges(memory, run_start, run_end - run_start,
                                        local + (run_start - m->offset));
                }
                run_start = pos;
                run_end = pos + chunk;
            }
        } else if (run_end > run_start) {
            memory_write_ranges(memory, run_start, run_end - run_start,
                                local + (run_start - m->offset));
            run_start = run_end = 0;
        }
    }
    if (run_end > run_start) {
        memory_write_ranges(memory, run_start, run_end - run_start,
                            local + (run_start - m->offset));
    }
    memcpy(m->shadow + (begin - m->offset), local + (begin - m->offset),
           (size_t)(end - begin));
}

/* Write back every mapping of the device, called before each submission. */
static void memory_sync_device(uml4t_vk_device *dev) {
    uml4t_vk_memory *memory;

    for (memory = dev ? dev->memories : NULL; memory; memory = memory->next) {
        uml4t_vk_mapping *m;

        for (m = memory->mappings; m; m = m->next) {
            mapping_sync_range(memory, m, m->offset, m->offset + m->size);
        }
    }
}

VKAPI_ATTR VkResult VKAPI_CALL vkMapMemory(VkDevice device, VkDeviceMemory memoryHandle,
                                          VkDeviceSize offset, VkDeviceSize size,
                                          VkMemoryMapFlags flags, void **ppData) {
    uml4t_vk_memory *memory =
        (uml4t_vk_memory *)as_object((uintptr_t)memoryHandle, UML4T_VK_OBJ_MEMORY);
    uml4t_vk_mapping *mapping;
    uint8_t *local;

    (void)device;
    (void)flags;
    if (!ppData) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *ppData = NULL;
    if (!memory || offset > memory->size) {
        return VK_ERROR_MEMORY_MAP_FAILED;
    }
    if (size == VK_WHOLE_SIZE) {
        size = memory->size - offset;
    }
    if (size == 0 || size > memory->size - offset) {
        return VK_ERROR_MEMORY_MAP_FAILED;
    }
    local = calloc(1, (size_t)size);
    if (!local) {
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    {
        VkResult result = memory_read_ranges(memory, offset, size, local);

        if (result != VK_SUCCESS) {
            free(local);
            return result;
        }
    }

    mapping = calloc(1, sizeof *mapping);
    if (!mapping) {
        free(local);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    mapping->shadow = malloc((size_t)size);
    if (!mapping->shadow) {
        free(local);
        free(mapping);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    memcpy(mapping->shadow, local, (size_t)size);
    mapping->offset = offset;
    mapping->size = size;
    mapping->ptr = local;
    log_msg("map memory %llu offset %llu size %llu",
            (unsigned long long)memory->base.host_id, (unsigned long long)offset,
            (unsigned long long)size);
    pthread_mutex_lock(&g_lock);
    mapping->next = memory->mappings;
    memory->mappings = mapping;
    pthread_mutex_unlock(&g_lock);
    *ppData = local;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkUnmapMemory(VkDevice device, VkDeviceMemory memoryHandle) {
    uml4t_vk_memory *memory =
        (uml4t_vk_memory *)as_object((uintptr_t)memoryHandle, UML4T_VK_OBJ_MEMORY);
    uml4t_vk_mapping *mapping;

    (void)device;
    if (!memory) {
        return;
    }
    pthread_mutex_lock(&g_lock);
    mapping = memory->mappings;
    memory->mappings = NULL;
    pthread_mutex_unlock(&g_lock);

    while (mapping) {
        uml4t_vk_mapping *next = mapping->next;

        log_msg("unmap memory %llu offset %llu size %llu",
                (unsigned long long)memory->base.host_id,
                (unsigned long long)mapping->offset,
                (unsigned long long)mapping->size);
        mapping_sync_range(memory, mapping, mapping->offset,
                           mapping->offset + mapping->size);
        free(mapping->ptr);
        free(mapping->shadow);
        free(mapping);
        mapping = next;
    }
}

/*
 * The mapping is a guest-side copy: flushing writes it back to the host
 * buffer, invalidating refreshes it. Both are no-ops for unmapped ranges,
 * matching the spec's "the range must be mapped" requirement being the
 * caller's responsibility.
 */
VKAPI_ATTR VkResult VKAPI_CALL vkFlushMappedMemoryRanges(
    VkDevice device, uint32_t memoryRangeCount, const VkMappedMemoryRange *pMemoryRanges) {
    (void)device;
    if (memoryRangeCount && !pMemoryRanges) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    for (uint32_t i = 0; i < memoryRangeCount; i++) {
        const VkMappedMemoryRange *range = &pMemoryRanges[i];
        uml4t_vk_memory *memory =
            (uml4t_vk_memory *)as_object((uintptr_t)range->memory, UML4T_VK_OBJ_MEMORY);
        uint64_t offset, size;

        if (!memory || range->offset > memory->size) {
            continue;
        }
        offset = range->offset;
        size = range->size == VK_WHOLE_SIZE ? memory->size - offset : range->size;
        if (size > memory->size - offset) {
            size = memory->size - offset;
        }
        /* External synchronization (Vulkan) makes a concurrent map/unmap
         * impossible here, so iterate without holding g_lock across RPCs. */
        log_msg("flush memory %llu offset %llu size %llu",
                (unsigned long long)memory->base.host_id,
                (unsigned long long)offset, (unsigned long long)size);
        for (uml4t_vk_mapping *m = memory->mappings; m; m = m->next) {
            mapping_sync_range(memory, m, offset, offset + size);
        }
    }
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkInvalidateMappedMemoryRanges(
    VkDevice device, uint32_t memoryRangeCount, const VkMappedMemoryRange *pMemoryRanges) {
    (void)device;
    if (memoryRangeCount && !pMemoryRanges) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    for (uint32_t i = 0; i < memoryRangeCount; i++) {
        const VkMappedMemoryRange *range = &pMemoryRanges[i];
        uml4t_vk_memory *memory =
            (uml4t_vk_memory *)as_object((uintptr_t)range->memory, UML4T_VK_OBJ_MEMORY);
        uint64_t offset, size;

        if (!memory || range->offset > memory->size) {
            continue;
        }
        offset = range->offset;
        size = range->size == VK_WHOLE_SIZE ? memory->size - offset : range->size;
        if (size > memory->size - offset) {
            size = memory->size - offset;
        }
        for (uml4t_vk_mapping *m = memory->mappings; m; m = m->next) {
            uint64_t lo = max_u64(offset, m->offset);
            uint64_t hi = min_u64(offset + size, m->offset + m->size);

            if (hi > lo) {
                (void)memory_read_ranges(memory, lo, hi - lo,
                                         (uint8_t *)m->ptr + (lo - m->offset));
                if (m->shadow) {
                    memcpy(m->shadow + (lo - m->offset),
                           (const uint8_t *)m->ptr + (lo - m->offset),
                           (size_t)(hi - lo));
                }
            }
        }
    }
    return VK_SUCCESS;
}

/* VK_KHR_map_memory2 / Vulkan 1.4 core: same mapping, struct arguments. */
VKAPI_ATTR VkResult VKAPI_CALL vkMapMemory2(VkDevice device,
                                           const VkMemoryMapInfo *pMemoryMapInfo,
                                           void **ppData) {
    if (!pMemoryMapInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    return vkMapMemory(device, pMemoryMapInfo->memory, pMemoryMapInfo->offset,
                       pMemoryMapInfo->size, pMemoryMapInfo->flags, ppData);
}

VKAPI_ATTR VkResult VKAPI_CALL vkUnmapMemory2(VkDevice device,
                                             const VkMemoryUnmapInfo *pMemoryUnmapInfo) {
    if (!pMemoryUnmapInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    vkUnmapMemory(device, pMemoryUnmapInfo->memory);
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateBuffer(VkDevice device,
                                             const VkBufferCreateInfo *pCreateInfo,
                                             const VkAllocationCallbacks *pAllocator,
                                             VkBuffer *pBuffer) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_buffer *buffer;

    (void)pAllocator;
    if (!pBuffer) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pBuffer = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo || pCreateInfo->size == 0) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    buffer = calloc(1, sizeof *buffer);
    if (!buffer) {
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    buffer->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    buffer->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    buffer->base.type = UML4T_VK_OBJ_BUFFER;
    buffer->size = pCreateInfo->size;
    buffer->usage = pCreateInfo->usage;
    buffer->device = dev;
    pthread_mutex_lock(&g_lock);
    buffer->next = dev->buffers;
    dev->buffers = buffer;
    pthread_mutex_unlock(&g_lock);
    *pBuffer = (VkBuffer)buffer;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkGetBufferMemoryRequirements(
    VkDevice device, VkBuffer bufferHandle, VkMemoryRequirements *pMemoryRequirements) {
    uml4t_vk_buffer *buffer =
        (uml4t_vk_buffer *)as_object((uintptr_t)bufferHandle, UML4T_VK_OBJ_BUFFER);

    (void)device;
    if (!pMemoryRequirements) {
        return;
    }
    memset(pMemoryRequirements, 0, sizeof *pMemoryRequirements);
    if (!buffer) {
        return;
    }
    /* The daemon owns the real requirements; this is a conservative view. */
    pMemoryRequirements->size = buffer->size;
    pMemoryRequirements->alignment = 64;
    pMemoryRequirements->memoryTypeBits = 0xFFFFFFFFu;
}

VKAPI_ATTR VkResult VKAPI_CALL vkBindBufferMemory(VkDevice device, VkBuffer bufferHandle,
                                                 VkDeviceMemory memoryHandle,
                                                 VkDeviceSize memoryOffset) {
    uml4t_vk_buffer *buffer =
        (uml4t_vk_buffer *)as_object((uintptr_t)bufferHandle, UML4T_VK_OBJ_BUFFER);
    uml4t_vk_memory *memory =
        (uml4t_vk_memory *)as_object((uintptr_t)memoryHandle, UML4T_VK_OBJ_MEMORY);
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uint8_t payload[36];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    if (!buffer || !memory || !dev || buffer->memory) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (memoryOffset > memory->size || buffer->size > memory->size - memoryOffset) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pthread_mutex_lock(&g_lock);
    if (memory->binding_count >= UML4T_VK_MAX_BINDINGS) {
        pthread_mutex_unlock(&g_lock);
        return VK_ERROR_OUT_OF_DEVICE_MEMORY;
    }
    uml4t_vk_put_u64(payload, dev->base.host_id);
    uml4t_vk_put_u64(payload + 8, memory->base.host_id);
    uml4t_vk_put_u64(payload + 16, memoryOffset);
    uml4t_vk_put_u64(payload + 24, buffer->size);
    uml4t_vk_put_u32(payload + 32, buffer->usage);
    pthread_mutex_unlock(&g_lock);

    result = rpc_call(UML4T_VK_OP_BUFFER_CREATE, payload, sizeof payload, &reply,
                      &reply_len);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    buffer->base.host_id = uml4t_vk_get_u64(reply + 4);
    free(reply);
    buffer->memory = memory->base.host_id;
    buffer->offset = memoryOffset;
    buffer->memory_obj = memory;

    pthread_mutex_lock(&g_lock);
    memory->bindings[memory->binding_count].buffer = buffer->base.host_id;
    memory->bindings[memory->binding_count].offset = memoryOffset;
    memory->bindings[memory->binding_count].size = buffer->size;
    memory->bindings[memory->binding_count].local = buffer;
    memory->binding_count++;
    pthread_mutex_unlock(&g_lock);
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyBuffer(VkDevice device, VkBuffer bufferHandle,
                                          const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_buffer *buffer =
        (uml4t_vk_buffer *)as_object((uintptr_t)bufferHandle, UML4T_VK_OBJ_BUFFER);
    uml4t_vk_device *dev;

    (void)device;
    (void)pAllocator;
    if (!buffer) {
        return;
    }
    if (buffer->base.host_id) {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, buffer->base.host_id);
        (void)rpc_call(UML4T_VK_OP_BUFFER_DESTROY, payload, sizeof payload, &reply,
                       &reply_len);
        free(reply);
    }
    pthread_mutex_lock(&g_lock);
    if (buffer->memory_obj) {
        uml4t_vk_memory *memory = buffer->memory_obj;

        for (uint32_t i = 0; i < memory->binding_count; i++) {
            if (memory->bindings[i].local == buffer) {
                memory->bindings[i] = memory->bindings[memory->binding_count - 1];
                memory->binding_count--;
                break;
            }
        }
    }
    dev = buffer->device;
    if (dev) {
        uml4t_vk_buffer **link = &dev->buffers;

        while (*link && *link != buffer) {
            link = &(*link)->next;
        }
        if (*link == buffer) {
            *link = buffer->next;
        }
    }
    pthread_mutex_unlock(&g_lock);
    buffer->base.loader_magic = 0;
    free(buffer);
}

/* ------------------------------------------------------------------------- */
/* M2b: images, render passes, pipelines, fences                              */
/* ------------------------------------------------------------------------- */

/* Shared tail of every M2b destroy entry point. */
static void object_release(uml4t_vk_device *dev, uml4t_vk_object *obj) {
    if (dev) {
        node_remove(dev, obj);
    }
    obj->loader_magic = 0;
    free(obj);
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateImage(VkDevice device,
                                            const VkImageCreateInfo *pCreateInfo,
                                            const VkAllocationCallbacks *pAllocator,
                                            VkImage *pImage) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_image *image;
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pAllocator;
    if (!pImage) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pImage = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (pCreateInfo->imageType != VK_IMAGE_TYPE_2D || pCreateInfo->extent.depth != 1) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    log_msg("create image %ux%u format=%u usage=%x tiling=%u mips=%u layers=%u samples=%u",
            pCreateInfo->extent.width, pCreateInfo->extent.height,
            (unsigned)pCreateInfo->format, (unsigned)pCreateInfo->usage,
            (unsigned)pCreateInfo->tiling, pCreateInfo->mipLevels,
            pCreateInfo->arrayLayers, (unsigned)pCreateInfo->samples);
    buf_u64(&b, dev->base.host_id);
    buf_u32(&b, pCreateInfo->extent.width);
    buf_u32(&b, pCreateInfo->extent.height);
    buf_u32(&b, (uint32_t)pCreateInfo->format);
    buf_u32(&b, pCreateInfo->usage);
    buf_u32(&b, (uint32_t)pCreateInfo->tiling);
    buf_u32(&b, (uint32_t)pCreateInfo->imageType);
    buf_u32(&b, pCreateInfo->mipLevels);
    buf_u32(&b, pCreateInfo->arrayLayers);
    buf_u32(&b, (uint32_t)pCreateInfo->samples);
    if (b.oom) {
        buf_free(&b);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    result = rpc_call(UML4T_VK_OP_IMAGE_CREATE, b.data, (uint32_t)b.len, &reply, &reply_len);
    buf_free(&b);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8 + 8 + 8 + 4) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    image = calloc(1, sizeof *image);
    if (!image) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    image->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    image->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    image->base.type = UML4T_VK_OBJ_IMAGE;
    image->base.host_id = uml4t_vk_get_u64(reply + 4);
    image->size = uml4t_vk_get_u64(reply + 12);
    image->alignment = uml4t_vk_get_u64(reply + 20);
    image->memory_type_bits = uml4t_vk_get_u32(reply + 28);
    image->format = pCreateInfo->format;
    image->width = pCreateInfo->extent.width;
    image->height = pCreateInfo->extent.height;
    free(reply);
    if (node_add(dev, &image->base) != 0) {
        free(image);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pImage = (VkImage)image;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyImage(VkDevice device, VkImage imageHandle,
                                         const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_image *image = (uml4t_vk_image *)as_object((uintptr_t)imageHandle,
                                                        UML4T_VK_OBJ_IMAGE);

    (void)pAllocator;
    if (!image) {
        return;
    }
    if (image->base.host_id) {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, image->base.host_id);
        (void)rpc_call(UML4T_VK_OP_IMAGE_DESTROY, payload, sizeof payload, &reply,
                       &reply_len);
        free(reply);
    }
    object_release(dev, &image->base);
}

VKAPI_ATTR void VKAPI_CALL vkGetImageMemoryRequirements(
    VkDevice device, VkImage imageHandle, VkMemoryRequirements *pMemoryRequirements) {
    uml4t_vk_image *image = (uml4t_vk_image *)as_object((uintptr_t)imageHandle,
                                                        UML4T_VK_OBJ_IMAGE);

    (void)device;
    if (!pMemoryRequirements) {
        return;
    }
    memset(pMemoryRequirements, 0, sizeof *pMemoryRequirements);
    if (!image) {
        return;
    }
    pMemoryRequirements->size = image->size;
    pMemoryRequirements->alignment = image->alignment;
    pMemoryRequirements->memoryTypeBits = image->memory_type_bits;
}

VKAPI_ATTR VkResult VKAPI_CALL vkBindImageMemory(VkDevice device, VkImage imageHandle,
                                                VkDeviceMemory memoryHandle,
                                                VkDeviceSize memoryOffset) {
    uml4t_vk_image *image = (uml4t_vk_image *)as_object((uintptr_t)imageHandle,
                                                        UML4T_VK_OBJ_IMAGE);
    uml4t_vk_memory *memory = (uml4t_vk_memory *)as_object((uintptr_t)memoryHandle,
                                                           UML4T_VK_OBJ_MEMORY);
    uint8_t payload[24];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)device;
    if (!image || !memory || image->memory) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (memoryOffset > memory->size || image->size > memory->size - memoryOffset) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    uml4t_vk_put_u64(payload, image->base.host_id);
    uml4t_vk_put_u64(payload + 8, memory->base.host_id);
    uml4t_vk_put_u64(payload + 16, memoryOffset);
    result = rpc_call(UML4T_VK_OP_IMAGE_BIND, payload, sizeof payload, &reply, &reply_len);
    free(reply);
    if (result != VK_SUCCESS) {
        return result;
    }
    image->memory = memory->base.host_id;
    image->offset = memoryOffset;
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateImageView(VkDevice device,
                                                const VkImageViewCreateInfo *pCreateInfo,
                                                const VkAllocationCallbacks *pAllocator,
                                                VkImageView *pView) {
    uml4t_vk_image *image;
    uml4t_vk_image_view *view;
    uml4t_vk_device *dev;
    uint8_t payload[36];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pAllocator;
    if (!pView) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pView = VK_NULL_HANDLE;
    if (!pCreateInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    dev = (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    image = (uml4t_vk_image *)as_object((uintptr_t)pCreateInfo->image, UML4T_VK_OBJ_IMAGE);
    if (!dev || !image || !image->memory) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    uml4t_vk_put_u64(payload, image->base.host_id);
    uml4t_vk_put_u32(payload + 8, (uint32_t)pCreateInfo->viewType);
    uml4t_vk_put_u32(payload + 12, (uint32_t)pCreateInfo->format);
    uml4t_vk_put_u32(payload + 16, pCreateInfo->subresourceRange.aspectMask);
    uml4t_vk_put_u32(payload + 20, pCreateInfo->subresourceRange.baseMipLevel);
    uml4t_vk_put_u32(payload + 24, pCreateInfo->subresourceRange.levelCount);
    uml4t_vk_put_u32(payload + 28, pCreateInfo->subresourceRange.baseArrayLayer);
    uml4t_vk_put_u32(payload + 32, pCreateInfo->subresourceRange.layerCount);
    result = rpc_call(UML4T_VK_OP_IMAGE_VIEW_CREATE, payload, sizeof payload, &reply,
                      &reply_len);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    view = calloc(1, sizeof *view);
    if (!view) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    view->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    view->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    view->base.type = UML4T_VK_OBJ_IMAGE_VIEW;
    view->base.host_id = uml4t_vk_get_u64(reply + 4);
    view->image = image;
    free(reply);
    if (node_add(dev, &view->base) != 0) {
        free(view);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pView = (VkImageView)view;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyImageView(VkDevice device, VkImageView imageView,
                                             const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_image_view *view = (uml4t_vk_image_view *)as_object(
        (uintptr_t)imageView, UML4T_VK_OBJ_IMAGE_VIEW);

    (void)pAllocator;
    if (!view) {
        return;
    }
    {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, view->base.host_id);
        (void)rpc_call(UML4T_VK_OP_IMAGE_VIEW_DESTROY, payload, sizeof payload, &reply,
                       &reply_len);
        free(reply);
    }
    object_release(dev, &view->base);
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateRenderPass(VkDevice device,
                                                 const VkRenderPassCreateInfo *pCreateInfo,
                                                 const VkAllocationCallbacks *pAllocator,
                                                 VkRenderPass *pRenderPass) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    const VkAttachmentDescription *attachment;
    const VkSubpassDescription *subpass;
    uml4t_vk_render_pass *render_pass;
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pAllocator;
    if (!pRenderPass) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pRenderPass = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    /*
     * M4 supports 1..4 color attachments and one subpass. Explicit subpass
     * dependencies are accepted but not forwarded: the host render pass keeps
     * Vulkan's implicit external dependencies, and the application's own
     * barriers order the surrounding work.
     */
    log_msg("render pass: %u attachments, %u subpasses, %u deps", pCreateInfo->attachmentCount,
            pCreateInfo->subpassCount, pCreateInfo->dependencyCount);
    for (uint32_t i = 0; pCreateInfo->pAttachments && i < pCreateInfo->attachmentCount; i++) {
        log_msg("  attachment[%u] format=%d samples=%u load=%d store=%d init=%d final=%d",
                i, (int)pCreateInfo->pAttachments[i].format,
                (unsigned)pCreateInfo->pAttachments[i].samples,
                (int)pCreateInfo->pAttachments[i].loadOp,
                (int)pCreateInfo->pAttachments[i].storeOp,
                (int)pCreateInfo->pAttachments[i].initialLayout,
                (int)pCreateInfo->pAttachments[i].finalLayout);
    }
    for (uint32_t i = 0; pCreateInfo->pSubpasses && i < pCreateInfo->subpassCount; i++) {
        const VkSubpassDescription *sp = &pCreateInfo->pSubpasses[i];

        log_msg("  subpass[%u] colors=%u depth=%d inputs=%u resolve=%d", i,
                sp->colorAttachmentCount, sp->pDepthStencilAttachment != NULL,
                sp->inputAttachmentCount, sp->pResolveAttachments != NULL);
        for (uint32_t c = 0; sp->pColorAttachments && c < sp->colorAttachmentCount; c++) {
            log_msg("    color[%u] -> attachment %d", c,
                    (int)sp->pColorAttachments[c].attachment);
        }
        if (sp->pDepthStencilAttachment) {
            log_msg("    depth -> attachment %d",
                    (int)sp->pDepthStencilAttachment->attachment);
        }
    }
    if (pCreateInfo->attachmentCount == 0 || !pCreateInfo->pAttachments ||
        pCreateInfo->subpassCount != 1 || !pCreateInfo->pSubpasses ||
        (pCreateInfo->dependencyCount != 0 && !pCreateInfo->pDependencies)) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    if (pCreateInfo->attachmentCount > UML4T_VK_MAX_RENDER_ATTACHMENTS) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    subpass = &pCreateInfo->pSubpasses[0];
    if (subpass->pipelineBindPoint != VK_PIPELINE_BIND_POINT_GRAPHICS ||
        !subpass->pColorAttachments || subpass->inputAttachmentCount != 0 ||
        subpass->pResolveAttachments || subpass->preserveAttachmentCount != 0 ||
        subpass->colorAttachmentCount > UML4T_VK_MAX_COLOR_ATTACHMENTS ||
        subpass->colorAttachmentCount + (subpass->pDepthStencilAttachment ? 1u : 0u) >
            pCreateInfo->attachmentCount) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    for (uint32_t i = 0; i < subpass->colorAttachmentCount; i++) {
        if (subpass->pColorAttachments[i].attachment != i) {
            return VK_ERROR_FEATURE_NOT_PRESENT;
        }
    }
    {
        /* Optional depth/stencil attachment; it must be distinct from the
         * color references (colors are 0..color_count-1). */
        uint32_t depth_attachment = 0xFFFFFFFFu;
        uint32_t depth_layout = 0;

        if (subpass->pDepthStencilAttachment) {
            depth_attachment = subpass->pDepthStencilAttachment->attachment;
            depth_layout = (uint32_t)subpass->pDepthStencilAttachment->layout;
            if (depth_attachment >= pCreateInfo->attachmentCount ||
                depth_attachment < subpass->colorAttachmentCount) {
                return VK_ERROR_FEATURE_NOT_PRESENT;
            }
        }
        buf_u64(&b, dev->base.host_id);
        buf_u32(&b, pCreateInfo->attachmentCount);
        for (uint32_t i = 0; i < pCreateInfo->attachmentCount; i++) {
            attachment = &pCreateInfo->pAttachments[i];
            buf_u32(&b, (uint32_t)attachment->format);
            buf_u32(&b, (uint32_t)attachment->samples);
            buf_u32(&b, (uint32_t)attachment->loadOp);
            buf_u32(&b, (uint32_t)attachment->storeOp);
            buf_u32(&b, (uint32_t)attachment->stencilLoadOp);
            buf_u32(&b, (uint32_t)attachment->stencilStoreOp);
            buf_u32(&b, (uint32_t)attachment->initialLayout);
            buf_u32(&b, (uint32_t)attachment->finalLayout);
        }
        buf_u32(&b, depth_attachment);
        buf_u32(&b, depth_layout);
    }
    if (b.oom) {
        buf_free(&b);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    result = rpc_call(UML4T_VK_OP_RENDER_PASS_CREATE, b.data, (uint32_t)b.len, &reply,
                      &reply_len);
    buf_free(&b);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    render_pass = calloc(1, sizeof *render_pass);
    if (!render_pass) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    render_pass->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    render_pass->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    render_pass->base.type = UML4T_VK_OBJ_RENDER_PASS;
    render_pass->base.host_id = uml4t_vk_get_u64(reply + 4);
    free(reply);
    if (node_add(dev, &render_pass->base) != 0) {
        free(render_pass);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pRenderPass = (VkRenderPass)render_pass;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyRenderPass(VkDevice device, VkRenderPass renderPass,
                                              const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_render_pass *render_pass = (uml4t_vk_render_pass *)as_object(
        (uintptr_t)renderPass, UML4T_VK_OBJ_RENDER_PASS);

    (void)pAllocator;
    if (!render_pass) {
        return;
    }
    {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, render_pass->base.host_id);
        (void)rpc_call(UML4T_VK_OP_RENDER_PASS_DESTROY, payload, sizeof payload, &reply,
                       &reply_len);
        free(reply);
    }
    object_release(dev, &render_pass->base);
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateFramebuffer(
    VkDevice device, const VkFramebufferCreateInfo *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkFramebuffer *pFramebuffer) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_render_pass *render_pass;
    uml4t_vk_image_view *view;
    uml4t_vk_framebuffer *framebuffer;
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pAllocator;
    if (!pFramebuffer) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pFramebuffer = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo || pCreateInfo->attachmentCount == 0 ||
        !pCreateInfo->pAttachments || pCreateInfo->width == 0 ||
        pCreateInfo->height == 0 || pCreateInfo->layers == 0) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    if (pCreateInfo->attachmentCount > UML4T_VK_MAX_RENDER_ATTACHMENTS) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    render_pass = (uml4t_vk_render_pass *)as_object((uintptr_t)pCreateInfo->renderPass,
                                                   UML4T_VK_OBJ_RENDER_PASS);
    if (!render_pass) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    for (uint32_t i = 0; i < pCreateInfo->attachmentCount; i++) {
        view = (uml4t_vk_image_view *)as_object((uintptr_t)pCreateInfo->pAttachments[i],
                                               UML4T_VK_OBJ_IMAGE_VIEW);
        if (!view) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        buf_u64(&b, view->base.host_id);
    }
    {
        uml4t_buf head = {0};

        buf_u64(&head, dev->base.host_id);
        buf_u64(&head, render_pass->base.host_id);
        buf_u32(&head, pCreateInfo->attachmentCount);
        buf_u32(&head, pCreateInfo->width);
        buf_u32(&head, pCreateInfo->height);
        buf_u32(&head, pCreateInfo->layers);
        if (head.oom || b.oom) {
            buf_free(&head);
            buf_free(&b);
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }
        /* Header, then the attachment views, then the geometry fields. */
        {
            uint32_t total = (uint32_t)head.len + (uint32_t)b.len;
            uint8_t *joined = malloc(total);

            if (!joined) {
                buf_free(&head);
                buf_free(&b);
                return VK_ERROR_OUT_OF_HOST_MEMORY;
            }
            memcpy(joined, head.data, head.len);
            memcpy(joined + head.len, b.data, b.len);
            buf_free(&head);
            buf_free(&b);
            result = rpc_call(UML4T_VK_OP_FRAMEBUFFER_CREATE, joined, total, &reply,
                              &reply_len);
            free(joined);
        }
    }
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    framebuffer = calloc(1, sizeof *framebuffer);
    if (!framebuffer) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    framebuffer->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    framebuffer->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    framebuffer->base.type = UML4T_VK_OBJ_FRAMEBUFFER;
    framebuffer->base.host_id = uml4t_vk_get_u64(reply + 4);
    free(reply);
    if (node_add(dev, &framebuffer->base) != 0) {
        free(framebuffer);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pFramebuffer = (VkFramebuffer)framebuffer;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyFramebuffer(VkDevice device,
                                               VkFramebuffer framebufferHandle,
                                               const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_framebuffer *framebuffer = (uml4t_vk_framebuffer *)as_object(
        (uintptr_t)framebufferHandle, UML4T_VK_OBJ_FRAMEBUFFER);

    (void)pAllocator;
    if (!framebuffer) {
        return;
    }
    {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, framebuffer->base.host_id);
        (void)rpc_call(UML4T_VK_OP_FRAMEBUFFER_DESTROY, payload, sizeof payload, &reply,
                       &reply_len);
        free(reply);
    }
    object_release(dev, &framebuffer->base);
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateShaderModule(
    VkDevice device, const VkShaderModuleCreateInfo *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkShaderModule *pShaderModule) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_shader *shader;
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pAllocator;
    if (!pShaderModule) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pShaderModule = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo || !pCreateInfo->pCode || pCreateInfo->codeSize == 0 ||
        pCreateInfo->codeSize % 4 != 0) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    buf_u64(&b, dev->base.host_id);
    buf_u32(&b, (uint32_t)pCreateInfo->codeSize);
    buf_bytes(&b, pCreateInfo->pCode, pCreateInfo->codeSize);
    if (b.oom) {
        buf_free(&b);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    result = rpc_call(UML4T_VK_OP_SHADER_CREATE, b.data, (uint32_t)b.len, &reply,
                      &reply_len);
    buf_free(&b);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    shader = calloc(1, sizeof *shader);
    if (!shader) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    shader->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    shader->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    shader->base.type = UML4T_VK_OBJ_SHADER;
    shader->base.host_id = uml4t_vk_get_u64(reply + 4);
    log_msg("shader host=%llu", (unsigned long long)shader->base.host_id);
    free(reply);
    if (node_add(dev, &shader->base) != 0) {
        free(shader);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pShaderModule = (VkShaderModule)shader;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyShaderModule(VkDevice device,
                                                VkShaderModule shaderModule,
                                                const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_shader *shader = (uml4t_vk_shader *)as_object((uintptr_t)shaderModule,
                                                          UML4T_VK_OBJ_SHADER);

    (void)pAllocator;
    if (!shader) {
        return;
    }
    {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, shader->base.host_id);
        (void)rpc_call(UML4T_VK_OP_SHADER_DESTROY, payload, sizeof payload, &reply,
                       &reply_len);
        free(reply);
    }
    object_release(dev, &shader->base);
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreatePipelineLayout(
    VkDevice device, const VkPipelineLayoutCreateInfo *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkPipelineLayout *pPipelineLayout) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_pipeline_layout *layout;
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pAllocator;
    if (!pPipelineLayout) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pPipelineLayout = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    /* M4b: set layouts and push-constant ranges are forwarded by host id. */
    if (pCreateInfo->setLayoutCount > 32 || pCreateInfo->pushConstantRangeCount > 32 ||
        (pCreateInfo->setLayoutCount && !pCreateInfo->pSetLayouts) ||
        (pCreateInfo->pushConstantRangeCount && !pCreateInfo->pPushConstantRanges)) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    {
        uml4t_buf b = {0};

        buf_u64(&b, dev->base.host_id);
        buf_u32(&b, pCreateInfo->setLayoutCount);
        log_msg("pipeline layout: %u sets, %u push ranges",
                pCreateInfo->setLayoutCount, pCreateInfo->pushConstantRangeCount);
        for (uint32_t i = 0; i < pCreateInfo->setLayoutCount; i++) {
            uml4t_vk_object *set_layout = as_object(
                (uintptr_t)pCreateInfo->pSetLayouts[i], UML4T_VK_OBJ_DESCRIPTOR_SET_LAYOUT);

            if (!set_layout) {
                buf_free(&b);
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            buf_u64(&b, set_layout->host_id);
            log_msg("  set %u layout=%llu", i, (unsigned long long)set_layout->host_id);
        }
        buf_u32(&b, pCreateInfo->pushConstantRangeCount);
        for (uint32_t i = 0; i < pCreateInfo->pushConstantRangeCount; i++) {
            buf_u32(&b, pCreateInfo->pPushConstantRanges[i].stageFlags);
            buf_u32(&b, pCreateInfo->pPushConstantRanges[i].offset);
            buf_u32(&b, pCreateInfo->pPushConstantRanges[i].size);
            log_msg("  push range %u: stages %x offset %u size %u", i,
                    (unsigned)pCreateInfo->pPushConstantRanges[i].stageFlags,
                    pCreateInfo->pPushConstantRanges[i].offset,
                    pCreateInfo->pPushConstantRanges[i].size);
        }
        if (b.oom) {
            buf_free(&b);
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }
        result = rpc_call(UML4T_VK_OP_PIPELINE_LAYOUT_CREATE, b.data, (uint32_t)b.len, &reply,
                          &reply_len);
        buf_free(&b);
    }
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    layout = calloc(1, sizeof *layout);
    if (!layout) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    layout->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    layout->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    layout->base.type = UML4T_VK_OBJ_PIPELINE_LAYOUT;
    layout->base.host_id = uml4t_vk_get_u64(reply + 4);
    free(reply);
    if (node_add(dev, &layout->base) != 0) {
        free(layout);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pPipelineLayout = (VkPipelineLayout)layout;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyPipelineLayout(VkDevice device,
                                                  VkPipelineLayout pipelineLayout,
                                                  const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_pipeline_layout *layout = (uml4t_vk_pipeline_layout *)as_object(
        (uintptr_t)pipelineLayout, UML4T_VK_OBJ_PIPELINE_LAYOUT);

    (void)pAllocator;
    if (!layout) {
        return;
    }
    {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, layout->base.host_id);
        (void)rpc_call(UML4T_VK_OP_PIPELINE_LAYOUT_DESTROY, payload, sizeof payload,
                       &reply, &reply_len);
        free(reply);
    }
    object_release(dev, &layout->base);
}

/* Walk a pNext chain for VkPipelineRenderingCreateInfo (dynamic rendering). */
static const VkPipelineRenderingCreateInfo *find_pipeline_rendering_info(
    const void *chain) {
    const VkBaseInStructure *entry = (const VkBaseInStructure *)chain;

    while (entry) {
        if (entry->sType == VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO) {
            return (const VkPipelineRenderingCreateInfo *)entry;
        }
        entry = entry->pNext;
    }
    return NULL;
}

static uint32_t f32_bits(float value) {
    uint32_t bits;

    memcpy(&bits, &value, sizeof bits);
    return bits;
}

/* Encode one VkStencilOpState (NULL encodes all-zero fields). */
static void buf_stencil_state(uml4t_buf *b, const VkStencilOpState *state) {
    buf_u32(b, state ? (uint32_t)state->failOp : 0);
    buf_u32(b, state ? (uint32_t)state->passOp : 0);
    buf_u32(b, state ? (uint32_t)state->depthFailOp : 0);
    buf_u32(b, state ? (uint32_t)state->compareOp : 0);
    buf_u32(b, state ? state->compareMask : 0);
    buf_u32(b, state ? state->writeMask : 0);
    buf_u32(b, state ? state->reference : 0);
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateGraphicsPipelines(
    VkDevice device, VkPipelineCache pipelineCache, uint32_t createInfoCount,
    const VkGraphicsPipelineCreateInfo *pCreateInfos,
    const VkAllocationCallbacks *pAllocator, VkPipeline *pPipelines) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    const VkGraphicsPipelineCreateInfo *info;
    const VkPipelineShaderStageCreateInfo *vert = NULL;
    const VkPipelineShaderStageCreateInfo *frag = NULL;
    const VkPipelineShaderStageCreateInfo *geom = NULL;
    const VkPipelineRenderingCreateInfo *rendering;
    const VkPipelineDepthStencilStateCreateInfo *ds;
    uml4t_vk_render_pass *render_pass = NULL;
    uml4t_vk_pipeline_layout *layout;
    uml4t_vk_shader *vert_shader;
    uml4t_vk_shader *frag_shader = NULL;
    uml4t_vk_shader *geom_shader = NULL;
    uml4t_vk_pipeline *pipeline;
    uint32_t color_count;
    uint32_t dynamic_count;
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pipelineCache;
    (void)pAllocator;
    if (!pPipelines) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pPipelines[0] = VK_NULL_HANDLE;
    /* M2b creates one pipeline per call. */
    if (!dev || !pCreateInfos || createInfoCount != 1) {
        log_msg("graphics pipeline: unsupported createInfoCount=%u", createInfoCount);
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    info = &pCreateInfos[0];
    if (!info->layout || !info->pInputAssemblyState || !info->pViewportState ||
        !info->pRasterizationState || !info->pMultisampleState ||
        !info->pColorBlendState) {
        log_msg("graphics pipeline: null state layout=%d ia=%d vp=%d rs=%d ms=%d cb=%d dyn=%d",
                info->layout != NULL, info->pInputAssemblyState != NULL,
                info->pViewportState != NULL, info->pRasterizationState != NULL,
                info->pMultisampleState != NULL, info->pColorBlendState != NULL,
                info->pDynamicState != NULL);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    layout = (uml4t_vk_pipeline_layout *)as_object((uintptr_t)info->layout,
                                                  UML4T_VK_OBJ_PIPELINE_LAYOUT);
    if (!layout) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    rendering = NULL;
    if (info->renderPass) {
        render_pass = (uml4t_vk_render_pass *)as_object((uintptr_t)info->renderPass,
                                                       UML4T_VK_OBJ_RENDER_PASS);
        if (!render_pass) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        color_count = info->pColorBlendState->attachmentCount;
    } else {
        rendering = find_pipeline_rendering_info(info->pNext);
        if (!rendering || rendering->colorAttachmentCount == 0 ||
            !rendering->pColorAttachmentFormats) {
            return VK_ERROR_FEATURE_NOT_PRESENT;
        }
        if (rendering->viewMask != 0) {
            return VK_ERROR_FEATURE_NOT_PRESENT;
        }
        if (rendering->colorAttachmentCount > UML4T_VK_MAX_RENDER_ATTACHMENTS) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        color_count = rendering->colorAttachmentCount;
    }
    if (color_count == 0 || color_count > UML4T_VK_MAX_RENDER_ATTACHMENTS ||
        !info->pColorBlendState->pAttachments ||
        info->pColorBlendState->attachmentCount != color_count) {
        log_msg("graphics pipeline: color attachments %u (blend %u, dynamic rendering %d)",
                color_count, info->pColorBlendState->attachmentCount,
                rendering != NULL);
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    ds = info->pDepthStencilState;
    dynamic_count = info->pDynamicState ? info->pDynamicState->dynamicStateCount : 0;
    if (dynamic_count > UML4T_VK_MAX_DYNAMIC_STATES ||
        (dynamic_count && !info->pDynamicState->pDynamicStates)) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    for (uint32_t i = 0; i < info->stageCount; i++) {
        const VkPipelineShaderStageCreateInfo *stage = &info->pStages[i];

        if (!stage->pName || strcmp(stage->pName, "main") != 0) {
            log_msg("graphics pipeline: unsupported stage entry point");
            return VK_ERROR_FEATURE_NOT_PRESENT;
        }
        if (stage->pSpecializationInfo) {
            log_msg("graphics pipeline: stage 0x%x has %u spec constants (%u bytes)",
                    stage->stage, stage->pSpecializationInfo->mapEntryCount,
                    (unsigned)stage->pSpecializationInfo->dataSize);
        }
        if (stage->stage == VK_SHADER_STAGE_VERTEX_BIT) {
            vert = stage;
        } else if (stage->stage == VK_SHADER_STAGE_FRAGMENT_BIT) {
            frag = stage;
        } else if (stage->stage == VK_SHADER_STAGE_GEOMETRY_BIT) {
            geom = stage;
        } else {
            log_msg("graphics pipeline: unsupported stage 0x%x", stage->stage);
            return VK_ERROR_FEATURE_NOT_PRESENT;
        }
    }
    if (!vert || !frag) {
        log_msg("graphics pipeline: missing vertex or fragment stage");
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    vert_shader = (uml4t_vk_shader *)as_object((uintptr_t)vert->module, UML4T_VK_OBJ_SHADER);
    frag_shader = (uml4t_vk_shader *)as_object((uintptr_t)frag->module, UML4T_VK_OBJ_SHADER);
    if (geom) {
        geom_shader = (uml4t_vk_shader *)as_object((uintptr_t)geom->module,
                                                  UML4T_VK_OBJ_SHADER);
    }
    if (!vert_shader || !frag_shader || (geom && !geom_shader)) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    /* M4: vertex input is forwarded; viewport/scissor stay dynamic. */
    if (info->pVertexInputState &&
        (info->pVertexInputState->vertexBindingDescriptionCount >
             UML4T_VK_MAX_VERTEX_BINDINGS ||
         info->pVertexInputState->vertexAttributeDescriptionCount >
             UML4T_VK_MAX_VERTEX_ATTRIBUTES ||
         (info->pVertexInputState->vertexBindingDescriptionCount &&
          !info->pVertexInputState->pVertexBindingDescriptions) ||
         (info->pVertexInputState->vertexAttributeDescriptionCount &&
          !info->pVertexInputState->pVertexAttributeDescriptions))) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    if (info->pInputAssemblyState->primitiveRestartEnable ||
        info->pViewportState->viewportCount != 1 ||
        info->pViewportState->scissorCount != 1 ||
        info->pRasterizationState->depthClampEnable ||
        info->pRasterizationState->rasterizerDiscardEnable ||
        info->pMultisampleState->rasterizationSamples != VK_SAMPLE_COUNT_1_BIT ||
        info->pMultisampleState->sampleShadingEnable ||
        info->pMultisampleState->alphaToCoverageEnable ||
        info->pMultisampleState->alphaToOneEnable ||
        info->pColorBlendState->logicOpEnable) {
        log_msg("graphics pipeline: unsupported static state (restart=%u vp=%u sc=%u clamp=%u "
                "discard=%u samples=%u sampleShading=%u a2c=%u a2o=%u logicOp=%u)",
                info->pInputAssemblyState->primitiveRestartEnable,
                info->pViewportState->viewportCount, info->pViewportState->scissorCount,
                info->pRasterizationState->depthClampEnable,
                info->pRasterizationState->rasterizerDiscardEnable,
                info->pMultisampleState->rasterizationSamples,
                info->pMultisampleState->sampleShadingEnable,
                info->pMultisampleState->alphaToCoverageEnable,
                info->pMultisampleState->alphaToOneEnable,
                info->pColorBlendState->logicOpEnable);
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    {
        int dynamic_viewport = 0;
        int dynamic_scissor = 0;

        for (uint32_t i = 0; i < dynamic_count; i++) {
            uint32_t state = (uint32_t)info->pDynamicState->pDynamicStates[i];

            if (state == VK_DYNAMIC_STATE_VIEWPORT ||
                state == VK_DYNAMIC_STATE_VIEWPORT_WITH_COUNT) {
                dynamic_viewport = 1;
            } else if (state == VK_DYNAMIC_STATE_SCISSOR ||
                       state == VK_DYNAMIC_STATE_SCISSOR_WITH_COUNT) {
                dynamic_scissor = 1;
            }
        }
        if (!dynamic_viewport && (!info->pViewportState->pViewports ||
                                  info->pViewportState->viewportCount == 0)) {
            log_msg("graphics pipeline: no viewport (dynamic or static)");
            return VK_ERROR_FEATURE_NOT_PRESENT;
        }
        if (!dynamic_scissor && (!info->pViewportState->pScissors ||
                                 info->pViewportState->scissorCount == 0)) {
            log_msg("graphics pipeline: no scissor (dynamic or static)");
            return VK_ERROR_FEATURE_NOT_PRESENT;
        }
    }
    log_msg("pipeline: topo=%u cull=%u front=%u ds(test=%d write=%d cmp=%u) blend0(enable=%d mask=%x) "
            "vb=%u va=%u dyn=%u vert=%llu frag=%llu geom=%llu",
            info->pInputAssemblyState->topology, info->pRasterizationState->cullMode,
            info->pRasterizationState->frontFace,
            ds ? ds->depthTestEnable : 0, ds ? ds->depthWriteEnable : 0,
            ds ? ds->depthCompareOp : 0,
            info->pColorBlendState->pAttachments[0].blendEnable,
            info->pColorBlendState->pAttachments[0].colorWriteMask,
            info->pVertexInputState ? info->pVertexInputState->vertexBindingDescriptionCount : 0,
            info->pVertexInputState ? info->pVertexInputState->vertexAttributeDescriptionCount : 0,
            dynamic_count,
            (unsigned long long)(vert_shader ? vert_shader->base.host_id : 0),
            (unsigned long long)(frag_shader ? frag_shader->base.host_id : 0),
            (unsigned long long)(geom_shader ? geom_shader->base.host_id : 0));
    for (uint32_t i = 0; i < dynamic_count; i++) {
        log_msg("  dynamic state %u", (uint32_t)info->pDynamicState->pDynamicStates[i]);
    }
    if (info->pVertexInputState) {
        for (uint32_t i = 0; i < info->pVertexInputState->vertexBindingDescriptionCount; i++) {
            const VkVertexInputBindingDescription *bd =
                &info->pVertexInputState->pVertexBindingDescriptions[i];

            log_msg("  vbind %u: stride=%u rate=%u", bd->binding, bd->stride, bd->inputRate);
        }
        for (uint32_t i = 0;
             i < info->pVertexInputState->vertexAttributeDescriptionCount; i++) {
            const VkVertexInputAttributeDescription *ad =
                &info->pVertexInputState->pVertexAttributeDescriptions[i];

            log_msg("  vattr %u: binding=%u format=%u offset=%u", ad->location,
                    ad->binding, ad->format, ad->offset);
        }
    }
    buf_u64(&b, dev->base.host_id);
    buf_u64(&b, layout->base.host_id);
    buf_u64(&b, render_pass ? render_pass->base.host_id : 0);
    buf_u64(&b, vert_shader->base.host_id);
    buf_u64(&b, frag_shader->base.host_id);
    buf_u64(&b, geom_shader ? geom_shader->base.host_id : 0);
    buf_u32(&b, info->subpass);
    buf_u32(&b, (uint32_t)info->pInputAssemblyState->topology);
    buf_u32(&b, (uint32_t)info->pRasterizationState->polygonMode);
    buf_u32(&b, (uint32_t)info->pRasterizationState->cullMode);
    buf_u32(&b, (uint32_t)info->pRasterizationState->frontFace);
    buf_u32(&b, (uint32_t)info->pMultisampleState->rasterizationSamples);
    buf_u32(&b, color_count);
    for (uint32_t i = 0; i < color_count; i++) {
        const VkPipelineColorBlendAttachmentState *blend =
            &info->pColorBlendState->pAttachments[i];

        buf_u32(&b, blend->blendEnable);
        buf_u32(&b, (uint32_t)blend->srcColorBlendFactor);
        buf_u32(&b, (uint32_t)blend->dstColorBlendFactor);
        buf_u32(&b, (uint32_t)blend->colorBlendOp);
        buf_u32(&b, (uint32_t)blend->srcAlphaBlendFactor);
        buf_u32(&b, (uint32_t)blend->dstAlphaBlendFactor);
        buf_u32(&b, (uint32_t)blend->alphaBlendOp);
        buf_u32(&b, blend->colorWriteMask);
    }
    buf_u32(&b, info->pRasterizationState->depthBiasEnable);
    buf_u32(&b, f32_bits(info->pRasterizationState->depthBiasConstantFactor));
    buf_u32(&b, f32_bits(info->pRasterizationState->depthBiasClamp));
    buf_u32(&b, f32_bits(info->pRasterizationState->depthBiasSlopeFactor));
    buf_u32(&b, rendering ? rendering->viewMask : 0);
    buf_u32(&b, color_count);
    for (uint32_t i = 0; i < color_count; i++) {
        buf_u32(&b, rendering ? (uint32_t)rendering->pColorAttachmentFormats[i] : 0);
    }
    buf_u32(&b, rendering ? (uint32_t)rendering->depthAttachmentFormat : 0);
    buf_u32(&b, rendering ? (uint32_t)rendering->stencilAttachmentFormat : 0);
    buf_u32(&b, dynamic_count);
    for (uint32_t i = 0; i < dynamic_count; i++) {
        buf_u32(&b, (uint32_t)info->pDynamicState->pDynamicStates[i]);
    }
    buf_u32(&b, ds ? ds->depthTestEnable : 0);
    buf_u32(&b, ds ? ds->depthWriteEnable : 0);
    buf_u32(&b, ds ? (uint32_t)ds->depthCompareOp : 0);
    buf_u32(&b, ds ? ds->depthBoundsTestEnable : 0);
    buf_u32(&b, ds ? ds->stencilTestEnable : 0);
    buf_u32(&b, f32_bits(ds ? ds->minDepthBounds : 0.0f));
    buf_u32(&b, f32_bits(ds ? ds->maxDepthBounds : 1.0f));
    buf_stencil_state(&b, ds ? &ds->front : NULL);
    buf_stencil_state(&b, ds ? &ds->back : NULL);
    if (info->pVertexInputState) {
        buf_u32(&b, info->pVertexInputState->vertexBindingDescriptionCount);
        for (uint32_t i = 0; i < info->pVertexInputState->vertexBindingDescriptionCount;
             i++) {
            const VkVertexInputBindingDescription *binding =
                &info->pVertexInputState->pVertexBindingDescriptions[i];

            buf_u32(&b, binding->binding);
            buf_u32(&b, binding->stride);
            buf_u32(&b, (uint32_t)binding->inputRate);
        }
        buf_u32(&b, info->pVertexInputState->vertexAttributeDescriptionCount);
        for (uint32_t i = 0;
             i < info->pVertexInputState->vertexAttributeDescriptionCount; i++) {
            const VkVertexInputAttributeDescription *attribute =
                &info->pVertexInputState->pVertexAttributeDescriptions[i];

            buf_u32(&b, attribute->location);
            buf_u32(&b, attribute->binding);
            buf_u32(&b, (uint32_t)attribute->format);
            buf_u32(&b, attribute->offset);
        }
    } else {
        buf_u32(&b, 0);
        buf_u32(&b, 0);
    }
    /* Specialization info for the vertex, fragment and geometry stages:
     * u32 entry_count, entries (u32 id, u32 offset), u32 data_size, bytes. */
    {
        const VkPipelineShaderStageCreateInfo *stages[3] = {vert, frag, geom};

        for (int st = 0; st < 3; st++) {
            const VkSpecializationInfo *spec =
                stages[st] ? stages[st]->pSpecializationInfo : NULL;

            if (spec && spec->mapEntryCount > 32) {
                buf_free(&b);
                return VK_ERROR_FEATURE_NOT_PRESENT;
            }
            if (spec && spec->dataSize > 256) {
                buf_free(&b);
                return VK_ERROR_FEATURE_NOT_PRESENT;
            }
            buf_u32(&b, spec ? spec->mapEntryCount : 0);
            for (uint32_t i = 0; spec && i < spec->mapEntryCount; i++) {
                buf_u32(&b, spec->pMapEntries[i].constantID);
                buf_u32(&b, spec->pMapEntries[i].offset);
                buf_u32(&b, spec->pMapEntries[i].size);
            }
            buf_u32(&b, spec ? (uint32_t)spec->dataSize : 0);
            if (spec && spec->dataSize) {
                buf_bytes(&b, spec->pData, spec->dataSize);
            }
        }
    }
    /* Static viewport/scissor rectangles (0 when the pipeline uses dynamic
     * state). The daemon feeds them to VkPipelineViewportStateCreateInfo. */
    {
        uint32_t viewport_count =
            info->pViewportState->pViewports ? info->pViewportState->viewportCount : 0;
        uint32_t scissor_count =
            info->pViewportState->pScissors ? info->pViewportState->scissorCount : 0;

        if (viewport_count > UML4T_VK_MAX_VIEWPORTS) {
            viewport_count = 0;
        }
        if (scissor_count > UML4T_VK_MAX_VIEWPORTS) {
            scissor_count = 0;
        }
        buf_u32(&b, viewport_count);
        for (uint32_t i = 0; i < viewport_count; i++) {
            const VkViewport *vp = &info->pViewportState->pViewports[i];

            buf_u32(&b, f32_bits(vp->x));
            buf_u32(&b, f32_bits(vp->y));
            buf_u32(&b, f32_bits(vp->width));
            buf_u32(&b, f32_bits(vp->height));
            buf_u32(&b, f32_bits(vp->minDepth));
            buf_u32(&b, f32_bits(vp->maxDepth));
        }
        buf_u32(&b, scissor_count);
        for (uint32_t i = 0; i < scissor_count; i++) {
            const VkRect2D *sc = &info->pViewportState->pScissors[i];

            buf_u32(&b, (uint32_t)sc->offset.x);
            buf_u32(&b, (uint32_t)sc->offset.y);
            buf_u32(&b, sc->extent.width);
            buf_u32(&b, sc->extent.height);
        }
    }
    if (b.oom) {
        buf_free(&b);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    result = rpc_call(UML4T_VK_OP_PIPELINE_CREATE, b.data, (uint32_t)b.len, &reply,
                      &reply_len);
    buf_free(&b);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pipeline = calloc(1, sizeof *pipeline);
    if (!pipeline) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    pipeline->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    pipeline->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    pipeline->base.type = UML4T_VK_OBJ_PIPELINE;
    pipeline->base.host_id = uml4t_vk_get_u64(reply + 4);
    free(reply);
    if (node_add(dev, &pipeline->base) != 0) {
        free(pipeline);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    pPipelines[0] = (VkPipeline)pipeline;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyPipeline(VkDevice device, VkPipeline pipelineHandle,
                                            const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_pipeline *pipeline = (uml4t_vk_pipeline *)as_object(
        (uintptr_t)pipelineHandle, UML4T_VK_OBJ_PIPELINE);

    (void)pAllocator;
    if (!pipeline) {
        return;
    }
    {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, pipeline->base.host_id);
        (void)rpc_call(UML4T_VK_OP_PIPELINE_DESTROY, payload, sizeof payload, &reply,
                       &reply_len);
        free(reply);
    }
    object_release(dev, &pipeline->base);
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateFence(VkDevice device,
                                            const VkFenceCreateInfo *pCreateInfo,
                                            const VkAllocationCallbacks *pAllocator,
                                            VkFence *pFence) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_fence *fence;
    uint8_t payload[12];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pAllocator;
    if (!pFence) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pFence = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    uml4t_vk_put_u64(payload, dev->base.host_id);
    uml4t_vk_put_u32(payload + 8, pCreateInfo->flags);
    result = rpc_call(UML4T_VK_OP_FENCE_CREATE, payload, sizeof payload, &reply,
                      &reply_len);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    fence = calloc(1, sizeof *fence);
    if (!fence) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    fence->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    fence->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    fence->base.type = UML4T_VK_OBJ_FENCE;
    fence->base.host_id = uml4t_vk_get_u64(reply + 4);
    free(reply);
    if (node_add(dev, &fence->base) != 0) {
        free(fence);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pFence = (VkFence)fence;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyFence(VkDevice device, VkFence fenceHandle,
                                         const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_fence *fence = (uml4t_vk_fence *)as_object((uintptr_t)fenceHandle,
                                                        UML4T_VK_OBJ_FENCE);

    (void)pAllocator;
    if (!fence) {
        return;
    }
    {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, fence->base.host_id);
        (void)rpc_call(UML4T_VK_OP_FENCE_DESTROY, payload, sizeof payload, &reply,
                       &reply_len);
        free(reply);
    }
    object_release(dev, &fence->base);
}

VKAPI_ATTR VkResult VKAPI_CALL vkWaitForFences(VkDevice device, uint32_t fenceCount,
                                              const VkFence *pFences, VkBool32 waitAll,
                                              uint64_t timeout) {
    (void)device;
    (void)waitAll;
    if (fenceCount && !pFences) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    /* The daemon already waits for the submission's fence, so each wait is a
     * quick host-side re-check. */
    for (uint32_t i = 0; i < fenceCount; i++) {
        uml4t_vk_fence *fence = (uml4t_vk_fence *)as_object((uintptr_t)pFences[i],
                                                            UML4T_VK_OBJ_FENCE);
        uint8_t payload[16];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;
        VkResult result;

        if (!fence) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        uml4t_vk_put_u64(payload, fence->base.host_id);
        uml4t_vk_put_u64(payload + 8, timeout);
        result = rpc_call(UML4T_VK_OP_FENCE_WAIT, payload, sizeof payload, &reply,
                          &reply_len);
        free(reply);
        if (result != VK_SUCCESS) {
            return result;
        }
    }
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkResetFences(VkDevice device, uint32_t fenceCount,
                                            const VkFence *pFences) {
    (void)device;
    if (fenceCount && !pFences) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    for (uint32_t i = 0; i < fenceCount; i++) {
        uml4t_vk_fence *fence = (uml4t_vk_fence *)as_object((uintptr_t)pFences[i],
                                                            UML4T_VK_OBJ_FENCE);
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;
        VkResult result;

        if (!fence) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        uml4t_vk_put_u64(payload, fence->base.host_id);
        result = rpc_call(UML4T_VK_OP_FENCE_RESET, payload, sizeof payload, &reply,
                          &reply_len);
        free(reply);
        if (result != VK_SUCCESS) {
            return result;
        }
    }
    return VK_SUCCESS;
}

/* ------------------------------------------------------------------------- */
/* M4: semaphores and events (guest-local: submissions are synchronous)      */
/* ------------------------------------------------------------------------- */

/*
 * Every submission completes before vkQueueSubmit returns (the daemon waits
 * for the fence or the queue), so semaphores only carry ordering between the
 * guest's own calls. They are plain guest objects: no RPC, no host handle.
 */
typedef struct {
    uml4t_vk_object base; /* type 19 */
    int timeline;
    uint64_t value;
} uml4t_vk_semaphore;

typedef struct {
    uml4t_vk_object base; /* type 20 */
    int signaled;
} uml4t_vk_event;

VKAPI_ATTR VkResult VKAPI_CALL vkCreateSemaphore(
    VkDevice device, const VkSemaphoreCreateInfo *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkSemaphore *pSemaphore) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    const VkBaseInStructure *next;
    uml4t_vk_semaphore *sem;

    (void)pAllocator;
    if (!pSemaphore) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pSemaphore = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    sem = calloc(1, sizeof *sem);
    if (!sem) {
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    sem->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    sem->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    sem->base.type = UML4T_VK_OBJ_SEMAPHORE;
    for (next = (const VkBaseInStructure *)pCreateInfo->pNext; next; next = next->pNext) {
        if (next->sType == VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO) {
            const VkSemaphoreTypeCreateInfo *type = (const void *)next;

            sem->timeline = type->semaphoreType == VK_SEMAPHORE_TYPE_TIMELINE;
            sem->value = type->initialValue;
            break;
        }
    }
    if (node_add(dev, &sem->base) != 0) {
        free(sem);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pSemaphore = (VkSemaphore)sem;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroySemaphore(VkDevice device,
                                             VkSemaphore semaphoreHandle,
                                             const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_semaphore *sem = (uml4t_vk_semaphore *)as_object(
        (uintptr_t)semaphoreHandle, UML4T_VK_OBJ_SEMAPHORE);

    (void)pAllocator;
    if (!sem) {
        return;
    }
    object_release(dev, &sem->base);
}

static int64_t monotonic_ns(void) {
    struct timespec ts;

    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000000000ll + ts.tv_nsec;
}

VKAPI_ATTR VkResult VKAPI_CALL vkGetSemaphoreCounterValue(VkDevice device,
                                                         VkSemaphore semaphoreHandle,
                                                         uint64_t *pValue) {
    uml4t_vk_semaphore *sem = (uml4t_vk_semaphore *)as_object(
        (uintptr_t)semaphoreHandle, UML4T_VK_OBJ_SEMAPHORE);

    (void)device;
    if (!sem || !pValue) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pthread_mutex_lock(&g_lock);
    *pValue = sem->value;
    pthread_mutex_unlock(&g_lock);
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkWaitSemaphores(VkDevice device,
                                               const VkSemaphoreWaitInfo *pWaitInfo,
                                               uint64_t timeout) {
    int64_t start = monotonic_ns();

    (void)device;
    if (!pWaitInfo || (pWaitInfo->semaphoreCount && !pWaitInfo->pSemaphores) ||
        (pWaitInfo->semaphoreCount && !pWaitInfo->pValues)) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    for (;;) {
        int pending = 0;

        pthread_mutex_lock(&g_lock);
        for (uint32_t i = 0; i < pWaitInfo->semaphoreCount; i++) {
            uml4t_vk_semaphore *sem = (uml4t_vk_semaphore *)as_object(
                (uintptr_t)pWaitInfo->pSemaphores[i], UML4T_VK_OBJ_SEMAPHORE);

            if (!sem) {
                pthread_mutex_unlock(&g_lock);
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            if (sem->value < pWaitInfo->pValues[i]) {
                pending = 1;
            }
        }
        pthread_mutex_unlock(&g_lock);
        if (!pending) {
            return VK_SUCCESS;
        }
        if (timeout != UINT64_MAX && monotonic_ns() - start >= (int64_t)timeout) {
            return VK_TIMEOUT;
        }
        {
            struct timespec delay = {0, 1000000}; /* 1 ms */

            nanosleep(&delay, NULL);
        }
    }
}

VKAPI_ATTR VkResult VKAPI_CALL vkSignalSemaphore(VkDevice device,
                                                const VkSemaphoreSignalInfo *pSignalInfo) {
    uml4t_vk_semaphore *sem;

    (void)device;
    if (!pSignalInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    sem = (uml4t_vk_semaphore *)as_object((uintptr_t)pSignalInfo->semaphore,
                                         UML4T_VK_OBJ_SEMAPHORE);
    if (!sem || !sem->timeline) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pthread_mutex_lock(&g_lock);
    if (sem->value < pSignalInfo->value) {
        sem->value = pSignalInfo->value;
    }
    pthread_mutex_unlock(&g_lock);
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateEvent(VkDevice device,
                                            const VkEventCreateInfo *pCreateInfo,
                                            const VkAllocationCallbacks *pAllocator,
                                            VkEvent *pEvent) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_event *event;

    (void)pCreateInfo;
    (void)pAllocator;
    if (!pEvent) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pEvent = VK_NULL_HANDLE;
    if (!dev) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    event = calloc(1, sizeof *event);
    if (!event) {
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    event->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    event->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    event->base.type = UML4T_VK_OBJ_EVENT;
    if (node_add(dev, &event->base) != 0) {
        free(event);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pEvent = (VkEvent)event;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyEvent(VkDevice device, VkEvent eventHandle,
                                         const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_event *event =
        (uml4t_vk_event *)as_object((uintptr_t)eventHandle, UML4T_VK_OBJ_EVENT);

    (void)pAllocator;
    if (!event) {
        return;
    }
    object_release(dev, &event->base);
}

VKAPI_ATTR VkResult VKAPI_CALL vkGetEventStatus(VkDevice device, VkEvent eventHandle) {
    uml4t_vk_event *event =
        (uml4t_vk_event *)as_object((uintptr_t)eventHandle, UML4T_VK_OBJ_EVENT);
    VkResult result;

    (void)device;
    if (!event) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pthread_mutex_lock(&g_lock);
    result = event->signaled ? VK_EVENT_SET : VK_EVENT_RESET;
    pthread_mutex_unlock(&g_lock);
    return result;
}

VKAPI_ATTR VkResult VKAPI_CALL vkSetEvent(VkDevice device, VkEvent eventHandle) {
    uml4t_vk_event *event =
        (uml4t_vk_event *)as_object((uintptr_t)eventHandle, UML4T_VK_OBJ_EVENT);

    (void)device;
    if (!event) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pthread_mutex_lock(&g_lock);
    event->signaled = 1;
    pthread_mutex_unlock(&g_lock);
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkResetEvent(VkDevice device, VkEvent eventHandle) {
    uml4t_vk_event *event =
        (uml4t_vk_event *)as_object((uintptr_t)eventHandle, UML4T_VK_OBJ_EVENT);

    (void)device;
    if (!event) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pthread_mutex_lock(&g_lock);
    event->signaled = 0;
    pthread_mutex_unlock(&g_lock);
    return VK_SUCCESS;
}

/* ------------------------------------------------------------------------- */
/* M2a: command pools, command buffers and fill submission                    */
/* ------------------------------------------------------------------------- */

VKAPI_ATTR VkResult VKAPI_CALL vkCreateCommandPool(
    VkDevice device, const VkCommandPoolCreateInfo *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkCommandPool *pCommandPool) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_pool *pool;

    (void)pCreateInfo;
    (void)pAllocator;
    if (!pCommandPool) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pCommandPool = VK_NULL_HANDLE;
    if (!dev) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pool = calloc(1, sizeof *pool);
    if (!pool) {
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    pool->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    pool->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    pool->base.type = UML4T_VK_OBJ_COMMAND_POOL;
    pool->device = dev;
    pthread_mutex_lock(&g_lock);
    pool->next = dev->pools;
    dev->pools = pool;
    pthread_mutex_unlock(&g_lock);
    *pCommandPool = (VkCommandPool)pool;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyCommandPool(VkDevice device,
                                               VkCommandPool commandPool,
                                               const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_pool *pool =
        (uml4t_vk_pool *)as_object((uintptr_t)commandPool, UML4T_VK_OBJ_COMMAND_POOL);
    uml4t_vk_device *dev;

    (void)device;
    (void)pAllocator;
    if (!pool) {
        return;
    }
    pthread_mutex_lock(&g_lock);
    dev = pool->device;
    if (dev) {
        uml4t_vk_pool **link = &dev->pools;

        while (*link && *link != pool) {
            link = &(*link)->next;
        }
        if (*link == pool) {
            *link = pool->next;
        }
    }
    while (pool->cmds) {
        uml4t_vk_cmd *cmd = pool->cmds;

        pool->cmds = cmd->next;
        cmd->base.loader_magic = 0;
        free(cmd);
    }
    pthread_mutex_unlock(&g_lock);
    pool->base.loader_magic = 0;
    free(pool);
}

VKAPI_ATTR VkResult VKAPI_CALL vkAllocateCommandBuffers(
    VkDevice device, const VkCommandBufferAllocateInfo *pAllocateInfo,
    VkCommandBuffer *pCommandBuffers) {
    uml4t_vk_pool *pool;
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);

    if (!dev || !pAllocateInfo || !pCommandBuffers) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pool = (uml4t_vk_pool *)as_object((uintptr_t)pAllocateInfo->commandPool,
                                      UML4T_VK_OBJ_COMMAND_POOL);
    if (!pool) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (pAllocateInfo->level != VK_COMMAND_BUFFER_LEVEL_PRIMARY) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    for (uint32_t i = 0; i < pAllocateInfo->commandBufferCount; i++) {
        uml4t_vk_cmd *cmd = calloc(1, sizeof *cmd);

        if (!cmd) {
            for (uint32_t j = 0; j < i; j++) {
                pCommandBuffers[j] = VK_NULL_HANDLE;
            }
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }
        cmd->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
        cmd->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
        cmd->base.type = UML4T_VK_OBJ_COMMAND_BUFFER;
        cmd->pool = pool;
        pthread_mutex_lock(&g_lock);
        cmd->next = pool->cmds;
        pool->cmds = cmd;
        pthread_mutex_unlock(&g_lock);
        pCommandBuffers[i] = (VkCommandBuffer)cmd;
    }
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkFreeCommandBuffers(VkDevice device,
                                               VkCommandPool commandPool,
                                               uint32_t commandBufferCount,
                                               const VkCommandBuffer *pCommandBuffers) {
    uml4t_vk_pool *pool =
        (uml4t_vk_pool *)as_object((uintptr_t)commandPool, UML4T_VK_OBJ_COMMAND_POOL);

    (void)device;
    if (!pool || !pCommandBuffers) {
        return;
    }
    pthread_mutex_lock(&g_lock);
    for (uint32_t i = 0; i < commandBufferCount; i++) {
        uml4t_vk_cmd *cmd =
            (uml4t_vk_cmd *)as_object((uintptr_t)pCommandBuffers[i],
                                      UML4T_VK_OBJ_COMMAND_BUFFER);
        uml4t_vk_cmd **link;

        if (!cmd) {
            continue;
        }
        link = &pool->cmds;
        while (*link && *link != cmd) {
            link = &(*link)->next;
        }
        if (*link == cmd) {
            *link = cmd->next;
        }
        cmd->base.loader_magic = 0;
        free(cmd->rec_data);
        free(cmd);
    }
    pthread_mutex_unlock(&g_lock);
}

/* Reset every command buffer of the pool to its initial state. */
VKAPI_ATTR VkResult VKAPI_CALL vkResetCommandPool(VkDevice device,
                                                 VkCommandPool commandPool,
                                                 VkCommandPoolResetFlags flags) {
    uml4t_vk_pool *pool =
        (uml4t_vk_pool *)as_object((uintptr_t)commandPool, UML4T_VK_OBJ_COMMAND_POOL);

    (void)device;
    (void)flags;
    if (!pool) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pthread_mutex_lock(&g_lock);
    for (uml4t_vk_cmd *cmd = pool->cmds; cmd; cmd = cmd->next) {
        cmd->recording = 0;
        cmd->fill_count = 0;
        cmd->rec_count = 0;
        cmd->rec_data_len = 0;
    }
    pthread_mutex_unlock(&g_lock);
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkBeginCommandBuffer(
    VkCommandBuffer commandBuffer, const VkCommandBufferBeginInfo *pBeginInfo) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    (void)pBeginInfo;
    if (!cmd || cmd->recording) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    cmd->recording = 1;
    cmd->fill_count = 0;
    cmd->rec_count = 0;
    cmd->rec_data_len = 0;
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkEndCommandBuffer(VkCommandBuffer commandBuffer) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    if (!cmd || !cmd->recording) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    cmd->recording = 0;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkCmdFillBuffer(VkCommandBuffer commandBuffer,
                                          VkBuffer bufferHandle, VkDeviceSize offset,
                                          VkDeviceSize size, uint32_t data) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_buffer *buffer =
        (uml4t_vk_buffer *)as_object((uintptr_t)bufferHandle, UML4T_VK_OBJ_BUFFER);

    if (!cmd || !cmd->recording || !buffer || !buffer->base.host_id) {
        return;
    }
    if (cmd->fill_count >= UML4T_VK_MAX_FILLS) {
        return; /* overflow is ignored */
    }
    cmd->fills[cmd->fill_count].buffer = buffer->base.host_id;
    cmd->fills[cmd->fill_count].offset = offset;
    cmd->fills[cmd->fill_count].size = size;
    cmd->fills[cmd->fill_count].data = data;
    cmd->fill_count++;
}

static uml4t_vk_rec *cmd_record(uml4t_vk_cmd *cmd, uint32_t type);

/* Record one pipeline barrier (image layout transitions and memory masks);
 * buffer memory barriers are dropped. */
static void record_barrier(uml4t_vk_cmd *cmd, uint64_t src_stage, uint64_t dst_stage,
                           uint32_t flags, uint32_t memory_count,
                           const VkMemoryBarrier *memory, uint32_t image_count,
                           const VkImageMemoryBarrier *images) {
    uml4t_vk_rec *rec;

    if (!cmd || !cmd->recording || (memory_count && !memory) ||
        (image_count && !images) || memory_count > 4 ||
        image_count > UML4T_VK_MAX_IMAGE_RANGES) {
        return;
    }
    /* Validate every image first so a bad handle cannot leave a half record. */
    for (uint32_t i = 0; i < image_count; i++) {
        if (!as_object((uintptr_t)images[i].image, UML4T_VK_OBJ_IMAGE)) {
            return;
        }
    }
    rec = cmd_record(cmd, UML4T_VK_REC_PIPELINE_BARRIER);
    if (!rec) {
        return;
    }
    rec->u.barrier.src_stage = src_stage;
    rec->u.barrier.dst_stage = dst_stage;
    rec->u.barrier.flags = flags;
    rec->u.barrier.memory_count = memory_count;
    for (uint32_t i = 0; i < memory_count; i++) {
        rec->u.barrier.memory[i].src_access = memory[i].srcAccessMask;
        rec->u.barrier.memory[i].dst_access = memory[i].dstAccessMask;
    }
    rec->u.barrier.image_count = image_count;
    for (uint32_t i = 0; i < image_count; i++) {
        rec->u.barrier.images[i].image =
            ((uml4t_vk_object *)(uintptr_t)images[i].image)->host_id;
        rec->u.barrier.images[i].old_layout = (uint32_t)images[i].oldLayout;
        rec->u.barrier.images[i].new_layout = (uint32_t)images[i].newLayout;
        rec->u.barrier.images[i].src_family = images[i].srcQueueFamilyIndex;
        rec->u.barrier.images[i].dst_family = images[i].dstQueueFamilyIndex;
        rec->u.barrier.images[i].src_access = images[i].srcAccessMask;
        rec->u.barrier.images[i].dst_access = images[i].dstAccessMask;
        rec->u.barrier.images[i].aspect = images[i].subresourceRange.aspectMask;
        rec->u.barrier.images[i].base_mip = images[i].subresourceRange.baseMipLevel;
        rec->u.barrier.images[i].level_count = images[i].subresourceRange.levelCount;
        rec->u.barrier.images[i].base_layer = images[i].subresourceRange.baseArrayLayer;
        rec->u.barrier.images[i].layer_count = images[i].subresourceRange.layerCount;
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdPipelineBarrier(
    VkCommandBuffer commandBuffer, VkPipelineStageFlags srcStageMask,
    VkPipelineStageFlags dstStageMask, VkDependencyFlags dependencyFlags,
    uint32_t memoryBarrierCount, const VkMemoryBarrier *pMemoryBarriers,
    uint32_t bufferMemoryBarrierCount,
    const VkBufferMemoryBarrier *pBufferMemoryBarriers,
    uint32_t imageMemoryBarrierCount,
    const VkImageMemoryBarrier *pImageMemoryBarriers) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    (void)bufferMemoryBarrierCount;
    (void)pBufferMemoryBarriers;
    record_barrier(cmd, srcStageMask, dstStageMask, dependencyFlags,
                   memoryBarrierCount, pMemoryBarriers, imageMemoryBarrierCount,
                   pImageMemoryBarriers);
}

/* Vulkan 1.3 synchronization2: flattened into the same barrier record. */
VKAPI_ATTR void VKAPI_CALL vkCmdPipelineBarrier2(
    VkCommandBuffer commandBuffer, const VkDependencyInfo *pDependencyInfo) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    VkMemoryBarrier memory[4];
    VkImageMemoryBarrier images[UML4T_VK_MAX_IMAGE_RANGES];
    uint64_t src_stage = 0, dst_stage = 0;
    uint32_t memory_count, image_count;

    if (!cmd || !pDependencyInfo) {
        return;
    }
    memory_count = pDependencyInfo->memoryBarrierCount;
    image_count = pDependencyInfo->imageMemoryBarrierCount;
    if ((memory_count && !pDependencyInfo->pMemoryBarriers) ||
        (image_count && !pDependencyInfo->pImageMemoryBarriers) ||
        memory_count > 4 || image_count > UML4T_VK_MAX_IMAGE_RANGES) {
        return;
    }
    for (uint32_t i = 0; i < memory_count; i++) {
        const VkMemoryBarrier2 *mb = &pDependencyInfo->pMemoryBarriers[i];

        src_stage |= mb->srcStageMask;
        dst_stage |= mb->dstStageMask;
        memory[i].sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER;
        memory[i].pNext = NULL;
        memory[i].srcAccessMask = (VkAccessFlags)mb->srcAccessMask;
        memory[i].dstAccessMask = (VkAccessFlags)mb->dstAccessMask;
    }
    for (uint32_t i = 0; i < image_count; i++) {
        const VkImageMemoryBarrier2 *ib = &pDependencyInfo->pImageMemoryBarriers[i];

        src_stage |= ib->srcStageMask;
        dst_stage |= ib->dstStageMask;
        images[i].sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
        images[i].pNext = NULL;
        images[i].srcAccessMask = (VkAccessFlags)ib->srcAccessMask;
        images[i].dstAccessMask = (VkAccessFlags)ib->dstAccessMask;
        images[i].oldLayout = ib->oldLayout;
        images[i].newLayout = ib->newLayout;
        images[i].srcQueueFamilyIndex = ib->srcQueueFamilyIndex;
        images[i].dstQueueFamilyIndex = ib->dstQueueFamilyIndex;
        images[i].image = ib->image;
        images[i].subresourceRange = ib->subresourceRange;
    }
    record_barrier(cmd, src_stage, dst_stage, pDependencyInfo->dependencyFlags,
                   memory_count, memory, image_count, images);
}

/* ------------------------------------------------------------------------- */
/* M2b: command recording                                                    */
/* ------------------------------------------------------------------------- */

static uml4t_vk_rec *cmd_record(uml4t_vk_cmd *cmd, uint32_t type) {
    uml4t_vk_rec *rec;

    if (!cmd->recording || cmd->rec_count >= UML4T_VK_MAX_RECS) {
        return NULL;
    }
    rec = &cmd->recs[cmd->rec_count++];
    memset(rec, 0, sizeof *rec);
    rec->type = type;
    log_msg("record type=%u", type);
    return rec;
}

/* Append variable-length record payload bytes; UINT32_MAX on overflow. */
static uint32_t cmd_data_append(uml4t_vk_cmd *cmd, const void *data, uint32_t size) {
    uint32_t offset = cmd->rec_data_len;

    if (size == 0) {
        return offset;
    }
    if (!data || size > 256u * 1024u || offset > 256u * 1024u - size) {
        return UINT32_MAX;
    }
    if (offset + size > cmd->rec_data_cap) {
        uint32_t cap = cmd->rec_data_cap ? cmd->rec_data_cap : 4096u;
        uint8_t *grown;

        while (cap < offset + size) {
            cap *= 2;
        }
        grown = realloc(cmd->rec_data, cap);
        if (!grown) {
            return UINT32_MAX;
        }
        cmd->rec_data = grown;
        cmd->rec_data_cap = cap;
    }
    memcpy(cmd->rec_data + offset, data, size);
    cmd->rec_data_len = offset + size;
    return offset;
}

/* Record one dynamic-state command: up to 8 raw u32 payload words. */
static void cmd_state(uml4t_vk_cmd *cmd, uint32_t type, const uint32_t *words,
                      uint32_t count) {
    uml4t_vk_rec *rec;

    if (!cmd || !words || count == 0 || count > 8) {
        return;
    }
    rec = cmd_record(cmd, type);
    if (!rec) {
        return;
    }
    memcpy(rec->u.state.words, words, count * sizeof(uint32_t));
}

VKAPI_ATTR void VKAPI_CALL vkCmdBeginRenderPass(
    VkCommandBuffer commandBuffer, const VkRenderPassBeginInfo *pRenderPassBegin,
    VkSubpassContents contents) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_render_pass *render_pass;
    uml4t_vk_framebuffer *framebuffer;
    uml4t_vk_rec *rec;

    (void)contents;
    if (!cmd || !pRenderPassBegin) {
        return;
    }
    render_pass = (uml4t_vk_render_pass *)as_object((uintptr_t)pRenderPassBegin->renderPass,
                                                   UML4T_VK_OBJ_RENDER_PASS);
    framebuffer = (uml4t_vk_framebuffer *)as_object((uintptr_t)pRenderPassBegin->framebuffer,
                                                   UML4T_VK_OBJ_FRAMEBUFFER);
    if (!render_pass || !framebuffer) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_BEGIN_RENDER_PASS);
    if (!rec) {
        return;
    }
    rec->u.begin_pass.render_pass = render_pass->base.host_id;
    rec->u.begin_pass.framebuffer = framebuffer->base.host_id;
    rec->u.begin_pass.x = pRenderPassBegin->renderArea.offset.x;
    rec->u.begin_pass.y = pRenderPassBegin->renderArea.offset.y;
    rec->u.begin_pass.width = pRenderPassBegin->renderArea.extent.width;
    rec->u.begin_pass.height = pRenderPassBegin->renderArea.extent.height;
    if (pRenderPassBegin->clearValueCount && pRenderPassBegin->pClearValues) {
        uint32_t count = pRenderPassBegin->clearValueCount;

        if (count > UML4T_VK_MAX_CLEAR_VALUES) {
            count = UML4T_VK_MAX_CLEAR_VALUES;
        }
        for (uint32_t i = 0; i < count; i++) {
            memcpy(rec->u.begin_pass.clear[i], &pRenderPassBegin->pClearValues[i],
                   sizeof rec->u.begin_pass.clear[i]);
        }
        rec->u.begin_pass.clear_count = count;
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdEndRenderPass(VkCommandBuffer commandBuffer) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    if (cmd) {
        (void)cmd_record(cmd, UML4T_VK_REC_END_RENDER_PASS);
    }
}

/*
 * Dynamic rendering (Vulkan 1.3 core): the daemon replays it on the host with
 * vkCmdBeginRendering, after transitioning each attachment to the requested
 * layout. Multiview and multiple layers are not supported.
 */
VKAPI_ATTR void VKAPI_CALL vkCmdBeginRendering(VkCommandBuffer commandBuffer,
                                              const VkRenderingInfo *pRenderingInfo) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    const VkRenderingAttachmentInfo *depth;
    uml4t_vk_rec *rec;
    uint32_t i;

    if (!cmd || !pRenderingInfo || pRenderingInfo->layerCount != 1 ||
        pRenderingInfo->viewMask != 0 ||
        pRenderingInfo->colorAttachmentCount > UML4T_VK_MAX_RENDER_ATTACHMENTS ||
        (pRenderingInfo->colorAttachmentCount && !pRenderingInfo->pColorAttachments)) {
        log_msg("vkCmdBeginRendering: unsupported parameters dropped");
        return;
    }
    depth = pRenderingInfo->pDepthAttachment;
    /* Validate every view first so a bad handle cannot leave a half record. */
    for (i = 0; i < pRenderingInfo->colorAttachmentCount; i++) {
        const VkRenderingAttachmentInfo *att = &pRenderingInfo->pColorAttachments[i];

        if (att->imageView &&
            !as_object((uintptr_t)att->imageView, UML4T_VK_OBJ_IMAGE_VIEW)) {
            return;
        }
    }
    if (depth && depth->imageView &&
        !as_object((uintptr_t)depth->imageView, UML4T_VK_OBJ_IMAGE_VIEW)) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_BEGIN_RENDERING);
    if (!rec) {
        return;
    }
    rec->u.begin_rendering.x = pRenderingInfo->renderArea.offset.x;
    rec->u.begin_rendering.y = pRenderingInfo->renderArea.offset.y;
    rec->u.begin_rendering.width = pRenderingInfo->renderArea.extent.width;
    rec->u.begin_rendering.height = pRenderingInfo->renderArea.extent.height;
    rec->u.begin_rendering.color_count = pRenderingInfo->colorAttachmentCount;
    for (i = 0; i < pRenderingInfo->colorAttachmentCount; i++) {
        const VkRenderingAttachmentInfo *att = &pRenderingInfo->pColorAttachments[i];
        uml4t_vk_object *view = as_object((uintptr_t)att->imageView,
                                         UML4T_VK_OBJ_IMAGE_VIEW);

        if (view) {
            uml4t_vk_image_view *iv = (uml4t_vk_image_view *)view;

            log_msg("begin rendering color[%u] view=%llu image=%llu layout=%u load=%u "
                    "clear=%08x %08x %08x %08x",
                    i, (unsigned long long)view->host_id,
                    (unsigned long long)(iv->image ? iv->image->base.host_id : 0),
                    (unsigned)att->imageLayout, (unsigned)att->loadOp,
                    att->clearValue.color.uint32[0], att->clearValue.color.uint32[1],
                    att->clearValue.color.uint32[2], att->clearValue.color.uint32[3]);
        }
        rec->u.begin_rendering.color[i].view = view ? view->host_id : 0;
        rec->u.begin_rendering.color[i].layout = (uint32_t)att->imageLayout;
        rec->u.begin_rendering.color[i].load_op = (uint32_t)att->loadOp;
        rec->u.begin_rendering.color[i].store_op = (uint32_t)att->storeOp;
        memcpy(rec->u.begin_rendering.color[i].clear,
               att->clearValue.color.float32,
               sizeof rec->u.begin_rendering.color[i].clear);
    }
    if (depth) {
        uml4t_vk_object *view = as_object((uintptr_t)depth->imageView,
                                         UML4T_VK_OBJ_IMAGE_VIEW);
        log_msg("begin rendering depth view=%llu layout=%u load=%u",
                (unsigned long long)(view ? view->host_id : 0),
                (unsigned)depth->imageLayout, (unsigned)depth->loadOp);

        rec->u.begin_rendering.depth_view = view ? view->host_id : 0;
        rec->u.begin_rendering.depth_layout = (uint32_t)depth->imageLayout;
        rec->u.begin_rendering.depth_load_op = (uint32_t)depth->loadOp;
        rec->u.begin_rendering.depth_store_op = (uint32_t)depth->storeOp;
        rec->u.begin_rendering.depth_clear = depth->clearValue.depthStencil.depth;
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdEndRendering(VkCommandBuffer commandBuffer) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    if (cmd) {
        (void)cmd_record(cmd, UML4T_VK_REC_END_RENDERING);
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdBindPipeline(VkCommandBuffer commandBuffer,
                                            VkPipelineBindPoint pipelineBindPoint,
                                            VkPipeline pipelineHandle) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_pipeline *pipeline =
        (uml4t_vk_pipeline *)as_object((uintptr_t)pipelineHandle, UML4T_VK_OBJ_PIPELINE);
    uml4t_vk_rec *rec;

    if (!cmd || !pipeline || pipelineBindPoint != VK_PIPELINE_BIND_POINT_GRAPHICS) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_BIND_PIPELINE);
    if (rec) {
        rec->u.bind_pipeline.pipeline = pipeline->base.host_id;
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetViewport(VkCommandBuffer commandBuffer,
                                           uint32_t firstViewport,
                                           uint32_t viewportCount,
                                           const VkViewport *pViewports) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_rec *rec;

    /* M2b records one viewport. */
    if (!cmd || firstViewport != 0 || viewportCount != 1 || !pViewports) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_SET_VIEWPORT);
    if (rec) {
        rec->u.viewport.x = pViewports[0].x;
        rec->u.viewport.y = pViewports[0].y;
        rec->u.viewport.width = pViewports[0].width;
        rec->u.viewport.height = pViewports[0].height;
        rec->u.viewport.min_depth = pViewports[0].minDepth;
        rec->u.viewport.max_depth = pViewports[0].maxDepth;
        log_msg("viewport %.1f %.1f %.1fx%.1f depth %.2f..%.2f", pViewports[0].x,
                pViewports[0].y, pViewports[0].width, pViewports[0].height,
                pViewports[0].minDepth, pViewports[0].maxDepth);
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetScissor(VkCommandBuffer commandBuffer,
                                          uint32_t firstScissor,
                                          uint32_t scissorCount,
                                          const VkRect2D *pScissors) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_rec *rec;

    /* M2b records one scissor. */
    if (!cmd || firstScissor != 0 || scissorCount != 1 || !pScissors) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_SET_SCISSOR);
    if (rec) {
        rec->u.scissor.x = pScissors[0].offset.x;
        rec->u.scissor.y = pScissors[0].offset.y;
        rec->u.scissor.width = pScissors[0].extent.width;
        rec->u.scissor.height = pScissors[0].extent.height;
        log_msg("scissor %d,%d %ux%u", pScissors[0].offset.x, pScissors[0].offset.y,
                pScissors[0].extent.width, pScissors[0].extent.height);
    }
}

/* Vulkan 1.3 dynamic state: the daemon replays one record per element. */
VKAPI_ATTR void VKAPI_CALL vkCmdSetViewportWithCount(
    VkCommandBuffer commandBuffer, uint32_t viewportCount, const VkViewport *pViewports) {
    if (!pViewports || viewportCount > 16) {
        return;
    }
    for (uint32_t i = 0; i < viewportCount; i++) {
        vkCmdSetViewport(commandBuffer, 0, 1, &pViewports[i]);
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetScissorWithCount(
    VkCommandBuffer commandBuffer, uint32_t scissorCount, const VkRect2D *pScissors) {
    if (!pScissors || scissorCount > 16) {
        return;
    }
    for (uint32_t i = 0; i < scissorCount; i++) {
        vkCmdSetScissor(commandBuffer, 0, 1, &pScissors[i]);
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdDraw(VkCommandBuffer commandBuffer,
                                    uint32_t vertexCount, uint32_t instanceCount,
                                    uint32_t firstVertex, uint32_t firstInstance) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_rec *rec;

    if (!cmd) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_DRAW);
    if (rec) {
        rec->u.draw.vertex_count = vertexCount;
        rec->u.draw.instance_count = instanceCount;
        rec->u.draw.first_vertex = firstVertex;
        rec->u.draw.first_instance = firstInstance;
        log_msg("draw %u verts, %u instances, first %u/%u", vertexCount, instanceCount,
                firstVertex, firstInstance);
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdCopyImageToBuffer(
    VkCommandBuffer commandBuffer, VkImage srcImage, VkImageLayout srcImageLayout,
    VkBuffer dstBuffer, uint32_t regionCount, const VkBufferImageCopy *pRegions) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_image *image =
        (uml4t_vk_image *)as_object((uintptr_t)srcImage, UML4T_VK_OBJ_IMAGE);
    uml4t_vk_buffer *buffer =
        (uml4t_vk_buffer *)as_object((uintptr_t)dstBuffer, UML4T_VK_OBJ_BUFFER);
    uml4t_vk_rec *rec;

    /* M2b copies one region. */
    if (!cmd || !image || !buffer || !buffer->base.host_id || regionCount != 1 ||
        !pRegions) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_COPY_IMAGE_TO_BUFFER);
    if (!rec) {
        return;
    }
    rec->u.copy.image = image->base.host_id;
    rec->u.copy.buffer = buffer->base.host_id;
    rec->u.copy.buffer_offset = pRegions[0].bufferOffset;
    rec->u.copy.image_x = pRegions[0].imageOffset.x;
    rec->u.copy.image_y = pRegions[0].imageOffset.y;
    rec->u.copy.width = pRegions[0].imageExtent.width;
    rec->u.copy.height = pRegions[0].imageExtent.height;
    rec->u.copy.mip = pRegions[0].imageSubresource.mipLevel;
    rec->u.copy.layer = pRegions[0].imageSubresource.baseArrayLayer;
    rec->u.copy.layout = (uint32_t)srcImageLayout;
    log_msg("copy image to buffer: image=%llu buffer=%llu offset=%llu %dx%d at %d,%d layout=%u",
            (unsigned long long)image->base.host_id,
            (unsigned long long)buffer->base.host_id,
            (unsigned long long)pRegions[0].bufferOffset,
            pRegions[0].imageExtent.width, pRegions[0].imageExtent.height,
            pRegions[0].imageOffset.x, pRegions[0].imageOffset.y,
            (unsigned)srcImageLayout);
}


/* M4e: buffer updates and image/buffer copies. Each entry point validates its
 * handles, then records a fixed-size transfer record replayed by the daemon. */

VKAPI_ATTR void VKAPI_CALL vkCmdUpdateBuffer(VkCommandBuffer commandBuffer,
                                            VkBuffer dstBuffer, VkDeviceSize dstOffset,
                                            VkDeviceSize dataSize, const void *pData) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_buffer *buffer =
        (uml4t_vk_buffer *)as_object((uintptr_t)dstBuffer, UML4T_VK_OBJ_BUFFER);
    uml4t_vk_rec *rec;
    uint32_t data_offset;

    if (!cmd || !buffer || !buffer->base.host_id || !pData || dataSize == 0 ||
        dataSize > 65536u || (dataSize & 3u) != 0 || dstOffset > buffer->size ||
        dataSize > buffer->size - dstOffset) {
        return;
    }
    data_offset = cmd_data_append(cmd, pData, (uint32_t)dataSize);
    if (data_offset == UINT32_MAX) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_UPDATE_BUFFER);
    if (rec) {
        rec->u.update_buffer.buffer = buffer->base.host_id;
        rec->u.update_buffer.offset = dstOffset;
        rec->u.update_buffer.size = (uint32_t)dataSize;
        rec->u.update_buffer.data_offset = data_offset;
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdCopyBuffer(VkCommandBuffer commandBuffer,
                                          VkBuffer srcBuffer, VkBuffer dstBuffer,
                                          uint32_t regionCount,
                                          const VkBufferCopy *pRegions) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_buffer *src =
        (uml4t_vk_buffer *)as_object((uintptr_t)srcBuffer, UML4T_VK_OBJ_BUFFER);
    uml4t_vk_buffer *dst =
        (uml4t_vk_buffer *)as_object((uintptr_t)dstBuffer, UML4T_VK_OBJ_BUFFER);
    uml4t_vk_rec *rec;

    if (!cmd || !src || !dst || !src->base.host_id || !dst->base.host_id ||
        !pRegions || regionCount == 0 || regionCount > UML4T_VK_MAX_IMAGE_RANGES) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_COPY_BUFFER);
    if (!rec) {
        return;
    }
    rec->u.copy_buffer.src = src->base.host_id;
    rec->u.copy_buffer.dst = dst->base.host_id;
    rec->u.copy_buffer.region_count = regionCount;
    for (uint32_t i = 0; i < regionCount; i++) {
        rec->u.copy_buffer.regions[i].src_offset = pRegions[i].srcOffset;
        rec->u.copy_buffer.regions[i].dst_offset = pRegions[i].dstOffset;
        rec->u.copy_buffer.regions[i].size = pRegions[i].size;
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdCopyBufferToImage(
    VkCommandBuffer commandBuffer, VkBuffer srcBuffer, VkImage dstImage,
    VkImageLayout dstImageLayout, uint32_t regionCount,
    const VkBufferImageCopy *pRegions) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_buffer *buffer =
        (uml4t_vk_buffer *)as_object((uintptr_t)srcBuffer, UML4T_VK_OBJ_BUFFER);
    uml4t_vk_image *image =
        (uml4t_vk_image *)as_object((uintptr_t)dstImage, UML4T_VK_OBJ_IMAGE);
    uml4t_vk_rec *rec;

    if (!cmd || !buffer || !image || !buffer->base.host_id || !image->base.host_id ||
        !pRegions || regionCount == 0 || regionCount > UML4T_VK_MAX_IMAGE_RANGES) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_COPY_BUFFER_TO_IMAGE);
    if (!rec) {
        return;
    }
    rec->u.copy_buffer_to_image.buffer = buffer->base.host_id;
    rec->u.copy_buffer_to_image.image = image->base.host_id;
    rec->u.copy_buffer_to_image.layout = (uint32_t)dstImageLayout;
    rec->u.copy_buffer_to_image.region_count = regionCount;
    for (uint32_t i = 0; i < regionCount; i++) {
        rec->u.copy_buffer_to_image.regions[i].buffer_offset = pRegions[i].bufferOffset;
        rec->u.copy_buffer_to_image.regions[i].buffer_row_length =
            pRegions[i].bufferRowLength;
        rec->u.copy_buffer_to_image.regions[i].buffer_image_height =
            pRegions[i].bufferImageHeight;
        rec->u.copy_buffer_to_image.regions[i].x = pRegions[i].imageOffset.x;
        rec->u.copy_buffer_to_image.regions[i].y = pRegions[i].imageOffset.y;
        rec->u.copy_buffer_to_image.regions[i].z = pRegions[i].imageOffset.z;
        rec->u.copy_buffer_to_image.regions[i].width = pRegions[i].imageExtent.width;
        rec->u.copy_buffer_to_image.regions[i].height = pRegions[i].imageExtent.height;
        rec->u.copy_buffer_to_image.regions[i].depth = pRegions[i].imageExtent.depth;
        rec->u.copy_buffer_to_image.regions[i].mip =
            pRegions[i].imageSubresource.mipLevel;
        rec->u.copy_buffer_to_image.regions[i].base_layer =
            pRegions[i].imageSubresource.baseArrayLayer;
        rec->u.copy_buffer_to_image.regions[i].layer_count =
            pRegions[i].imageSubresource.layerCount;
        rec->u.copy_buffer_to_image.regions[i].aspect =
            pRegions[i].imageSubresource.aspectMask;
    }
}

/* Shared encoding for vkCmdCopyImage/vkCmdBlitImage regions. */
static void record_image_regions(uml4t_vk_rec *rec, uint32_t regionCount,
                                 const VkImageCopy *copies,
                                 const VkImageBlit *blits) {
    for (uint32_t i = 0; i < regionCount; i++) {
        if (copies) {
            rec->u.copy_image.regions[i].src_x = copies[i].srcOffset.x;
            rec->u.copy_image.regions[i].src_y = copies[i].srcOffset.y;
            rec->u.copy_image.regions[i].src_z = copies[i].srcOffset.z;
            rec->u.copy_image.regions[i].dst_x = copies[i].dstOffset.x;
            rec->u.copy_image.regions[i].dst_y = copies[i].dstOffset.y;
            rec->u.copy_image.regions[i].dst_z = copies[i].dstOffset.z;
            rec->u.copy_image.regions[i].width = copies[i].extent.width;
            rec->u.copy_image.regions[i].height = copies[i].extent.height;
            rec->u.copy_image.regions[i].depth = copies[i].extent.depth;
            rec->u.copy_image.regions[i].src_mip = copies[i].srcSubresource.mipLevel;
            rec->u.copy_image.regions[i].src_layer =
                copies[i].srcSubresource.baseArrayLayer;
            rec->u.copy_image.regions[i].src_aspect =
                copies[i].srcSubresource.aspectMask;
            rec->u.copy_image.regions[i].dst_mip = copies[i].dstSubresource.mipLevel;
            rec->u.copy_image.regions[i].dst_layer =
                copies[i].dstSubresource.baseArrayLayer;
            rec->u.copy_image.regions[i].dst_aspect =
                copies[i].dstSubresource.aspectMask;
        } else {
            int32_t *dst = &rec->u.blit_image.regions[i].src_x0;

            dst[0] = blits[i].srcOffsets[0].x;
            dst[1] = blits[i].srcOffsets[0].y;
            dst[2] = blits[i].srcOffsets[0].z;
            dst[3] = blits[i].srcOffsets[1].x;
            dst[4] = blits[i].srcOffsets[1].y;
            dst[5] = blits[i].srcOffsets[1].z;
            dst[6] = blits[i].dstOffsets[0].x;
            dst[7] = blits[i].dstOffsets[0].y;
            dst[8] = blits[i].dstOffsets[0].z;
            dst[9] = blits[i].dstOffsets[1].x;
            dst[10] = blits[i].dstOffsets[1].y;
            dst[11] = blits[i].dstOffsets[1].z;
            rec->u.blit_image.regions[i].src_mip = blits[i].srcSubresource.mipLevel;
            rec->u.blit_image.regions[i].src_layer =
                blits[i].srcSubresource.baseArrayLayer;
            rec->u.blit_image.regions[i].src_aspect =
                blits[i].srcSubresource.aspectMask;
            rec->u.blit_image.regions[i].dst_mip = blits[i].dstSubresource.mipLevel;
            rec->u.blit_image.regions[i].dst_layer =
                blits[i].dstSubresource.baseArrayLayer;
            rec->u.blit_image.regions[i].dst_aspect =
                blits[i].dstSubresource.aspectMask;
        }
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdCopyImage(VkCommandBuffer commandBuffer,
                                         VkImage srcImage,
                                         VkImageLayout srcImageLayout,
                                         VkImage dstImage,
                                         VkImageLayout dstImageLayout,
                                         uint32_t regionCount,
                                         const VkImageCopy *pRegions) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_image *src =
        (uml4t_vk_image *)as_object((uintptr_t)srcImage, UML4T_VK_OBJ_IMAGE);
    uml4t_vk_image *dst =
        (uml4t_vk_image *)as_object((uintptr_t)dstImage, UML4T_VK_OBJ_IMAGE);
    uml4t_vk_rec *rec;

    if (!cmd || !src || !dst || !src->base.host_id || !dst->base.host_id ||
        !pRegions || regionCount == 0 || regionCount > UML4T_VK_MAX_IMAGE_RANGES) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_COPY_IMAGE);
    if (!rec) {
        return;
    }
    rec->u.copy_image.src = src->base.host_id;
    rec->u.copy_image.dst = dst->base.host_id;
    rec->u.copy_image.src_layout = (uint32_t)srcImageLayout;
    rec->u.copy_image.dst_layout = (uint32_t)dstImageLayout;
    rec->u.copy_image.region_count = regionCount;
    record_image_regions(rec, regionCount, pRegions, NULL);
}

VKAPI_ATTR void VKAPI_CALL vkCmdBlitImage(VkCommandBuffer commandBuffer,
                                         VkImage srcImage,
                                         VkImageLayout srcImageLayout,
                                         VkImage dstImage,
                                         VkImageLayout dstImageLayout,
                                         uint32_t regionCount,
                                         const VkImageBlit *pRegions,
                                         VkFilter filter) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_image *src =
        (uml4t_vk_image *)as_object((uintptr_t)srcImage, UML4T_VK_OBJ_IMAGE);
    uml4t_vk_image *dst =
        (uml4t_vk_image *)as_object((uintptr_t)dstImage, UML4T_VK_OBJ_IMAGE);
    uml4t_vk_rec *rec;

    if (!cmd || !src || !dst || !src->base.host_id || !dst->base.host_id ||
        !pRegions || regionCount == 0 || regionCount > UML4T_VK_MAX_IMAGE_RANGES) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_BLIT_IMAGE);
    if (!rec) {
        return;
    }
    rec->u.blit_image.src = src->base.host_id;
    rec->u.blit_image.dst = dst->base.host_id;
    rec->u.blit_image.src_layout = (uint32_t)srcImageLayout;
    rec->u.blit_image.dst_layout = (uint32_t)dstImageLayout;
    rec->u.blit_image.filter = (uint32_t)filter;
    rec->u.blit_image.region_count = regionCount;
    record_image_regions(rec, regionCount, NULL, pRegions);
}

/* ------------------------------------------------------------------------- */
/* VK_KHR_maintenance5: emulated over the core entry points                  */
/* ------------------------------------------------------------------------- */

/*
 * The host driver never sees VK_KHR_maintenance5: the guest advertises it and
 * these entry points translate onto the base commands the RPC protocol already
 * records. Extensions of a copy/list/rendering struct (sType/pNext) are
 * dropped; the base fields are identical.
 */

VKAPI_ATTR void VKAPI_CALL vkCmdCopyBuffer2KHR(
    VkCommandBuffer commandBuffer, const VkCopyBufferInfo2 *pCopyBufferInfo) {
    VkBufferCopy regions[UML4T_VK_MAX_IMAGE_RANGES];

    if (!pCopyBufferInfo || !pCopyBufferInfo->pRegions ||
        pCopyBufferInfo->regionCount > UML4T_VK_MAX_IMAGE_RANGES) {
        return;
    }
    for (uint32_t i = 0; i < pCopyBufferInfo->regionCount; i++) {
        regions[i].srcOffset = pCopyBufferInfo->pRegions[i].srcOffset;
        regions[i].dstOffset = pCopyBufferInfo->pRegions[i].dstOffset;
        regions[i].size = pCopyBufferInfo->pRegions[i].size;
    }
    vkCmdCopyBuffer(commandBuffer, pCopyBufferInfo->srcBuffer,
                    pCopyBufferInfo->dstBuffer, pCopyBufferInfo->regionCount,
                    regions);
}

VKAPI_ATTR void VKAPI_CALL vkCmdCopyImage2KHR(
    VkCommandBuffer commandBuffer, const VkCopyImageInfo2 *pCopyImageInfo) {
    VkImageCopy regions[UML4T_VK_MAX_IMAGE_RANGES];

    if (!pCopyImageInfo || !pCopyImageInfo->pRegions ||
        pCopyImageInfo->regionCount > UML4T_VK_MAX_IMAGE_RANGES) {
        return;
    }
    for (uint32_t i = 0; i < pCopyImageInfo->regionCount; i++) {
        const VkImageCopy2 *region = &pCopyImageInfo->pRegions[i];

        regions[i].srcSubresource = region->srcSubresource;
        regions[i].srcOffset = region->srcOffset;
        regions[i].dstSubresource = region->dstSubresource;
        regions[i].dstOffset = region->dstOffset;
        regions[i].extent = region->extent;
    }
    vkCmdCopyImage(commandBuffer, pCopyImageInfo->srcImage,
                   pCopyImageInfo->srcImageLayout, pCopyImageInfo->dstImage,
                   pCopyImageInfo->dstImageLayout, pCopyImageInfo->regionCount,
                   regions);
}

VKAPI_ATTR void VKAPI_CALL vkCmdCopyBufferToImage2KHR(
    VkCommandBuffer commandBuffer,
    const VkCopyBufferToImageInfo2 *pCopyBufferToImageInfo) {
    VkBufferImageCopy regions[UML4T_VK_MAX_IMAGE_RANGES];

    if (!pCopyBufferToImageInfo || !pCopyBufferToImageInfo->pRegions ||
        pCopyBufferToImageInfo->regionCount > UML4T_VK_MAX_IMAGE_RANGES) {
        return;
    }
    for (uint32_t i = 0; i < pCopyBufferToImageInfo->regionCount; i++) {
        const VkBufferImageCopy2 *region = &pCopyBufferToImageInfo->pRegions[i];

        regions[i].bufferOffset = region->bufferOffset;
        regions[i].bufferRowLength = region->bufferRowLength;
        regions[i].bufferImageHeight = region->bufferImageHeight;
        regions[i].imageSubresource = region->imageSubresource;
        regions[i].imageOffset = region->imageOffset;
        regions[i].imageExtent = region->imageExtent;
    }
    vkCmdCopyBufferToImage(commandBuffer, pCopyBufferToImageInfo->srcBuffer,
                           pCopyBufferToImageInfo->dstImage,
                           pCopyBufferToImageInfo->dstImageLayout,
                           pCopyBufferToImageInfo->regionCount, regions);
}

VKAPI_ATTR void VKAPI_CALL vkCmdCopyImageToBuffer2KHR(
    VkCommandBuffer commandBuffer,
    const VkCopyImageToBufferInfo2 *pCopyImageToBufferInfo) {
    VkBufferImageCopy regions[UML4T_VK_MAX_IMAGE_RANGES];

    if (!pCopyImageToBufferInfo || !pCopyImageToBufferInfo->pRegions ||
        pCopyImageToBufferInfo->regionCount > UML4T_VK_MAX_IMAGE_RANGES) {
        return;
    }
    for (uint32_t i = 0; i < pCopyImageToBufferInfo->regionCount; i++) {
        const VkBufferImageCopy2 *region = &pCopyImageToBufferInfo->pRegions[i];

        regions[i].bufferOffset = region->bufferOffset;
        regions[i].bufferRowLength = region->bufferRowLength;
        regions[i].bufferImageHeight = region->bufferImageHeight;
        regions[i].imageSubresource = region->imageSubresource;
        regions[i].imageOffset = region->imageOffset;
        regions[i].imageExtent = region->imageExtent;
    }
    vkCmdCopyImageToBuffer(commandBuffer, pCopyImageToBufferInfo->srcImage,
                           pCopyImageToBufferInfo->srcImageLayout,
                           pCopyImageToBufferInfo->dstBuffer,
                           pCopyImageToBufferInfo->regionCount, regions);
}

/* Plausible linear layout: packed RGBA-style rows, no mip/layer padding. The
 * real layout is host-specific and never queried over the protocol. */
static uint32_t format_texel_size(VkFormat format) {
    switch (format) {
    case VK_FORMAT_R8_UNORM:
    case VK_FORMAT_R8_SNORM:
    case VK_FORMAT_R8_UINT:
    case VK_FORMAT_R8_SINT:
    case VK_FORMAT_R8_SRGB:
        return 1;
    case VK_FORMAT_R8G8_UNORM:
    case VK_FORMAT_R8G8_SNORM:
    case VK_FORMAT_R8G8_UINT:
    case VK_FORMAT_R8G8_SINT:
    case VK_FORMAT_R8G8_SRGB:
    case VK_FORMAT_R16_UNORM:
    case VK_FORMAT_R16_SNORM:
    case VK_FORMAT_R16_UINT:
    case VK_FORMAT_R16_SINT:
    case VK_FORMAT_R16_SFLOAT:
    case VK_FORMAT_D16_UNORM:
        return 2;
    case VK_FORMAT_R16G16_UNORM:
    case VK_FORMAT_R16G16_SNORM:
    case VK_FORMAT_R16G16_UINT:
    case VK_FORMAT_R16G16_SINT:
    case VK_FORMAT_R16G16_SFLOAT:
    case VK_FORMAT_R32_UINT:
    case VK_FORMAT_R32_SINT:
    case VK_FORMAT_R32_SFLOAT:
    case VK_FORMAT_D32_SFLOAT:
    case VK_FORMAT_D24_UNORM_S8_UINT:
    case VK_FORMAT_X8_D24_UNORM_PACK32:
        return 4;
    case VK_FORMAT_R16G16B16A16_UNORM:
    case VK_FORMAT_R16G16B16A16_SNORM:
    case VK_FORMAT_R16G16B16A16_UINT:
    case VK_FORMAT_R16G16B16A16_SINT:
    case VK_FORMAT_R16G16B16A16_SFLOAT:
    case VK_FORMAT_R32G32_UINT:
    case VK_FORMAT_R32G32_SINT:
    case VK_FORMAT_R32G32_SFLOAT:
        return 8;
    case VK_FORMAT_R32G32B32A32_UINT:
    case VK_FORMAT_R32G32B32A32_SINT:
    case VK_FORMAT_R32G32B32A32_SFLOAT:
        return 16;
    default:
        return 4; /* R8G8B8A8 family, D32_SFLOAT_S8_UINT, ... */
    }
}

static void fill_subresource_layout(VkSubresourceLayout *layout, VkFormat format,
                                    uint32_t width, uint32_t height, uint32_t mip) {
    uint32_t texel = format_texel_size(format);
    uint32_t w = mip < 32 ? width >> mip : 1;
    uint32_t h = mip < 32 ? height >> mip : 1;

    if (!w) {
        w = 1;
    }
    if (!h) {
        h = 1;
    }
    memset(layout, 0, sizeof *layout);
    layout->rowPitch = (VkDeviceSize)w * texel;
    layout->depthPitch = layout->rowPitch * h;
    layout->arrayPitch = layout->depthPitch;
    layout->size = layout->depthPitch;
}

VKAPI_ATTR void VKAPI_CALL vkGetImageSubresourceLayout2KHR(
    VkDevice device, VkImage image, const VkImageSubresource2KHR *pSubresource,
    VkSubresourceLayout2KHR *pLayout) {
    uml4t_vk_image *img =
        (uml4t_vk_image *)as_object((uintptr_t)image, UML4T_VK_OBJ_IMAGE);

    (void)device;
    if (!pLayout) {
        return;
    }
    memset(&pLayout->subresourceLayout, 0, sizeof pLayout->subresourceLayout);
    if (!img || !pSubresource) {
        return;
    }
    fill_subresource_layout(&pLayout->subresourceLayout, img->format, img->width,
                            img->height, pSubresource->imageSubresource.mipLevel);
}

VKAPI_ATTR void VKAPI_CALL vkGetDeviceImageSubresourceLayoutKHR(
    VkDevice device, const VkDeviceImageSubresourceInfoKHR *pInfo,
    VkSubresourceLayout2KHR *pLayout) {
    (void)device;
    if (!pLayout) {
        return;
    }
    memset(&pLayout->subresourceLayout, 0, sizeof pLayout->subresourceLayout);
    if (!pInfo || !pInfo->pCreateInfo || !pInfo->pSubresource) {
        return;
    }
    fill_subresource_layout(&pLayout->subresourceLayout, pInfo->pCreateInfo->format,
                            pInfo->pCreateInfo->extent.width,
                            pInfo->pCreateInfo->extent.height,
                            pInfo->pSubresource->imageSubresource.mipLevel);
}

VKAPI_ATTR void VKAPI_CALL vkGetRenderingAreaGranularityKHR(
    VkDevice device, const VkRenderingAreaInfoKHR *pRenderingAreaInfo,
    VkExtent2D *pGranularity) {
    (void)device;
    (void)pRenderingAreaInfo;
    /* Every render area is valid: no tiling restriction to report. */
    if (pGranularity) {
        pGranularity->width = 1;
        pGranularity->height = 1;
    }
}

/* Append one recorded command to a CMD_EXECUTE payload. */
static void serialize_record(uml4t_buf *b, const uml4t_vk_cmd *cmd,
                             const uml4t_vk_rec *rec) {
    buf_u32(b, rec->type);
    switch (rec->type) {
    case UML4T_VK_REC_BEGIN_RENDER_PASS:
        buf_u64(b, rec->u.begin_pass.render_pass);
        buf_u64(b, rec->u.begin_pass.framebuffer);
        buf_u32(b, (uint32_t)rec->u.begin_pass.x);
        buf_u32(b, (uint32_t)rec->u.begin_pass.y);
        buf_u32(b, rec->u.begin_pass.width);
        buf_u32(b, rec->u.begin_pass.height);
        buf_u32(b, rec->u.begin_pass.clear_count);
        for (uint32_t i = 0; i < rec->u.begin_pass.clear_count; i++) {
            for (int j = 0; j < 4; j++) {
                buf_u32(b, rec->u.begin_pass.clear[i][j]);
            }
        }
        break;
    case UML4T_VK_REC_END_RENDER_PASS:
        break;
    case UML4T_VK_REC_BIND_PIPELINE:
        buf_u64(b, rec->u.bind_pipeline.pipeline);
        break;
    case UML4T_VK_REC_SET_VIEWPORT: {
        const float fields[6] = {rec->u.viewport.x,       rec->u.viewport.y,
                                 rec->u.viewport.width,   rec->u.viewport.height,
                                 rec->u.viewport.min_depth, rec->u.viewport.max_depth};

        for (int i = 0; i < 6; i++) {
            uint32_t bits;

            memcpy(&bits, &fields[i], sizeof bits);
            buf_u32(b, bits);
        }
        break;
    }
    case UML4T_VK_REC_SET_SCISSOR:
        buf_u32(b, (uint32_t)rec->u.scissor.x);
        buf_u32(b, (uint32_t)rec->u.scissor.y);
        buf_u32(b, rec->u.scissor.width);
        buf_u32(b, rec->u.scissor.height);
        break;
    case UML4T_VK_REC_DRAW:
        buf_u32(b, rec->u.draw.vertex_count);
        buf_u32(b, rec->u.draw.instance_count);
        buf_u32(b, rec->u.draw.first_vertex);
        buf_u32(b, rec->u.draw.first_instance);
        break;
    case UML4T_VK_REC_COPY_IMAGE_TO_BUFFER:
        buf_u64(b, rec->u.copy.image);
        buf_u64(b, rec->u.copy.buffer);
        buf_u64(b, rec->u.copy.buffer_offset);
        buf_u32(b, (uint32_t)rec->u.copy.image_x);
        buf_u32(b, (uint32_t)rec->u.copy.image_y);
        buf_u32(b, rec->u.copy.width);
        buf_u32(b, rec->u.copy.height);
        buf_u32(b, rec->u.copy.mip);
        buf_u32(b, rec->u.copy.layer);
        buf_u32(b, rec->u.copy.layout);
        break;
    case UML4T_VK_REC_BIND_DESCRIPTOR_SETS:
        buf_u32(b, rec->u.bind_sets.bind_point);
        buf_u64(b, rec->u.bind_sets.layout);
        buf_u32(b, rec->u.bind_sets.first_set);
        buf_u32(b, rec->u.bind_sets.set_count);
        for (uint32_t i = 0; i < rec->u.bind_sets.set_count; i++) {
            buf_u64(b, rec->u.bind_sets.sets[i]);
        }
        buf_u32(b, rec->u.bind_sets.dynamic_count);
        for (uint32_t i = 0; i < rec->u.bind_sets.dynamic_count; i++) {
            buf_u32(b, rec->u.bind_sets.dynamic_offsets[i]);
        }
        break;
    case UML4T_VK_REC_PUSH_CONSTANTS:
        buf_u64(b, rec->u.push_constants.layout);
        buf_u32(b, rec->u.push_constants.stage_flags);
        buf_u32(b, rec->u.push_constants.offset);
        buf_u32(b, rec->u.push_constants.size);
        buf_bytes(b, rec->u.push_constants.data, rec->u.push_constants.size);
        break;
    case UML4T_VK_REC_BIND_VERTEX_BUFFERS:
        buf_u32(b, rec->u.vertex_buffers.first_binding);
        buf_u32(b, rec->u.vertex_buffers.count);
        for (uint32_t i = 0; i < rec->u.vertex_buffers.count; i++) {
            buf_u64(b, rec->u.vertex_buffers.buffers[i]);
            buf_u64(b, rec->u.vertex_buffers.offsets[i]);
        }
        break;
    case UML4T_VK_REC_BIND_INDEX_BUFFER:
        buf_u64(b, rec->u.index_buffer.buffer);
        buf_u64(b, rec->u.index_buffer.offset);
        buf_u32(b, rec->u.index_buffer.index_type);
        break;
    case UML4T_VK_REC_DRAW_INDEXED:
        buf_u32(b, rec->u.draw_indexed.index_count);
        buf_u32(b, rec->u.draw_indexed.instance_count);
        buf_u32(b, rec->u.draw_indexed.first_index);
        buf_u32(b, (uint32_t)rec->u.draw_indexed.vertex_offset);
        buf_u32(b, rec->u.draw_indexed.first_instance);
        break;
    case UML4T_VK_REC_DRAW_INDIRECT:
        buf_u64(b, rec->u.draw_indirect.buffer);
        buf_u64(b, rec->u.draw_indirect.offset);
        buf_u32(b, rec->u.draw_indirect.draw_count);
        buf_u32(b, rec->u.draw_indirect.stride);
        break;
    case UML4T_VK_REC_BEGIN_RENDERING:
        buf_u32(b, (uint32_t)rec->u.begin_rendering.x);
        buf_u32(b, (uint32_t)rec->u.begin_rendering.y);
        buf_u32(b, rec->u.begin_rendering.width);
        buf_u32(b, rec->u.begin_rendering.height);
        buf_u32(b, rec->u.begin_rendering.color_count);
        for (uint32_t i = 0; i < rec->u.begin_rendering.color_count; i++) {
            uint32_t bits[4];

            memcpy(bits, rec->u.begin_rendering.color[i].clear, sizeof bits);
            buf_u64(b, rec->u.begin_rendering.color[i].view);
            buf_u32(b, rec->u.begin_rendering.color[i].layout);
            buf_u32(b, rec->u.begin_rendering.color[i].load_op);
            buf_u32(b, rec->u.begin_rendering.color[i].store_op);
            for (int j = 0; j < 4; j++) {
                buf_u32(b, bits[j]);
            }
        }
        buf_u64(b, rec->u.begin_rendering.depth_view);
        buf_u32(b, rec->u.begin_rendering.depth_layout);
        buf_u32(b, rec->u.begin_rendering.depth_load_op);
        buf_u32(b, rec->u.begin_rendering.depth_store_op);
        {
            uint32_t bits;

            memcpy(&bits, &rec->u.begin_rendering.depth_clear, sizeof bits);
            buf_u32(b, bits);
        }
        break;
    case UML4T_VK_REC_END_RENDERING:
        break;
    case UML4T_VK_REC_SET_DEPTH_TEST_ENABLE:
    case UML4T_VK_REC_SET_DEPTH_WRITE_ENABLE:
    case UML4T_VK_REC_SET_CULL_MODE:
    case UML4T_VK_REC_SET_FRONT_FACE:
    case UML4T_VK_REC_SET_PRIMITIVE_TOPOLOGY:
    case UML4T_VK_REC_SET_DEPTH_COMPARE_OP:
    case UML4T_VK_REC_SET_DEPTH_BOUNDS_TEST_ENABLE:
    case UML4T_VK_REC_SET_DEPTH_BIAS_ENABLE:
    case UML4T_VK_REC_SET_STENCIL_TEST_ENABLE:
        buf_u32(b, rec->u.state.words[0]);
        break;
    case UML4T_VK_REC_SET_DEPTH_BOUNDS:
        buf_u32(b, rec->u.state.words[0]);
        buf_u32(b, rec->u.state.words[1]);
        break;
    case UML4T_VK_REC_SET_STENCIL_COMPARE_MASK:
    case UML4T_VK_REC_SET_STENCIL_WRITE_MASK:
    case UML4T_VK_REC_SET_STENCIL_REFERENCE:
        buf_u32(b, rec->u.state.words[0]);
        buf_u32(b, rec->u.state.words[1]);
        break;
    case UML4T_VK_REC_SET_DEPTH_BIAS:
        for (int i = 0; i < 3; i++) {
            buf_u32(b, rec->u.state.words[i]);
        }
        break;
    case UML4T_VK_REC_SET_BLEND_CONSTANTS:
        for (int i = 0; i < 4; i++) {
            buf_u32(b, rec->u.state.words[i]);
        }
        break;
    case UML4T_VK_REC_SET_STENCIL_OP:
        for (int i = 0; i < 5; i++) {
            buf_u32(b, rec->u.state.words[i]);
        }
        break;
    case UML4T_VK_REC_SET_LINE_WIDTH:
        buf_u32(b, rec->u.state.words[0]);
        break;
    case UML4T_VK_REC_BIND_VERTEX_BUFFERS2:
        buf_u32(b, rec->u.vertex_buffers2.first_binding);
        buf_u32(b, rec->u.vertex_buffers2.count);
        for (uint32_t i = 0; i < rec->u.vertex_buffers2.count; i++) {
            buf_u64(b, rec->u.vertex_buffers2.buffers[i]);
            buf_u64(b, rec->u.vertex_buffers2.offsets[i]);
            buf_u64(b, rec->u.vertex_buffers2.sizes[i]);
            buf_u64(b, rec->u.vertex_buffers2.strides[i]);
        }
        break;
    case UML4T_VK_REC_CLEAR_ATTACHMENTS:
        buf_u32(b, rec->u.clear_attachments.attachment_count);
        for (uint32_t i = 0; i < rec->u.clear_attachments.attachment_count; i++) {
            buf_u32(b, rec->u.clear_attachments.attachments[i].aspect_mask);
            buf_u32(b, rec->u.clear_attachments.attachments[i].color_attachment);
            for (int j = 0; j < 4; j++) {
                buf_u32(b, rec->u.clear_attachments.attachments[i].clear[j]);
            }
        }
        buf_u32(b, rec->u.clear_attachments.rect_count);
        for (uint32_t i = 0; i < rec->u.clear_attachments.rect_count; i++) {
            buf_u32(b, (uint32_t)rec->u.clear_attachments.rects[i].x);
            buf_u32(b, (uint32_t)rec->u.clear_attachments.rects[i].y);
            buf_u32(b, rec->u.clear_attachments.rects[i].width);
            buf_u32(b, rec->u.clear_attachments.rects[i].height);
            buf_u32(b, rec->u.clear_attachments.rects[i].base_array_layer);
            buf_u32(b, rec->u.clear_attachments.rects[i].layer_count);
        }
        break;
    case UML4T_VK_REC_CLEAR_COLOR_IMAGE:
        buf_u64(b, rec->u.clear_image.image);
        buf_u32(b, rec->u.clear_image.layout);
        for (int i = 0; i < 4; i++) {
            buf_u32(b, rec->u.clear_image.clear[i]);
        }
        buf_u32(b, rec->u.clear_image.range_count);
        for (uint32_t i = 0; i < rec->u.clear_image.range_count; i++) {
            buf_u32(b, rec->u.clear_image.ranges[i].aspect_mask);
            buf_u32(b, rec->u.clear_image.ranges[i].base_mip);
            buf_u32(b, rec->u.clear_image.ranges[i].level_count);
            buf_u32(b, rec->u.clear_image.ranges[i].base_layer);
            buf_u32(b, rec->u.clear_image.ranges[i].layer_count);
        }
        break;
    case UML4T_VK_REC_CLEAR_DEPTH_STENCIL_IMAGE:
        buf_u64(b, rec->u.clear_depth_image.image);
        buf_u32(b, rec->u.clear_depth_image.layout);
        buf_u32(b, rec->u.clear_depth_image.depth);
        buf_u32(b, rec->u.clear_depth_image.stencil);
        buf_u32(b, rec->u.clear_depth_image.range_count);
        for (uint32_t i = 0; i < rec->u.clear_depth_image.range_count; i++) {
            buf_u32(b, rec->u.clear_depth_image.ranges[i].aspect_mask);
            buf_u32(b, rec->u.clear_depth_image.ranges[i].base_mip);
            buf_u32(b, rec->u.clear_depth_image.ranges[i].level_count);
            buf_u32(b, rec->u.clear_depth_image.ranges[i].base_layer);
            buf_u32(b, rec->u.clear_depth_image.ranges[i].layer_count);
        }
        break;
    case UML4T_VK_REC_UPDATE_BUFFER:
        buf_u64(b, rec->u.update_buffer.buffer);
        buf_u64(b, rec->u.update_buffer.offset);
        buf_u32(b, rec->u.update_buffer.size);
        if (cmd && rec->u.update_buffer.data_offset <= cmd->rec_data_len &&
            rec->u.update_buffer.size <=
                cmd->rec_data_len - rec->u.update_buffer.data_offset) {
            buf_bytes(b, cmd->rec_data + rec->u.update_buffer.data_offset,
                      rec->u.update_buffer.size);
        } else {
            /* Truncated data would desynchronize the stream: emit zeros of
             * the recorded size and let the host bounds-check fail. */
            static const uint8_t zeros[64];
            uint32_t left = rec->u.update_buffer.size;

            while (left) {
                uint32_t n = left < sizeof zeros ? left : (uint32_t)sizeof zeros;

                buf_bytes(b, zeros, n);
                left -= n;
            }
        }
        break;
    case UML4T_VK_REC_COPY_BUFFER:
        buf_u64(b, rec->u.copy_buffer.src);
        buf_u64(b, rec->u.copy_buffer.dst);
        buf_u32(b, rec->u.copy_buffer.region_count);
        for (uint32_t i = 0; i < rec->u.copy_buffer.region_count; i++) {
            buf_u64(b, rec->u.copy_buffer.regions[i].src_offset);
            buf_u64(b, rec->u.copy_buffer.regions[i].dst_offset);
            buf_u64(b, rec->u.copy_buffer.regions[i].size);
        }
        break;
    case UML4T_VK_REC_COPY_BUFFER_TO_IMAGE:
        buf_u64(b, rec->u.copy_buffer_to_image.buffer);
        buf_u64(b, rec->u.copy_buffer_to_image.image);
        buf_u32(b, rec->u.copy_buffer_to_image.layout);
        buf_u32(b, rec->u.copy_buffer_to_image.region_count);
        for (uint32_t i = 0; i < rec->u.copy_buffer_to_image.region_count; i++) {
            buf_u64(b, rec->u.copy_buffer_to_image.regions[i].buffer_offset);
            buf_u32(b, rec->u.copy_buffer_to_image.regions[i].buffer_row_length);
            buf_u32(b, rec->u.copy_buffer_to_image.regions[i].buffer_image_height);
            buf_u32(b, (uint32_t)rec->u.copy_buffer_to_image.regions[i].x);
            buf_u32(b, (uint32_t)rec->u.copy_buffer_to_image.regions[i].y);
            buf_u32(b, (uint32_t)rec->u.copy_buffer_to_image.regions[i].z);
            buf_u32(b, rec->u.copy_buffer_to_image.regions[i].width);
            buf_u32(b, rec->u.copy_buffer_to_image.regions[i].height);
            buf_u32(b, rec->u.copy_buffer_to_image.regions[i].depth);
            buf_u32(b, rec->u.copy_buffer_to_image.regions[i].mip);
            buf_u32(b, rec->u.copy_buffer_to_image.regions[i].base_layer);
            buf_u32(b, rec->u.copy_buffer_to_image.regions[i].layer_count);
            buf_u32(b, rec->u.copy_buffer_to_image.regions[i].aspect);
        }
        break;
    case UML4T_VK_REC_COPY_IMAGE:
        buf_u64(b, rec->u.copy_image.src);
        buf_u64(b, rec->u.copy_image.dst);
        buf_u32(b, rec->u.copy_image.src_layout);
        buf_u32(b, rec->u.copy_image.dst_layout);
        buf_u32(b, rec->u.copy_image.region_count);
        for (uint32_t i = 0; i < rec->u.copy_image.region_count; i++) {
            const int32_t *src = &rec->u.copy_image.regions[i].src_x;

            for (int j = 0; j < 6; j++) {
                buf_u32(b, (uint32_t)src[j]);
            }
            buf_u32(b, rec->u.copy_image.regions[i].width);
            buf_u32(b, rec->u.copy_image.regions[i].height);
            buf_u32(b, rec->u.copy_image.regions[i].depth);
            buf_u32(b, rec->u.copy_image.regions[i].src_mip);
            buf_u32(b, rec->u.copy_image.regions[i].src_layer);
            buf_u32(b, rec->u.copy_image.regions[i].src_aspect);
            buf_u32(b, rec->u.copy_image.regions[i].dst_mip);
            buf_u32(b, rec->u.copy_image.regions[i].dst_layer);
            buf_u32(b, rec->u.copy_image.regions[i].dst_aspect);
        }
        break;
    case UML4T_VK_REC_BLIT_IMAGE:
        buf_u64(b, rec->u.blit_image.src);
        buf_u64(b, rec->u.blit_image.dst);
        buf_u32(b, rec->u.blit_image.src_layout);
        buf_u32(b, rec->u.blit_image.dst_layout);
        buf_u32(b, rec->u.blit_image.filter);
        buf_u32(b, rec->u.blit_image.region_count);
        for (uint32_t i = 0; i < rec->u.blit_image.region_count; i++) {
            const int32_t *src = &rec->u.blit_image.regions[i].src_x0;

            for (int j = 0; j < 12; j++) {
                buf_u32(b, (uint32_t)src[j]);
            }
            buf_u32(b, rec->u.blit_image.regions[i].src_mip);
            buf_u32(b, rec->u.blit_image.regions[i].src_layer);
            buf_u32(b, rec->u.blit_image.regions[i].src_aspect);
            buf_u32(b, rec->u.blit_image.regions[i].dst_mip);
            buf_u32(b, rec->u.blit_image.regions[i].dst_layer);
            buf_u32(b, rec->u.blit_image.regions[i].dst_aspect);
        }
        break;
    case UML4T_VK_REC_PIPELINE_BARRIER:
        buf_u64(b, rec->u.barrier.src_stage);
        buf_u64(b, rec->u.barrier.dst_stage);
        buf_u32(b, rec->u.barrier.flags);
        buf_u32(b, rec->u.barrier.memory_count);
        for (uint32_t i = 0; i < rec->u.barrier.memory_count; i++) {
            buf_u32(b, rec->u.barrier.memory[i].src_access);
            buf_u32(b, rec->u.barrier.memory[i].dst_access);
        }
        buf_u32(b, rec->u.barrier.image_count);
        for (uint32_t i = 0; i < rec->u.barrier.image_count; i++) {
            buf_u64(b, rec->u.barrier.images[i].image);
            buf_u32(b, rec->u.barrier.images[i].old_layout);
            buf_u32(b, rec->u.barrier.images[i].new_layout);
            buf_u32(b, rec->u.barrier.images[i].src_family);
            buf_u32(b, rec->u.barrier.images[i].dst_family);
            buf_u32(b, rec->u.barrier.images[i].src_access);
            buf_u32(b, rec->u.barrier.images[i].dst_access);
            buf_u32(b, rec->u.barrier.images[i].aspect);
            buf_u32(b, rec->u.barrier.images[i].base_mip);
            buf_u32(b, rec->u.barrier.images[i].level_count);
            buf_u32(b, rec->u.barrier.images[i].base_layer);
            buf_u32(b, rec->u.barrier.images[i].layer_count);
        }
        break;
    default:
        break;
    }
}

/* Empty implementations: nothing is executed yet, so every wait completes. */
VKAPI_ATTR VkResult VKAPI_CALL vkDeviceWaitIdle(VkDevice device) {
    (void)device;
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkQueueWaitIdle(VkQueue queue) {
    (void)queue;
    return VK_SUCCESS;
}

static const VkTimelineSemaphoreSubmitInfo *submit_timeline_info(
    const VkSubmitInfo *submit) {
    const VkBaseInStructure *next;

    for (next = (const VkBaseInStructure *)submit->pNext; next; next = next->pNext) {
        if (next->sType == VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO) {
            return (const VkTimelineSemaphoreSubmitInfo *)next;
        }
    }
    return NULL;
}

/* Waits are already satisfied: every earlier submission ran synchronously. */
static void submit_wait_semaphores(const VkSubmitInfo *submit) {
    const VkTimelineSemaphoreSubmitInfo *info = submit_timeline_info(submit);

    for (uint32_t i = 0; i < submit->waitSemaphoreCount; i++) {
        uml4t_vk_semaphore *sem = (uml4t_vk_semaphore *)as_object(
            (uintptr_t)submit->pWaitSemaphores[i], UML4T_VK_OBJ_SEMAPHORE);

        if (!sem) {
            continue;
        }
        pthread_mutex_lock(&g_lock);
        if (!sem->timeline) {
            sem->value = 0;
        } else if (info && i < info->waitSemaphoreValueCount &&
                   info->pWaitSemaphoreValues && sem->value < info->pWaitSemaphoreValues[i]) {
            log_msg("timeline wait on unsignaled value %llu (have %llu)",
                    (unsigned long long)info->pWaitSemaphoreValues[i],
                    (unsigned long long)sem->value);
        }
        pthread_mutex_unlock(&g_lock);
    }
}

static void submit_signal_semaphores(const VkSubmitInfo *submit) {
    const VkTimelineSemaphoreSubmitInfo *info = submit_timeline_info(submit);

    for (uint32_t i = 0; i < submit->signalSemaphoreCount; i++) {
        uml4t_vk_semaphore *sem = (uml4t_vk_semaphore *)as_object(
            (uintptr_t)submit->pSignalSemaphores[i], UML4T_VK_OBJ_SEMAPHORE);

        if (!sem) {
            continue;
        }
        pthread_mutex_lock(&g_lock);
        if (sem->timeline && info && i < info->signalSemaphoreValueCount &&
            info->pSignalSemaphoreValues) {
            if (sem->value < info->pSignalSemaphoreValues[i]) {
                sem->value = info->pSignalSemaphoreValues[i];
            }
        } else {
            sem->value = 1;
        }
        pthread_mutex_unlock(&g_lock);
    }
}

VKAPI_ATTR VkResult VKAPI_CALL vkQueueSubmit(VkQueue queue, uint32_t submitCount,
                                            const VkSubmitInfo *pSubmits,
                                            VkFence fence) {
    uml4t_vk_queue *q = (uml4t_vk_queue *)as_object((uintptr_t)queue, UML4T_VK_OBJ_QUEUE);
    uml4t_vk_fence *fence_obj = NULL;
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    uint32_t record_count = 0;
    VkResult result;

    if (!q || (submitCount && !pSubmits)) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (fence != VK_NULL_HANDLE) {
        fence_obj = (uml4t_vk_fence *)as_object((uintptr_t)fence, UML4T_VK_OBJ_FENCE);
        if (!fence_obj) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
    }
    for (uint32_t s = 0; s < submitCount; s++) {
        const VkSubmitInfo *submit = &pSubmits[s];

        if ((submit->waitSemaphoreCount && !submit->pWaitSemaphores) ||
            (submit->signalSemaphoreCount && !submit->pSignalSemaphores)) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        submit_wait_semaphores(submit);
        if (submit->commandBufferCount && !submit->pCommandBuffers) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        for (uint32_t c = 0; c < submit->commandBufferCount; c++) {
            uml4t_vk_cmd *cmd =
                (uml4t_vk_cmd *)as_object((uintptr_t)submit->pCommandBuffers[c],
                                          UML4T_VK_OBJ_COMMAND_BUFFER);

            if (!cmd) {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            record_count += cmd->rec_count;
        }
    }
    /* M2a fills keep their own synchronous RPC and run before the stream. */
    for (uint32_t s = 0; s < submitCount; s++) {
        for (uint32_t c = 0; c < pSubmits[s].commandBufferCount; c++) {
            uml4t_vk_cmd *cmd =
                (uml4t_vk_cmd *)as_object((uintptr_t)pSubmits[s].pCommandBuffers[c],
                                          UML4T_VK_OBJ_COMMAND_BUFFER);

            for (uint32_t f = 0; cmd && f < cmd->fill_count; f++) {
                uint8_t payload[28];
                uint8_t *fill_reply = NULL;
                uint32_t fill_reply_len = 0;
                VkResult fill_result;

                uml4t_vk_put_u64(payload, cmd->fills[f].buffer);
                uml4t_vk_put_u64(payload + 8, cmd->fills[f].offset);
                uml4t_vk_put_u64(payload + 16, cmd->fills[f].size);
                uml4t_vk_put_u32(payload + 24, cmd->fills[f].data);
                fill_result = rpc_call(UML4T_VK_OP_FILL_AND_WAIT, payload,
                                       sizeof payload, &fill_reply, &fill_reply_len);
                free(fill_reply);
                if (fill_result != VK_SUCCESS) {
                    return fill_result;
                }
            }
        }
    }
    /* The daemon only sees the host copies: flush changed mapped pages
     * before replaying this submission. */
    memory_sync_device((uml4t_vk_device *)q->device);
    if (record_count == 0 && !fence_obj) {
        for (uint32_t s = 0; s < submitCount; s++) {
            submit_signal_semaphores(&pSubmits[s]);
        }
        return VK_SUCCESS;
    }
    buf_u64(&b, q->base.host_id);
    buf_u64(&b, fence_obj ? fence_obj->base.host_id : 0);
    buf_u32(&b, record_count);
    for (uint32_t s = 0; s < submitCount; s++) {
        for (uint32_t c = 0; c < pSubmits[s].commandBufferCount; c++) {
            uml4t_vk_cmd *cmd =
                (uml4t_vk_cmd *)as_object((uintptr_t)pSubmits[s].pCommandBuffers[c],
                                          UML4T_VK_OBJ_COMMAND_BUFFER);

            for (uint32_t r = 0; cmd && r < cmd->rec_count; r++) {
                serialize_record(&b, cmd, &cmd->recs[r]);
            }
        }
    }
    if (b.oom) {
        buf_free(&b);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    result = rpc_call(UML4T_VK_OP_CMD_EXECUTE, b.data, (uint32_t)b.len, &reply,
                      &reply_len);
    buf_free(&b);
    free(reply);
    if (result == VK_SUCCESS) {
        for (uint32_t s = 0; s < submitCount; s++) {
            submit_signal_semaphores(&pSubmits[s]);
        }
    }
    return result;
}

/* ------------------------------------------------------------------------- */
/* M4b: descriptor sets, samplers and pipeline caches                         */
/* ------------------------------------------------------------------------- */

static uint32_t uml4t_vk_float_bits(float value) {
    uint32_t bits;

    memcpy(&bits, &value, sizeof bits);
    return bits;
}

typedef struct {
    uml4t_vk_object base; /* type 21 */
    uml4t_vk_device *device;
} uml4t_vk_descriptor_layout;

typedef struct {
    uml4t_vk_object base; /* type 22 */
    uml4t_vk_device *device;
} uml4t_vk_descriptor_pool;

typedef struct {
    uml4t_vk_object base; /* type 23 */
    uml4t_vk_device *device;
    uml4t_vk_descriptor_pool *pool;
} uml4t_vk_descriptor_set;

typedef struct {
    uml4t_vk_object base; /* type 24 */
    uml4t_vk_device *device;
} uml4t_vk_sampler;

/* Guest-local: the daemon's pipeline cache is never consulted. */
typedef struct {
    uml4t_vk_object base; /* type 26 */
    uml4t_vk_device *device;
} uml4t_vk_pipeline_cache;

/* Guest-local: vkUpdateDescriptorSetWithTemplate expands the entries into
 * DESCRIPTOR_SET_UPDATE writes, so the daemon never sees the template. */
typedef struct {
    uml4t_vk_object base; /* type 27 */
    uml4t_vk_device *device;
    uint32_t entry_count;
    VkDescriptorUpdateTemplateEntry *entries;
} uml4t_vk_descriptor_template;

/*
 * Query pools are guest-local: submissions complete before vkQueueSubmit
 * returns, so a query is evaluated when its command is recorded. Occlusion
 * queries report one passing sample and timestamps use the guest's monotonic
 * clock - approximations, but availability is never faked: a query reports a
 * value only after its command was recorded.
 */
#define UML4T_VK_MAX_QUERIES 4096u

typedef struct {
    uml4t_vk_object base; /* type 25 */
    uml4t_vk_device *device;
    VkQueryType type;
    uint32_t count;
    uint64_t *results;
    uint8_t *available;
    uint32_t active; /* index between vkCmdBeginQuery and vkCmdEndQuery */
} uml4t_vk_query_pool;

/* Fill the common header of a device child object. */
static void child_init(uml4t_vk_object *obj, uint32_t type, uint64_t host_id) {
    obj->loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    obj->magic = UML4T_VK_ICD_OBJECT_MAGIC;
    obj->type = type;
    obj->host_id = host_id;
}

/* The loader scans an ICD advertising 1.3 for the KHR aliases too. */
VKAPI_ATTR VkResult VKAPI_CALL vkQueueSubmit2(VkQueue queue, uint32_t submitCount,
                                             const VkSubmitInfo2 *pSubmits,
                                             VkFence fence);
VKAPI_ATTR VkResult VKAPI_CALL vkQueueSubmit2KHR(VkQueue queue, uint32_t submitCount,
                                                const VkSubmitInfo2 *pSubmits,
                                                VkFence fence) {
    return vkQueueSubmit2(queue, submitCount, pSubmits, fence);
}

/* Vulkan 1.3 / VK_KHR_synchronization2: flatten the submit lists into the
 * synchronous vkQueueSubmit path. Semaphores remain guest-local. */
VKAPI_ATTR VkResult VKAPI_CALL vkQueueSubmit2(VkQueue queue, uint32_t submitCount,
                                             const VkSubmitInfo2 *pSubmits,
                                             VkFence fence) {
    VkCommandBuffer buffers[64];
    VkSubmitInfo flat;
    uint32_t count = 0;

    if (submitCount && !pSubmits) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    for (uint32_t s = 0; s < submitCount; s++) {
        const VkSubmitInfo2 *submit = &pSubmits[s];

        if (submit->commandBufferInfoCount && !submit->pCommandBufferInfos) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        for (uint32_t c = 0; c < submit->commandBufferInfoCount; c++) {
            if (count >= sizeof buffers / sizeof buffers[0]) {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            buffers[count++] = submit->pCommandBufferInfos[c].commandBuffer;
        }
    }
    memset(&flat, 0, sizeof flat);
    flat.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
    flat.commandBufferCount = count;
    flat.pCommandBuffers = count ? buffers : NULL;
    return vkQueueSubmit(queue, 1, &flat, fence);
}

/*
 * A descriptor pool owns its sets: resetting or destroying it invalidates
 * them on the daemon. Clear the guest copies' host ids so a later
 * vkFreeDescriptorSets does not send dangling ids.
 */
static void pool_invalidate_sets(uml4t_vk_descriptor_pool *pool) {
    uml4t_vk_node *node;

    if (!pool || !pool->device) {
        return;
    }
    pthread_mutex_lock(&g_lock);
    for (node = pool->device->children; node; node = node->next) {
        uml4t_vk_object *obj = node->obj;

        if (obj && obj->type == UML4T_VK_OBJ_DESCRIPTOR_SET) {
            uml4t_vk_descriptor_set *set = (uml4t_vk_descriptor_set *)obj;

            if (set->pool == pool) {
                set->base.host_id = 0;
            }
        }
    }
    pthread_mutex_unlock(&g_lock);
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateDescriptorSetLayout(
    VkDevice device, const VkDescriptorSetLayoutCreateInfo *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkDescriptorSetLayout *pSetLayout) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_descriptor_layout *layout;
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pAllocator;
    if (!pSetLayout) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pSetLayout = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (pCreateInfo->bindingCount > 64 ||
        (pCreateInfo->bindingCount && !pCreateInfo->pBindings)) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    buf_u64(&b, dev->base.host_id);
    buf_u32(&b, pCreateInfo->flags);
    buf_u32(&b, pCreateInfo->bindingCount);
    log_msg("descriptor set layout: %u bindings", pCreateInfo->bindingCount);
    for (uint32_t i = 0; i < pCreateInfo->bindingCount; i++) {
        const VkDescriptorSetLayoutBinding *binding = &pCreateInfo->pBindings[i];
        uint32_t immutable = binding->pImmutableSamplers ? binding->descriptorCount : 0;

        if (immutable > 64) {
            buf_free(&b);
            return VK_ERROR_FEATURE_NOT_PRESENT;
        }
        log_msg("  binding %u type %u count %u stages %x immutable %u",
                binding->binding, (unsigned)binding->descriptorType,
                binding->descriptorCount, (unsigned)binding->stageFlags, immutable);
        buf_u32(&b, binding->binding);
        buf_u32(&b, (uint32_t)binding->descriptorType);
        buf_u32(&b, binding->descriptorCount);
        buf_u32(&b, binding->stageFlags);
        buf_u32(&b, immutable);
        for (uint32_t j = 0; j < immutable; j++) {
            uml4t_vk_object *sampler = as_object(
                (uintptr_t)binding->pImmutableSamplers[j], UML4T_VK_OBJ_SAMPLER);

            if (!sampler) {
                buf_free(&b);
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            buf_u64(&b, sampler->host_id);
        }
    }
    if (b.oom) {
        buf_free(&b);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    result = rpc_call(UML4T_VK_OP_DESCRIPTOR_SET_LAYOUT_CREATE, b.data, (uint32_t)b.len,
                      &reply, &reply_len);
    buf_free(&b);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    layout = calloc(1, sizeof *layout);
    if (!layout) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    child_init(&layout->base, UML4T_VK_OBJ_DESCRIPTOR_SET_LAYOUT, uml4t_vk_get_u64(reply + 4));
    layout->device = dev;
    free(reply);
    if (node_add(dev, &layout->base) != 0) {
        free(layout);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pSetLayout = (VkDescriptorSetLayout)layout;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyDescriptorSetLayout(
    VkDevice device, VkDescriptorSetLayout descriptorSetLayout,
    const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_descriptor_layout *layout =
        (uml4t_vk_descriptor_layout *)as_object((uintptr_t)descriptorSetLayout,
                                               UML4T_VK_OBJ_DESCRIPTOR_SET_LAYOUT);

    (void)pAllocator;
    if (!layout) {
        return;
    }
    {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, layout->base.host_id);
        (void)rpc_call(UML4T_VK_OP_DESCRIPTOR_SET_LAYOUT_DESTROY, payload, sizeof payload,
                       &reply, &reply_len);
        free(reply);
    }
    object_release(dev ? dev : layout->device, &layout->base);
}

/*
 * Pure query: every layout the daemon can create is supported (the real
 * limits are enforced by the host vkCreateDescriptorSetLayout and by the
 * descriptor pool's maxSets at allocation time).
 */
VKAPI_ATTR void VKAPI_CALL vkGetDescriptorSetLayoutSupport(
    VkDevice device, const VkDescriptorSetLayoutCreateInfo *pCreateInfo,
    VkDescriptorSetLayoutSupport *pSupport) {
    (void)device;
    (void)pCreateInfo;

    if (!pSupport) {
        return;
    }
    pSupport->supported = VK_TRUE;
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateDescriptorPool(
    VkDevice device, const VkDescriptorPoolCreateInfo *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkDescriptorPool *pDescriptorPool) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_descriptor_pool *pool;
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pAllocator;
    if (!pDescriptorPool) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pDescriptorPool = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (pCreateInfo->poolSizeCount > 64 ||
        (pCreateInfo->poolSizeCount && !pCreateInfo->pPoolSizes)) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    buf_u64(&b, dev->base.host_id);
    buf_u32(&b, pCreateInfo->flags);
    buf_u32(&b, pCreateInfo->maxSets);
    buf_u32(&b, pCreateInfo->poolSizeCount);
    for (uint32_t i = 0; i < pCreateInfo->poolSizeCount; i++) {
        buf_u32(&b, (uint32_t)pCreateInfo->pPoolSizes[i].type);
        buf_u32(&b, pCreateInfo->pPoolSizes[i].descriptorCount);
    }
    if (b.oom) {
        buf_free(&b);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    result = rpc_call(UML4T_VK_OP_DESCRIPTOR_POOL_CREATE, b.data, (uint32_t)b.len, &reply,
                      &reply_len);
    buf_free(&b);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pool = calloc(1, sizeof *pool);
    if (!pool) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    child_init(&pool->base, UML4T_VK_OBJ_DESCRIPTOR_POOL, uml4t_vk_get_u64(reply + 4));
    pool->device = dev;
    free(reply);
    if (node_add(dev, &pool->base) != 0) {
        free(pool);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pDescriptorPool = (VkDescriptorPool)pool;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyDescriptorPool(
    VkDevice device, VkDescriptorPool descriptorPool,
    const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_descriptor_pool *pool =
        (uml4t_vk_descriptor_pool *)as_object((uintptr_t)descriptorPool,
                                             UML4T_VK_OBJ_DESCRIPTOR_POOL);

    (void)pAllocator;
    if (!pool) {
        return;
    }
    {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, pool->base.host_id);
        (void)rpc_call(UML4T_VK_OP_DESCRIPTOR_POOL_DESTROY, payload, sizeof payload, &reply,
                       &reply_len);
        free(reply);
    }
    pool_invalidate_sets(pool);
    object_release(dev ? dev : pool->device, &pool->base);
}

VKAPI_ATTR VkResult VKAPI_CALL vkResetDescriptorPool(
    VkDevice device, VkDescriptorPool descriptorPool, VkDescriptorPoolResetFlags flags) {
    uml4t_vk_descriptor_pool *pool =
        (uml4t_vk_descriptor_pool *)as_object((uintptr_t)descriptorPool,
                                             UML4T_VK_OBJ_DESCRIPTOR_POOL);
    uint8_t payload[12];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)device;
    if (!pool) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    uml4t_vk_put_u64(payload, pool->base.host_id);
    uml4t_vk_put_u32(payload + 8, flags);
    result = rpc_call(UML4T_VK_OP_DESCRIPTOR_POOL_RESET, payload, sizeof payload, &reply,
                      &reply_len);
    free(reply);
    if (result == VK_SUCCESS) {
        pool_invalidate_sets(pool);
    }
    return result;
}

VKAPI_ATTR VkResult VKAPI_CALL vkAllocateDescriptorSets(
    VkDevice device, const VkDescriptorSetAllocateInfo *pAllocateInfo,
    VkDescriptorSet *pDescriptorSets) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_descriptor_pool *pool;
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    uint32_t count;
    VkResult result;

    if (!pAllocateInfo || !pDescriptorSets) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (!dev) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pool = (uml4t_vk_descriptor_pool *)as_object(
        (uintptr_t)pAllocateInfo->descriptorPool, UML4T_VK_OBJ_DESCRIPTOR_POOL);
    count = pAllocateInfo->descriptorSetCount;
    if (!pool || count == 0 || count > 64 || !pAllocateInfo->pSetLayouts) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    buf_u64(&b, dev->base.host_id);
    buf_u64(&b, pool->base.host_id);
    buf_u32(&b, count);
    for (uint32_t i = 0; i < count; i++) {
        uml4t_vk_object *layout = as_object((uintptr_t)pAllocateInfo->pSetLayouts[i],
                                           UML4T_VK_OBJ_DESCRIPTOR_SET_LAYOUT);

        if (!layout) {
            buf_free(&b);
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        buf_u64(&b, layout->host_id);
    }
    if (b.oom) {
        buf_free(&b);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    result = rpc_call(UML4T_VK_OP_DESCRIPTOR_SET_ALLOCATE, b.data, (uint32_t)b.len, &reply,
                      &reply_len);
    buf_free(&b);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 4 || uml4t_vk_get_u32(reply + 4) != count ||
        reply_len < 4 + 4 + count * 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    for (uint32_t i = 0; i < count; i++) {
        uml4t_vk_descriptor_set *set = calloc(1, sizeof *set);

        if (!set) {
            free(reply);
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }
        child_init(&set->base, UML4T_VK_OBJ_DESCRIPTOR_SET,
                   uml4t_vk_get_u64(reply + 8 + i * 8));
        set->device = dev;
        set->pool = pool;
        if (node_add(dev, &set->base) != 0) {
            free(set);
            free(reply);
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }
        pDescriptorSets[i] = (VkDescriptorSet)set;
    }
    free(reply);
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkFreeDescriptorSets(
    VkDevice device, VkDescriptorPool descriptorPool, uint32_t descriptorSetCount,
    const VkDescriptorSet *pDescriptorSets) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_descriptor_pool *pool =
        (uml4t_vk_descriptor_pool *)as_object((uintptr_t)descriptorPool,
                                             UML4T_VK_OBJ_DESCRIPTOR_POOL);
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    uint32_t live = 0;
    VkResult result = VK_SUCCESS;

    if (!dev || !pool || (descriptorSetCount && !pDescriptorSets)) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (descriptorSetCount > 64) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    buf_u64(&b, dev->base.host_id);
    buf_u64(&b, pool->base.host_id);
    buf_u32(&b, 0); /* patched below once the live count is known */
    for (uint32_t i = 0; i < descriptorSetCount; i++) {
        uml4t_vk_descriptor_set *set =
            (uml4t_vk_descriptor_set *)as_object((uintptr_t)pDescriptorSets[i],
                                                UML4T_VK_OBJ_DESCRIPTOR_SET);

        if (set && set->pool == pool && set->base.host_id) {
            buf_u64(&b, set->base.host_id);
            live++;
        }
    }
    if (b.oom) {
        buf_free(&b);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    uml4t_vk_put_u32(b.data + 16, live);
    if (live) {
        result = rpc_call(UML4T_VK_OP_DESCRIPTOR_SET_FREE, b.data, (uint32_t)b.len, &reply,
                          &reply_len);
        free(reply);
    }
    buf_free(&b);
    for (uint32_t i = 0; i < descriptorSetCount; i++) {
        uml4t_vk_descriptor_set *set =
            (uml4t_vk_descriptor_set *)as_object((uintptr_t)pDescriptorSets[i],
                                                UML4T_VK_OBJ_DESCRIPTOR_SET);

        if (set && set->pool == pool) {
            object_release(dev, &set->base);
        }
    }
    return result;
}

/* Append one write to a DESCRIPTOR_SET_UPDATE payload; 0 on invalid handles. */
static int serialize_descriptor_write(uml4t_buf *b, const VkWriteDescriptorSet *write) {
    uml4t_vk_object *dst = as_object((uintptr_t)write->dstSet, UML4T_VK_OBJ_DESCRIPTOR_SET);
    uint32_t type = (uint32_t)write->descriptorType;
    int is_image = type == VK_DESCRIPTOR_TYPE_SAMPLER ||
                   type == VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER ||
                   type == VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE ||
                   type == VK_DESCRIPTOR_TYPE_STORAGE_IMAGE ||
                   type == VK_DESCRIPTOR_TYPE_INPUT_ATTACHMENT;
    int is_buffer = type == VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER ||
                    type == VK_DESCRIPTOR_TYPE_STORAGE_BUFFER ||
                    type == VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC ||
                    type == VK_DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC;
    int is_texel = type == VK_DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER ||
                   type == VK_DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER;

    if (!dst || (!is_image && !is_buffer && !is_texel) ||
        (is_image && write->descriptorCount && !write->pImageInfo) ||
        (is_buffer && write->descriptorCount && !write->pBufferInfo) ||
        (is_texel && write->descriptorCount && !write->pTexelBufferView)) {
        return 0;
    }
    log_msg("descriptor write set=%llu binding=%u elem=%u type=%u count=%u "
            "img=%p buf=%p texel=%p",
            (unsigned long long)dst->host_id, write->dstBinding, write->dstArrayElement,
            type, write->descriptorCount, (void *)write->pImageInfo,
            (void *)write->pBufferInfo, (void *)write->pTexelBufferView);
    buf_u64(b, dst->host_id);
    buf_u32(b, write->dstBinding);
    buf_u32(b, write->dstArrayElement);
    buf_u32(b, type);
    buf_u32(b, write->descriptorCount);
    for (uint32_t j = 0; j < write->descriptorCount; j++) {
        if (is_image) {
            const VkDescriptorImageInfo *info = &write->pImageInfo[j];
            uml4t_vk_object *sampler =
                as_object((uintptr_t)info->sampler, UML4T_VK_OBJ_SAMPLER);
            uml4t_vk_object *view =
                as_object((uintptr_t)info->imageView, UML4T_VK_OBJ_IMAGE_VIEW);

            if ((info->sampler && !sampler) || (info->imageView && !view)) {
                return 0;
            }
            log_msg("  image sampler=%llu view=%llu image=%llu layout=%u",
                    (unsigned long long)(sampler ? sampler->host_id : 0),
                    (unsigned long long)(view ? view->host_id : 0),
                    (unsigned long long)(view
                                             ? ((uml4t_vk_image_view *)view)->image->base.host_id
                                             : 0),
                    (unsigned)info->imageLayout);
            buf_u64(b, sampler ? sampler->host_id : 0);
            buf_u64(b, view ? view->host_id : 0);
            buf_u64(b, (uint64_t)info->imageLayout);
        } else if (is_buffer) {
            const VkDescriptorBufferInfo *info = &write->pBufferInfo[j];
            uml4t_vk_buffer *buffer =
                info->buffer ? (uml4t_vk_buffer *)as_object((uintptr_t)info->buffer,
                                                           UML4T_VK_OBJ_BUFFER)
                             : NULL;

            if (info->buffer && (!buffer || !buffer->base.host_id)) {
                return 0;
            }
            log_msg("  buffer %llu offset %llu range %llu",
                    (unsigned long long)(buffer ? buffer->base.host_id : 0),
                    (unsigned long long)info->offset,
                    (unsigned long long)info->range);
            buf_u64(b, buffer ? buffer->base.host_id : 0);
            buf_u64(b, info->offset);
            buf_u64(b, info->range);
        } else {
            uml4t_vk_object *view =
                as_object((uintptr_t)write->pTexelBufferView[j], UML4T_VK_OBJ_IMAGE_VIEW);

            if (!view) {
                return 0;
            }
            buf_u64(b, view->host_id);
            buf_u64(b, 0);
            buf_u64(b, 0);
        }
    }
    return 1;
}

VKAPI_ATTR void VKAPI_CALL vkUpdateDescriptorSets(
    VkDevice device, uint32_t descriptorWriteCount,
    const VkWriteDescriptorSet *pDescriptorWrites, uint32_t descriptorCopyCount,
    const VkCopyDescriptorSet *pDescriptorCopies) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;

    if (!dev || (descriptorWriteCount && !pDescriptorWrites) ||
        (descriptorCopyCount && !pDescriptorCopies)) {
        return;
    }
    if (descriptorWriteCount > 64 || descriptorCopyCount > 64) {
        return;
    }
    buf_u64(&b, dev->base.host_id);
    {
        /* A write or copy that cannot be encoded (bad handle, unsupported
         * descriptor type) is skipped; the counts are patched afterwards so
         * one bad entry never drops the valid updates of the same call. */
        size_t write_count_at = b.len;
        uint32_t written = 0;
        size_t copy_count_at;
        uint32_t copied = 0;

        buf_u32(&b, 0);
        for (uint32_t i = 0; i < descriptorWriteCount; i++) {
            if (serialize_descriptor_write(&b, &pDescriptorWrites[i])) {
                written++;
            }
        }
        copy_count_at = b.len;
        buf_u32(&b, 0);
        for (uint32_t i = 0; i < descriptorCopyCount; i++) {
            const VkCopyDescriptorSet *copy = &pDescriptorCopies[i];
            uml4t_vk_object *src = as_object((uintptr_t)copy->srcSet, UML4T_VK_OBJ_DESCRIPTOR_SET);
            uml4t_vk_object *dst = as_object((uintptr_t)copy->dstSet, UML4T_VK_OBJ_DESCRIPTOR_SET);

            if (!src || !dst) {
                continue;
            }
            buf_u64(&b, src->host_id);
            buf_u64(&b, dst->host_id);
            buf_u32(&b, copy->srcBinding);
            buf_u32(&b, copy->dstBinding);
            buf_u32(&b, copy->srcArrayElement);
            buf_u32(&b, copy->dstArrayElement);
            buf_u32(&b, copy->descriptorCount);
            copied++;
        }
        if (b.oom || !b.data) {
            buf_free(&b);
            return;
        }
        uml4t_vk_put_u32(b.data + write_count_at, written);
        uml4t_vk_put_u32(b.data + copy_count_at, copied);
    }
    (void)rpc_call(UML4T_VK_OP_DESCRIPTOR_SET_UPDATE, b.data, (uint32_t)b.len, &reply,
                   &reply_len);
    buf_free(&b);
    free(reply);
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateDescriptorUpdateTemplate(
    VkDevice device, const VkDescriptorUpdateTemplateCreateInfo *pCreateInfo,
    const VkAllocationCallbacks *pAllocator,
    VkDescriptorUpdateTemplate *pDescriptorUpdateTemplate) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_descriptor_template *templ;

    (void)pAllocator;
    if (!pDescriptorUpdateTemplate) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pDescriptorUpdateTemplate = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo ||
        (pCreateInfo->descriptorUpdateEntryCount &&
         !pCreateInfo->pDescriptorUpdateEntries) ||
        pCreateInfo->descriptorUpdateEntryCount > 64) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    templ = calloc(1, sizeof *templ);
    if (!templ) {
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    if (pCreateInfo->descriptorUpdateEntryCount) {
        size_t bytes = (size_t)pCreateInfo->descriptorUpdateEntryCount * sizeof *templ->entries;

        templ->entries = malloc(bytes);
        if (!templ->entries) {
            free(templ);
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }
        memcpy(templ->entries, pCreateInfo->pDescriptorUpdateEntries, bytes);
        templ->entry_count = pCreateInfo->descriptorUpdateEntryCount;
    }
    child_init(&templ->base, UML4T_VK_OBJ_DESCRIPTOR_UPDATE_TEMPLATE, 0);
    templ->device = dev;
    if (node_add(dev, &templ->base) != 0) {
        free(templ->entries);
        free(templ);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pDescriptorUpdateTemplate = (VkDescriptorUpdateTemplate)templ;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyDescriptorUpdateTemplate(
    VkDevice device, VkDescriptorUpdateTemplate descriptorUpdateTemplate,
    const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_descriptor_template *templ = (uml4t_vk_descriptor_template *)as_object(
        (uintptr_t)descriptorUpdateTemplate, UML4T_VK_OBJ_DESCRIPTOR_UPDATE_TEMPLATE);

    (void)pAllocator;
    if (!templ) {
        return;
    }
    free(templ->entries);
    object_release(dev ? dev : templ->device, &templ->base);
}

VKAPI_ATTR void VKAPI_CALL vkUpdateDescriptorSetWithTemplate(
    VkDevice device, VkDescriptorSet descriptorSet,
    VkDescriptorUpdateTemplate descriptorUpdateTemplate, const void *pData) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_descriptor_template *templ = (uml4t_vk_descriptor_template *)as_object(
        (uintptr_t)descriptorUpdateTemplate, UML4T_VK_OBJ_DESCRIPTOR_UPDATE_TEMPLATE);
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    int ok = 1;

    if (!dev || !templ || !pData) {
        return;
    }
    buf_u64(&b, dev->base.host_id);
    buf_u32(&b, templ->entry_count);
    for (uint32_t i = 0; i < templ->entry_count && ok; i++) {
        const VkDescriptorUpdateTemplateEntry *entry = &templ->entries[i];
        uint32_t type = (uint32_t)entry->descriptorType;
        int is_image = type == VK_DESCRIPTOR_TYPE_SAMPLER ||
                       type == VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER ||
                       type == VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE ||
                       type == VK_DESCRIPTOR_TYPE_STORAGE_IMAGE ||
                       type == VK_DESCRIPTOR_TYPE_INPUT_ATTACHMENT;
        int is_buffer = type == VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER ||
                        type == VK_DESCRIPTOR_TYPE_STORAGE_BUFFER ||
                        type == VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC ||
                        type == VK_DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC;
        size_t element = is_image ? sizeof(VkDescriptorImageInfo)
                         : is_buffer ? sizeof(VkDescriptorBufferInfo)
                                     : sizeof(VkBufferView);
        size_t stride = entry->stride ? entry->stride : element;
        const uint8_t *data = (const uint8_t *)pData + entry->offset;

        for (uint32_t j = 0; j < entry->descriptorCount && ok; j++) {
            VkWriteDescriptorSet write = {0};
            const uint8_t *item = data + (size_t)j * stride;

            write.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
            write.dstSet = descriptorSet;
            write.dstBinding = entry->dstBinding;
            write.dstArrayElement = entry->dstArrayElement + j;
            write.descriptorCount = 1;
            write.descriptorType = entry->descriptorType;
            if (is_image) {
                write.pImageInfo = (const VkDescriptorImageInfo *)item;
            } else if (is_buffer) {
                write.pBufferInfo = (const VkDescriptorBufferInfo *)item;
            } else {
                write.pTexelBufferView = (const VkBufferView *)item;
            }
            ok = serialize_descriptor_write(&b, &write);
        }
    }
    if (ok) {
        buf_u32(&b, 0); /* no copies */
    }
    if (!ok || b.oom) {
        buf_free(&b);
        return;
    }
    (void)rpc_call(UML4T_VK_OP_DESCRIPTOR_SET_UPDATE, b.data, (uint32_t)b.len, &reply,
                   &reply_len);
    buf_free(&b);
    free(reply);
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateSampler(
    VkDevice device, const VkSamplerCreateInfo *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkSampler *pSampler) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_sampler *sampler;
    uml4t_buf b = {0};
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    VkResult result;

    (void)pAllocator;
    if (!pSampler) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pSampler = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    buf_u64(&b, dev->base.host_id);
    buf_u32(&b, pCreateInfo->flags);
    buf_u32(&b, pCreateInfo->magFilter);
    buf_u32(&b, pCreateInfo->minFilter);
    buf_u32(&b, pCreateInfo->mipmapMode);
    buf_u32(&b, pCreateInfo->addressModeU);
    buf_u32(&b, pCreateInfo->addressModeV);
    buf_u32(&b, pCreateInfo->addressModeW);
    buf_u32(&b, uml4t_vk_float_bits(pCreateInfo->mipLodBias));
    buf_u32(&b, pCreateInfo->anisotropyEnable);
    buf_u32(&b, uml4t_vk_float_bits(pCreateInfo->maxAnisotropy));
    buf_u32(&b, pCreateInfo->compareEnable);
    buf_u32(&b, pCreateInfo->compareOp);
    buf_u32(&b, uml4t_vk_float_bits(pCreateInfo->minLod));
    buf_u32(&b, uml4t_vk_float_bits(pCreateInfo->maxLod));
    buf_u32(&b, pCreateInfo->borderColor);
    buf_u32(&b, pCreateInfo->unnormalizedCoordinates);
    if (b.oom) {
        buf_free(&b);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    result = rpc_call(UML4T_VK_OP_SAMPLER_CREATE, b.data, (uint32_t)b.len, &reply,
                      &reply_len);
    buf_free(&b);
    if (result != VK_SUCCESS) {
        free(reply);
        return result;
    }
    if (reply_len < 4 + 8) {
        free(reply);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    sampler = calloc(1, sizeof *sampler);
    if (!sampler) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    child_init(&sampler->base, UML4T_VK_OBJ_SAMPLER, uml4t_vk_get_u64(reply + 4));
    sampler->device = dev;
    free(reply);
    if (node_add(dev, &sampler->base) != 0) {
        free(sampler);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pSampler = (VkSampler)sampler;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroySampler(VkDevice device, VkSampler samplerHandle,
                                           const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_sampler *sampler = (uml4t_vk_sampler *)as_object(
        (uintptr_t)samplerHandle, UML4T_VK_OBJ_SAMPLER);

    (void)pAllocator;
    if (!sampler) {
        return;
    }
    {
        uint8_t payload[8];
        uint8_t *reply = NULL;
        uint32_t reply_len = 0;

        uml4t_vk_put_u64(payload, sampler->base.host_id);
        (void)rpc_call(UML4T_VK_OP_SAMPLER_DESTROY, payload, sizeof payload, &reply,
                       &reply_len);
        free(reply);
    }
    object_release(dev ? dev : sampler->device, &sampler->base);
}

/* Pipeline caches are guest-local: the daemon never caches pipelines. */
VKAPI_ATTR VkResult VKAPI_CALL vkCreatePipelineCache(
    VkDevice device, const VkPipelineCacheCreateInfo *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkPipelineCache *pPipelineCache) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_pipeline_cache *cache;

    (void)pCreateInfo;
    (void)pAllocator;
    if (!pPipelineCache) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pPipelineCache = VK_NULL_HANDLE;
    if (!dev) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    cache = calloc(1, sizeof *cache);
    if (!cache) {
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    child_init(&cache->base, UML4T_VK_OBJ_PIPELINE_CACHE, 0);
    cache->device = dev;
    if (node_add(dev, &cache->base) != 0) {
        free(cache);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pPipelineCache = (VkPipelineCache)cache;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyPipelineCache(VkDevice device,
                                                 VkPipelineCache pipelineCache,
                                                 const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_pipeline_cache *cache = (uml4t_vk_pipeline_cache *)as_object(
        (uintptr_t)pipelineCache, UML4T_VK_OBJ_PIPELINE_CACHE);

    (void)pAllocator;
    if (cache) {
        object_release(dev ? dev : cache->device, &cache->base);
    }
}

VKAPI_ATTR VkResult VKAPI_CALL vkGetPipelineCacheData(VkDevice device,
                                                     VkPipelineCache pipelineCache,
                                                     size_t *pDataSize, void *pData) {
    uml4t_vk_pipeline_cache *cache = (uml4t_vk_pipeline_cache *)as_object(
        (uintptr_t)pipelineCache, UML4T_VK_OBJ_PIPELINE_CACHE);

    (void)device;
    if (!cache || !pDataSize) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    /* The cache is always empty; a zero-byte blob is valid cache data. */
    if (pData) {
        *pDataSize = 0;
    } else {
        *pDataSize = 0;
    }
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkMergePipelineCaches(VkDevice device,
                                                    VkPipelineCache dstCache,
                                                    uint32_t srcCacheCount,
                                                    const VkPipelineCache *pSrcCaches) {
    uml4t_vk_pipeline_cache *dst = (uml4t_vk_pipeline_cache *)as_object(
        (uintptr_t)dstCache, UML4T_VK_OBJ_PIPELINE_CACHE);

    (void)device;
    (void)srcCacheCount;
    (void)pSrcCaches;
    return dst ? VK_SUCCESS : VK_ERROR_INITIALIZATION_FAILED;
}

/* ------------------------------------------------------------------------- */
/* M4c: query pools (guest-local approximation, see uml4t_vk_query_pool)     */
/* ------------------------------------------------------------------------- */

VKAPI_ATTR VkResult VKAPI_CALL vkCreateQueryPool(
    VkDevice device, const VkQueryPoolCreateInfo *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkQueryPool *pQueryPool) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_query_pool *pool;

    (void)pAllocator;
    if (!pQueryPool) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pQueryPool = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo || pCreateInfo->queryCount == 0 ||
        pCreateInfo->queryCount > UML4T_VK_MAX_QUERIES) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    pool = calloc(1, sizeof *pool);
    if (!pool) {
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    pool->results = calloc(pCreateInfo->queryCount, sizeof *pool->results);
    pool->available = calloc(pCreateInfo->queryCount, sizeof *pool->available);
    if (!pool->results || !pool->available) {
        free(pool->results);
        free(pool->available);
        free(pool);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    child_init(&pool->base, UML4T_VK_OBJ_QUERY_POOL, 0);
    pool->device = dev;
    pool->type = pCreateInfo->queryType;
    pool->count = pCreateInfo->queryCount;
    pool->active = UINT32_MAX;
    if (node_add(dev, &pool->base) != 0) {
        free(pool->results);
        free(pool->available);
        free(pool);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    *pQueryPool = (VkQueryPool)pool;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroyQueryPool(VkDevice device, VkQueryPool queryPool,
                                             const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_query_pool *pool =
        (uml4t_vk_query_pool *)as_object((uintptr_t)queryPool, UML4T_VK_OBJ_QUERY_POOL);

    (void)pAllocator;
    if (!pool) {
        return;
    }
    free(pool->results);
    free(pool->available);
    object_release(dev ? dev : pool->device, &pool->base);
}

static void query_pool_reset(uml4t_vk_query_pool *pool, uint32_t first, uint32_t count) {
    if (!pool || first >= pool->count) {
        return;
    }
    if (count > pool->count - first) {
        count = pool->count - first;
    }
    memset(pool->results + first, 0, (size_t)count * sizeof *pool->results);
    memset(pool->available + first, 0, (size_t)count);
}

VKAPI_ATTR void VKAPI_CALL vkResetQueryPool(VkDevice device, VkQueryPool queryPool,
                                           uint32_t firstQuery, uint32_t queryCount) {
    (void)device;
    query_pool_reset(
        (uml4t_vk_query_pool *)as_object((uintptr_t)queryPool, UML4T_VK_OBJ_QUERY_POOL),
        firstQuery, queryCount);
}

VKAPI_ATTR void VKAPI_CALL vkCmdResetQueryPool(VkCommandBuffer commandBuffer,
                                              VkQueryPool queryPool, uint32_t firstQuery,
                                              uint32_t queryCount) {
    (void)commandBuffer;
    query_pool_reset(
        (uml4t_vk_query_pool *)as_object((uintptr_t)queryPool, UML4T_VK_OBJ_QUERY_POOL),
        firstQuery, queryCount);
}

static void query_pool_write(uml4t_vk_query_pool *pool, uint32_t query, uint64_t value) {
    if (!pool || query >= pool->count) {
        return;
    }
    pthread_mutex_lock(&g_lock);
    pool->results[query] = value;
    pool->available[query] = 1;
    pthread_mutex_unlock(&g_lock);
}

VKAPI_ATTR void VKAPI_CALL vkCmdWriteTimestamp(VkCommandBuffer commandBuffer,
                                              VkPipelineStageFlagBits pipelineStage,
                                              VkQueryPool queryPool, uint32_t query) {
    (void)commandBuffer;
    (void)pipelineStage;
    query_pool_write(
        (uml4t_vk_query_pool *)as_object((uintptr_t)queryPool, UML4T_VK_OBJ_QUERY_POOL),
        query, (uint64_t)monotonic_ns());
}

VKAPI_ATTR void VKAPI_CALL vkCmdWriteTimestamp2(VkCommandBuffer commandBuffer,
                                               VkPipelineStageFlags2 stage,
                                               VkQueryPool queryPool, uint32_t query) {
    (void)stage;
    vkCmdWriteTimestamp(commandBuffer, 0, queryPool, query);
}

VKAPI_ATTR void VKAPI_CALL vkCmdBeginQuery(VkCommandBuffer commandBuffer,
                                          VkQueryPool queryPool, uint32_t query,
                                          VkQueryControlFlags flags) {
    uml4t_vk_query_pool *pool =
        (uml4t_vk_query_pool *)as_object((uintptr_t)queryPool, UML4T_VK_OBJ_QUERY_POOL);

    (void)commandBuffer;
    (void)flags;
    if (!pool || query >= pool->count) {
        return;
    }
    pool->active = query;
}

VKAPI_ATTR void VKAPI_CALL vkCmdEndQuery(VkCommandBuffer commandBuffer,
                                        VkQueryPool queryPool, uint32_t query) {
    uml4t_vk_query_pool *pool =
        (uml4t_vk_query_pool *)as_object((uintptr_t)queryPool, UML4T_VK_OBJ_QUERY_POOL);

    (void)commandBuffer;
    if (!pool || query >= pool->count) {
        return;
    }
    /* One passing sample: the draw between begin and end is replayed as a
     * whole, so per-sample counting has nothing finer to report. */
    query_pool_write(pool, query, pool->type == VK_QUERY_TYPE_OCCLUSION ? 1 : 0);
    pool->active = UINT32_MAX;
}

VKAPI_ATTR VkResult VKAPI_CALL vkGetQueryPoolResults(
    VkDevice device, VkQueryPool queryPool, uint32_t firstQuery, uint32_t queryCount,
    size_t dataSize, void *pData, VkDeviceSize stride, VkQueryResultFlags flags) {
    uml4t_vk_query_pool *pool =
        (uml4t_vk_query_pool *)as_object((uintptr_t)queryPool, UML4T_VK_OBJ_QUERY_POOL);
    uint8_t *out = pData;
    size_t query_size = (flags & VK_QUERY_RESULT_64_BIT) ? sizeof(uint64_t) : sizeof(uint32_t);
    VkResult result = VK_SUCCESS;

    (void)device;
    if (!pool || (!pData && dataSize)) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (firstQuery >= pool->count) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (queryCount > pool->count - firstQuery) {
        queryCount = pool->count - firstQuery;
    }
    if (stride == 0) {
        stride = (VkDeviceSize)query_size +
                 ((flags & VK_QUERY_RESULT_WITH_AVAILABILITY_BIT) ? query_size : 0);
    }
    pthread_mutex_lock(&g_lock);
    for (uint32_t i = 0; i < queryCount; i++) {
        uint32_t query = firstQuery + i;
        size_t offset = (size_t)(stride * i);
        int available = pool->available[query] != 0;
        uint64_t value = pool->results[query];

        if (!available && !(flags & VK_QUERY_RESULT_PARTIAL_BIT)) {
            /* Nothing asynchronous can make it available later, so WAIT
             * cannot block here: report VK_NOT_READY. */
            result = VK_NOT_READY;
            value = 0;
        }
        if ((flags & VK_QUERY_RESULT_WITH_AVAILABILITY_BIT) &&
            offset + 2 * query_size <= dataSize) {
            if (query_size == sizeof(uint64_t)) {
                memcpy(out + offset, &value, sizeof value);
                memcpy(out + offset + query_size, &(uint64_t){available}, sizeof(uint64_t));
            } else {
                uint32_t v32 = (uint32_t)value;

                memcpy(out + offset, &v32, sizeof v32);
                memcpy(out + offset + query_size, &(uint32_t){available},
                       sizeof(uint32_t));
            }
        } else if (offset + query_size <= dataSize) {
            if (query_size == sizeof(uint64_t)) {
                memcpy(out + offset, &value, sizeof value);
            } else {
                uint32_t v32 = (uint32_t)value;

                memcpy(out + offset, &v32, sizeof v32);
            }
        }
    }
    pthread_mutex_unlock(&g_lock);
    return result;
}

/* ------------------------------------------------------------------------- */
/* M4b: command records                                                      */
/* ------------------------------------------------------------------------- */

VKAPI_ATTR void VKAPI_CALL vkCmdBindDescriptorSets(
    VkCommandBuffer commandBuffer, VkPipelineBindPoint pipelineBindPoint,
    VkPipelineLayout layoutHandle, uint32_t firstSet, uint32_t descriptorSetCount,
    const VkDescriptorSet *pDescriptorSets, uint32_t dynamicOffsetCount,
    const uint32_t *pDynamicOffsets) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer, UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_pipeline_layout *layout =
        (uml4t_vk_pipeline_layout *)as_object((uintptr_t)layoutHandle,
                                             UML4T_VK_OBJ_PIPELINE_LAYOUT);
    uml4t_vk_rec *rec;

    if (!cmd || !layout || (descriptorSetCount && !pDescriptorSets) ||
        (dynamicOffsetCount && !pDynamicOffsets) ||
        descriptorSetCount > UML4T_VK_MAX_DESCRIPTOR_SETS ||
        dynamicOffsetCount > UML4T_VK_MAX_DYNAMIC_OFFSETS) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_BIND_DESCRIPTOR_SETS);
    if (!rec) {
        return;
    }
    rec->u.bind_sets.bind_point = (uint32_t)pipelineBindPoint;
    rec->u.bind_sets.layout = layout->base.host_id;
    rec->u.bind_sets.first_set = firstSet;
    for (uint32_t i = 0; i < descriptorSetCount; i++) {
        uml4t_vk_object *set = as_object((uintptr_t)pDescriptorSets[i],
                                         UML4T_VK_OBJ_DESCRIPTOR_SET);

        if (!set) {
            return;
        }
        rec->u.bind_sets.sets[i] = set->host_id;
    }
    rec->u.bind_sets.set_count = descriptorSetCount;
    for (uint32_t i = 0; i < dynamicOffsetCount; i++) {
        rec->u.bind_sets.dynamic_offsets[i] = pDynamicOffsets[i];
    }
    rec->u.bind_sets.dynamic_count = dynamicOffsetCount;
    log_msg("bind sets first=%u count=%u dyn=%u", firstSet, descriptorSetCount,
            dynamicOffsetCount);
    for (uint32_t i = 0; i < dynamicOffsetCount; i++) {
        log_msg("  dynamic offset %u", pDynamicOffsets[i]);
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdPushConstants(
    VkCommandBuffer commandBuffer, VkPipelineLayout layoutHandle,
    VkShaderStageFlags stageFlags, uint32_t offset, uint32_t size, const void *pValues) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer, UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_pipeline_layout *layout =
        (uml4t_vk_pipeline_layout *)as_object((uintptr_t)layoutHandle,
                                             UML4T_VK_OBJ_PIPELINE_LAYOUT);
    uml4t_vk_rec *rec;

    if (!cmd || !layout || (size && !pValues) || size > UML4T_VK_MAX_PUSH_CONSTANTS) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_PUSH_CONSTANTS);
    if (!rec) {
        return;
    }
    rec->u.push_constants.layout = layout->base.host_id;
    rec->u.push_constants.stage_flags = stageFlags;
    rec->u.push_constants.offset = offset;
    rec->u.push_constants.size = size;
    if (size) {
        memcpy(rec->u.push_constants.data, pValues, size);
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdBindVertexBuffers(
    VkCommandBuffer commandBuffer, uint32_t firstBinding, uint32_t bindingCount,
    const VkBuffer *pBuffers, const VkDeviceSize *pOffsets) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer, UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_rec *rec;

    if (!cmd || (bindingCount && (!pBuffers || !pOffsets)) ||
        bindingCount > UML4T_VK_MAX_VERTEX_BINDINGS) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_BIND_VERTEX_BUFFERS);
    if (!rec) {
        return;
    }
    rec->u.vertex_buffers.first_binding = firstBinding;
    for (uint32_t i = 0; i < bindingCount; i++) {
        uml4t_vk_buffer *buffer =
            (uml4t_vk_buffer *)as_object((uintptr_t)pBuffers[i], UML4T_VK_OBJ_BUFFER);

        if (!buffer || !buffer->base.host_id) {
            return;
        }
        rec->u.vertex_buffers.buffers[i] = buffer->base.host_id;
        rec->u.vertex_buffers.offsets[i] = pOffsets[i];
    }
    rec->u.vertex_buffers.count = bindingCount;
}

VKAPI_ATTR void VKAPI_CALL vkCmdBindIndexBuffer(VkCommandBuffer commandBuffer,
                                               VkBuffer bufferHandle,
                                               VkDeviceSize offset,
                                               VkIndexType indexType) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer, UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_buffer *buffer =
        (uml4t_vk_buffer *)as_object((uintptr_t)bufferHandle, UML4T_VK_OBJ_BUFFER);
    uml4t_vk_rec *rec;

    if (!cmd || !buffer || !buffer->base.host_id) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_BIND_INDEX_BUFFER);
    if (!rec) {
        return;
    }
    rec->u.index_buffer.buffer = buffer->base.host_id;
    rec->u.index_buffer.offset = offset;
    rec->u.index_buffer.index_type = (uint32_t)indexType;
}

/* VK_KHR_maintenance5: the size only bounds the following draws, and the
 * recorded index bind carries buffer/offset/type, so forward it as-is. */
VKAPI_ATTR void VKAPI_CALL vkCmdBindIndexBuffer2KHR(
    VkCommandBuffer commandBuffer, VkBuffer buffer, VkDeviceSize offset,
    VkDeviceSize size, VkIndexType indexType) {
    uml4t_vk_buffer *buf =
        (uml4t_vk_buffer *)as_object((uintptr_t)buffer, UML4T_VK_OBJ_BUFFER);

    if (buf && size != VK_WHOLE_SIZE &&
        (offset > buf->size || size > buf->size - offset)) {
        return;
    }
    vkCmdBindIndexBuffer(commandBuffer, buffer, offset, indexType);
}

VKAPI_ATTR void VKAPI_CALL vkCmdDrawIndexed(VkCommandBuffer commandBuffer,
                                           uint32_t indexCount, uint32_t instanceCount,
                                           uint32_t firstIndex, int32_t vertexOffset,
                                           uint32_t firstInstance) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer, UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_rec *rec;

    if (!cmd) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_DRAW_INDEXED);
    if (rec) {
        rec->u.draw_indexed.index_count = indexCount;
        rec->u.draw_indexed.instance_count = instanceCount;
        rec->u.draw_indexed.first_index = firstIndex;
        rec->u.draw_indexed.vertex_offset = vertexOffset;
        rec->u.draw_indexed.first_instance = firstInstance;
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdDrawIndirect(VkCommandBuffer commandBuffer,
                                            VkBuffer bufferHandle, VkDeviceSize offset,
                                            uint32_t drawCount, uint32_t stride) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer, UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_buffer *buffer =
        (uml4t_vk_buffer *)as_object((uintptr_t)bufferHandle, UML4T_VK_OBJ_BUFFER);
    uml4t_vk_rec *rec;

    if (!cmd || !buffer || !buffer->base.host_id || drawCount == 0) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_DRAW_INDIRECT);
    if (rec) {
        rec->u.draw_indirect.buffer = buffer->base.host_id;
        rec->u.draw_indirect.offset = offset;
        rec->u.draw_indirect.draw_count = drawCount;
        rec->u.draw_indirect.stride = stride;
    }
}

/* Dynamic state: recorded and replayed by the daemon with the matching
 * vkCmdSet* call between pipeline bind and draw. */
VKAPI_ATTR void VKAPI_CALL vkCmdSetDepthTestEnable(VkCommandBuffer commandBuffer,
                                                  VkBool32 depthTestEnable) {
    uint32_t words[1] = {depthTestEnable};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_DEPTH_TEST_ENABLE, words, 1);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetDepthWriteEnable(VkCommandBuffer commandBuffer,
                                                   VkBool32 depthWriteEnable) {
    uint32_t words[1] = {depthWriteEnable};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_DEPTH_WRITE_ENABLE, words, 1);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetCullMode(VkCommandBuffer commandBuffer,
                                           VkCullModeFlags cullMode) {
    uint32_t words[1] = {(uint32_t)cullMode};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_CULL_MODE, words, 1);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetFrontFace(VkCommandBuffer commandBuffer,
                                            VkFrontFace frontFace) {
    uint32_t words[1] = {(uint32_t)frontFace};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_FRONT_FACE, words, 1);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetPrimitiveTopology(VkCommandBuffer commandBuffer,
                                                    VkPrimitiveTopology topology) {
    uint32_t words[1] = {(uint32_t)topology};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_PRIMITIVE_TOPOLOGY, words, 1);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetStencilOp(
    VkCommandBuffer commandBuffer, VkStencilFaceFlags faceMask, VkStencilOp failOp,
    VkStencilOp passOp, VkStencilOp depthFailOp, VkCompareOp compareOp) {
    uint32_t words[5] = {(uint32_t)faceMask, (uint32_t)failOp, (uint32_t)passOp,
                         (uint32_t)depthFailOp, (uint32_t)compareOp};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_STENCIL_OP, words, 5);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetBlendConstants(VkCommandBuffer commandBuffer,
                                                 const float blendConstants[4]) {
    uint32_t words[4];
    uml4t_vk_cmd *cmd;

    if (!blendConstants) {
        return;
    }
    for (int i = 0; i < 4; i++) {
        words[i] = f32_bits(blendConstants[i]);
    }
    cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                   UML4T_VK_OBJ_COMMAND_BUFFER);
    cmd_state(cmd, UML4T_VK_REC_SET_BLEND_CONSTANTS, words, 4);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetDepthBias(VkCommandBuffer commandBuffer,
                                            float depthBiasConstantFactor,
                                            float depthBiasClamp,
                                            float depthBiasSlopeFactor) {
    uint32_t words[3] = {f32_bits(depthBiasConstantFactor), f32_bits(depthBiasClamp),
                         f32_bits(depthBiasSlopeFactor)};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_DEPTH_BIAS, words, 3);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetLineWidth(VkCommandBuffer commandBuffer,
                                            float lineWidth) {
    uint32_t words[1] = {f32_bits(lineWidth)};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_LINE_WIDTH, words, 1);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetStencilCompareMask(VkCommandBuffer commandBuffer,
                                                     VkStencilFaceFlags faceMask,
                                                     uint32_t compareMask) {
    uint32_t words[2] = {(uint32_t)faceMask, compareMask};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_STENCIL_COMPARE_MASK, words, 2);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetStencilWriteMask(VkCommandBuffer commandBuffer,
                                                   VkStencilFaceFlags faceMask,
                                                   uint32_t writeMask) {
    uint32_t words[2] = {(uint32_t)faceMask, writeMask};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_STENCIL_WRITE_MASK, words, 2);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetStencilReference(VkCommandBuffer commandBuffer,
                                                   VkStencilFaceFlags faceMask,
                                                   uint32_t reference) {
    uint32_t words[2] = {(uint32_t)faceMask, reference};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_STENCIL_REFERENCE, words, 2);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetDepthBounds(VkCommandBuffer commandBuffer,
                                              float minDepthBounds,
                                              float maxDepthBounds) {
    uint32_t words[2] = {f32_bits(minDepthBounds), f32_bits(maxDepthBounds)};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_DEPTH_BOUNDS, words, 2);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetDepthCompareOp(VkCommandBuffer commandBuffer,
                                                 VkCompareOp depthCompareOp) {
    uint32_t words[1] = {(uint32_t)depthCompareOp};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_DEPTH_COMPARE_OP, words, 1);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetDepthBoundsTestEnable(VkCommandBuffer commandBuffer,
                                                        VkBool32 depthBoundsTestEnable) {
    uint32_t words[1] = {depthBoundsTestEnable};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_DEPTH_BOUNDS_TEST_ENABLE, words, 1);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetDepthBiasEnable(VkCommandBuffer commandBuffer,
                                                  VkBool32 depthBiasEnable) {
    uint32_t words[1] = {depthBiasEnable};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_DEPTH_BIAS_ENABLE, words, 1);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetStencilTestEnable(VkCommandBuffer commandBuffer,
                                                    VkBool32 stencilTestEnable) {
    uint32_t words[1] = {stencilTestEnable};
    uml4t_vk_cmd *cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    cmd_state(cmd, UML4T_VK_REC_SET_STENCIL_TEST_ENABLE, words, 1);
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetVertexInputEXT(
    VkCommandBuffer commandBuffer, uint32_t vertexBindingDescriptionCount,
    const VkVertexInputBindingDescription2EXT *pVertexBindingDescriptions,
    uint32_t vertexAttributeDescriptionCount,
    const VkVertexInputAttributeDescription2EXT *pVertexAttributeDescriptions) {
    (void)commandBuffer;
    (void)vertexBindingDescriptionCount;
    (void)pVertexBindingDescriptions;
    (void)vertexAttributeDescriptionCount;
    (void)pVertexAttributeDescriptions;
}

VKAPI_ATTR void VKAPI_CALL vkCmdBindVertexBuffers2(
    VkCommandBuffer commandBuffer, uint32_t firstBinding, uint32_t bindingCount,
    const VkBuffer *pBuffers, const VkDeviceSize *pOffsets, const VkDeviceSize *pSizes,
    const VkDeviceSize *pStrides) {
    uml4t_vk_cmd *cmd;
    uml4t_vk_rec *rec;

    /* Without the extra arrays the call is a plain vkCmdBindVertexBuffers. */
    if (!pSizes && !pStrides) {
        vkCmdBindVertexBuffers(commandBuffer, firstBinding, bindingCount, pBuffers,
                               pOffsets);
        return;
    }
    cmd = (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                   UML4T_VK_OBJ_COMMAND_BUFFER);
    if (!cmd || (bindingCount && (!pBuffers || !pOffsets)) ||
        bindingCount > UML4T_VK_MAX_VERTEX_BINDINGS) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_BIND_VERTEX_BUFFERS2);
    if (!rec) {
        return;
    }
    rec->u.vertex_buffers2.first_binding = firstBinding;
    for (uint32_t i = 0; i < bindingCount; i++) {
        uml4t_vk_buffer *buffer =
            (uml4t_vk_buffer *)as_object((uintptr_t)pBuffers[i], UML4T_VK_OBJ_BUFFER);

        if (!buffer || !buffer->base.host_id) {
            return;
        }
        rec->u.vertex_buffers2.buffers[i] = buffer->base.host_id;
        rec->u.vertex_buffers2.offsets[i] = pOffsets[i];
        rec->u.vertex_buffers2.sizes[i] = pSizes ? pSizes[i] : VK_WHOLE_SIZE;
        rec->u.vertex_buffers2.strides[i] = pStrides ? pStrides[i] : 0;
    }
    rec->u.vertex_buffers2.count = bindingCount;
}

/* Attachment clears: replayed verbatim inside the active render pass. */
VKAPI_ATTR void VKAPI_CALL vkCmdClearAttachments(
    VkCommandBuffer commandBuffer, uint32_t attachmentCount,
    const VkClearAttachment *pAttachments, uint32_t rectCount,
    const VkClearRect *pRects) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    if (!cmd || rectCount == 0 || (attachmentCount && !pAttachments) || !pRects ||
        attachmentCount > UML4T_VK_MAX_CLEAR_ATTACHMENTS) {
        return;
    }
    for (uint32_t first = 0; first < rectCount;) {
        uml4t_vk_rec *rec = cmd_record(cmd, UML4T_VK_REC_CLEAR_ATTACHMENTS);
        uint32_t count = rectCount - first;

        if (!rec) {
            return;
        }
        if (count > UML4T_VK_MAX_CLEAR_RECTS) {
            count = UML4T_VK_MAX_CLEAR_RECTS;
        }
        rec->u.clear_attachments.attachment_count = attachmentCount;
        for (uint32_t i = 0; i < attachmentCount; i++) {
            rec->u.clear_attachments.attachments[i].aspect_mask =
                (uint32_t)pAttachments[i].aspectMask;
            rec->u.clear_attachments.attachments[i].color_attachment =
                pAttachments[i].colorAttachment;
            memcpy(rec->u.clear_attachments.attachments[i].clear,
                   &pAttachments[i].clearValue, 16);
        }
        rec->u.clear_attachments.rect_count = count;
        for (uint32_t i = 0; i < count; i++) {
            const VkClearRect *rect = &pRects[first + i];

            rec->u.clear_attachments.rects[i].x = rect->rect.offset.x;
            rec->u.clear_attachments.rects[i].y = rect->rect.offset.y;
            rec->u.clear_attachments.rects[i].width = rect->rect.extent.width;
            rec->u.clear_attachments.rects[i].height = rect->rect.extent.height;
            rec->u.clear_attachments.rects[i].base_array_layer = rect->baseArrayLayer;
            rec->u.clear_attachments.rects[i].layer_count = rect->layerCount;
        }
        first += count;
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdClearColorImage(
    VkCommandBuffer commandBuffer, VkImage imageHandle, VkImageLayout imageLayout,
    const VkClearColorValue *pColor, uint32_t rangeCount,
    const VkImageSubresourceRange *pRanges) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_image *image =
        (uml4t_vk_image *)as_object((uintptr_t)imageHandle, UML4T_VK_OBJ_IMAGE);
    uml4t_vk_rec *rec;

    if (!cmd || !image || !image->base.host_id || !pColor ||
        (rangeCount && !pRanges) || rangeCount > UML4T_VK_MAX_IMAGE_RANGES) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_CLEAR_COLOR_IMAGE);
    if (!rec) {
        return;
    }
    rec->u.clear_image.image = image->base.host_id;
    rec->u.clear_image.layout = (uint32_t)imageLayout;
    memcpy(rec->u.clear_image.clear, pColor, 16);
    rec->u.clear_image.range_count = rangeCount;
    for (uint32_t i = 0; i < rangeCount; i++) {
        rec->u.clear_image.ranges[i].aspect_mask = (uint32_t)pRanges[i].aspectMask;
        rec->u.clear_image.ranges[i].base_mip = pRanges[i].baseMipLevel;
        rec->u.clear_image.ranges[i].level_count = pRanges[i].levelCount;
        rec->u.clear_image.ranges[i].base_layer = pRanges[i].baseArrayLayer;
        rec->u.clear_image.ranges[i].layer_count = pRanges[i].layerCount;
    }
}

VKAPI_ATTR void VKAPI_CALL vkCmdClearDepthStencilImage(
    VkCommandBuffer commandBuffer, VkImage imageHandle, VkImageLayout imageLayout,
    const VkClearDepthStencilValue *pDepthStencil, uint32_t rangeCount,
    const VkImageSubresourceRange *pRanges) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);
    uml4t_vk_image *image =
        (uml4t_vk_image *)as_object((uintptr_t)imageHandle, UML4T_VK_OBJ_IMAGE);
    uml4t_vk_rec *rec;

    if (!cmd || !image || !image->base.host_id || !pDepthStencil ||
        (rangeCount && !pRanges) || rangeCount > UML4T_VK_MAX_IMAGE_RANGES) {
        return;
    }
    rec = cmd_record(cmd, UML4T_VK_REC_CLEAR_DEPTH_STENCIL_IMAGE);
    if (!rec) {
        return;
    }
    rec->u.clear_depth_image.image = image->base.host_id;
    rec->u.clear_depth_image.layout = (uint32_t)imageLayout;
    rec->u.clear_depth_image.depth = f32_bits(pDepthStencil->depth);
    rec->u.clear_depth_image.stencil = pDepthStencil->stencil;
    rec->u.clear_depth_image.range_count = rangeCount;
    for (uint32_t i = 0; i < rangeCount; i++) {
        rec->u.clear_depth_image.ranges[i].aspect_mask = (uint32_t)pRanges[i].aspectMask;
        rec->u.clear_depth_image.ranges[i].base_mip = pRanges[i].baseMipLevel;
        rec->u.clear_depth_image.ranges[i].level_count = pRanges[i].levelCount;
        rec->u.clear_depth_image.ranges[i].base_layer = pRanges[i].baseArrayLayer;
        rec->u.clear_depth_image.ranges[i].layer_count = pRanges[i].layerCount;
    }
}

VKAPI_ATTR VkResult VKAPI_CALL vkResetCommandBuffer(VkCommandBuffer commandBuffer,
                                                   VkCommandBufferResetFlags flags) {
    uml4t_vk_cmd *cmd =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer, UML4T_VK_OBJ_COMMAND_BUFFER);

    (void)flags;
    if (!cmd) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (cmd->recording) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    cmd->fill_count = 0;
    cmd->rec_count = 0;
    return VK_SUCCESS;
}

/* VK_KHR_maintenance1 / VK_EXT_line_rasterization entry points: no host work
 * is needed because command pools are per-submission and line stipple is not
 * replayed (the host pipeline carries the static state). */
VKAPI_ATTR void VKAPI_CALL vkTrimCommandPool(VkDevice device, VkCommandPool commandPool,
                                            VkCommandPoolTrimFlags flags) {
    (void)device;
    (void)commandPool;
    (void)flags;
}

VKAPI_ATTR void VKAPI_CALL vkCmdSetLineStippleEXT(VkCommandBuffer commandBuffer,
                                                 uint32_t lineStippleFactor,
                                                 uint16_t lineStipplePattern) {
    (void)commandBuffer;
    (void)lineStippleFactor;
    (void)lineStipplePattern;
}

/* Secondary command buffers are not supported; the call is harmless. */
/*
 * Secondary command buffers are flattened into the primary at record time:
 * their records are appended in order, so the daemon replays one stream and
 * inheritance (dynamic rendering, viewport state) needs no extra protocol.
 */
VKAPI_ATTR void VKAPI_CALL vkCmdExecuteCommands(VkCommandBuffer commandBuffer,
                                               uint32_t commandBufferCount,
                                               const VkCommandBuffer *pCommandBuffers) {
    uml4t_vk_cmd *primary =
        (uml4t_vk_cmd *)as_object((uintptr_t)commandBuffer,
                                  UML4T_VK_OBJ_COMMAND_BUFFER);

    if (!primary || !primary->recording ||
        (commandBufferCount && !pCommandBuffers)) {
        return;
    }
    /* Validate every handle first: a bad one must not leave a half copy. */
    for (uint32_t i = 0; i < commandBufferCount; i++) {
        uml4t_vk_cmd *secondary =
            (uml4t_vk_cmd *)as_object((uintptr_t)pCommandBuffers[i],
                                      UML4T_VK_OBJ_COMMAND_BUFFER);

        if (!secondary || secondary == primary || secondary->recording) {
            return;
        }
    }
    for (uint32_t i = 0; i < commandBufferCount; i++) {
        uml4t_vk_cmd *secondary =
            (uml4t_vk_cmd *)as_object((uintptr_t)pCommandBuffers[i],
                                      UML4T_VK_OBJ_COMMAND_BUFFER);

        for (uint32_t r = 0; r < secondary->rec_count; r++) {
            uml4t_vk_rec *rec = &secondary->recs[r];

            if (primary->rec_count >= UML4T_VK_MAX_RECS) {
                return;
            }
            if (rec->type == UML4T_VK_REC_UPDATE_BUFFER) {
                uint32_t data_offset;

                if (rec->u.update_buffer.data_offset > secondary->rec_data_len ||
                    rec->u.update_buffer.size >
                        secondary->rec_data_len - rec->u.update_buffer.data_offset) {
                    return;
                }
                data_offset =
                    cmd_data_append(primary, secondary->rec_data + rec->u.update_buffer.data_offset,
                                    rec->u.update_buffer.size);

                if (data_offset == UINT32_MAX) {
                    return;
                }
                primary->recs[primary->rec_count] = *rec;
                primary->recs[primary->rec_count].u.update_buffer.data_offset = data_offset;
            } else {
                primary->recs[primary->rec_count] = *rec;
            }
            primary->rec_count++;
        }
    }
}

VKAPI_ATTR void VKAPI_CALL vkGetDeviceQueue2(VkDevice device,
                                            const VkDeviceQueueInfo2 *pQueueInfo,
                                            VkQueue *pQueue) {
    if (!pQueueInfo) {
        return;
    }
    vkGetDeviceQueue(device, pQueueInfo->queueFamilyIndex, pQueueInfo->queueIndex,
                     pQueue);
}
/* Device-level entry points; everything unknown is NULL (the loader
 * trampolines never ask for instance commands here). */
VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL vkGetDeviceProcAddr(VkDevice device,
                                                            const char *pName) {
    (void)device;
    if (!pName) {
        return NULL;
    }
    log_msg("device proc: %s", pName);
#define UML4T_VK_DEVICE_PROC(fn) \
    if (strcmp(pName, #fn) == 0) \
    return (PFN_vkVoidFunction)fn
    UML4T_VK_DEVICE_PROC(vkGetDeviceQueue);
    UML4T_VK_DEVICE_PROC(vkMapMemory2);
    UML4T_VK_DEVICE_PROC(vkUnmapMemory2);
    UML4T_VK_DEVICE_PROC(vkDestroyDevice);
    UML4T_VK_DEVICE_PROC(vkDeviceWaitIdle);
    UML4T_VK_DEVICE_PROC(vkQueueWaitIdle);
    UML4T_VK_DEVICE_PROC(vkQueueSubmit);
    UML4T_VK_DEVICE_PROC(vkQueueSubmit2);
    UML4T_VK_DEVICE_PROC(vkQueueSubmit2KHR);
    UML4T_VK_DEVICE_PROC(vkQueuePresentKHR);
    UML4T_VK_DEVICE_PROC(vkCreateSwapchainKHR);
    UML4T_VK_DEVICE_PROC(vkDestroySwapchainKHR);
    UML4T_VK_DEVICE_PROC(vkGetSwapchainImagesKHR);
    UML4T_VK_DEVICE_PROC(vkAcquireNextImageKHR);
    UML4T_VK_DEVICE_PROC(vkAllocateMemory);
    UML4T_VK_DEVICE_PROC(vkFreeMemory);
    UML4T_VK_DEVICE_PROC(vkMapMemory);
    UML4T_VK_DEVICE_PROC(vkUnmapMemory);
    UML4T_VK_DEVICE_PROC(vkFlushMappedMemoryRanges);
    UML4T_VK_DEVICE_PROC(vkInvalidateMappedMemoryRanges);
    UML4T_VK_DEVICE_PROC(vkCreateBuffer);
    UML4T_VK_DEVICE_PROC(vkDestroyBuffer);
    UML4T_VK_DEVICE_PROC(vkGetBufferMemoryRequirements);
    UML4T_VK_DEVICE_PROC(vkBindBufferMemory);
    UML4T_VK_DEVICE_PROC(vkCreateCommandPool);
    UML4T_VK_DEVICE_PROC(vkDestroyCommandPool);
    UML4T_VK_DEVICE_PROC(vkAllocateCommandBuffers);
    UML4T_VK_DEVICE_PROC(vkResetCommandPool);
    UML4T_VK_DEVICE_PROC(vkFreeCommandBuffers);
    UML4T_VK_DEVICE_PROC(vkBeginCommandBuffer);
    UML4T_VK_DEVICE_PROC(vkEndCommandBuffer);
    UML4T_VK_DEVICE_PROC(vkCmdFillBuffer);
    UML4T_VK_DEVICE_PROC(vkCmdPipelineBarrier);
    UML4T_VK_DEVICE_PROC(vkCmdPipelineBarrier2);
    UML4T_VK_DEVICE_PROC(vkCreateImage);
    UML4T_VK_DEVICE_PROC(vkDestroyImage);
    UML4T_VK_DEVICE_PROC(vkGetImageMemoryRequirements);
    UML4T_VK_DEVICE_PROC(vkBindImageMemory);
    UML4T_VK_DEVICE_PROC(vkCreateImageView);
    UML4T_VK_DEVICE_PROC(vkDestroyImageView);
    UML4T_VK_DEVICE_PROC(vkCreateRenderPass);
    UML4T_VK_DEVICE_PROC(vkDestroyRenderPass);
    UML4T_VK_DEVICE_PROC(vkCreateFramebuffer);
    UML4T_VK_DEVICE_PROC(vkDestroyFramebuffer);
    UML4T_VK_DEVICE_PROC(vkCreateShaderModule);
    UML4T_VK_DEVICE_PROC(vkDestroyShaderModule);
    UML4T_VK_DEVICE_PROC(vkCreatePipelineLayout);
    UML4T_VK_DEVICE_PROC(vkDestroyPipelineLayout);
    UML4T_VK_DEVICE_PROC(vkCreateGraphicsPipelines);
    UML4T_VK_DEVICE_PROC(vkDestroyPipeline);
    UML4T_VK_DEVICE_PROC(vkCreateFence);
    UML4T_VK_DEVICE_PROC(vkDestroyFence);
    UML4T_VK_DEVICE_PROC(vkWaitForFences);
    UML4T_VK_DEVICE_PROC(vkResetFences);
    UML4T_VK_DEVICE_PROC(vkCmdBeginRenderPass);
    UML4T_VK_DEVICE_PROC(vkCmdEndRenderPass);
    UML4T_VK_DEVICE_PROC(vkCmdBeginRendering);
    UML4T_VK_DEVICE_PROC(vkCmdEndRendering);
    UML4T_VK_DEVICE_PROC(vkCmdSetViewportWithCount);
    UML4T_VK_DEVICE_PROC(vkCmdSetScissorWithCount);
    UML4T_VK_DEVICE_PROC(vkCmdBindPipeline);
    UML4T_VK_DEVICE_PROC(vkCmdSetViewport);
    UML4T_VK_DEVICE_PROC(vkCmdSetScissor);
    UML4T_VK_DEVICE_PROC(vkCmdDraw);
    UML4T_VK_DEVICE_PROC(vkCmdCopyImageToBuffer);
    UML4T_VK_DEVICE_PROC(vkCmdUpdateBuffer);
    UML4T_VK_DEVICE_PROC(vkCmdCopyBuffer);
    UML4T_VK_DEVICE_PROC(vkCmdCopyBufferToImage);
    UML4T_VK_DEVICE_PROC(vkCmdCopyImage);
    UML4T_VK_DEVICE_PROC(vkCmdBlitImage);
    UML4T_VK_DEVICE_PROC(vkCreateSemaphore);
    UML4T_VK_DEVICE_PROC(vkDestroySemaphore);
    UML4T_VK_DEVICE_PROC(vkGetSemaphoreCounterValue);
    UML4T_VK_DEVICE_PROC(vkWaitSemaphores);
    UML4T_VK_DEVICE_PROC(vkSignalSemaphore);
    UML4T_VK_DEVICE_PROC(vkCreateEvent);
    UML4T_VK_DEVICE_PROC(vkDestroyEvent);
    UML4T_VK_DEVICE_PROC(vkGetEventStatus);
    UML4T_VK_DEVICE_PROC(vkSetEvent);
    UML4T_VK_DEVICE_PROC(vkResetEvent);
    UML4T_VK_DEVICE_PROC(vkGetDeviceQueue2);
    UML4T_VK_DEVICE_PROC(vkResetCommandBuffer);
    UML4T_VK_DEVICE_PROC(vkCmdExecuteCommands);
    UML4T_VK_DEVICE_PROC(vkCmdDrawIndirect);
    UML4T_VK_DEVICE_PROC(vkCmdDrawIndexed);
    UML4T_VK_DEVICE_PROC(vkCmdBindVertexBuffers);
    UML4T_VK_DEVICE_PROC(vkCmdBindVertexBuffers2);
    UML4T_VK_DEVICE_PROC(vkCmdBindIndexBuffer);
    UML4T_VK_DEVICE_PROC(vkCmdBindIndexBuffer2KHR);
    UML4T_VK_DEVICE_PROC(vkCmdCopyBuffer2KHR);
    UML4T_VK_DEVICE_PROC(vkCmdCopyImage2KHR);
    UML4T_VK_DEVICE_PROC(vkCmdCopyBufferToImage2KHR);
    UML4T_VK_DEVICE_PROC(vkCmdCopyImageToBuffer2KHR);
    UML4T_VK_DEVICE_PROC(vkGetImageSubresourceLayout2KHR);
    UML4T_VK_DEVICE_PROC(vkGetDeviceImageSubresourceLayoutKHR);
    UML4T_VK_DEVICE_PROC(vkGetRenderingAreaGranularityKHR);
    UML4T_VK_DEVICE_PROC(vkCmdBindDescriptorSets);
    UML4T_VK_DEVICE_PROC(vkCmdPushConstants);
    UML4T_VK_DEVICE_PROC(vkCmdClearAttachments);
    UML4T_VK_DEVICE_PROC(vkCmdClearColorImage);
    UML4T_VK_DEVICE_PROC(vkCmdClearDepthStencilImage);
    UML4T_VK_DEVICE_PROC(vkCmdSetDepthTestEnable);
    UML4T_VK_DEVICE_PROC(vkCmdSetDepthWriteEnable);
    UML4T_VK_DEVICE_PROC(vkCmdSetCullMode);
    UML4T_VK_DEVICE_PROC(vkCmdSetFrontFace);
    UML4T_VK_DEVICE_PROC(vkCmdSetPrimitiveTopology);
    UML4T_VK_DEVICE_PROC(vkCmdSetStencilOp);
    UML4T_VK_DEVICE_PROC(vkCmdSetBlendConstants);
    UML4T_VK_DEVICE_PROC(vkCmdSetDepthBias);
    UML4T_VK_DEVICE_PROC(vkCmdSetLineWidth);
    UML4T_VK_DEVICE_PROC(vkCmdSetLineStippleEXT);
    UML4T_VK_DEVICE_PROC(vkTrimCommandPool);
    UML4T_VK_DEVICE_PROC(vkCmdSetStencilCompareMask);
    UML4T_VK_DEVICE_PROC(vkCmdSetStencilWriteMask);
    UML4T_VK_DEVICE_PROC(vkCmdSetStencilReference);
    UML4T_VK_DEVICE_PROC(vkCmdSetVertexInputEXT);
    UML4T_VK_DEVICE_PROC(vkCreateDescriptorSetLayout);
    UML4T_VK_DEVICE_PROC(vkDestroyDescriptorSetLayout);
    UML4T_VK_DEVICE_PROC(vkGetDescriptorSetLayoutSupport);
    UML4T_VK_DEVICE_PROC(vkCreateDescriptorPool);
    UML4T_VK_DEVICE_PROC(vkDestroyDescriptorPool);
    UML4T_VK_DEVICE_PROC(vkResetDescriptorPool);
    UML4T_VK_DEVICE_PROC(vkAllocateDescriptorSets);
    UML4T_VK_DEVICE_PROC(vkFreeDescriptorSets);
    UML4T_VK_DEVICE_PROC(vkUpdateDescriptorSets);
    UML4T_VK_DEVICE_PROC(vkCreateDescriptorUpdateTemplate);
    UML4T_VK_DEVICE_PROC(vkDestroyDescriptorUpdateTemplate);
    UML4T_VK_DEVICE_PROC(vkUpdateDescriptorSetWithTemplate);
    UML4T_VK_DEVICE_PROC(vkCreateSampler);
    UML4T_VK_DEVICE_PROC(vkDestroySampler);
    UML4T_VK_DEVICE_PROC(vkCreatePipelineCache);
    UML4T_VK_DEVICE_PROC(vkDestroyPipelineCache);
    UML4T_VK_DEVICE_PROC(vkGetPipelineCacheData);
    UML4T_VK_DEVICE_PROC(vkMergePipelineCaches);
    UML4T_VK_DEVICE_PROC(vkCreateQueryPool);
    UML4T_VK_DEVICE_PROC(vkDestroyQueryPool);
    UML4T_VK_DEVICE_PROC(vkResetQueryPool);
    UML4T_VK_DEVICE_PROC(vkCmdResetQueryPool);
    UML4T_VK_DEVICE_PROC(vkCmdWriteTimestamp);
    UML4T_VK_DEVICE_PROC(vkCmdWriteTimestamp2);
    UML4T_VK_DEVICE_PROC(vkCmdBeginQuery);
    UML4T_VK_DEVICE_PROC(vkCmdEndQuery);
    UML4T_VK_DEVICE_PROC(vkGetQueryPoolResults);
#undef UML4T_VK_DEVICE_PROC
    /* Extension aliases of core entry points. */
    if (strcmp(pName, "vkMapMemory2KHR") == 0) {
        return (PFN_vkVoidFunction)vkMapMemory2;
    }
    if (strcmp(pName, "vkUnmapMemory2KHR") == 0) {
        return (PFN_vkVoidFunction)vkUnmapMemory2;
    }
    if (strcmp(pName, "vkCreateDescriptorUpdateTemplateKHR") == 0) {
        return (PFN_vkVoidFunction)vkCreateDescriptorUpdateTemplate;
    }
    if (strcmp(pName, "vkDestroyDescriptorUpdateTemplateKHR") == 0) {
        return (PFN_vkVoidFunction)vkDestroyDescriptorUpdateTemplate;
    }
    if (strcmp(pName, "vkUpdateDescriptorSetWithTemplateKHR") == 0) {
        return (PFN_vkVoidFunction)vkUpdateDescriptorSetWithTemplate;
    }
    if (strcmp(pName, "vkGetImageSubresourceLayout2EXT") == 0) {
        return (PFN_vkVoidFunction)vkGetImageSubresourceLayout2KHR;
    }
    if (strcmp(pName, "vkCmdCopyBuffer2") == 0) {
        return (PFN_vkVoidFunction)vkCmdCopyBuffer2KHR;
    }
    if (strcmp(pName, "vkCmdCopyImage2") == 0) {
        return (PFN_vkVoidFunction)vkCmdCopyImage2KHR;
    }
    if (strcmp(pName, "vkCmdCopyBufferToImage2") == 0) {
        return (PFN_vkVoidFunction)vkCmdCopyBufferToImage2KHR;
    }
    if (strcmp(pName, "vkCmdCopyImageToBuffer2") == 0) {
        return (PFN_vkVoidFunction)vkCmdCopyImageToBuffer2KHR;
    }
    if (strcmp(pName, "vkGetImageSubresourceLayout2") == 0) {
        return (PFN_vkVoidFunction)vkGetImageSubresourceLayout2KHR;
    }
    if (strcmp(pName, "vkGetRenderingAreaGranularity") == 0) {
        return (PFN_vkVoidFunction)vkGetRenderingAreaGranularityKHR;
    }
    if (strcmp(pName, "vkGetDeviceImageSubresourceLayout") == 0) {
        return (PFN_vkVoidFunction)vkGetDeviceImageSubresourceLayoutKHR;
    }
    if (strcmp(pName, "vkCmdBindIndexBuffer2") == 0) {
        return (PFN_vkVoidFunction)vkCmdBindIndexBuffer2KHR;
    }
    /*
     * Debug-utils entry points are optional: VK_EXT_debug_utils is not
     * advertised, so report them as absent even when the proc trap is armed
     * (callers check for NULL and skip).
     */
    if (strstr(pName, "DebugUtils") || strstr(pName, "DebugMarker")) {
        return NULL;
    }
    log_msg("device proc missing: %s", pName);
    if (getenv("UML4T_VK_TRAP")) {
        return trap_proc(pName);
    }
    return NULL;
}

/* ------------------------------------------------------------------------- */
/* M1 stubs: no opcode exists for these yet                                  */
/* ------------------------------------------------------------------------- */

VKAPI_ATTR void VKAPI_CALL vkGetPhysicalDeviceFormatProperties(
    VkPhysicalDevice physicalDevice, VkFormat format,
    VkFormatProperties *pFormatProperties) {
    uint8_t payload[12];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    uint64_t pd = pd_host_id(physicalDevice);

    if (!pFormatProperties) {
        return;
    }
    memset(pFormatProperties, 0, sizeof *pFormatProperties);
    if (!pd) {
        return;
    }
    uml4t_vk_put_u64(payload, pd);
    uml4t_vk_put_u32(payload + 8, (uint32_t)format);
    if (rpc_call(UML4T_VK_OP_PD_FORMAT_PROPERTIES, payload, sizeof payload, &reply,
                 &reply_len) == VK_SUCCESS &&
        reply_len >= 4 + sizeof *pFormatProperties) {
        memcpy(pFormatProperties, reply + 4, sizeof *pFormatProperties);
    }
    free(reply);
}

VKAPI_ATTR VkResult VKAPI_CALL vkGetPhysicalDeviceImageFormatProperties(
    VkPhysicalDevice physicalDevice, VkFormat format, VkImageType type,
    VkImageTiling tiling, VkImageUsageFlags usage, VkImageCreateFlags flags,
    VkImageFormatProperties *pImageFormatProperties) {
    uint8_t payload[28];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    uint64_t pd = pd_host_id(physicalDevice);
    VkResult result;

    if (!pImageFormatProperties) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    memset(pImageFormatProperties, 0, sizeof *pImageFormatProperties);
    if (!pd) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    uml4t_vk_put_u64(payload, pd);
    uml4t_vk_put_u32(payload + 8, (uint32_t)format);
    uml4t_vk_put_u32(payload + 12, (uint32_t)type);
    uml4t_vk_put_u32(payload + 16, (uint32_t)tiling);
    uml4t_vk_put_u32(payload + 20, (uint32_t)usage);
    uml4t_vk_put_u32(payload + 24, (uint32_t)flags);
    result = rpc_call(UML4T_VK_OP_PD_IMAGE_FORMAT_PROPERTIES, payload, sizeof payload,
                      &reply, &reply_len);
    if (result == VK_SUCCESS && reply_len >= 4 + sizeof *pImageFormatProperties) {
        memcpy(pImageFormatProperties, reply + 4, sizeof *pImageFormatProperties);
    }
    free(reply);
    return result;
}

VKAPI_ATTR void VKAPI_CALL vkGetPhysicalDeviceSparseImageFormatProperties(
    VkPhysicalDevice physicalDevice, VkFormat format, VkImageType type,
    VkSampleCountFlagBits samples, VkImageUsageFlags usage, VkImageTiling tiling,
    uint32_t *pPropertyCount, VkSparseImageFormatProperties *pProperties) {
    (void)physicalDevice;
    (void)format;
    (void)type;
    (void)samples;
    (void)usage;
    (void)tiling;
    if (!pPropertyCount) {
        return;
    }
    if (pProperties && *pPropertyCount) {
        memset(pProperties, 0, (size_t)*pPropertyCount * sizeof *pProperties);
    }
    *pPropertyCount = 0;
}

/* ------------------------------------------------------------------------- */
/* M3a: WSI (X11 surfaces and swapchains, guest-local)                       */
/* ------------------------------------------------------------------------- */

/*
 * Minimal libX11 binding, resolved once with dlopen. Only the entry points
 * the ICD needs are loaded; the application's own Xlib calls are unaffected.
 */
typedef struct {
    int loaded;
    int available;
    void *handle;
    int (*GetWindowAttributes)(Display *, Window, XWindowAttributes *);
    GC (*CreateGC)(Display *, Drawable, unsigned long, XGCValues *);
    int (*FreeGC)(Display *, GC);
    XImage *(*CreateImage)(Display *, Visual *, unsigned int, int, int, char *,
                           unsigned int, unsigned int, int, int);
    int (*PutImage)(Display *, Drawable, GC, XImage *, int, int, int, int,
                    unsigned int, unsigned int);
    int (*DestroyImage)(XImage *);
    int (*Flush)(Display *);
} uml4t_x11;

static uml4t_x11 g_x11;

/* Caller holds g_lock. */
static const uml4t_x11 *x11_locked(void) {
    if (g_x11.loaded) {
        return g_x11.available ? &g_x11 : NULL;
    }
    g_x11.loaded = 1;
    g_x11.handle = dlopen("libX11.so.6", RTLD_NOW | RTLD_LOCAL);
    if (!g_x11.handle) {
        return NULL;
    }
#define UML4T_X11_LOAD(field, name)                                            \
    do {                                                                      \
        void *symbol_ = dlsym(g_x11.handle, name);                             \
        if (!symbol_) {                                                       \
            goto fail;                                                        \
        }                                                                     \
        memcpy(&g_x11.field, &symbol_, sizeof symbol_);                        \
    } while (0)
    UML4T_X11_LOAD(GetWindowAttributes, "XGetWindowAttributes");
    UML4T_X11_LOAD(CreateGC, "XCreateGC");
    UML4T_X11_LOAD(FreeGC, "XFreeGC");
    UML4T_X11_LOAD(CreateImage, "XCreateImage");
    UML4T_X11_LOAD(PutImage, "XPutImage");
    UML4T_X11_LOAD(DestroyImage, "XDestroyImage");
    UML4T_X11_LOAD(Flush, "XFlush");
#undef UML4T_X11_LOAD
    g_x11.available = 1;
    return &g_x11;
fail:
    dlclose(g_x11.handle);
    g_x11.handle = NULL;
    return NULL;
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateXlibSurfaceKHR(
    VkInstance instance, const VkXlibSurfaceCreateInfoKHR *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkSurfaceKHR *pSurface) {
    uml4t_vk_object *inst = as_object((uintptr_t)instance, UML4T_VK_OBJ_INSTANCE);
    uml4t_vk_surface *surface;
    const uml4t_x11 *x11;
    XWindowAttributes attributes;

    (void)pAllocator;
    if (!pSurface) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pSurface = VK_NULL_HANDLE;
    if (!inst || !pCreateInfo || !pCreateInfo->dpy || !pCreateInfo->window) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pthread_mutex_lock(&g_lock);
    x11 = x11_locked();
    pthread_mutex_unlock(&g_lock);
    if (!x11) {
        return VK_ERROR_EXTENSION_NOT_PRESENT;
    }
    memset(&attributes, 0, sizeof attributes);
    if (!x11->GetWindowAttributes(pCreateInfo->dpy, pCreateInfo->window, &attributes) ||
        attributes.width <= 0 || attributes.height <= 0) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    surface = calloc(1, sizeof *surface);
    if (!surface) {
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    surface->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    surface->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    surface->base.type = UML4T_VK_OBJ_SURFACE;
    surface->display = pCreateInfo->dpy;
    surface->window = pCreateInfo->window;
    surface->width = (uint32_t)attributes.width;
    surface->height = (uint32_t)attributes.height;
    log_msg("xlib surface window=0x%lx %ux%u", (unsigned long)pCreateInfo->window,
            surface->width, surface->height);
    *pSurface = (VkSurfaceKHR)surface;
    return VK_SUCCESS;
}

/*
 * Minimal libxcb binding for the xcb WSI, resolved once with dlopen. The
 * surface keeps the application's connection: xcb_window_t is only meaningful
 * on it, and xcb_put_image draws into the window like the Xlib path's
 * XPutImage does through the application's Display*.
 */
typedef struct {
    int loaded;
    int available;
    void *handle;
    int (*connection_has_error)(void *);
    uint32_t (*get_geometry)(void *, uint32_t);
    void *(*get_geometry_reply)(void *, uint32_t, void *);
    uint32_t (*generate_id)(void *);
    uint32_t (*create_gc)(void *, uint32_t, uint32_t, uint32_t, const uint32_t *);
    uint32_t (*free_gc)(void *, uint32_t);
    uint32_t (*put_image)(void *, uint8_t, uint32_t, uint32_t, uint16_t, uint16_t,
                          int16_t, int16_t, uint8_t, uint8_t, uint32_t,
                          const void *);
    int (*flush)(void *);
} uml4t_xcb;

static uml4t_xcb g_xcb;

/* Caller holds g_lock. */
static const uml4t_xcb *xcb_locked(void) {
    if (g_xcb.loaded) {
        return g_xcb.available ? &g_xcb : NULL;
    }
    g_xcb.loaded = 1;
    /* Debian/Ubuntu guests ship libxcb.so.1; Termux only libxcb.so. */
    g_xcb.handle = dlopen("libxcb.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!g_xcb.handle) {
        g_xcb.handle = dlopen("libxcb.so", RTLD_NOW | RTLD_LOCAL);
    }
    if (!g_xcb.handle) {
        return NULL;
    }
#define UML4T_XCB_LOAD(field, name)                                            \
    do {                                                                      \
        void *symbol_ = dlsym(g_xcb.handle, name);                             \
        if (!symbol_) {                                                       \
            goto fail;                                                        \
        }                                                                     \
        memcpy(&g_xcb.field, &symbol_, sizeof symbol_);                        \
    } while (0)
    UML4T_XCB_LOAD(connection_has_error, "xcb_connection_has_error");
    UML4T_XCB_LOAD(get_geometry, "xcb_get_geometry");
    UML4T_XCB_LOAD(get_geometry_reply, "xcb_get_geometry_reply");
    UML4T_XCB_LOAD(generate_id, "xcb_generate_id");
    UML4T_XCB_LOAD(create_gc, "xcb_create_gc");
    UML4T_XCB_LOAD(free_gc, "xcb_free_gc");
    UML4T_XCB_LOAD(put_image, "xcb_put_image");
    UML4T_XCB_LOAD(flush, "xcb_flush");
#undef UML4T_XCB_LOAD
    g_xcb.available = 1;
    return &g_xcb;
fail:
    dlclose(g_xcb.handle);
    g_xcb.handle = NULL;
    return NULL;
}

/* Prefix of xcb_get_geometry_reply_t (xproto.h): only depth and size are read. */
typedef struct {
    uint8_t response_type;
    uint8_t depth;
    uint16_t sequence;
    uint32_t length;
    uint32_t root;
    int16_t x, y;
    uint16_t width, height;
    uint16_t border_width;
    uint8_t pad0[2];
} uml4t_xcb_geometry_reply;

/*
 * vulkan_xcb.h pulls in <xcb/xcb.h>; declare the ABI-compatible struct
 * (LP64: 40 bytes) locally.
 */
typedef struct {
    VkStructureType sType;
    const void *pNext;
    uint32_t flags;
    void *connection;
    uint32_t window;
} uml4t_xcb_surface_create_info;

VKAPI_ATTR VkResult VKAPI_CALL vkCreateXcbSurfaceKHR(
    VkInstance instance, const uml4t_xcb_surface_create_info *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkSurfaceKHR *pSurface) {
    uml4t_vk_object *inst = as_object((uintptr_t)instance, UML4T_VK_OBJ_INSTANCE);
    uml4t_vk_surface *surface;
    const uml4t_xcb *xcb;
    uml4t_xcb_geometry_reply *geometry;

    (void)pAllocator;
    if (!pSurface) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pSurface = VK_NULL_HANDLE;
    if (!inst || !pCreateInfo || !pCreateInfo->connection || !pCreateInfo->window) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pthread_mutex_lock(&g_lock);
    xcb = xcb_locked();
    pthread_mutex_unlock(&g_lock);
    if (!xcb || xcb->connection_has_error(pCreateInfo->connection)) {
        return VK_ERROR_EXTENSION_NOT_PRESENT;
    }
    geometry = xcb->get_geometry_reply(
        pCreateInfo->connection,
        xcb->get_geometry(pCreateInfo->connection, pCreateInfo->window), NULL);
    if (!geometry || geometry->width == 0 || geometry->height == 0) {
        free(geometry);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    surface = calloc(1, sizeof *surface);
    if (!surface) {
        free(geometry);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    surface->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    surface->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    surface->base.type = UML4T_VK_OBJ_SURFACE;
    surface->xcb_connection = pCreateInfo->connection;
    surface->window = (Window)pCreateInfo->window;
    surface->width = geometry->width;
    surface->height = geometry->height;
    log_msg("xcb surface window=0x%lx %ux%u", (unsigned long)surface->window,
            surface->width, surface->height);
    free(geometry);
    *pSurface = (VkSurfaceKHR)surface;
    return VK_SUCCESS;
}

VKAPI_ATTR void VKAPI_CALL vkDestroySurfaceKHR(VkInstance instance,
                                              VkSurfaceKHR surfaceHandle,
                                              const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_surface *surface =
        (uml4t_vk_surface *)as_object((uintptr_t)surfaceHandle, UML4T_VK_OBJ_SURFACE);

    (void)instance;
    (void)pAllocator;
    if (!surface) {
        return;
    }
    surface->base.loader_magic = 0;
    free(surface);
}

VKAPI_ATTR VkResult VKAPI_CALL vkGetPhysicalDeviceSurfaceSupportKHR(
    VkPhysicalDevice physicalDevice, uint32_t queueFamilyIndex,
    VkSurfaceKHR surfaceHandle, VkBool32 *pSupported) {
    (void)physicalDevice;
    if (!pSupported) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pSupported = VK_FALSE;
    if (!as_object((uintptr_t)surfaceHandle, UML4T_VK_OBJ_SURFACE)) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    /* The shim's single queue family presents through the guest's X11. */
    *pSupported = queueFamilyIndex == 0 ? VK_TRUE : VK_FALSE;
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkGetPhysicalDeviceSurfaceCapabilitiesKHR(
    VkPhysicalDevice physicalDevice, VkSurfaceKHR surfaceHandle,
    VkSurfaceCapabilitiesKHR *pSurfaceCapabilities) {
    uml4t_vk_surface *surface =
        (uml4t_vk_surface *)as_object((uintptr_t)surfaceHandle, UML4T_VK_OBJ_SURFACE);

    (void)physicalDevice;
    if (!pSurfaceCapabilities) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    memset(pSurfaceCapabilities, 0, sizeof *pSurfaceCapabilities);
    if (!surface) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    pSurfaceCapabilities->minImageCount = 2;
    pSurfaceCapabilities->maxImageCount = UML4T_VK_MAX_SWAPCHAIN_IMAGES;
    pSurfaceCapabilities->currentExtent.width = surface->width;
    pSurfaceCapabilities->currentExtent.height = surface->height;
    pSurfaceCapabilities->minImageExtent.width = 1;
    pSurfaceCapabilities->minImageExtent.height = 1;
    pSurfaceCapabilities->maxImageExtent.width = surface->width;
    pSurfaceCapabilities->maxImageExtent.height = surface->height;
    pSurfaceCapabilities->maxImageArrayLayers = 1;
    pSurfaceCapabilities->supportedTransforms = VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR;
    pSurfaceCapabilities->currentTransform = VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR;
    pSurfaceCapabilities->supportedCompositeAlpha = VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR;
    pSurfaceCapabilities->supportedUsageFlags = UML4T_VK_SWAPCHAIN_USAGE;
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkGetPhysicalDeviceSurfaceFormatsKHR(
    VkPhysicalDevice physicalDevice, VkSurfaceKHR surfaceHandle,
    uint32_t *pSurfaceFormatCount, VkSurfaceFormatKHR *pSurfaceFormats) {
    (void)physicalDevice;
    if (!pSurfaceFormatCount ||
        !as_object((uintptr_t)surfaceHandle, UML4T_VK_OBJ_SURFACE)) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (!pSurfaceFormats) {
        *pSurfaceFormatCount = 1;
        return VK_SUCCESS;
    }
    if (*pSurfaceFormatCount < 1) {
        *pSurfaceFormatCount = 0;
        return VK_INCOMPLETE;
    }
    pSurfaceFormats[0].format = VK_FORMAT_B8G8R8A8_UNORM;
    pSurfaceFormats[0].colorSpace = VK_COLOR_SPACE_SRGB_NONLINEAR_KHR;
    *pSurfaceFormatCount = 1;
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkGetPhysicalDeviceSurfacePresentModesKHR(
    VkPhysicalDevice physicalDevice, VkSurfaceKHR surfaceHandle,
    uint32_t *pPresentModeCount, VkPresentModeKHR *pPresentModes) {
    (void)physicalDevice;
    if (!pPresentModeCount ||
        !as_object((uintptr_t)surfaceHandle, UML4T_VK_OBJ_SURFACE)) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    /*
     * Presentation is a synchronous XPutImage inside vkQueuePresentKHR, so
     * every mode degenerates to FIFO-like behavior; advertise them all so
     * apps that default to mailbox/immediate do not bail out.
     */
    if (!pPresentModes) {
        *pPresentModeCount = 4;
        return VK_SUCCESS;
    }
    if (*pPresentModeCount < 4) {
        static const VkPresentModeKHR modes[4] = {
            VK_PRESENT_MODE_FIFO_KHR,
            VK_PRESENT_MODE_FIFO_RELAXED_KHR,
            VK_PRESENT_MODE_IMMEDIATE_KHR,
            VK_PRESENT_MODE_MAILBOX_KHR,
        };
        uint32_t written = *pPresentModeCount;

        for (uint32_t i = 0; i < written; i++) {
            pPresentModes[i] = modes[i];
        }
        *pPresentModeCount = written;
        return VK_INCOMPLETE;
    }
    pPresentModes[0] = VK_PRESENT_MODE_FIFO_KHR;
    pPresentModes[1] = VK_PRESENT_MODE_FIFO_RELAXED_KHR;
    pPresentModes[2] = VK_PRESENT_MODE_IMMEDIATE_KHR;
    pPresentModes[3] = VK_PRESENT_MODE_MAILBOX_KHR;
    *pPresentModeCount = 4;
    return VK_SUCCESS;
}

/* Presentation is supported on any queue family: the daemon never presents
 * through Vulkan (the ICD blits into the X11 window itself). */
VKAPI_ATTR VkBool32 VKAPI_CALL vkGetPhysicalDeviceXlibPresentationSupportKHR(
    VkPhysicalDevice physicalDevice, uint32_t queueFamilyIndex, Display *dpy,
    VisualID visualID) {
    (void)dpy;
    (void)visualID;
    if (!as_object((uintptr_t)physicalDevice, UML4T_VK_OBJ_PHYSICAL_DEVICE)) {
        return VK_FALSE;
    }
    return queueFamilyIndex == 0 ? VK_TRUE : VK_FALSE;
}

/* Same as the Xlib variant; the connection is the application's. */
VKAPI_ATTR VkBool32 VKAPI_CALL vkGetPhysicalDeviceXcbPresentationSupportKHR(
    VkPhysicalDevice physicalDevice, uint32_t queueFamilyIndex, void *connection,
    uint32_t visual_id) {
    (void)connection;
    (void)visual_id;
    if (!as_object((uintptr_t)physicalDevice, UML4T_VK_OBJ_PHYSICAL_DEVICE)) {
        return VK_FALSE;
    }
    return queueFamilyIndex == 0 ? VK_TRUE : VK_FALSE;
}

/* First memory type accepted by a resource; the daemon maps it to a real one. */
static uint32_t first_memory_type(uint32_t type_bits) {
    for (uint32_t i = 0; i < 32; i++) {
        if (type_bits & (1u << i)) {
            return i;
        }
    }
    return 0;
}

VKAPI_ATTR VkResult VKAPI_CALL vkCreateSwapchainKHR(
    VkDevice device, const VkSwapchainCreateInfoKHR *pCreateInfo,
    const VkAllocationCallbacks *pAllocator, VkSwapchainKHR *pSwapchain) {
    uml4t_vk_device *dev =
        (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);
    uml4t_vk_surface *surface;
    uml4t_vk_swapchain *sc;
    uint32_t count, width, height;
    VkFormat format;
    VkResult result;

    (void)pAllocator;
    if (!pSwapchain) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pSwapchain = VK_NULL_HANDLE;
    if (!dev || !pCreateInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    surface = (uml4t_vk_surface *)as_object((uintptr_t)pCreateInfo->surface,
                                           UML4T_VK_OBJ_SURFACE);
    if (!surface || pCreateInfo->minImageCount < 2 ||
        pCreateInfo->minImageCount > UML4T_VK_MAX_SWAPCHAIN_IMAGES ||
        pCreateInfo->imageArrayLayers != 1) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    count = pCreateInfo->minImageCount;
    width = pCreateInfo->imageExtent.width;
    height = pCreateInfo->imageExtent.height;
    if (width == UINT32_MAX || height == UINT32_MAX || width == 0 || height == 0) {
        width = surface->width;
        height = surface->height;
    }
    format = pCreateInfo->imageFormat == VK_FORMAT_UNDEFINED
                 ? VK_FORMAT_B8G8R8A8_UNORM
                 : pCreateInfo->imageFormat;
    /* The swapchain images support exactly what the surface capabilities
     * advertise; TRANSFER_SRC is always added for the present readback. */
    if (pCreateInfo->imageUsage &
        ~(VkImageUsageFlags)UML4T_VK_SWAPCHAIN_USAGE) {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    sc = calloc(1, sizeof *sc);
    if (!sc) {
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    sc->base.loader_magic = UML4T_VK_ICD_LOADER_MAGIC;
    sc->base.magic = UML4T_VK_ICD_OBJECT_MAGIC;
    sc->base.type = UML4T_VK_OBJ_SWAPCHAIN;
    sc->device = dev;
    sc->surface = surface;
    sc->count = count;
    sc->width = width;
    sc->height = height;
    sc->format = format;

    for (uint32_t i = 0; i < count; i++) {
        VkImageCreateInfo image_info = {0};
        VkMemoryRequirements requirements;
        VkMemoryAllocateInfo allocate_info = {0};
        VkImage image = VK_NULL_HANDLE;
        VkDeviceMemory memory = VK_NULL_HANDLE;

        image_info.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
        image_info.imageType = VK_IMAGE_TYPE_2D;
        image_info.format = format;
        image_info.extent.width = width;
        image_info.extent.height = height;
        image_info.extent.depth = 1;
        image_info.mipLevels = 1;
        image_info.arrayLayers = 1;
        image_info.samples = VK_SAMPLE_COUNT_1_BIT;
        image_info.tiling = VK_IMAGE_TILING_OPTIMAL;
        image_info.usage = UML4T_VK_SWAPCHAIN_USAGE;
        image_info.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        image_info.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        result = vkCreateImage(device, &image_info, NULL, &image);
        if (result != VK_SUCCESS) {
            goto fail;
        }
        vkGetImageMemoryRequirements(device, image, &requirements);
        allocate_info.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        allocate_info.allocationSize = requirements.size;
        allocate_info.memoryTypeIndex = first_memory_type(requirements.memoryTypeBits);
        result = vkAllocateMemory(device, &allocate_info, NULL, &memory);
        if (result != VK_SUCCESS) {
            vkDestroyImage(device, image, NULL);
            goto fail;
        }
        result = vkBindImageMemory(device, image, memory, 0);
        if (result != VK_SUCCESS) {
            vkDestroyImage(device, image, NULL);
            vkFreeMemory(device, memory, NULL);
            goto fail;
        }
        sc->images[i] = (uml4t_vk_image *)image;
        sc->image_memories[i] = (uml4t_vk_memory *)memory;
        log_msg("swapchain image[%u] = %llu mem=%llu %ux%u", i,
                (unsigned long long)sc->images[i]->base.host_id,
                (unsigned long long)sc->image_memories[i]->base.host_id, width,
                height);
    }

    /* Host-visible staging buffer for the present readback. Memory type 0 is
     * redirected by the daemon to a host-visible type when needed. */
    {
        VkBufferCreateInfo buffer_info = {0};
        VkMemoryRequirements requirements;
        VkMemoryAllocateInfo allocate_info = {0};
        VkBuffer buffer = VK_NULL_HANDLE;
        VkDeviceMemory memory = VK_NULL_HANDLE;

        buffer_info.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
        buffer_info.size = (VkDeviceSize)width * height * 4u;
        buffer_info.usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT;
        buffer_info.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        result = vkCreateBuffer(device, &buffer_info, NULL, &buffer);
        if (result != VK_SUCCESS) {
            goto fail;
        }
        vkGetBufferMemoryRequirements(device, buffer, &requirements);
        allocate_info.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        allocate_info.allocationSize = requirements.size;
        allocate_info.memoryTypeIndex = 0;
        result = vkAllocateMemory(device, &allocate_info, NULL, &memory);
        if (result != VK_SUCCESS) {
            vkDestroyBuffer(device, buffer, NULL);
            goto fail;
        }
        result = vkBindBufferMemory(device, buffer, memory, 0);
        if (result != VK_SUCCESS) {
            vkDestroyBuffer(device, buffer, NULL);
            vkFreeMemory(device, memory, NULL);
            goto fail;
        }
        sc->readback = (uml4t_vk_buffer *)buffer;
        sc->readback_memory = (uml4t_vk_memory *)memory;
    }

    if (node_add(dev, &sc->base) != 0) {
        result = VK_ERROR_OUT_OF_HOST_MEMORY;
        goto fail;
    }
    *pSwapchain = (VkSwapchainKHR)sc;
    return VK_SUCCESS;

fail:
    for (uint32_t i = 0; i < UML4T_VK_MAX_SWAPCHAIN_IMAGES; i++) {
        if (sc->images[i]) {
            vkDestroyImage(device, (VkImage)sc->images[i], NULL);
        }
        if (sc->image_memories[i]) {
            vkFreeMemory(device, (VkDeviceMemory)sc->image_memories[i], NULL);
        }
    }
    if (sc->readback) {
        vkDestroyBuffer(device, (VkBuffer)sc->readback, NULL);
    }
    if (sc->readback_memory) {
        vkFreeMemory(device, (VkDeviceMemory)sc->readback_memory, NULL);
    }
    free(sc);
    return result;
}

VKAPI_ATTR void VKAPI_CALL vkDestroySwapchainKHR(VkDevice device,
                                                VkSwapchainKHR swapchainHandle,
                                                const VkAllocationCallbacks *pAllocator) {
    uml4t_vk_swapchain *sc =
        (uml4t_vk_swapchain *)as_object((uintptr_t)swapchainHandle,
                                        UML4T_VK_OBJ_SWAPCHAIN);

    (void)pAllocator;
    if (!sc) {
        return;
    }
    for (uint32_t i = 0; i < sc->count; i++) {
        if (sc->images[i]) {
            vkDestroyImage(device, (VkImage)sc->images[i], NULL);
        }
        if (sc->image_memories[i]) {
            vkFreeMemory(device, (VkDeviceMemory)sc->image_memories[i], NULL);
        }
    }
    if (sc->readback) {
        vkDestroyBuffer(device, (VkBuffer)sc->readback, NULL);
    }
    if (sc->readback_memory) {
        vkFreeMemory(device, (VkDeviceMemory)sc->readback_memory, NULL);
    }
    object_release(sc->device, &sc->base);
}

VKAPI_ATTR VkResult VKAPI_CALL vkGetSwapchainImagesKHR(
    VkDevice device, VkSwapchainKHR swapchainHandle, uint32_t *pSwapchainImageCount,
    VkImage *pSwapchainImages) {
    uml4t_vk_swapchain *sc =
        (uml4t_vk_swapchain *)as_object((uintptr_t)swapchainHandle,
                                        UML4T_VK_OBJ_SWAPCHAIN);
    uint32_t written;

    (void)device;
    if (!sc || !pSwapchainImageCount) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (!pSwapchainImages) {
        *pSwapchainImageCount = sc->count;
        return VK_SUCCESS;
    }
    written = *pSwapchainImageCount < sc->count ? *pSwapchainImageCount : sc->count;
    for (uint32_t i = 0; i < written; i++) {
        pSwapchainImages[i] = (VkImage)sc->images[i];
    }
    *pSwapchainImageCount = written;
    return written < sc->count ? VK_INCOMPLETE : VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkAcquireNextImageKHR(
    VkDevice device, VkSwapchainKHR swapchainHandle, uint64_t timeout,
    VkSemaphore semaphore, VkFence fence, uint32_t *pImageIndex) {
    uml4t_vk_swapchain *sc =
        (uml4t_vk_swapchain *)as_object((uintptr_t)swapchainHandle,
                                        UML4T_VK_OBJ_SWAPCHAIN);

    (void)timeout;
    if (!sc || !pImageIndex || sc->count == 0 || !sc->surface) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *pImageIndex = sc->next_image;
    sc->next_image = (sc->next_image + 1) % sc->count;
    /* Everything is synchronous, so the acquire has already completed:
     * signal the semaphore (and fence) the application asked for. */
    if (semaphore != VK_NULL_HANDLE) {
        uml4t_vk_semaphore *sem = (uml4t_vk_semaphore *)as_object(
            (uintptr_t)semaphore, UML4T_VK_OBJ_SEMAPHORE);

        if (sem) {
            pthread_mutex_lock(&g_lock);
            if (sem->timeline) {
                sem->value++;
            } else {
                sem->value = 1;
            }
            pthread_mutex_unlock(&g_lock);
        }
    }
    if (fence != VK_NULL_HANDLE) {
        uml4t_vk_fence *fence_obj =
            (uml4t_vk_fence *)as_object((uintptr_t)fence, UML4T_VK_OBJ_FENCE);
        uml4t_vk_device *dev =
            (uml4t_vk_device *)as_object((uintptr_t)device, UML4T_VK_OBJ_DEVICE);

        if (!fence_obj || !dev) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        {
            uml4t_buf b = {0};
            uint8_t *reply = NULL;
            uint32_t reply_len = 0;

            buf_u64(&b, dev->base.host_id); /* queue host id is the device id */
            buf_u64(&b, fence_obj->base.host_id);
            buf_u32(&b, 0);
            if (!b.oom) {
                (void)rpc_call(UML4T_VK_OP_CMD_EXECUTE, b.data, (uint32_t)b.len,
                               &reply, &reply_len);
            }
            buf_free(&b);
            free(reply);
        }
    }
    return VK_SUCCESS;
}

/* Copy a presented image back through the RPC and blit it into the window. */
static VkResult swapchain_present(uml4t_vk_swapchain *sc, uint32_t index) {
    uint32_t len = sc->width * sc->height * 4u;
    uint8_t payload[24];
    uint8_t read_payload[20];
    uint8_t *reply = NULL;
    uint32_t reply_len = 0;
    uint8_t *pixels;
    VkResult result;

    log_msg("present image[%u] = %llu", index,
            (unsigned long long)sc->images[index]->base.host_id);
    uml4t_vk_put_u64(payload, sc->images[index]->base.host_id);
    uml4t_vk_put_u64(payload + 8, sc->readback->base.host_id);
    uml4t_vk_put_u32(payload + 16, sc->width);
    uml4t_vk_put_u32(payload + 20, sc->height);
    result = rpc_call(UML4T_VK_OP_IMAGE_READ, payload, sizeof payload, &reply,
                      &reply_len);
    free(reply);
    if (result != VK_SUCCESS) {
        return result;
    }
    uml4t_vk_put_u64(read_payload, sc->readback->base.host_id);
    uml4t_vk_put_u64(read_payload + 8, 0);
    uml4t_vk_put_u32(read_payload + 16, len);
    reply = NULL;
    reply_len = 0;
    result = rpc_call(UML4T_VK_OP_BUFFER_READ, read_payload, sizeof read_payload,
                      &reply, &reply_len);
    if (result != VK_SUCCESS || reply_len < 4 + len) {
        free(reply);
        return result != VK_SUCCESS ? result : VK_ERROR_INITIALIZATION_FAILED;
    }
    pixels = malloc(len);
    if (!pixels) {
        free(reply);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    memcpy(pixels, reply + 4, len);
    free(reply);

    if (sc->surface->xcb_connection) {
        const uml4t_xcb *xcb;
        uml4t_xcb_geometry_reply *geometry;
        uint32_t gc;

        pthread_mutex_lock(&g_lock);
        xcb = xcb_locked();
        pthread_mutex_unlock(&g_lock);
        if (!xcb) {
            free(pixels);
            return VK_ERROR_EXTENSION_NOT_PRESENT;
        }
        geometry = xcb->get_geometry_reply(
            sc->surface->xcb_connection,
            xcb->get_geometry(sc->surface->xcb_connection,
                              (uint32_t)sc->surface->window),
            NULL);
        if (!geometry) {
            free(pixels);
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        gc = xcb->generate_id(sc->surface->xcb_connection);
        xcb->create_gc(sc->surface->xcb_connection, gc, (uint32_t)sc->surface->window,
                       0, NULL);
        /* XCB_IMAGE_FORMAT_Z_PIXMAP = 2; data_len is the byte count. */
        xcb->put_image(sc->surface->xcb_connection, 2, (uint32_t)sc->surface->window,
                       gc, (uint16_t)sc->width, (uint16_t)sc->height, 0, 0, 0,
                       geometry->depth, len, pixels);
        xcb->free_gc(sc->surface->xcb_connection, gc);
        xcb->flush(sc->surface->xcb_connection);
        free(geometry);
        free(pixels);
        return VK_SUCCESS;
    }

    {
        const uml4t_x11 *x11;
        int screen = DefaultScreen(sc->surface->display);
        XImage *image;
        GC gc;

        pthread_mutex_lock(&g_lock);
        x11 = x11_locked();
        pthread_mutex_unlock(&g_lock);
        if (!x11) {
            free(pixels);
            return VK_ERROR_EXTENSION_NOT_PRESENT;
        }
        /* Xlib takes ownership of the pixel data (freed by XDestroyImage). */
        image = x11->CreateImage(sc->surface->display,
                                DefaultVisual(sc->surface->display, screen),
                                (unsigned int)DefaultDepth(sc->surface->display, screen),
                                ZPixmap, 0, (char *)pixels, sc->width, sc->height, 32, 0);
        if (!image) {
            free(pixels);
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }
        gc = x11->CreateGC(sc->surface->display, sc->surface->window, 0, NULL);
        if (!gc) {
            x11->DestroyImage(image);
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        (void)x11->PutImage(sc->surface->display, sc->surface->window, gc, image, 0,
                            0, 0, 0, image->width, image->height);
        x11->FreeGC(sc->surface->display, gc);
        x11->DestroyImage(image);
        x11->Flush(sc->surface->display);
    }
    return VK_SUCCESS;
}

VKAPI_ATTR VkResult VKAPI_CALL vkQueuePresentKHR(VkQueue queue,
                                                const VkPresentInfoKHR *pPresentInfo) {
    uml4t_vk_queue *q = (uml4t_vk_queue *)as_object((uintptr_t)queue, UML4T_VK_OBJ_QUEUE);

    if (!q || !pPresentInfo) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (pPresentInfo->swapchainCount &&
        (!pPresentInfo->pSwapchains || !pPresentInfo->pImageIndices)) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    for (uint32_t i = 0; i < pPresentInfo->swapchainCount; i++) {
        uml4t_vk_swapchain *sc =
            (uml4t_vk_swapchain *)as_object((uintptr_t)pPresentInfo->pSwapchains[i],
                                            UML4T_VK_OBJ_SWAPCHAIN);
        VkResult result;

        if (!sc || pPresentInfo->pImageIndices[i] >= sc->count) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        result = swapchain_present(sc, pPresentInfo->pImageIndices[i]);
        if (pPresentInfo->pResults) {
            pPresentInfo->pResults[i] = result;
        }
        if (result != VK_SUCCESS) {
            return result;
        }
    }
    return VK_SUCCESS;
}

/* ------------------------------------------------------------------------- */
/* ICD interface                                                             */
/* ------------------------------------------------------------------------- */

static PFN_vkVoidFunction lookup_proc(const char *name) {
    if (!name) {
        return NULL;
    }
#define UML4T_VK_PROC(fn)      \
    if (strcmp(name, #fn) == 0) \
    return (PFN_vkVoidFunction)fn
    UML4T_VK_PROC(vkCreateInstance);
    UML4T_VK_PROC(vkDestroyInstance);
    UML4T_VK_PROC(vkEnumerateInstanceExtensionProperties);
    UML4T_VK_PROC(vkEnumerateInstanceVersion);
    UML4T_VK_PROC(vkEnumeratePhysicalDevices);
    UML4T_VK_PROC(vkGetPhysicalDeviceProperties);
    UML4T_VK_PROC(vkGetPhysicalDeviceProperties2);
    UML4T_VK_PROC(vkGetPhysicalDeviceFeatures);
    UML4T_VK_PROC(vkGetPhysicalDeviceFeatures2);
    UML4T_VK_PROC(vkGetPhysicalDeviceQueueFamilyProperties);
    UML4T_VK_PROC(vkGetPhysicalDeviceQueueFamilyProperties2);
    UML4T_VK_PROC(vkGetPhysicalDeviceMemoryProperties);
    UML4T_VK_PROC(vkGetPhysicalDeviceMemoryProperties2);
    UML4T_VK_PROC(vkEnumerateDeviceExtensionProperties);
    UML4T_VK_PROC(vkGetPhysicalDeviceFormatProperties);
    UML4T_VK_PROC(vkGetPhysicalDeviceFormatProperties2);
    UML4T_VK_PROC(vkGetPhysicalDeviceImageFormatProperties);
    UML4T_VK_PROC(vkGetPhysicalDeviceImageFormatProperties2);
    UML4T_VK_PROC(vkGetPhysicalDeviceSparseImageFormatProperties);
    UML4T_VK_PROC(vkCreateDevice);
    UML4T_VK_PROC(vkGetDeviceProcAddr);
    UML4T_VK_PROC(vkGetPhysicalDeviceSurfaceSupportKHR);
    UML4T_VK_PROC(vkGetPhysicalDeviceSurfaceCapabilitiesKHR);
    UML4T_VK_PROC(vkGetPhysicalDeviceSurfaceFormatsKHR);
    UML4T_VK_PROC(vkGetPhysicalDeviceSurfacePresentModesKHR);
    UML4T_VK_PROC(vkGetPhysicalDeviceXlibPresentationSupportKHR);
    UML4T_VK_PROC(vkGetPhysicalDeviceXcbPresentationSupportKHR);
    UML4T_VK_PROC(vkCreateXlibSurfaceKHR);
    UML4T_VK_PROC(vkCreateXcbSurfaceKHR);
    UML4T_VK_PROC(vkDestroySurfaceKHR);
    UML4T_VK_PROC(vkCreateSwapchainKHR);
    UML4T_VK_PROC(vkDestroySwapchainKHR);
    UML4T_VK_PROC(vkGetSwapchainImagesKHR);
    UML4T_VK_PROC(vkAcquireNextImageKHR);
    UML4T_VK_PROC(vkQueuePresentKHR);
#undef UML4T_VK_PROC
    log_msg("instance proc missing: %s", name);
    if (getenv("UML4T_VK_TRAP")) {
        return trap_proc(name);
    }
    return NULL;
}

VKAPI_ATTR VkResult VKAPI_CALL
vk_icdNegotiateLoaderICDInterfaceVersion(uint32_t *pSupportedVersion) {
    if (!pSupportedVersion) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    /* We implement loader interface 5 (the max this ICD knows about). */
    if (*pSupportedVersion > 5) {
        *pSupportedVersion = 5;
    }
    return VK_SUCCESS;
}

VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL
vk_icdGetInstanceProcAddr(VkInstance instance, const char *pName) {
    (void)instance;
    return lookup_proc(pName);
}

VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL
vk_icdGetPhysicalDeviceProcAddr(VkInstance instance, const char *pName) {
    (void)instance;
    if (!pName || strncmp(pName, "vkGetPhysicalDevice", 19) != 0) {
        return NULL;
    }
    return lookup_proc(pName);
}
