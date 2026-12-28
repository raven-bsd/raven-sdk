<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Application build, overlay and runtime rules

## Boundaries

- **Cargo builds applications.** A build command compiles a binary and writes
  it under `target/`. It does not create an overlay, image, archive or package.
- **Overlay preparation is separate.** An overlay is an ordinary directory
  whose relative paths map directly to absolute target paths. The SDK does not
  infer an overlay from a Cargo project.
- **`raven-flash` is generic.** It composes base images with explicit overlays,
  verifies them, saves copies and flashes confirmed removable media. It must
  not contain demo-specific or Cargo-specific actions.
- **Original images are never modified.** Composition always writes a separate
  output image and sidecars.
- **No binary-rewriting workarounds.** Do not post-process linked ELF files to
  hide linker flags such as `TEXTREL`. If the toolchain emits an invalid ELF,
  fix the toolchain, target specification or link flags and verify the output
  directly.

## Shared libraries in overlays

Place a shared library at the exact target path where it must exist:

```text
overlay/usr/bin/myapp
overlay/usr/lib/libfoo.so.1
overlay/opt/myapp/lib/libbar.so
```

Rules for `.so` files:

- Prefer standard loader directories such as `/usr/lib` when the application
  has no reason to use another location.
- If a library lives in a non-standard directory, the executable must set
  `DT_RUNPATH` (or `DT_RPATH`) to that directory, or be launched with
  `LD_LIBRARY_PATH` set to it. RavenBSD's loader supports RPATH/RUNPATH and
  `LD_LIBRARY_PATH`.
- Copy the SONAME filename and any version symlinks exactly as the runtime
  loader expects them.
- Include transitive library dependencies that are not already present in the
  base image.
- Libraries opened dynamically with `dlopen()` cannot be discovered by static
  `DT_NEEDED` scanning. They still must exist at the path the application uses.

Overlay preview checks ELF architecture and reports missing `DT_NEEDED`
libraries found under `/lib`, `/usr/lib`, `/lib64`, `/usr/lib64`,
`/usr/local/lib`, or explicit path names. It does **not** currently evaluate
RPATH/RUNPATH or `dlopen()` paths, and missing-library warnings do not block
composition. Static preview therefore does not prove that an application will
start.

## Runtime testing before imaging

A RavenBSD AArch64 executable cannot run directly on a Linux x86_64 host.
QEMU user mode emulates Linux system calls, not RavenBSD. Static ELF and overlay
checks are not runtime proof.

Actual execution requires a RavenBSD AArch64 runtime:

- **Disposable hardware test:** compose the overlay into a separate image copy,
  write that copy to a spare SD card, boot the Pi 4 and run the application.
  Neither the original image nor the original card is modified.
- **Disposable QEMU test:** boot a QEMU-compatible AArch64 RavenBSD `virt`
  image, place the exact overlay contents in a temporary root filesystem, run
  the application, and collect its output and exit status. The release Pi 4
  image cannot be used for this: it contains Raspberry Pi firmware and
  `kernel8.img`, whereas QEMU `virt` requires a UEFI/generic boot image.

The SDK does not currently include a QEMU runtime-test runner. Such a runner is
a separate generic facility, not a demo action in `raven-flash`, and requires
a separately supplied QEMU-bootable RavenBSD AArch64 test image.
