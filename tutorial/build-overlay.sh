#!/bin/sh
# SPDX-License-Identifier: BSD-3-Clause
# Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors
#
# Cross-compile tutorial/demo-app for RavenBSD (aarch64), patch the precompiled
# aarch64 std text relocations and stage the binary into tutorial/overlay.

set -eu

tutorial=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
sdk=$(CDPATH= cd -- "$tutorial/.." && pwd -P)

if [ -n "${RAVENBSD_ROOT:-}" ]; then
    root=$RAVENBSD_ROOT
elif [ -f "$sdk/../ravenbsd/build/aarch64/Scrt1.o" ]; then
    root=$(CDPATH= cd -- "$sdk/../ravenbsd" && pwd -P)
else
    echo "build-overlay: set RAVENBSD_ROOT to a RavenBSD checkout with a built aarch64 sysroot" >&2
    exit 2
fi
root=$(CDPATH= cd -- "$root" && pwd -P)

scrt="$root/build/aarch64/Scrt1.o"
sysroot="$root/build/aarch64/sysroot"
linker="$root/userland/linker/rust-lld-dynamic.sh"

for file in \
    "$scrt" \
    "$sysroot/lib/libc.so.1" \
    "$sysroot/usr/lib" \
    "$linker"; do
    if [ ! -e "$file" ]; then
        echo "build-overlay: missing $file" >&2
        echo "build-overlay: build the aarch64 libc sysroot in RavenBSD (cargo xtask libc-pack --arch aarch64)" >&2
        exit 1
    fi
done

if ! cargo +ravenbsd --version >/dev/null 2>&1; then
    echo "build-overlay: the +ravenbsd Rust toolchain is required (RavenBSD toolchain setup)" >&2
    exit 1
fi

flags="--cfg getrandom_backend=\"custom\""
flags="$flags -C strip=symbols"
flags="$flags -C target-feature=-crt-static"
flags="$flags -C link-arg=$scrt"
flags="$flags -C relocation-model=pic"
flags="$flags -C force-frame-pointers=yes"
flags="$flags -C linker=$linker"
flags="$flags -C link-arg=-pie"
flags="$flags -C link-arg=-Bdynamic"
flags="$flags -C link-arg=-dynamic-linker"
flags="$flags -C link-arg=/usr/libexec/ld-elf.so.1"
flags="$flags -C link-arg=--image-base=0x400000"
flags="$flags -C link-arg=-z -C link-arg=max-page-size=4096"
flags="$flags -C link-arg=-z -C link-arg=common-page-size=4096"
flags="$flags -C link-arg=-z -C link-arg=notext"
flags="$flags -C link-arg=-L$sysroot/lib"
flags="$flags -C link-arg=-L$sysroot/usr/lib"
flags="$flags -C link-arg=--allow-shlib-undefined"
flags="$flags -C link-arg=--no-as-needed"
flags="$flags -C link-arg=-lc"
flags="$flags -C link-arg=-u -C link-arg=__rl_fmt_float_impl"
flags="$flags --cfg sha2_backend=\"soft\""

echo "==> cross-compiling tutorial/demo-app for aarch64-unknown-ravenbsd"
(
    cd "$tutorial"
    RUSTFLAGS="$flags" cargo +ravenbsd build \
        --locked --release \
        --manifest-path "$tutorial/demo-app/Cargo.toml" \
        --target aarch64-unknown-ravenbsd \
        --target-dir "$tutorial/build/cargo"
)

artifact="$tutorial/build/cargo/aarch64-unknown-ravenbsd/release/raven-demo"
if [ ! -f "$artifact" ]; then
    echo "build-overlay: expected artifact missing: $artifact" >&2
    exit 1
fi

echo "==> patching aarch64 textrel flags"
(
    cd "$tutorial"
    cargo run --quiet \
        --manifest-path "$tutorial/tools/patch-textrel/Cargo.toml" \
        --target-dir "$tutorial/build/host" \
        -- "$artifact"
)

mkdir -p "$tutorial/overlay/usr/bin"
install -m 0755 "$artifact" "$tutorial/overlay/usr/bin/raven-demo"
echo "==> staged tutorial/overlay/usr/bin/raven-demo"
file "$tutorial/overlay/usr/bin/raven-demo" 2>/dev/null || true
