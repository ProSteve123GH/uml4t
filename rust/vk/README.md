# Vulkan-RPC shim (`vk/`)

Guest Vulkan ICD + host daemon that forwards Vulkan calls from a UML guest to
the Android Vulkan loader. Guest and host are both aarch64 LP64, so Vulkan
structs travel over the wire as opaque bytes and clients only see `u64`
handles.

## Layout

- `icd/uml4t_icd.c` - guest ICD (`libvulkan_uml4t.so`): implements the
  instance/physical-device queries and device/queue creation, speaks the RPC
  protocol over TCP.
- `icd/vk_rpc.h` - shared wire protocol (16-byte LE header, opcodes, object
  tags, encode helpers).
- `icd/uml4t_icd.aarch64.json` - ICD manifest installed in the guest.
- `icd/Makefile` - builds the ICD in the guest.
- `test/vk_enum_test.c` - guest smoke test (create instance, list devices).
- `test/vk_buffer_test.c` - guest buffer test (allocate, bind, fill, map and
  verify 4096 bytes).
- `test/vk_triangle_test.c` - guest offscreen triangle test (image, render
  pass, graphics pipeline, draw, image-to-buffer copy). Embedded SPIR-V, no
  shader compiler needed.
- `test/vk_wsi_test.c` - guest WSI test (M3a): X11 window, xlib surface,
  swapchain, 10 presented triangle frames, verified with XGetImage.
- `test/run_triangle.sh` - host-side end-to-end runner for the triangle test:
  builds the ICD, starts `__vk-daemon` against the Termux loader (lavapipe)
  and runs the test through a temporary ICD manifest.
- `test/run_wsi.sh` - host-side end-to-end runner for the WSI test: same
  setup, plus `DISPLAY=:0` against the running X server.
- `test/run_zink.sh` - host-side end-to-end runner for Mesa zink: runs
  `glmark2-es2` with `MESA_LOADER_DRIVER_OVERRIDE=zink` and the ICD manifest,
  so zink's Vulkan calls go through the ICD to the daemon (M3b, see below).
- `test/run_vkmark.sh` - host-side end-to-end runner for `vkmark`, a native
  Vulkan benchmark: builds the ICD, starts the daemon (lavapipe by default;
  `UML4T_VK_TEST_LOADER=android` uses the platform loader / Mali) and runs
  `vkmark --winsys xcb` against the ICD manifest (M4g, see below).
- Host side: `rust/src/vk.rs` (`uml4t __vk-daemon`).

## Build the ICD (inside the guest)

Needs `gcc`, `libvulkan-dev` (headers) and, for the X11 WSI, `libx11-dev`:

```sh
cd rust/vk/icd
make
install -Dm755 libvulkan_uml4t.so /usr/lib/aarch64-linux-gnu/
install -Dm644 uml4t_icd.aarch64.json /usr/share/vulkan/icd.d/
```

The manifest (`uml4t_icd.aarch64.json`) must point `library_path` at the
installed `.so`; the loader reads every JSON in `/usr/share/vulkan/icd.d/`.

## Run the daemon (Android host)

```sh
uml4t __vk-daemon --port 9500 --token dev
# optional: --bind 127.0.0.1, --log FILE, --once, --loader PATH
uml4t __vk-daemon --selftest          # loader + device sanity check
```

The daemon binds TCP (RPC) and UDP (health ping) on the same port.

## Environment (guest)

| Variable | Default | Meaning |
|----------|---------|---------|
| `UML4T_VK_HOST` | `192.168.127.254` | Host address reachable from the guest |
| `UML4T_VK_PORT` | `9500` | Daemon TCP/UDP port |
| `UML4T_VK_TOKEN` | empty | Shared token, must match `--token` |
| `UML4T_VK_LOG` | `0` | `1` logs each RPC request/response to stderr |

Then run a Vulkan app or `vk_enum_test` with `UML4T_VK_TOKEN=dev`.

## `-Wl,-Bsymbolic` is required

The ICD exports the same entry-point names as the loader that loads it.
Without `-Bsymbolic`, ELF symbol interposition can bind the ICD's internal
references to the loader's copies; the call re-enters the loader while it is
waiting for the ICD and deadlocks. The Makefile always passes it - do not
remove it when building by hand.

## Milestones

- **M1 (done)** - instance creation, physical-device enumeration and
  properties/features/queue-family/memory/extension queries.
- **M1b (done)** - device and queue creation
  (`vkCreateDevice`/`vkGetDeviceQueue`/`vkDestroyDevice`).
