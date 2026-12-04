# UML4T — static User-Mode Linux container manager
# Requires Zig (provides a static musl C++ toolchain) and e2fsprogs on Termux.
PREFIX ?= $(HOME)/.local
BIN    := build/uml4t
SRC    := src/util.cpp src/store.cpp src/runtime.cpp src/main.cpp \
          src/arch.hpp src/util.hpp src/store.hpp src/runtime.hpp
PATCHES := $(wildcard patches/guest/*)

all: $(BIN)

$(BIN): $(SRC) $(PATCHES) tools/embed-patches.sh build.sh
	./build.sh

install: $(BIN)
	install -Dm755 $(BIN) $(PREFIX)/bin/uml4t

clean:
	rm -rf build src/guest_files.inc

.PHONY: all install clean
