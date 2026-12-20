# UML4T Vulkan ICD (guest side). Run inside the guest:
#
#   make            # libvulkan_uml4t.so
#   make test       # vk_enum_test (needs libvulkan-dev)
#
# -Wl,-Bsymbolic is REQUIRED, not an optimization. The ICD defines the same
# entry-point names as the Vulkan loader (libvulkan.so) that dlopens it. With
# the default ELF interposition rules, the ICD's internal references to its own
# functions (e.g. vkGetPhysicalDeviceProperties2 calling
# vkGetPhysicalDeviceProperties, or the loader resolving vkCreateDevice) can
# bind to the loader's exported symbols instead. The call then re-enters the
# loader, which is waiting for the ICD while holding its locks, and the process
# deadlocks. -Bsymbolic binds references to symbols defined in this shared
# object at link time, keeping the calls inside the ICD.

CC      ?= gcc
CFLAGS  ?= -O2 -Wall -Wextra
LDFLAGS ?= -Wl,-Bsymbolic -pthread

ICD     := libvulkan_uml4t.so
SRC     := uml4t_icd.c
HDR     := vk_rpc.h
TEST    := vk_enum_test

all: $(ICD)

$(ICD): $(SRC) $(HDR)
	$(CC) -shared -fPIC $(CFLAGS) $(LDFLAGS) -o $@ $(SRC)

test: $(TEST)

$(TEST): ../test/vk_enum_test.c
	$(CC) $(CFLAGS) -o $@ $< -lvulkan

clean:
	rm -f $(ICD) $(TEST)

.PHONY: all test clean
