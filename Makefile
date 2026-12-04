CARGO  ?= $(HOME)/.cargo/bin/cargo
PREFIX ?= /usr/local

.PHONY: build test lint install itest clean

build:
	$(CARGO) build --release

test:
	$(CARGO) test --release

lint:
	$(CARGO) clippy --release -- -D warnings

install: build
	install -m 0755 target/release/cell $(PREFIX)/bin/cell
	install -m 0755 builder/cell-build.sh $(PREFIX)/bin/cell-build.sh

# Root-only end-to-end checks on the host.
itest: install
	tests/integration.sh

clean:
	$(CARGO) clean
