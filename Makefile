.DEFAULT_GOAL := all

CARGO ?= cargo

.PHONY: all build cli gui run check test clean help

all: build

build: cli gui

cli:
	$(CARGO) build --release --locked

gui:
	$(CARGO) build --release --locked --manifest-path gui/Cargo.toml

run: gui
	./gui/target/release/fsconverter-gui

check:
	$(CARGO) check --locked --all-targets
	$(CARGO) check --locked --all-targets --manifest-path gui/Cargo.toml

test:
	$(CARGO) test --locked
	$(CARGO) test --locked --manifest-path gui/Cargo.toml

clean:
	$(CARGO) clean
	$(CARGO) clean --manifest-path gui/Cargo.toml

help:
	@printf '%s\n' \
	  'make          Build the release CLI and GUI' \
	  'make run      Build and open the desktop app' \
	  'make cli      Build only the CLI' \
	  'make gui      Build only the GUI' \
	  'make check    Check code and test targets' \
	  'make test     Run Rust tests for both projects' \
	  'make clean    Remove build artifacts' \
	  'make help     Show these commands'
