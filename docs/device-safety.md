<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Device safety

`raven-flash` treats physical media conservatively. Image inspection,
verification and composition never open or write a block device. The media
inspector opens a selected medium read-only only on explicit navigation to its
Files tab. Physical writes are available only from the interactive TUI after
explicit destination selection and one deliberate Flash activation. There is
no force flag and no non-interactive physical write command.

## Discovery and eligibility

Startup, image selection and `raven-flash list` perform read-only discovery.
They check sysfs, udev and host storage use before probing signatures.
A card is eligible only
when all of these checks pass:

- The device is a local, writable, removable whole disk with a non-zero
  capacity and a valid kernel disk sequence number.
- Vendor, model and non-zero serial/identity fields are complete. Duplicate
  card or reader identities are rejected because they cannot be distinguished.
- The medium is either an SD card with a valid CID, or a directly attached USB
  mass-storage card reader with corroborated SD/reader classification and one
  unambiguous populated removable slot.
- Internal, virtual, network-backed, software-RADOS, multipath, mounted, swap
  and layered storage are refused. Kernel partition inventory must agree with
  the expected boundaries.

Refusal details are available with `raven-flash list --verbose`. No destination
is selected by default, including when exactly one card is present.

## Discovery and authorization

Device inventory is automatic and passive: events and periodic reconciliation update the list without a refresh button. Opening an image, browsing, or passively detecting media never prompts, unmounts or writes. Unprivileged metadata is shown; raw preview access is deferred until explicitly requested. Where Linux denies raw access, OS-managed authorization is requested only for an explicit operation and is bound to the selected media snapshot. Unknown USB flash drives remain excluded because no reviewed positive hardware fixture exists in this repository; internal disks, USB HDD/SSD enclosures, host/swap/RAID/LVM/backing storage, remote and ambiguous media are excluded before raw opens.

The media inspector is bound to the device snapshot captured when it opens and
discards stale results on removal or replacement. Its Files tab requests bounded
FAT or UFS directory listings and file previews only on explicit navigation,
never mounts media, never writes and never prompts for authorization. The Linux
backend revalidates the full media snapshot before and after each preview
request; unsupported, malformed or denied previews show safe metadata and one
typed unavailable state.

## Write preparation

Before a write, the selected card's identity, capacity, topology, kernel disk
sequence, partition signatures and mount state are revalidated. Eligible direct
desktop mounts of that card are unmounted without force or lazy detach; the
mount ID and device number are checked first. Busy filesystems, critical host
mounts, swap, and layered backing devices are protected recursively. If a mount
cannot be detached safely, preparation stops.

The device is then opened with `O_NOFOLLOW | O_CLOEXEC | O_EXCL`, verified to be
the expected block device, and rechecked. Any replacement, removal, capacity
change, remount or busy state invalidates the operation. The image is loaded
and verified as an immutable snapshot before any destination write begins.

## Confirmation and transfer

In the TUI the user explicitly selects one card and focuses the displayed Flash
action. The warning and exact device path are rendered together. Arming the
privileged session performs only a read-only identity probe; no mount is
detached before activation. The TUI then starts the single-card helper through
`sudo`, leaves alternate screen during the handoff, reclaims the dashboard and
renders the warning before signalling `ready` over a private Unix socket.

The trusted helper owns the final activation edge:

1. The helper independently validates its interactive terminal and private TUI
   socket. Missing terminal input/output or a non-socket standard output is
   refused; an argv flag, boolean, token, pipe message, `isatty` check alone or
   auto-filled path cannot activate a write.
2. The helper revalidates the card fingerprint, sends `armed` and waits for the
   TUI to confirm that the warning with the destination path is displayed.
3. While the TUI event loop is blocked, the helper flushes queued terminal
   input (including held-key repeats and type-ahead), then reads the actual
   terminal key event itself. A fresh Enter activates; Escape or Ctrl+C cancels;
   any navigation key is forwarded back to the TUI with zero writes. Repeats
   queued behind activation are flushed before transfer continues.
4. On activation the helper accepts exactly one SHA-256 bound, size-bounded
   image snapshot over the private socket, revalidates the card fingerprint
   again, and only then lets the privileged write path prepare eligible desktop
   mounts, validate post-detach changes, acquire exclusive no-follow access and
   recheck identity.
5. A final `ready`/`continue` handshake occurs after exclusive open and before
   the first byte. Cancellation or a disconnect before `continue` aborts with zero
   writes. Once writing starts, progress write failures are ignored so loss of
   the display cannot interrupt flush or full read-back verification.
6. Success requires complete byte-for-byte read-back verification and a
   successful helper exit. Errors remain visible until dismissed and a failed
   write is never reported as successful. The terminal is reclaimed after the
   helper joins.

