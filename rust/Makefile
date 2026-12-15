# UML4T Rust crate.
# Requires Rust (Termux: pkg install rust).
PREFIX ?= $(HOME)/.local
CARGO  ?= cargo
BIN    := target/release/uml4t

all:
	$(CARGO) build --release

install: all
	install -Dm755 $(BIN) $(PREFIX)/bin/uml4t

test:
	$(CARGO) test

clean:
	$(CARGO) clean

.PHONY: all install test clean
