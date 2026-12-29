<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Filesystem overlays

An overlay is an ordinary host directory whose relative paths map directly to
absolute paths in the target UFS root. No manifest or special structure is
required.

```text
examples/overlay/
├── usr/
│   ├── bin/
│   │   ├── raven-demo                -> /usr/bin/raven-demo
│   │   └── raven-demo-message        -> /usr/bin/raven-demo-message (symlink)
│   └── share/raven-demo/message.txt -> /usr/share/raven-demo/message.txt
├── etc/raven-demo.conf               -> /etc/raven-demo.conf
└── var/lib/raven-demo/               -> /var/lib/raven-demo/ (empty directory)
```

## Semantics

- **Recursive merge.** Directories merge with existing target directories.
  Empty directories are created.
- **Regular files.** Contents, permission bits (including executable bits) and
  mtime are taken from the host file. Ownership defaults to `root:wheel`
  (uid 0, gid 0), never the host user.
- **Symbolic links.** Overlay symlinks are recreated as target symlinks; their
  targets are never followed on the host. Symlink targets must be non-empty,
  UTF-8, at most 1024 bytes, and may not traverse above the target root.
- **Existing directories.** Metadata of an existing target directory is
  preserved. Overlay directory mode/mtime is applied only to newly created
  directories.
- **Ordering.** Repeated `--overlay` arguments are applied in the given order:
  earlier overlays have lower priority, later overlays override earlier entries
  at the same path. In the Customise pane, Up/Down lightly selects an overlay;
  Enter grabs it (bright highlight) for Up/Down repositioning, Esc accepts the
  position, and Del removes it. While reordering, the Add/Preview button bar is
  replaced by a compact single-line movement hint. Adding the same canonical
  overlay directory more than once (including alternate path spellings) is
  refused with a notice and leaves the list unchanged. The pane also supports
  reversible guest deletions and export of a standalone `.raven-overlay.toml`
  removal layer. Final mutation order is deterministic (parents before
  children, lexical paths).
- **Unchanged entries.** An overlay file whose content, mode and ownership
  already match the base image is classified `Unchanged` and is not rewritten.
  Existing directories are always `Unchanged`.

## Change classifications

| Marker | Status | Meaning |
| --- | --- | --- |
| `+` | Added | Path does not exist in the base image. |
| `~` | Replaced | Existing file/symlink is replaced (content, metadata or type). |
| `=` | Unchanged | Existing entry already matches; existing directory preserved. |
| `!` | Conflicting | Unresolvable type or parent conflict; blocks composition. |
| `x` | Invalid | Unsupported or unsafe entry; blocks composition. |

Conflicts include a file/symlink where the base has a directory, a directory
where the base has a file/symlink, a symlink/non-directory in a base parent
position, and differing entry types between overlays for the same path. A
regular file and a symlink at the same path may replace each other.

Invalid entries include special files (FIFO, socket, block/character device),
non-UTF-8 names or symlink targets, escaping symlinks, unreadable/changed host
files, malformed ELF files and ELF architecture mismatches. Composition refuses
any `Conflicting` or `Invalid` entry; preview shows the reason inline.

## Host safety

- Overlay root directories must be real directories, not symlinks.
- Directory traversal uses `symlink_metadata` and never follows symlinks into
  the host filesystem.
- Regular host files are opened with `O_NOFOLLOW`; their size and SHA-256 are
  captured during planning and revalidated during composition. If a file
  changes between preview and apply, composition fails without publishing.
- Unsupported special files are rejected rather than silently skipped.
- No compatibility paths or automatic path rewriting are introduced; paths
  remain native to RavenBSD (for example `/usr/bin`, `/etc`, `/usr/lib`).

## ELF validation

The target architecture is derived from ELF files already present in the
selected image (probing `/usr/bin/sh` and entries of `/usr/bin`,
`/usr/libexec`, `/usr/lib`). No platform or AArch64/Pi assumption is
hardcoded. Every overlay regular file beginning with the ELF magic is parsed:
class, endianness and machine must match the derived target identity; malformed
headers and mismatches are `Invalid`.

For valid overlay ELF files, `DT_NEEDED` entries are reported when they cannot
be found in the base image or the planned overlay under `/usr/lib`,
`/usr/local/lib` (or their explicit relative/absolute
path). Missing libraries are printed as warnings and do not block composition.
Dependency reporting is best-effort; files larger than 64 MiB skip dynamic
scanning (headers are still validated), and loader `RPATH`/`RUNPATH` rules and
`dlopen()` targets are not evaluated. Preview warnings do not prove runtime
loading.

## Shared libraries

Place `.so` files at their exact target paths, for example
`overlay/usr/lib/libfoo.so.1` or `overlay/opt/myapp/lib/libbar.so`. Prefer
standard loader directories. For a non-standard directory, set the executable's
`DT_RUNPATH` to that directory or launch it with `LD_LIBRARY_PATH`. Preserve
the SONAME filename and version symlinks, and include transitive dependencies
not present in the base image. See
[application workflow rules](application-workflow.md#shared-libraries-in-overlays).

## Space accounting

Before writing, the planner estimates additional UFS bytes (fragment-rounded
file data, directory blocks, long symlink data) and inodes, subtracting blocks
already held by replaced regular files. If the estimate exceeds the root
filesystem's `StatFs` free blocks/inodes, preview and compose report required
bytes, available bytes, shortage bytes and inode counts, and exit with code 5.
Automatic filesystem resizing is intentionally not implemented.

## Example

See [`examples/overlay`](../examples/overlay) and the
[tutorial](../examples/README.md). The tutorial cross-builds a normal Rust
program, stages it as `/usr/bin/raven-demo` (an AArch64 executable), installs
`/etc/raven-demo.conf`, `/usr/share/raven-demo/message.txt` and a symlink.
Empty directories are supported by the same mapping (tested in the composition
suite).


## Removal manifests and deletion markers

An overlay root may contain `.raven-overlay.toml` version 1. Declared removals
apply before that layer's additions, are excluded from guest files, and are
validated strictly (absolute paths only, no traversal, no root deletion, no
type mismatches). Plain directory overlays need no manifest. See
[composition.md](composition.md) for the example and CLI `--delete` support.
The preview marker `-` / `Deleted` represents an existing guest path removed
from the effective filesystem; interactive deletions and exported manifests
produce the same plan and diff. Guest deletion removes filesystem entries and
is not media sanitisation.
