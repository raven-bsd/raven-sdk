<!-- SPDX-License-Identifier: BSD-3-Clause -->
# RavenBSD SDK tutorial: a normal Rust program in a custom image

This tutorial builds a normal `std` Rust program, cross-compiles it for
RavenBSD, places it in an overlay, composes a **new copy** of an existing
RavenBSD image, and flashes that copy to an SD card through the protected
`raven-flash` TUI.

The original image and its sidecars are never modified. No prebuilt binary is
stored in this repository: `tutorial/build-overlay.sh` produces the binary from
`tutorial/demo-app` and stages it in `tutorial/overlay`.

```text
tutorial/
├── demo-app/                  normal Rust program (std, no crates.io dependencies)
│   ├── Cargo.toml
│   ├── Cargo.lock
│   └── src/main.rs
├── overlay/                   ordinary host directory -> target filesystem paths
│   ├── etc/raven-demo.conf
│   ├── usr/share/raven-demo/message.txt
│   └── usr/bin/               generated binary + symlink staged here
├── build-overlay.sh           cross-compile + patch + stage into overlay
└── tools/patch-textrel/       host helper for the precompiled aarch64 std textrel
```

## Prerequisites

From the `raven-sdk` repository root:

- Build the SDK: `make release` (and install `target/release/raven-flash` or use
  `./target/release/raven-flash`).
- A RavenBSD development toolchain with the patched `+ravenbsd` Rust toolchain
  (`aarch64-unknown-ravenbsd` target) and a built AArch64 libc sysroot. The
  cross-build script expects `RAVENBSD_ROOT` (default: sibling `../ravenbsd`)
  to contain:
  - `build/aarch64/Scrt1.o`
  - `build/aarch64/sysroot/lib/libc.so.1` and `build/aarch64/sysroot/usr/lib`
  - `userland/linker/rust-lld-dynamic.sh`
- An existing RavenBSD image (for example a downloaded release image) with its
  `.sha256` and `.manifest.json` sidecars.
- An SD card and card reader are only needed for step 6. The tutorial never
  touches a physical device until you explicitly select and confirm it in the
  TUI.

The SDK executable itself remains standalone; the cross toolchain is only used
in step 2 to produce the demo application binary.

## 1. A normal Rust program

`tutorial/demo-app` is an ordinary Rust binary crate using only `std`:

```rust
use std::env;
use std::fs;
use std::process::ExitCode;

const CONFIG_PATH: &str = "/etc/raven-demo.conf";
const DATA_PATH: &str = "/usr/share/raven-demo/message.txt";

fn parse_config(text: &str) -> (String, String) {
    let mut greeting = String::from("Hello from RavenBSD");
    let mut mode = String::from("default");
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"').to_owned();
        match key.trim() {
            "RAVEN_DEMO_GREETING" | "greeting" => greeting = value,
            "RAVEN_DEMO_MODE" | "mode" => mode = value,
            _ => {}
        }
    }
    (greeting, mode)
}

fn main() -> ExitCode {
    let name = env::args().skip(1).next().unwrap_or_else(|| "RavenBSD".into());
    let config = match fs::read_to_string(CONFIG_PATH) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("raven-demo: cannot read {CONFIG_PATH}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let message = match fs::read_to_string(DATA_PATH) {
        Ok(message) => message,
        Err(error) => {
            eprintln!("raven-demo: cannot read {DATA_PATH}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let (greeting, mode) = parse_config(&config);
    println!("{greeting}, {name}!");
    println!("mode: {mode}");
    print!("{message}");
    ExitCode::SUCCESS
}
```

See [`demo-app/src/main.rs`](demo-app/src/main.rs) for the full program. It uses
`std::env`, `std::fs`, `std::process::ExitCode` and standard printing; there
are no external crates and no platform-specific `unsafe` code.

## 2. Cross-compile to RavenBSD

Run the build script from the SDK repository root:

```sh
./tutorial/build-overlay.sh
# or point at another RavenBSD checkout with a built aarch64 sysroot:
RAVENBSD_ROOT=/path/to/ravenbsd ./tutorial/build-overlay.sh
```

What the script does:

1. Runs `cargo +ravenbsd build --locked --release --target
   aarch64-unknown-ravenbsd` for `tutorial/demo-app`.
2. Links a dynamic PIE against RavenBSD's libc using the same flags as
   RavenBSD's own dynamic userland builds:
   - `-C target-feature=-crt-static`, `-C relocation-model=pic`;
   - startup object `build/aarch64/Scrt1.o`;
   - linker wrapper `userland/linker/rust-lld-dynamic.sh`;
   - dynamic linker `/usr/libexec/ld-elf.so.1`, image base `0x400000`,
     4 KiB page alignment, `-lc` and the sysroot library paths.
3. Patches the binary with `tutorial/tools/patch-textrel`. The current
   precompiled AArch64 Rust `std` carries text relocations; RavenBSD's loader
   rejects `DF_TEXTREL`. The helper applies the same rewrite as RavenBSD's
   build tooling (clears `DT_TEXTREL`/`DF_TEXTREL` and makes the affected
   read-only load segment writable). If the toolchain later ships PIC `std`,
   the helper reports that no textrel flag is present.
4. Installs the result as `tutorial/overlay/usr/bin/raven-demo` with mode 0755.

Verify the produced executable:

```sh
file tutorial/overlay/usr/bin/raven-demo
readelf -h tutorial/overlay/usr/bin/raven-demo | grep -E 'Class|Type|Machine'
readelf -l tutorial/overlay/usr/bin/raven-demo | grep INTERP
readelf -d tutorial/overlay/usr/bin/raven-demo | grep -E 'NEEDED|TEXTREL|FLAGS'
```

