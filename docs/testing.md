<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Testing

## Commands

```sh
make test        # cargo nextest run --locked --workspace
make clippy      # cargo clippy --locked --workspace --all-targets -- -D warnings
make verify-real-image REAL_IMAGE=/path/to/ravenbsd-release.img
```

Unit tests live in separate `<name>_ut.rs` files next to their modules. No test
discovers live storage devices or opens physical devices. Synthetic devices are
used everywhere, including TUI tests.

The terminal regression test uses Python 3's standard library to drive a private
pseudo-terminal. It exercises confirmation in a separate process, simulates a
helper resetting terminal input on exit, and checks Enter, Esc and shell mode
restoration. It requires neither sudo nor a card reader.

## Coverage

- **Migrated flasher safety regressions** (`raven-flash-core/src/linux_ut.rs`)
  — exact-path confirmation, protected host/swap/layered mounts, desktop unmount
  planning only for the confirmed card, multi-slot reader identity rules,
  refusal of fixed/ambiguous readers and internal/NAS/SAN storage, recursive
  backing-storage protection, identity/removal invalidation, preparation stops
  on replacement/remount/busy filesystem.
- **Transfer** (`transfer_ut.rs`) — capacity checks, tail preservation,
  removal/write/flush failures, read-back mismatches, short writes, phase order.
- **Raven image** (`raven-image/src/*_ut.rs`) — path normalization, FAT BPB
  validation, manifest/checksum parsing, developer vs official classification,
  layout matching.
- **Overlays** (`raven-overlay/src/*_ut.rs`) — ELF architecture, interpreter and
  `DT_NEEDED` parsing, symlink escape detection, change markers, space rounding,
  parent traversal.
- **End-to-end composition** (`tests/sdk-e2e/tests/composition.rs`) — synthetic
  GPT+FAT+UFS fixture builder with complete image composition, permissions,
  symlinks, executable bits, empty dirs, existing-directory metadata
  preservation, base/metadata immutability, GPT/FAT preservation, developer
  metadata, independent UFS read-back, replacements, ordered overlays,
  conflicts, cross-overlay type conflicts, ELF architecture derived from both
  AArch64 and x86_64 target fixtures, missing library reporting, insufficient
  UFS space, cancellation, existing-output refusal, cleanup, unsupported special
  files/sockets, escaping symlinks, pipeline progress, symlink-to-file
  replacement, and save-only workflow.
- **CLI** (`tools/raven-flash/src/cli/mod_ut.rs`) — parsing, usage errors,
  verbose/ASCII semantics, exit codes 3/4/5, verify tamper detection and missing
  sidecars, inspect, preview classifications, compose publishing and refusal to
  overwrite.
- **TUI state** (`tui/app_ut.rs`) — browser enumeration only of opened
  directories, parent navigation, direct path entry, errors/cancellation,
  image selection, overlay add/remove/reorder, plan recomputation, preview
  navigation, conflict blocking, exact device selection and confirmation,
  wrong-path/empty-Enter/Escape cancellation, no automatic device selection,
  automatic inventory updates without preselecting or clearing matching
  identity, async image verification/generation rejection, async plan
  generation rejection, deletion staging/undo/export/source scoping, fresh
  Flash activation invalidation, progress stages, pre-write cancellation vs
  write-phase refusal, dedicated result/Flash another/safe-removal rules,
  help/diagnostics/inspector scrolling, output editing/clearing and quit modal
  default No.
- **TUI rendering** (`tui/render_ut.rs`) — rtop palette constants, rounded
  glamour shell, powerline title, gradient slash rules, Yes/No selected button
  styling/underline, modal content, browser/preview/progress/diagnostics/help
  content, Glamour classic tabs, media inspector tabs, filesystem/change
  popups, filtered search and text/binary inspection, progress fire-gradient
  meter, result screen, sanitized control characters, ASCII mode and small
  terminal sizes.

## Real release image test

`tests/sdk-e2e/tests/real_image.rs` is `#[ignore]` because it needs an existing
release image with sidecars. It is the focused end-to-end check required for
real images. Prepare the demo overlay using steps 1–4 in [the example](../examples/README.md) first:

```sh
make verify-real-image REAL_IMAGE=/path/to/ravenbsd-rpi4-0.1-release.img
```

It copies the image and sidecars into a temporary directory, composes
`examples/overlay`, asserts the source and base copy hashes/sidecars are
unchanged, verifies developer-modified output metadata and structural/fsck
integrity, checks GPT partitions, independently reads `/usr/bin/raven-demo` (executable mode preserved
from the generated tutorial overlay, root:wheel, content, AArch64 ELF), `/etc/raven-demo.conf`, `/usr/share/raven-demo/message.txt`,
the symlink through the pinned `ufs-core` reader, and
checks an existing base file's content/mode is preserved.

## Runtime testing note

The SDK keeps GPT boundaries and the FAT boot partition byte-identical and
verifies the UFS root with fsck and read-back. It does not execute application
binaries on the Linux host or current QEMU harness.

A RavenBSD AArch64 app must be run in a RavenBSD environment: either a
disposable composed-image copy on a spare SD card in the Pi 4, or a disposable
QEMU `virt` image with a QEMU-compatible RavenBSD boot image. The Pi 4 release
image contains Raspberry Pi firmware and `kernel8.img`; it is not a QEMU `virt`
boot image. No QEMU runtime-test runner or QEMU-image artifact is part of the
SDK today. See
[application workflow rules](application-workflow.md#runtime-testing-before-imaging).


The redesigned UI tests cover Glamour tabs, browser history and sanitization,
async image verification with stale-generation rejection, asynchronous overlay
planning, verified save selection, result-screen safe-removal rules, media
inspector tabs, deletion staging/undo/export, unified text/binary change
inspection, and delayed-sync transfer progress. All such tests use synthetic
media, fixtures and private PTYs only.