The normal-user frontend binds the activation intent to the displayed path,
full media snapshot, verified immutable image digest and size, and presentation
generation. Selection, highlighting, image swaps, popup dismissal, focus or panel
change, replacement at the same path, cancellation and authorization refusal
invalidate that intent. There is no typed device-path dialog and no second confirmation
prompt. The image browser, overlay processing, composition and verification
continue as the normal user.

Transfer writes the image sequentially, flushes device caches, then reads every
byte back and compares it with the image snapshot. Progress reports bytes,
speed, percentage and ETA. Cancellation is accepted only before writing starts;
once writing, flushing or read-back begins, cancellation is refused to avoid
leaving an unverified partial write. Images larger than 1 GiB are refused for
flashing because the original tool's memory bound is preserved.

## Composition safety

Image composition always writes a separate output path and refuses to overwrite
existing files or sidecars. It copies the base image read-only into a hidden
temporary file in the output directory, modifies only the UFS root slice, runs
UFS fsck and read-back verification, confirms GPT boundaries and boot partition
bytes are unchanged, then publishes the output, checksum and developer-modified
manifest atomically. The original image and its sidecars are never modified.

Sidecars are unsigned consistency records, not authenticated provenance.
Composed images are explicitly marked developer-modified and are never
classified as official release images.

## Single-action consent boundary review

Status: **reviewed single-action cutover implemented** for `rf-9fa.17` through
`rf-9fa.20`. The earlier blocked disposition was resolved by making the
privileged helper the independent interactive observer of the final Flash key
while the TUI is frozen on the rendered warning. The legacy typed path prompt
and its duplicate dialog were removed after the replacement enforcement and
negative tests passed.

### State/event table

| State | Event | Required check | Result |
|---|---|---|---|
| Idle / unselected | Highlight or insert | Passive only | Stay unselected; no request |
| Idle / unselected | Explicit selection (Press Enter on Destination) | Eligible snapshot fits verified image | `Selected`; focus moves to Flash; never write |
| Selected / Flash focused | Arm helper | Read-only fingerprint probe, terminal + private socket, current snapshot and verified image binding | Helper armed; no mounts, no write |
| Displayed warning | Helper waits for fresh terminal key | Warning rendered and TUI event loop blocked; queued input flushed before helper reads | Waiting for independent key; pipe/bool/token/argv cannot activate |
| Displayed warning | Fresh Enter observed by helper | Plain Press; helper-owned terminal event | One-shot activation; repeat input flushed |
| Displayed warning | Esc / Ctrl+C | Helper-owned terminal event | Cancelled; zero writes; destination retained |
| Displayed warning | Navigation key | Helper-owned terminal event | Forwarded to TUI; helper exits; zero writes |
| Armed / selected | Release, Repeat, popup close, focus change, stale generation | Same press must be fresh Press and current | No intent / cancelled |
| Armed | Image swap, media removal/replacement, identity/capacity/mount/topology change, auth refusal, cancellation | Recompute displayed binding and generation | Invalidate intent; return unselected |
| Activated | Duplicate/replayed pipe message or malformed/tampered snapshot | Single SHA-256 bound snapshot, complete `verified` marker, no replay | Reject; zero writes |
| Post-snapshot | Identity revalidation fails | Fresh card fingerprint scan required | Abort before pre-write gate; zero writes |
| Final gate | Pre-write `continue` missing or cancellation | Exclusive open, mount preparation, final cancellation check, helper/receiver handshake | Write once or reject before first byte |
| Writing started | Display loss / disconnect | Helper retains device and ignores progress-write errors | Continue flush + read-back; success only after complete read-back and helper exit |
| Terminal | Helper exit / auth refusal / cancellation | Reclaim tty settings after join | Usable terminal; single visible failure/notice |

### Executable checks

`tools/raven-flash/src/device_session_ut.rs` exercises the production activation
protocol with fake device effects and a private pseudo-terminal. It covers:

- independent fresh Enter observation plus flush-before-key and
  flush-after-activation for queued/held repeats on a real private PTY;
- zero writes for Escape, Ctrl+C, navigation keys, forged pipe messages,
  tampered/truncated snapshots, stale media, cancellation before the pre-write
  handshake and non-interactive helper entry combinations;
- display loss after `continue` still completing flush and read-back;
- complete read-back without a successful helper exit rejected;
- one authorization/session trace for mounted and unmounted media with ordered
  identity, mount preparation, exclusive open, final handshake, write, flush,
  read-back and completion events.

`tools/raven-flash/src/tui/app_ut.rs` and `terminal_ut.py` drive the complete
open → select → Flash → simulated write path and auth refusal, helper disconnect,
cancellation and verification failure on a private pseudo-terminal with a fake
backend/session and no sudo or real device.