Expected shape:

```text
tutorial/overlay/usr/bin/raven-demo: ELF 64-bit LSB pie executable, ARM aarch64,
  dynamically linked, interpreter /usr/libexec/ld-elf.so.1, stripped
Class:   ELF64
Type:    DYN (Position-Independent Executable file)
Machine: AArch64
NEEDED:  Shared library: [libc.so.1]
```

There must be no `TEXTREL` entry after the patch. The cross-build output lives
under `tutorial/build/` and is ignored by Git.

## 3. Put it into an overlay

`tutorial/overlay` is an ordinary directory whose relative paths map to
absolute paths in the target root filesystem:

```text
tutorial/overlay/etc/raven-demo.conf                -> /etc/raven-demo.conf
tutorial/overlay/usr/share/raven-demo/message.txt   -> /usr/share/raven-demo/message.txt
tutorial/overlay/usr/bin/raven-demo                 -> /usr/bin/raven-demo (generated, 0755)
tutorial/overlay/usr/bin/raven-demo-message         -> /usr/bin/raven-demo-message (symlink)
```

The overlay is plain host data. Ownership in the target defaults to
`root:wheel` (0:0); the executable bit and file mode are preserved. Symlink
targets are stored as target symlinks and never followed on the host.

## 4. Take an existing image

Keep the base image and its two sidecars together. Pick an existing image path
and record its original digest:

```sh
IMAGE=/path/to/ravenbsd-rpi4-0.1-release.img
sha256sum "$IMAGE"
./target/release/raven-flash inspect "$IMAGE"
./target/release/raven-flash verify "$IMAGE"
```

Preview the overlay without writing anything:

```sh
./target/release/raven-flash preview "$IMAGE" --overlay tutorial/overlay
```

The TUI equivalent is:

```sh
./target/release/raven-flash "$IMAGE" --overlay tutorial/overlay
```

The preview should list the new files under `/etc`, `/usr/bin` and
`/usr/share/raven-demo` as `+ Added`, existing directories as `= Unchanged`,
the derived target ELF architecture as `aarch64`, and the estimated UFS space.
It does not modify the image.

## 5. Modify it and make a copy (never destroy the original)

Composition always writes a separate output path and refuses to overwrite
existing files:

```sh
mkdir -p tutorial/output
./target/release/raven-flash compose "$IMAGE" \
    --overlay tutorial/overlay \
    --output tutorial/output/ravenbsd-raven-demo.img
```

The output directory is ignored by Git. The command:

- copies the base image to a temporary file in the output directory;
- applies the overlay to the UFS root slice only;
- runs UFS fsck, full read-back verification of contents/ownership/mode,
  GPT boundary checks and a byte comparison of the FAT boot partition;
- publishes the new image atomically with developer-modified metadata:
  `tutorial/output/ravenbsd-raven-demo.img`,
  `ravenbsd-raven-demo.img.sha256`,
  `ravenbsd-raven-demo.manifest.json`.

Confirm the original was not touched and the copy is valid:

```sh
sha256sum "$IMAGE"                       # same digest as before compose
./target/release/raven-flash verify tutorial/output/ravenbsd-raven-demo.img
./target/release/raven-flash inspect tutorial/output/ravenbsd-raven-demo.img
```

The output is classified `developer-modified image`, not as an official
release. Both official and developer sidecars are unsigned consistency
records; they do not authenticate the distributor.

## 6. Place it on the SD card

**Writing erases the selected card. Back up the card first.** The tutorial
never writes to a physical device automatically; do this step explicitly with
the card inserted:

```sh
./target/release/raven-flash tutorial/output/ravenbsd-raven-demo.img
```

In the full-screen TUI:

1. `Tab` to **Destinations**; use arrows to highlight the card. The card shows
   its device path, manufacturer/model, capacity, transport and relevant
   mounted partitions. No destination is selected by default.
2. Press `Enter` on the card to select it.
3. `Tab` to **Actions**, highlight **Flash to /dev/...** and press `Enter`.
   Review the card summary and the warning:
   `Writing will erase the selected card.`
4. Type the **exact** device path shown (for example `/dev/sdc`) and press
   `Enter`. Empty `Enter` or `Esc` cancels without changing anything; a wrong
   path stays in the dialog with an inline error.
5. Watch the stages: preparing image, applying overlay, verifying image,
   unmounting eligible card partitions, revalidating destination, writing,
   flushing, full read-back verification, completion. Progress shows percentage,
   transferred bytes, speed and ETA. Errors and completion remain visible until
   dismissed; after a failure during writing, treat the card as incomplete.
6. Remove the card safely, insert it into the board and boot. At the shell run:

   ```sh
   /usr/bin/raven-demo
   ```

   It reads `/etc/raven-demo.conf` and `/usr/share/raven-demo/message.txt` and
   prints the greeting, mode and message from the overlay.

If you integrate with the RavenBSD repository's external-flasher Makefile
integration, the same image can be launched with:

```sh
make flash IMAGE=/absolute/path/to/tutorial/output/ravenbsd-raven-demo.img
```

There is no force mode and no non-interactive physical write command.
`raven-flash list` (or `make flash VERBOSE=1`) shows device refusal reasons if
your card is not offered.

## Clean-up

Generated files are ignored and safe to remove at any time:

```sh
rm -rf tutorial/build tutorial/output
rm -f tutorial/overlay/usr/bin/raven-demo
```

Keep `tutorial/overlay/usr/bin/raven-demo-message` (a tracked symlink) and the
tracked configuration/data files.
