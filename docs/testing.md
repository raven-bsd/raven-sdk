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

The terminal regression tests use Python 3's standard library to drive private
pseudo-terminals. One exercises the complete open → select → Flash → simulated
write path plus auth refusal, helper disconnect, cancellation and verification
failure through a fake backend/session; another verifies that the helper flushes
queued repeats and independently observes a fresh activation key. They simulate
helper exit and terminal input reset, then check Enter, Esc, quit and shell mode
restoration. They require neither sudo nor a card reader.

## Coverage

- **Migrated flasher safety regressions** (`raven-flash-core/src/linux_ut.rs`)
  — protected host/swap/layered mounts, desktop unmount planning only for the
  confirmed card, multi-slot reader identity rules, refusal of
  fixed/ambiguous readers and internal/NAS/SAN storage, recursive
  backing-storage protection, identity/removal invalidation, preparation stops
  on replacement/remount/busy filesystem and authorization bound to the full
  media and mount snapshot.
- **Single-action activation and scoped session**
  (`tools/raven-flash/src/device_session_ut.rs`, `device_session_ut.py`) —
  independent terminal key observation, flush of queued/held repeats, forwarded
  navigation keys, cancellation, forged pipe message, tampered/truncated
  snapshot, stale media, pre-write disconnect, display loss after writing
  starts, failed helper exit, non-interactive helper rejection and an ordered
  mounted/unmounted mock check trace with one authorization/session.
- **Media preview** (`crates/raven-flash-core/src/media_ut.rs`,
  `simulated_ut.rs`, `tools/raven-flash/src/tui/render_ut.rs`) — bounded FAT and
  UFS fixture listings/file previews, traversal/symlink/invalid-bound rejection,
  simulated backend identity/removal/cancellation invalidation, Linux snapshot
  revalidation before/after explicit preview, Files-tab directory navigation,
  file preview, partition switch and stale-inspector close without mounts,
  writes or automatic authorization.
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
  image selection, overlay add/remove/reorder, duplicate canonical-overlay
  rejection, plan recomputation, preview navigation, overlay light/bright
  reorder with Enter/Esc/Del, compact single-line reorder hint, conflict
  blocking, explicit device selection, single-action
  binding and invalidation, cancellation without write, no automatic device
  selection, automatic inventory updates without preselecting or clearing
  matching identity, async image verification/generation rejection, async plan
  generation rejection, deletion staging/undo/export/source scoping, fresh
  Flash activation invalidation, progress stages, pre-write cancellation vs
  write-phase refusal, dedicated result/Flash another/safe-removal rules,
  media inspector stale/replacement invalidation, help/diagnostics/inspector
  scrolling, output editing/clearing, quit modal default No and the complete
  private-PTY fake-session flow.
- **TUI rendering** (`tui/render_ut.rs`) — rtop palette constants, rounded
  glamour shell, powerline title, gradient slash rules, Yes/No selected button
  styling/underline, modal content, browser/preview/progress/diagnostics/help
  content, Glamour classic tabs for the media inspector, split Flash/Customise panes, rtop-style solid buttons and backend-loaded
  Files listings/previews, compact separated overlay directory names, dynamic
  all-warning summary layout, filesystem/change popups, filtered search and
  text/binary inspection, progress fire-gradient meter, result screen,
  sanitized control characters, ASCII mode and small terminal sizes.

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


The redesigned UI tests cover the split Flash/Customise dashboard and Glamour media-inspector tabs, rtop-style solid buttons, alignment and title contrast, browser history and sanitization,
async image verification with stale-generation rejection, asynchronous overlay
planning, verified save selection, result-screen safe-removal rules, backend
media Files listings/previews, deletion staging/undo/export, unified text/binary
change inspection, delayed-sync transfer progress and single-action terminal
activation. All such tests use synthetic media, fixtures and private PTYs only.
