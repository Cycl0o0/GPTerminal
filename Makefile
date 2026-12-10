BINARY := gpterminal
PREFIX ?= /usr/local

.PHONY: build install test lint clean

build:
	cargo build --release --locked -p $(BINARY)

# Run `make build` first, then `sudo make install`: cargo should not run as root.
install:
	@test -x target/release/$(BINARY) || { echo "target/release/$(BINARY) not found: run 'make build' first"; exit 1; }
	install -d $(DESTDIR)$(PREFIX)/bin
	install -m 755 target/release/$(BINARY) $(DESTDIR)$(PREFIX)/bin/$(BINARY)

test:
	cargo test --workspace --locked

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets --locked -- -D warnings

clean:
	cargo clean
