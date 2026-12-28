#!/bin/sh
# SPDX-License-Identifier: BSD-3-Clause
# Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors
# Focused end-to-end check on a copy of an existing RavenBSD release image.
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
image=${1:-${RAVENBSD_IMAGE:-}}
if [ -z "$image" ]; then
    echo "usage: scripts/verify-real-image.sh /path/to/ravenbsd-release.img" >&2
    exit 2
fi
RAVENBSD_IMAGE=$(CDPATH= cd -- "$(dirname -- "$image")" && pwd -P)/$(basename -- "$image") \
    exec cargo test --locked --manifest-path "$root/Cargo.toml" \
        -p raven-sdk-e2e --test real_image -- --ignored --nocapture
