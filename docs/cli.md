<!-- SPDX-License-Identifier: BSD-3-Clause -->
# CLI reference

`raven-flash` accepts global `--verbose`, `--ascii` and `--unicode` flags.
Inspection, preview and composition are non-interactive and suitable for CI.
Physical flashing is available only through the interactive TUI.

```text
raven-flash
raven-flash IMAGE [--overlay DIRECTORY ...]
raven-flash list [--verbose]
raven-flash verify IMAGE [--verbose]
raven-flash inspect IMAGE [--verbose]
raven-flash preview IMAGE [--overlay DIRECTORY ...] [--delete GUEST_PATH ...]
raven-flash compose IMAGE [--overlay DIRECTORY ...] [--delete GUEST_PATH ...] --output OUTPUT
```

## Commands

### `raven-flash`

Launches the full-screen TUI. An interactive terminal is required; otherwise the
command exits with code 2 and suggests the non-interactive commands.

### `raven-flash IMAGE [--overlay DIRECTORY ...]`

Launches the TUI with the base image and optional ordered overlays preselected.
There is no positional destination: the user selects a card and confirms its
exact path in the TUI.

### `raven-flash list [--verbose]`

Lists eligible removable SD devices as path, manufacturer/model and decimal
capacity. `--verbose` prints refusal diagnostics and device details. Discovery
never opens ineligible devices for signatures and never selects a destination.
With no eligible card the command prints `No eligible removable SD cards.` and
exits 0.

### `raven-flash inspect IMAGE [--verbose]`

Structurally validates and displays, where available: OS name/version, image
profile, platform, metadata architecture, ELF architecture derived from the
image, embedded kernel revision, size, SHA-256, GPT layout, FAT boot summary,
UFS root capacity/free space, checksum/manifest status and the explicit
provenance statement.

Inspection does not modify the image and does not run the full UFS fsck.
Structural errors exit 3.

### `raven-flash verify IMAGE [--verbose]`

Runs structural validation, checks existing sidecars for mismatches and runs a
read-only UFS filesystem check. Missing sidecars are reported as structural
success with an unverified warning; malformed or mismatching sidecars fail with
exit 3. Sidecars are unsigned consistency records, not authenticated provenance.

### `raven-flash preview IMAGE [--overlay DIR ...] [--delete PATH ...]`

Scans the overlay directories without writing and prints every target path with
its classification:

```text
+ /usr/bin/raven-demo        482 KiB  Added
~ /etc/raven-demo.conf                   Replaced
= /usr/share/raven-demo                  Unchanged
! /usr                                     Conflicting
x /usr/bin/socket                          Invalid
```

It also reports totals, UFS capacity/available/estimated required bytes,
remaining space or the byte/inode shortage, the derived target ELF
architecture, warnings and missing dynamic libraries. Exit codes:

- 0: plan is valid and fits (warnings/missing libraries are non-blocking).
- 3: image structural failure.
- 4: overlay scan failure, conflict or invalid entry.
- 5: insufficient UFS space.

### `raven-flash compose IMAGE --overlay DIR [...] --output OUTPUT`

Creates a customised image without flashing. `--delete /absolute/guest/path`
stages final guest removals, including deletion-only compositions. Repeated `--overlay` arguments
are applied in order. The base image is never modified. The output and its
sidecars are created only after copy, UFS mutation, fsck, read-back verification
and GPT/FAT immutability checks succeed, then published atomically:

- `OUTPUT` — complete image, mode 0644.
- `<image>.sha256` — SHA-256 of the output.
- `<image>.manifest.json` (stem-based) — developer-modified metadata with the
  partition layout and `base_sha256`.

Output or sidecar paths that already exist are refused. Use `--verbose` for
periodic progress lines on stderr. Exit codes:

| Code | Meaning |
| ---: | --- |
| 0 | success |
| 1 | general I/O or composition failure (including existing output) |
| 2 | usage error / interactive terminal required |
| 3 | image structural validation failure |
| 4 | overlay error, conflict or invalid entry |
| 5 | insufficient UFS or host disk space |
| 6 | device discovery failure (`list`) |

Cancellation/interruption never publishes a partial image as successful.

## TUI controls

When launched without arguments, the dashboard offers the newest SDK copy
in the current directory or its `examples/` folder. Press **Enter** on
**Open saved image** to verify it and choose a destination. To use another
file, choose **Open image (original or customised)**.

After **Save customised image**, the dialog shows the saved filename and full
location. The verified copy is selected automatically on the Flash tab without
reapplying overlays and without starting a write.
**Esc** keeps the original editing session; **s** on the dashboard reopens the
last saved copy in this session. Use Up/Down to scroll long results.

On later launches, the image browser marks SDK copies with `[Custom]` based
on their manifest. Opening the file verifies its contents and sidecars. For
**Flash as-is**, select the destination with Enter. Focus moves to **Flash saved
image**. The current helper confirmation requires typing the exact device path once; single-action cutover remains blocked pending the documented independent consent review. After
verification, Enter or Esc closes the result. Opening another image preserves
an explicit selection only when the entire card inventory still matches.

- `Tab` / `Shift-Tab` — move focus between visible controls on the active tab.
- `Left` / `Right` — switch between Flash and Customise tabs outside editors.
- `Arrow keys` — navigate sections, actions, browser entries and preview rows.
- `Enter` — open/activate; on Destinations it selects one card explicitly (no
  default selection exists).
- `Esc` — back, cancel or dismiss; empty `Enter` or `Esc` during device
  confirmation changes nothing.
- `F1` — help. `v` — scrollable diagnostics. On the dashboard `r` unmounts
  eligible desktop mounts on the selected or sole matching SD card and
  refreshes the list. In the browser it only reloads the directory.
  `q` — quit (Yes/No confirmation, default
  No) when no write is active.
- Browser: `p` enters a direct path, `Left`/`Backspace` goes to the parent,
  `r` re-reads only the opened directory. Directories are never scanned
  recursively or automatically.
- Confirmation: type the exact device path shown for the selected card and
  press Enter; wrong paths remain in the dialog with an inline error. `Esc` or
  empty Enter cancels. There is no force mode and no default confirmation.
- Progress: `Esc` cancels before writing starts; once writing, flushing or
  read-back begins, cancellation is refused for card safety.
