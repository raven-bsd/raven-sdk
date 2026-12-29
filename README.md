<!-- SPDX-License-Identifier: BSD-3-Clause -->
# RavenBSD SDK

Build a Rust app and put it on a copy of an existing RavenBSD image.
Start with the [five-step example](examples/README.md).

```sh
make                       # show available commands
make setup                 # enter the path to the toolchain .tgz
make install
raven-sdk build /path/to/my-app
```

`raven-sdk build` defaults to AArch64 release builds. For x86_64 use
`raven-sdk build /path/to/my-app --target x86_64-unknown-ravenbsd`.
The command runs Cargo from the application's directory and accepts Cargo
options such as `--locked` or `--bin player`. Copy the executable from
`target/<target>/release/` into `overlay/usr/bin/` when ready to deploy.

`raven-flash` is a standalone host-side tool for inspecting, customising and
safely deploying RavenBSD images. It composes overlays into the UFS root of an
existing image without mounting it, previews every filesystem change, publishes
customised images atomically, and writes confirmed images to removable SD cards
with full read-back verification.

The SDK includes the four portable RavenBSD crates it uses. No RavenBSD
checkout or OS build is required. `raven-flash` runs independently of Cargo
and the cross toolchain.

## Repository layout

```text
crates/
  raven-image/       image validation, inspection, sidecars, atomic UFS composition
  raven-overlay/     overlay discovery, diff planning, ELF checks, space accounting
  raven-flash-core/  Linux device safety, pipeline orchestration, write/verify
tools/
  raven-flash/       CLI, non-interactive commands, rtop-styled ratatui TUI
scripts/raven-sdk    Cargo application build command
examples/            Rust demo app and overlay
tests/sdk-e2e/       synthetic fixtures, end-to-end tests, real-image test
docs/                CLI, overlay, composition, safety and testing reference
```

`raven-image`, `raven-overlay` and `raven-flash-core` are independent reusable
libraries. The TUI and CLI depend on them; future SDK tools and a GUI can do the
same without reimplementing safety or filesystem logic.

## Build and install

Requirements for building:

- Linux x86_64 host (initial supported platform).
- A trusted RavenBSD toolchain archive with both application sysroots.
  To build only the flasher, host Rust 1.97.1 also works.
- For SDK development: host Rust with Clippy, rustfmt and cargo-nextest.
- `libblkid` development files so the final executable links `libblkid`
  (Debian/Ubuntu: `libblkid-dev`; Fedora: `libblkid-devel`).
- Access to crates.io for any dependencies missing from the local Cargo cache.

`make setup TOOLCHAIN=/path/to/raven-toolchain-1.97.1.tgz` skips the prompt.
Setup can install missing host build packages with confirmation on apt and
dnf systems. It tests both targets offline, reuses a working toolchain and
can repair it from the original archive. It leaves rustup untouched. The
default location is `$XDG_DATA_HOME/raven-sdk` (normally
`~/.local/share/raven-sdk`). Export `SDK_HOME` to override it for both
setup and `raven-sdk`. Use archives only from trusted sources: setup executes
the compiler and Cargo they contain.

```sh
make build      # build the workspace (debug)
make release    # build the standalone release executable
make test       # cargo nextest run --locked --workspace
make clippy     # cargo clippy --locked --workspace --all-targets -- -D warnings
make install    # install both commands to $(PREFIX)/bin
```

`make install` runs setup automatically and defaults to `~/.local/bin`.
Repeat it to check the toolchain and restore missing commands. Unchanged
commands are reused. The installer records their checksums in
`~/.local/bin/.raven-sdk.sha256` (or the selected `BINDIR`).
It verifies both commands resolve to the installed files on `PATH` and start
with `--help`. A missing or shadowed command fails the target. For a staged
package (`DESTDIR`), it checks executable files without running them.
The release artifact is `target/release/raven-flash`; users do not need Rust or
Cargo to run it.

### Uninstall and reinstall

```sh
make uninstall DRY_RUN=1   # preview only
make uninstall
make install TOOLCHAIN=/path/to/raven-toolchain-1.97.1.tgz
```

Use the same `PREFIX`, `BINDIR` and `SDK_HOME` overrides as during installation.
Uninstall removes both commands, their receipt, the active link, SDK-managed
toolchains (including previous versions, libraries and sysroots), and setup
probes. Repeating uninstall with nothing installed is safe. Unrecognised or
modified commands stop removal before it starts. With `DESTDIR` only staged
commands and their receipt are in scope.

Keep the original `.tgz` outside the extracted toolchain directories. It is
needed again after uninstall. The SDK checkout, project builds, images,
overlays, shared Cargo caches, rustup and host packages are left alone.

Runtime dependencies of the release executable: a compatible 64-bit Linux
system with glibc, `libgcc_s.so.1`, `libblkid.so.1`, procfs, sysfs, udev data under `/run/udev`,
and Linux 5.16 or later (disk sequence ioctls). Launch `raven-flash` as your
normal user. Destination inventory updates automatically. Select one card and
press the displayed Flash action once; the privileged helper independently
observes that activation on the terminal. There is no typed device path or
second confirmation prompt.

## Quick start

```sh
# Inspect and verify an official image (structural integrity, sidecars, fsck).
raven-flash inspect /path/to/ravenbsd-rpi4-0.1-release.img
raven-flash verify  /path/to/ravenbsd-rpi4-0.1-release.img

# Build the demo, then stage the executable separately.
raven-sdk build examples/demo-app
cp examples/demo-app/target/aarch64-unknown-ravenbsd/release/raven-demo examples/overlay/usr/bin/

# Preview an overlay without modifying anything.
raven-flash preview /path/to/ravenbsd-rpi4-0.1-release.img \
    --overlay examples/overlay

# Compose a customised image non-interactively (CI-friendly, meaningful exits).
raven-flash compose /path/to/ravenbsd-rpi4-0.1-release.img \
    --overlay examples/overlay --output ravenbsd-custom.img

# Interactive TUI on a terminal; physical flashing is only available here.
raven-flash
raven-flash /path/to/ravenbsd-rpi4-0.1-release.img --overlay examples/overlay

# List eligible removable SD cards (never writes or selects one).
raven-flash list
```

The TUI uses the same presentation language as RavenBSD `rtop` and Raven
Setup: palette from `raven-theme`, `ratatui-glamour` rounded gradient panels,
powerline title segments, gradient section rules, meters and Yes/No buttons.
The interactive TUI uses a split Glamour dashboard: the left **Flash** pane chooses a verified image and one explicit destination, and the right **Customise** pane handles ordered overlays, reversible guest deletions, output naming and saving a newly verified copy; buttons use the same solid marmalade/rtop style as modal Yes/No controls, with aligned section titles, gutters and action bars, and table headers use rtop's bright header roles. Up/Down lightly selects an overlay; Enter grabs it with a bright reorder highlight (replacing the Add/Preview bar with a compact movement hint), Esc accepts the new order, and Del removes it. Adding the same canonical overlay twice is refused. Browsers and inspectors are contextual popups. Destination inventory updates automatically; there is no manual refresh button. A saved copy is selected on Flash without replaying its overlays. Physical flashing uses one explicit activation of the displayed Flash action: the privileged helper independently observes the terminal key while the warning and exact path are shown, and no typed path or repeated confirmation prompt is used. The read-only media inspector includes backend-loaded bounded Files listings and file previews for supported FAT and UFS media.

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
test composes `examples/overlay` into a copy, verifies the base image stayed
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
