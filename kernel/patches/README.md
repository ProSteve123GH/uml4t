# UML4T kernel patches

These patches are applied after checkout and before `olddefconfig`/build by both
payload pipelines:

- `.github/workflows/runtime-assets.yml` → pinned `Raymer8639/linux-um-arm64`
  commit `169b17ff3f66d507cb137b770ceb1fd9f4547a32`, built with
  `ARCH=um SUBARCH=arm64` (arm64, Android).
- `.github/workflows/runtime-assets-x86_64.yml` → upstream `torvalds/linux`
  commit `1590cf0329716306e948a8fc29f1d3ee87d3989f` (v7.2-rc4), built with
  `ARCH=um SUBARCH=x86_64` (x86_64 Linux). The earlier mainline-built x86_64
  UML kernel was reported to show guest memory growth during
  installs/unpacking/downloads (user observation; unproven hypothesis, to be
  validated).

| Patch | Purpose |
|---|---|
| `0001-ubd-flush-fix.patch` | Dispatch `REQ_OP_FLUSH` from `io_thread()` (it has `desc_cnt == 0`, so the descriptor loop skipped it) and `fdatasync()` the writable fd (`fds[1]`, correct for COW too) instead of the read-only backing fd. |
| `0002-ubd-vectored-io.patch` | For non-COW READ/WRITE requests with more than one segment, issue one `preadv()`/`pwritev()` over the adjacent segments instead of one syscall per segment. COW, FLUSH, DISCARD and single-segment requests keep the original per-segment path. |
| `0003-um-host-headers-guard-alloc-size.patch` | In `include/linux/compiler_attributes.h`, wrap the `__alloc_size__` definition in `#ifndef __UM_HOST__`: UML host-side files include the host glibc headers, whose `__attribute_alloc_size__` expands `__alloc_size__` inside `__attribute__`, so the kernel definition would nest a second `__attribute__` and fail to parse. `__UM_HOST__` is a compile-time `-D` for every `USER_OBJ` (`arch/um/Makefile` `USER_CFLAGS`). Applies to both pipelines. |

Order matters: apply `0001` before `0002`, then `0003`. All three apply cleanly
in sequence to both pinned commits above (verified with `git apply --check` on
the fork tree and `patch --dry-run -p1` on upstream v7.2-rc4).

Regenerate from a patched kernel tree (kept locally at `~/linux-um-arm64`):

```sh
diff -u --label a/arch/um/drivers/ubd_kern.c --label b/arch/um/drivers/ubd_kern.c \
  pristine/ubd_kern.c patched/ubd_kern.c > 0001-ubd-flush-fix.patch
# 0002 is the delta from the 0001 state to the final state for ubd_kern.c,
# os-Linux/file.c and include/shared/os.h.
```

The vectored fast path uses `struct iovec` wrappers in `arch/um/os-Linux/file.c`;
`preadv`/`pwritev` are available on Android/Bionic and do not need `io_uring`
(which Android's app seccomp blocks).

Test coverage: full ARM64 kernel build; guest boot with a disposable ext4 rootfs;
guest `fsync()` + readback. Host-level `fdatasync` tracing and COW runtime tests
remain outstanding.
