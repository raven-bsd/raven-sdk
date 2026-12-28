<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Image composition workflow

Composition modifies the UFS root filesystem of an existing RavenBSD image
through userspace image operations. It never mounts untrusted images, never
requires root privileges and never rebuilds the kernel, initfs, boot firmware
or userland.

## Workflow

1. **Validate the base image** (`raven-image`): canonical GPT with exactly one
   FAT boot partition followed by one UFS root partition; valid FAT boot
   geometry; readable root filesystem. `verify` and deployment additionally
   require a clean UFS filesystem check.
2. **Plan the overlay** (`raven-overlay`): scan host directories safely, merge
   overlays in order, compare with the base UFS using no-follow traversal,
   validate ELF architecture (derived from the image), report missing dynamic
   libraries, detect conflicts/invalid entries and estimate UFS bytes/inodes.
3. **Check host space and destinations**: the output directory must have room
   for a complete image copy plus incoming file content and a small margin.
   Existing output or sidecar paths are refused.
4. **Copy the base image** into a hidden temporary file in the output directory.
   The original image and its sidecars are opened read-only and remain
   unchanged.
5. **Apply mutations** on the UFS root slice only, using the public API of the
   pinned `ufs-core` crate (the same proven engine used by RavenBSD's
   host-side UFS tools). The root slice is bounded to the GPT root partition.
   Mutations are ordered parents-first and preserve the base FAT boot partition
   and all unrelated filesystem content/metadata.
6. **Sync and unmount** the UFS mount, flush the image and sync the file.
7. **Verify independently**:
   - read-only UFS fsck must report no findings;
   - every written file is re-read and compared by size, SHA-256, ownership and
     permissions; every symlink target and ownership is compared; every new
     directory's metadata is checked;
   - GPT is rescanned: canonical backup, identical partition list/boundaries and
     unchanged image size are required;
   - the complete FAT boot partition is hashed and compared with the base.
8. **Regenerate metadata**: compute the output SHA-256 and write a checksum
   sidecar plus a developer-modified manifest. The manifest contains
   `"kind": "raven-sdk-composed-image"`, `"developer_modified": true`,
   `"verification": "developer-modified"`, `"official": false`,
   `"base_sha256"` and the output partition layout. It is never classified as
   an official release.
9. **Publish atomically**: the complete image is renamed into place first, then
   the checksum, then the manifest as the commit marker; the directory is
   synced. A crash or error before/during publishing cannot leave an incomplete
   file at the output path. On normal errors or cancellation the temporary file
   is removed.

## Guarantees and failure handling

- **Base preservation**: base image, base `.sha256` and base manifest are never
  opened for writing. Output is always a separate path and existing paths are
  refused, so the base cannot be overwritten.
- **Bootability**: GPT geometry/boundaries and boot partition bytes are
  verified unchanged; only the UFS root slice is updated through the existing
  UFS engine with fsck verification. Composed images remain independently
  bootable.
- **Insufficient UFS space**: reported before any mutation as required bytes,
  available bytes, shortage and inode counts. No resizing is attempted.
- **Insufficient host space**: checked with `statvfs` before creating the copy.
- **Cancellation**: checked during copy, between mutations, while writing each
  chunk, during verification and before publish. TUI workers can be cancelled
  before a physical write starts; `compose` CLI returns an error and leaves no
  output.
- **Interrupted composition**: the output name is only created by an atomic
  rename after every check; hidden temporary files are not presented as
  successful outputs.
- **Metadata preservation**: unrelated UFS files, modes, owners, symlinks,
  directories and directory metadata are untouched; the FAT boot partition is
  byte-identical.

## Verification classes in output metadata

| Field/classification | Official release image | SDK composed image |
| --- | --- | --- |
| Manifest `verification` | `passed` (from RavenBSD build) | `developer-modified` |
| Manifest `developer_modified` | absent/false | `true` |
| Manifest `official` | not set | `false` |
| `base_sha256` | absent | base image digest |
| Structural validation | required | required |
| Deployment eligibility | checksum + manifest verified | checksum + manifest verified |

Both remain **unauthenticated**: local sidecars prove consistency only. Publish
checksums through a trusted channel if distribution authenticity matters.

## Non-goals

No partition resizing, filesystem creation, kernel/initfs/userland rebuild,
package management, remote deployment, OTA or
graphical desktop frontend.


## Guest file removal

An optional `.raven-overlay.toml` at the overlay root declares version 1 removals:

```toml
version = 1

[remove]
files = ["/etc/obsolete.conf", "/usr/local/bin/old-app"]
directories = ["/usr/local/share/old-app"]
```

Removals in a layer apply before that layer's additions; later overlays can still
replace paths. The manifest is never copied into the guest. The same UFS unlink
and rmdir operations are used for reversible interactive deletions in the TUI
filesystem popup and can be exported as a standalone final overlay directory.
CLI `preview` and `compose` accept repeated `--delete /guest/path` arguments and
use the same planner. Deletion-only compositions are valid and record versioned
counts, source digest and per-path provenance in the developer manifest. This
removes filesystem entries; it is not sanitisation. Flashing a smaller image
also does not erase bytes beyond the image region, and whole-media erase remains
a separate future operation.