- **M2a (done)** - device memory, buffers, host mapping
  (`vkAllocateMemory`/`vkMapMemory`/...), command pools/buffers and
  `vkCmdFillBuffer` executed at submit time. The daemon selftest fills a
  4096-byte buffer and verifies the readback (`buffer: ok`).
- **M2b (done)** - images (`vkCreateImage`/`vkGetImageMemoryRequirements`/
  `vkBindImageMemory`), image views, single-attachment render passes,
  framebuffers, shader modules, one empty pipeline layout and one graphics
  pipeline, fences, and a recorded command stream (begin/end render pass,
  bind pipeline, dynamic viewport/scissor, draw, image-to-buffer copy)
  replayed by the daemon at submit time. `test/run_triangle.sh` renders a
  64x64 offscreen triangle and checks the center and corner pixels.
- **M3a (done)** - guest-local X11 WSI: `vkCreateXlibSurfaceKHR`/
  `vkDestroySurfaceKHR` (the ICD keeps the `Display*`/window; they never reach
  the daemon), surface capabilities/formats/present modes, swapchain creation
  (2-4 images) on the existing image path, `vkAcquireNextImageKHR` and
  `vkQueuePresentKHR` (image readback through the RPC, then `XPutImage` into
  the window via a runtime `dlopen` of libX11). `test/run_wsi.sh` presents a
  triangle into a real window and verifies it with `XGetImage`.
- **M4 (partial, done)** - semaphores and events, guest-local: every
  submission completes before `vkQueueSubmit` returns (the daemon waits for
  the fence or the queue), so semaphores only order the guest's own calls.
  `vkCreateSemaphore`/`vkDestroySemaphore`/`vkGetSemaphoreCounterValue`/
  `vkWaitSemaphores`/`vkSignalSemaphore` (binary and timeline) and
  `vkCreateEvent`/`vkDestroyEvent`/`vkGetEventStatus`/`vkSetEvent`/
  `vkResetEvent`. No RPC and no host object.
- **M3b (done)** - zink. `test/run_zink.sh` runs stock `glmark2-es2`
  through Mesa's zink GL driver against the ICD (zink -> ICD -> TCP ->
  `__vk-daemon` -> loader/lavapipe), with the X11 window provided by the
  M3a WSI path. glmark2 runs and scores:
  `GL_RENDERER: zink Vulkan 1.4(llvmpipe (LLVM 21.1.8, 128 bits)
  (MESA_LLVMPIPE))`. The score is FPS-based only: `glmark2-es2 --validate`
  still reports pixel mismatches (see the M4d note), so do not read the
  score as a rendering-correctness result. Getting this far took:
  - `VkFormatProperties3` support: the daemon only forwards the 32-bit
    `VkFormatProperties`, so `vkGetPhysicalDeviceFormatProperties2` mirrors
    those flags into the `VkFormatProperties3` pNext struct. Without it
    every format looks unsupported and EGL cannot build a single config.
  - swapchain images supporting `COLOR_ATTACHMENT | SAMPLED |
    TRANSFER_SRC | TRANSFER_DST` (kopper asks for all four).
  - dynamic rendering (`vkCmdBeginRendering`/`vkCmdEndRendering` recorded
    and replayed on the host), `vkCmdPipelineBarrier2`,
    `vkGetDescriptorSetLayoutSupport`, `vkResetCommandPool`,
    `vkMapMemory2`/`vkUnmapMemory2`, `vkFlushMappedMemoryRanges`/
    `vkInvalidateMappedMemoryRanges`, descriptor update templates
    (`vkCreateDescriptorUpdateTemplate`/.../`vkUpdateDescriptorSetWithTemplate`)
    and chunked mapping RPCs (a 2 MiB mapping used to exceed the 1 MiB frame
    cap and dropped the connection).
- **M4b/M4c (partial, done)** - the zink batch: descriptor set
  layouts/pools/sets (allocate/free/reset/update), `vkCmdBindDescriptorSets`,
  samplers, vertex/index buffer binds, indexed draws, `vkCmdPushConstants`,
  pipeline cache create/destroy/get-data/merge (guest-local, always empty),
  `vkGetDeviceQueue2`, `vkResetCommandBuffer`, indirect draw records,
  dynamic rendering and query pools. Query pools are guest-local
  approximations: commands are evaluated when recorded (occlusion reports one
  sample, timestamps use the guest monotonic clock), so availability is real
  but the values are coarse. Pipeline caches and query pools never cross the
  wire.
