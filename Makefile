# SPDX-License-Identifier: BSD-3-Clause
# Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

.DEFAULT_GOAL := help
HELP_SCRIPT ?= scripts/make-help.sh
HELP_MANIFEST ?= scripts/help.txt
SDK_HOME ?= $(if $(XDG_DATA_HOME),$(XDG_DATA_HOME),$(HOME)/.local/share)/raven-sdk
export SDK_HOME TOOLCHAIN
CARGO ?= cargo
SDK_CARGO = $(if $(shell test -x "$(SDK_HOME)/current/bin/cargo" && echo yes),$(SDK_HOME)/current/bin/cargo,$(CARGO))
PREFIX ?= $(HOME)/.local
BINDIR ?= $(PREFIX)/bin
DESTDIR ?=
DRY_RUN ?= 0
REAL_IMAGE ?=

.PHONY: help setup all build release test nextest clippy fmt fmt-check check install local-install uninstall verify-real-image

help:
	@sh "$(HELP_SCRIPT)" "RavenBSD SDK" "$(HELP_MANIFEST)"

setup:
	@sh scripts/setup.sh

all: build

build:
	@"$(SDK_CARGO)" build --locked --workspace

release:
	@"$(SDK_CARGO)" build --locked --release -p raven-flash

test:
	@"$(CARGO)" nextest run --locked --workspace

nextest: test

clippy:
	@"$(CARGO)" clippy --locked --workspace --all-targets -- -D warnings

fmt:
	@"$(CARGO)" fmt --all

fmt-check:
	@"$(CARGO)" fmt --all -- --check

check: clippy test

ifeq ($(strip $(DESTDIR)),)
install: setup
endif
install:
	@$(MAKE) --no-print-directory release
	@bash scripts/sdk-files.sh install "$(BINDIR)" "$(DESTDIR)"
	@sh scripts/verify-install.sh "$(BINDIR)" "$(DESTDIR)"

local-install:
	@$(MAKE) --no-print-directory install PREFIX="$(HOME)/.local"

uninstall:
	@bash scripts/sdk-files.sh uninstall "$(BINDIR)" "$(DESTDIR)" "$(DRY_RUN)"

# Focused end-to-end composition check against a copy of a real release image.
# Usage: make verify-real-image REAL_IMAGE=/path/to/ravenbsd.img
verify-real-image:
	@test -n "$(REAL_IMAGE)" || { echo 'Usage: make verify-real-image REAL_IMAGE=/path/to/image.img' >&2; exit 2; }
	@RAVENBSD_IMAGE="$$(realpath -- "$(REAL_IMAGE)")" "$(SDK_CARGO)" test --locked -p raven-sdk-e2e --test real_image -- --ignored --nocapture
