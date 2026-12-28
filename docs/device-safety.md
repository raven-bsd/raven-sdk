<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Device safety

`raven-flash` treats physical media conservatively. Inspection, verification,
preview and composition never open or write a block device. Physical writes are
available only from the interactive TUI after explicit destination selection
and confirmation. There is no force flag and no non-interactive physical write
command.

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

## Explicit refresh

On the dashboard, `r` or **Refresh and unmount SD card** prepares the selected
card or the sole matching candidate. With several candidates, select one first.
The browser's refresh key only reloads the directory. Refresh never opens a
device for writing and clears any prior selection.

If Linux denies raw access, press `r` to authorize device operations through
`sudo`. This works for mounted and unmounted cards. The helper repeats discovery
and matches the device name, kernel disk sequence, capacity and mount IDs before
probing or detaching eligible desktop mounts. A busy filesystem stops preparation.
The read-only probe returns a fingerprint of the complete card inventory,
including partition signatures. A denied probe or changed card stays unselectable.
Preparing a mounted card returns the post-unmount probe in the same authorization.
Opening an image never requests authorization. It can reuse a previous dashboard
probe only if the kernel and udev inventory still matches. A failed session
clears the selection and shows the failed check until dismissed.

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

In the TUI the user explicitly selects a card and chooses the flash action.
For a normal user, `sudo` starts a single-card session. Its interactive
terminal prompt requires the exact device path after rechecking the fingerprint.
The image browser, overlay processing, composition and verification continue
as the normal user. Only a bounded, SHA-256 checked snapshot crosses the private
socket. The helper verifies the fingerprint again, then uses the same exclusive
open, cancellation check, cache flush and full read-back as the direct path.
The session refuses a missing terminal or socket. Device permissions and group
membership are unchanged. Empty Enter or Escape cancels;
a wrong path remains in the dialog with an inline error. The warning states that
writing erases the selected card.

Transfer writes the image sequentially, flushes device caches, then reads every
byte back and compares it with the image snapshot. Progress reports bytes,
speed, percentage and ETA. Cancellation is accepted only before writing starts;
once writing, flushing or read-back begins, cancellation is refused to avoid
leaving an unverified partial write. Errors remain visible until dismissed and a
failed write is never reported as successful. Images larger than 1 GiB are
refused for flashing because the original tool's memory bound is preserved.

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