- **M4d (partial, done)** - zink pipeline/state forwarding:
  - `vkCreateGraphicsPipelines` with `renderPass = NULL`: the
    `VkPipelineRenderingCreateInfo` pNext struct (`viewMask`, color
    attachment formats, depth/stencil formats) is parsed and the host
    pipeline is built with a real `VkPipelineRenderingCreateInfo`
    (structure type 1000044002) attached to
    `VkGraphicsPipelineCreateInfo::pNext`.
  - vertex input bindings/attributes, blend state per attachment, static
    depth/stencil state, depth bias and the geometry-shader stage are
    forwarded to the host pipeline.
  - every `vkCmdSet*` state the host can replay is recorded and applied in
    stream order: depth test/write, depth compare op, depth bounds(+test),
    depth bias(+enable), cull mode, front face, primitive topology, stencil
    test/op/masks/reference, blend constants, line width. The pipeline's
    dynamic-state list is forwarded so the host pipeline enables exactly
    those states.
  - `vkCmdBindVertexBuffers2` records sizes/strides when given.
  - `vkCmdClearAttachments`, `vkCmdClearColorImage` and
    `vkCmdClearDepthStencilImage` are recorded and replayed.
  - `vkCreateRenderPass`/`vkCreateFramebuffer` accept 1..4 color
    attachments (more than 4 is rejected with
    `VK_ERROR_INITIALIZATION_FAILED`), and `vkCmdBeginRenderPass` carries
    one raw `VkClearValue` per attachment.
