# SPDX-License-Identifier: BSD-3-Clause
# Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

CARGO ?= cargo
PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin
DESTDIR ?=
REAL_IMAGE ?=

.PHONY: all build release test nextest clippy fmt fmt-check check install uninstall verify-real-image

all: build

build:
	$(CARGO) build --locked --workspace

release:
	$(CARGO) build --locked --release -p raven-flash

test:
	$(CARGO) nextest run --locked --workspace

nextest: test

clippy:
	$(CARGO) clippy --locked --workspace --all-targets -- -D warnings

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

check: clippy test

install: release
	install -d "$(DESTDIR)$(BINDIR)"
	install -m 0755 target/release/raven-flash "$(DESTDIR)$(BINDIR)/raven-flash"

uninstall:
	rm -f "$(DESTDIR)$(BINDIR)/raven-flash"

# Focused end-to-end composition check against a copy of a real release image.
# Usage: make verify-real-image REAL_IMAGE=/path/to/ravenbsd.img
verify-real-image:
	@test -n "$(REAL_IMAGE)" || { echo 'Usage: make verify-real-image REAL_IMAGE=/path/to/image.img' >&2; exit 2; }
	RAVENBSD_IMAGE="$(abspath $(REAL_IMAGE))" $(CARGO) test --locked -p raven-sdk-e2e --test real_image -- --ignored --nocapture
