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
There is no positional destination or direct destination flag: the user selects
one card in the TUI, then presses the displayed Flash action once.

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

Raven Flash uses a split Glamour dashboard: the **Flash** pane on the left and
the **Customise** pane on the right are both visible at once, separated by a
vertical divider. Startup focuses the Browse button on the Image section. The
Image browser lists recent images and the current directory, hides sidecars,
and remembers independent image, overlay and output directories. Discovery is
automatic and passive; there is no manual refresh key or button. At startup a
newest local SDK copy is shown in the Image section and can be reopened with
`s`. On narrow terminals the two panes stack vertically.

In the **Flash** pane, Tab/Shift-Tab reaches Browse, Destination and the
path-labelled Flash control from either pane. Arrow keys preview the highlighted
destination without selecting it; Enter explicitly selects one destination and
focuses Flash when the image and capacity are ready. The warning and exact device path are shown together. On
the focused Flash action, a single fresh Enter is observed directly by the
privileged helper while the TUI is frozen on the rendered warning; queued
repeats are flushed, Escape cancels and navigation keys are forwarded without a
write. No typed device path or second confirmation prompt is used. The
destination and immutable image snapshot are bound to the activation, rechecked
after the snapshot, and all written bytes are read back before the dedicated
result screen offers Done, Flash another or Quit. Flash another keeps the
verified image, clears the destination and requires a fresh explicit selection.
Save-only results report the saved location and never show card-removal advice.

In the **Customise** pane, Up/Down selects an overlay row with a light
highlight; Enter grabs it with a bright highlight so Up/Down reorders it, Esc
accepts the new position and returns to the light selection, and Del removes
the selected overlay. Adding the same canonical overlay directory twice is
refused with a notice and does not change the list or replan. The buttons bar
contains only Add and Preview when not reordering; while reordering it is
replaced by a compact single-line hint (`↑↓ move  Esc confirm  Del delete`).
Overlay rows show compact ellipsised directory basenames separated from the
Changes column. The Image filesystem summary expands to fit every warning and
missing-library line instead of clipping them. View/Change and Save actions use
the same solid marmalade/rtop button style as the modal Yes/No controls. Saving
publishes a new non-colliding output name such as `demo-custom.img` or
`demo-custom-2.img`, verifies the bytes and sidecars, clears only the applied
draft and selects the copy on Flash without replaying overlays. `f` opens the
effective image filesystem popup (`Del` stages reversible deletions, `u` undoes
them, `d` opens changes, `e` exports a final removal manifest). `d` opens the searchable changes popup with All, Added, Modified,
Deleted and Conflicts tabs; Enter on a change shows a bounded unified text diff
or binary metadata. `i` opens image details or the selected destination's
read-only media inspector (Overview, Partitions, Files); in Files, Up/Down
select an entry, Enter opens a directory or bounded file preview, Backspace
returns to the parent/listing, and `[`/`]` switches partitions for the captured
snapshot without mounting media.

- `Tab` / `Shift+Tab` — move focus across the visible controls in both panes.
- `Arrow keys` — navigate lists, cards and scrollable details.
- `Enter` — activate the focused control; on Destination it explicitly selects
  one card (there is no default selection); on the overlay list it grabs the
  selected row for Up/Down repositioning.
- `Del` — removes the selected overlay when the overlay list is focused; inside
  the filesystem popup it stages a reversible guest deletion.
- `Esc` — back, cancel, dismiss or Done; on the overlay list in reorder mode it
  accepts the new position and returns to light selection. Popup closing keys
  never leak to an underlying destructive action. Escape during the armed Flash
  activation cancels before writing.
- `F1` — contextual help. `v` — scrollable diagnostics. `q` — quit when no
  write is active.
- Browser: `p` edits a direct path, `~` opens home, `Ctrl+U` clears the path,
  `Left`/`Backspace` goes to the parent, Esc cancels; `r` reloads only the
  opened directory. No automatic device scan happens from the browser.
- Confirmation: after selecting a card, press the displayed Flash action once.
  The privileged helper independently reads that fresh terminal Enter while the
  warning is displayed; no typed path, repeated prompt, force mode or default
  confirmation exists. Auth refusal, cancellation, disconnect and repeat keys
  never authorize a write.
- Progress: `Esc` cancels only before writing starts; once writing, flushing or
  read-back begins, cancellation is refused for card safety. Measured synced
  batches, rate, ETA and elapsed time are shown; unknown rates hide ETA.
- Result: default is Done (`Enter`/`Esc`). `Left`/`Right` selects Flash another
  when available; `q` quits. Safe removal appears only after complete read-back
  and helper release.
