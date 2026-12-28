<!-- SPDX-License-Identifier: BSD-3-Clause -->
# RavenBSD SDK — standalone image composer and flasher

`raven-flash` is a standalone host-side tool for inspecting, customising and
safely deploying RavenBSD images. It composes overlays into the UFS root of an
existing image without mounting it, previews every filesystem change, publishes
customised images atomically, and writes confirmed images to removable SD cards
with full read-back verification.

The SDK has no runtime dependency on a RavenBSD source checkout, Cargo, Python
or an operating-system build. The distributed executable embeds all required
functionality; portable filesystem, partition and theme code is consumed from
pinned RavenBSD Git dependencies.

## Repository layout

```text
crates/
  raven-image/       image validation, inspection, sidecars, atomic UFS composition
  raven-overlay/     overlay discovery, diff planning, ELF checks, space accounting
  raven-flash-core/  Linux device safety, pipeline orchestration, write/verify
tools/
  raven-flash/       CLI, non-interactive commands, rtop-styled ratatui TUI
tutorial/          Rust demo app, overlay and cross-build script
tests/sdk-e2e/       synthetic fixtures, end-to-end tests, real-image test
docs/                CLI, overlay, composition, safety and testing reference
```

`raven-image`, `raven-overlay` and `raven-flash-core` are independent reusable
libraries. The TUI and CLI depend on them; future SDK tools and a GUI can do the
same without reimplementing safety or filesystem logic.

## Build and install

Requirements for building:

- Linux x86_64 host (initial supported platform).
- Rust 1.97.1 (pinned by `rust-toolchain.toml`) with `clippy` and `rustfmt`.
- `cargo-nextest` for `make test`.
- `libblkid` development files so the final executable links `libblkid`
  (Debian/Ubuntu: `libblkid-dev`; Fedora: `libblkid-devel`).
- Network access for the pinned Git dependencies and crates.io on the first
  build. `Cargo.lock` pins every dependency.

```sh
make            # build the workspace (debug)
make release    # build the standalone release executable
make test       # cargo nextest run --locked --workspace
make clippy     # cargo clippy --locked --workspace --all-targets -- -D warnings
make install    # install target/release/raven-flash to $(PREFIX)/bin
```

`make install` defaults to `/usr/local/bin` and supports `PREFIX` and `DESTDIR`.
The release artifact is `target/release/raven-flash`; users do not need Rust or
Cargo to run it.

Runtime dependencies of the release executable: a compatible 64-bit Linux
system with glibc, `libgcc_s.so.1`, `libblkid.so.1`, procfs, sysfs, udev data under `/run/udev`,
and Linux 5.16 or later (disk sequence ioctls). Flashing requires privileges
sufficient for exclusive block-device access and cache invalidation.

## Quick start

```sh
# Inspect and verify an official image (structural integrity, sidecars, fsck).
raven-flash inspect /path/to/ravenbsd-rpi4-0.1-release.img
raven-flash verify  /path/to/ravenbsd-rpi4-0.1-release.img

# Cross-build the tutorial demo app into tutorial/overlay (see tutorial/README.md).
./tutorial/build-overlay.sh

# Preview an overlay without modifying anything.
raven-flash preview /path/to/ravenbsd-rpi4-0.1-release.img \
    --overlay tutorial/overlay

# Compose a customised image non-interactively (CI-friendly, meaningful exits).
raven-flash compose /path/to/ravenbsd-rpi4-0.1-release.img \
    --overlay tutorial/overlay --output /tmp/ravenbsd-custom.img

# Interactive TUI on a terminal; physical flashing is only available here.
raven-flash
raven-flash /path/to/ravenbsd-rpi4-0.1-release.img --overlay tutorial/overlay

# List eligible removable SD cards (never writes or selects one).
raven-flash list
```

The TUI uses the same presentation language as RavenBSD `rtop` and Raven
Setup: palette from `raven-theme`, `ratatui-glamour` rounded gradient panels,
powerline title segments, gradient section rules, meters and Yes/No buttons.
See [docs/cli.md](docs/cli.md), [docs/overlays.md](docs/overlays.md),
[docs/composition.md](docs/composition.md),
[docs/device-safety.md](docs/device-safety.md) and
[docs/application-workflow.md](docs/application-workflow.md).

## Verification model

Three concepts are reported separately and are never conflated:

- **Structural integrity** — GPT validity and canonical backup, FAT boot
  geometry, readable UFS root, and (for `verify`/composition) a clean UFS
  filesystem check.
- **Checksum validation** — the image SHA-256 compared with `<image>.sha256`
  and the manifest's declared digest.
- **Release provenance** — sidecars are unsigned consistency records. Neither
  official metadata nor developer-modified metadata authenticates the
  distributor. Use a trusted checksum channel when downloading releases.

Images produced by `raven-flash compose` carry explicit developer-modified
metadata (`"developer_modified": true`, `"verification": "developer-modified"`,
`"official": false`) and are never classified as official release metadata.
The original image and its sidecars are never modified.

## Testing

```sh
make test
make clippy
# Focused end-to-end check against a copy of a real release image:
make verify-real-image REAL_IMAGE=/path/to/ravenbsd-rpi4-0.1-release.img
```

Tests use synthetic GPT+FAT+UFS images and synthetic device inventories. No
physical device is accessed or discovered during `make test`. The real-image
test composes `tutorial/overlay` into a copy, verifies the base image stayed
unchanged, checks developer metadata, and reads the resulting UFS files
independently through the pinned `ufs-core` reader. See
[docs/testing.md](docs/testing.md) for coverage and the QEMU note.

## Known limitations

- No authenticated release signing exists in the image metadata; sidecars prove
  consistency only.
- Composition accepts RavenBSD-style images with a canonical GPT, a FAT boot
  partition and a UFS root partition. Automatic partition resizing, creating
  filesystems or rebuilding kernel/initfs/userland are out of scope.
- Overlay operations add, replace and merge files, symlinks and directories.
  Deletions/whiteouts, hard-link preservation, ACLs and extended attributes are
  not implemented. Existing directory metadata is preserved; new directories
  take overlay ownership `root:wheel` (0:0) and mode.
- ELF architecture validation derives the target architecture from ELF files in
  the selected image (never a hardcoded platform). Missing dynamic-library
  reporting is best effort: `DT_NEEDED` entries are searched in standard native
  paths and planned overlay paths; ELF files larger than 64 MiB skip dependency
  scanning, and dynamic loader search rules such as `RPATH` are not evaluated.
- Composition needs temporary space for a complete copy of the base image in
  the output directory. Insufficient host or UFS space is reported before
  publishing. Abrupt process termination may leave a hidden temporary file, but
  never a partial image at the output path.
- Physical flashing is Linux x86_64 only and requires eligible removable media
  with positive SD/card-reader identification. Image snapshots for flashing are
  limited to 1 GiB, preserving the original utility's memory bound.
- TUI rendering, navigation, cancellation and error states are unit-tested with
  synthetic inventories. A Pi 4 QEMU boot smoke test is not part of `make test`;
  see [docs/testing.md](docs/testing.md).

## Licence and provenance

BSD-3-Clause (see `LICENSE` and `NOTICE`). The Linux safety backend and transfer
logic originate from RavenBSD `tools/raven-flash`. UFS, GPT, FAT, theme and
portable crates are pinned to RavenBSD commit
`6cf4bedfb39d5452f64b0da67f3ab84ab86e81b5`. The TUI presentation adapts
RavenBSD `rtop` (Apache-2.0); see `LICENSES/Apache-2.0.txt`.