- **M4e (partial, done)** - dynamic rendering correctness and the transfer
  batch:
  - `VkRenderingInfo` was missing the `flags` member, shifting every later
    field: the host read `colorAttachmentCount` from the depth-attachment
    slot, so dynamic rendering silently drew nothing (the black-zink root
    cause). The struct now matches the Khronos layout, checked by offset
    assertions in the Rust unit tests.
  - `vkGetPhysicalDeviceImageFormatProperties2` used to return
    `VK_ERROR_FORMAT_NOT_SUPPORTED` unconditionally, which made zink report
    every framebuffer texture as unsupported (`GL_FRAMEBUFFER_UNSUPPORTED`,
    `glCheckFramebufferStatus` 0x8cdd). It now forwards to the daemon's
    image-format query.
  - `vkCmdUpdateBuffer`, `vkCmdCopyBuffer`, `vkCmdCopyBufferToImage`,
    `vkCmdCopyImage` and `vkCmdBlitImage` are recorded and replayed
    (`UML4T_VK_REC_UPDATE_BUFFER` .. `UML4T_VK_REC_BLIT_IMAGE`); the daemon
    bounds-checks every region against the stored buffer sizes and image
    extents.
  - `vkCmdPipelineBarrier`/`vkCmdPipelineBarrier2` are recorded
    (`UML4T_VK_REC_PIPELINE_BARRIER`): image layout transitions and memory
    barriers are replayed on the host with `vkCmdPipelineBarrier` (buffer
    barriers are dropped; the stage/access masks are 64-bit on the wire and
    replayed as their 32-bit low halves). Layout transitions of active
    attachments inside a render pass are suppressed (illegal and able to
    stall the host driver); queue-family ownership transfers are replayed as
    `VK_QUEUE_FAMILY_IGNORED` since there is one queue family end to end.
  - `vkCmdExecuteCommands` flattens the secondary command buffers' records
    into the primary in order (it used to be a no-op), so inherited draws
    execute.
  - `vkQueueSubmit2`/`vkQueueSubmit2KHR` flatten their command buffer
    lists into the synchronous `vkQueueSubmit` path.
  - specialization constants (`VkSpecializationInfo`) are forwarded per
    shader stage in the pipeline-create payload.
  - mappings are a guest-side copy, so host-visible memory is reported as
    non-coherent and changed mapped pages are written back before each
    submission (page-diffed against a shadow copy; zink keeps mappings and
    never flushes).
  - a descriptor write or copy that cannot be encoded no longer discards
    the whole `vkUpdateDescriptorSets` batch, and null buffer descriptors
    (zink's unused bindings) are forwarded as null handles.
- **M4f (partial, done)** - Mali bring-up (Android `libGLES_mali.so` via the
  Android loader, no `--loader`):
  - instance extensions the host driver lacks are dropped before
    `vkCreateInstance` (surface extensions stay guest-local);
  - device extensions requested by the guest are intersected with the host's
    list in the daemon, and feature structs for extensions the host does not
    have are dropped from `vkCreateDevice` (the guest still advertises and
    enables them);
  - `VK_KHR_maintenance5` is emulated in the ICD: `vkCmdBindIndexBuffer2KHR`
    forwards the index bind (the size is only validated), the `*2` copy
    commands translate to the existing copy records,
    `vkGetRenderingAreaGranularityKHR` reports 1x1 and
    `vkGetImageSubresourceLayout2KHR`/`vkGetDeviceImageSubresourceLayoutKHR`
    return a plausible packed layout (4-byte texels by default);
  - `VK_EXT_robustness2` reports `nullDescriptor = VK_TRUE`; the daemon
    replaces null descriptor handles with a lazily created 4096-byte buffer,
    1x1 image/view and a nearest sampler so the Mali driver never sees
    `VK_NULL_HANDLE` (it crashes on null descriptors). This only happens when
    the host lacks robustness2; lavapipe keeps native null descriptors;
  - geometry shaders are reported unsupported: the Mali compiler segfaults on
    zink's generated GS SPIR-V (`cmpbe_v2_compile_multiple_shaders`), so zink
    uses its no-GS path (point sizes degrade to 1px).
  Result: `GL_RENDERER: zink Vulkan 1.3(Mali-G615 MC2 (ARM_PROPRIETARY))`,
  glmark2 `build` score ~55 at 320x240 (FPS only, like the lavapipe run).
  Gaps on this path: `vkGetImageSubresourceLayout*` is an approximation, the
  maintenance5/robustness2 properties are forwarded as zeros, the dummy
  image is not cleared (null samples read uninitialized texels), geometry
  shaders are unavailable, and `VK_EXT_depth_clip_enable`/`logicOp` are still
  unsupported.
- **M4g (done)** - `vkmark`, a native Vulkan benchmark, through the ICD. What
  it needed beyond the zink paths:
  - `vkGetPhysicalDeviceSurfacePresentModesKHR` advertises FIFO,
    FIFO_RELAXED, IMMEDIATE and MAILBOX. Presentation is a synchronous
    `XPutImage` inside `vkQueuePresentKHR`, so every mode behaves like FIFO;
    vkmark picks mailbox by default and refuses to start without it.
  - classic render passes accept explicit subpass dependencies (accepted,
    not forwarded - the host pass keeps Vulkan's implicit external
    dependencies) and one depth/stencil attachment. The protocol carries
    stencil load/store ops per attachment and the depth attachment index and
    layout, so the daemon builds a real depth reference.
  - graphics pipelines may use static viewport/scissor rectangles
    (`VkPipelineViewportStateCreateInfo`); they are forwarded with the
    pipeline. `pDynamicState` is now optional, and dynamic viewport/scissor
    is only required when no static rectangles are given.
  - `vkGetPhysicalDeviceMemoryProperties` keeps the host's
    `HOST_COHERENT` flag: mappings are a guest-side copy written back before
    each submission, so host-visible memory behaves coherently at submission
    boundaries, and vkmark aborts when no coherent type exists.
  Result: all seven scenes (cube, shading, vertex, texture, effect2d,
  desktop, clear) run on lavapipe and on Mali:
  lavapipe `vkmark Score: 92` (320x240, 2 s per scene),
  Mali `vkmark Score: 125`. Scores are FPS-based; pixels are not validated.
  Remaining gaps on this path: a swapchain format list with one format only
  (`B8G8R8A8_UNORM`), no swapchain recreation (`oldSwapchain` is ignored) and
  one present format/present-mode queue.
- **Not yet** - `glmark2-es2 --validate` still reports 0 Success. The build
  scene now draws the model into the swapchain image (the window shows the
  shaded object instead of black), but glmark2's validation pixel is read
  through a 1x1 sampling pass whose result is still 0x0. A multi-scene
  validation run can also stall inside glmark2 (spinning in userspace after
  a few scenes; each scene alone completes). Remaining gaps:
  descriptor binding flags (`VkDescriptorSetLayoutBindingFlagsCreateInfo` is
  not forwarded), push descriptors (`vkCmdPushDescriptorSet*`), tessellation
  stages, depth attachments in classic render passes, multiple subpasses,
  swapchain recreation (`oldSwapchain` is ignored), semaphores/fences for
  present, and host-side layout tracking (barriers are forwarded but the
  daemon does not remember per-image layouts).
  `UML4T_VK_TRAP=1 UML4T_VK_LOG=1` reports the first missing entry point
  zink calls; `UML4T_VK_LOG=1` alone lists every requested proc, every RPC
  and every recorded command type; `UML4T_VK_DEBUG=1` traces the daemon's
  host-side record replay.
