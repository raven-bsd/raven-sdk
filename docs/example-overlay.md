<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Example application overlay

`examples/overlay` is a working overlay for a small application called `raven-demo`.
It maps directly into the target root filesystem:

```text
examples/overlay/usr/bin/raven-demo                  -> /usr/bin/raven-demo (executable, #!/usr/bin/sh)
examples/overlay/usr/bin/raven-demo-message          -> /usr/bin/raven-demo-message (symlink)
examples/overlay/etc/raven-demo.conf                 -> /etc/raven-demo.conf
examples/overlay/usr/share/raven-demo/message.txt    -> /usr/share/raven-demo/message.txt
```

The executable script uses RavenBSD's native `#!/usr/bin/sh` shebang, reads its
configuration and data file, and runs unchanged inside the customised image.
File permissions are preserved (the script is executable), ownership becomes
`root:wheel` (0:0), and the symlink stays a target-filesystem symlink whose
target is never followed on the host.

## Try it

```sh
# Read-only preview of changes to an official release image.
raven-flash preview /path/to/ravenbsd-rpi4-0.1-release.img \
    --overlay examples/overlay

# Build a customised image (base remains unchanged).
raven-flash compose /path/to/ravenbsd-rpi4-0.1-release.img \
    --overlay examples/overlay \
    --output /tmp/ravenbsd-raven-demo.img

# Verify and inspect the result; it is marked developer-modified.
raven-flash verify /tmp/ravenbsd-raven-demo.img
raven-flash inspect /tmp/ravenbsd-raven-demo.img

# Or launch the TUI with both preselected and browse the preview.
raven-flash /path/to/ravenbsd-rpi4-0.1-release.img --overlay examples/overlay
```

Inside the booted customised image, `/usr/bin/raven-demo` should print the greeting,
the data message and the configured mode.

## Combining overlays

Overlays are ordered: later `--overlay` directories override files at the same
path from earlier ones. For example:

```sh
raven-flash compose base.img \
    --overlay examples/overlay \
    --overlay ./site-config \
    --output /tmp/custom.img
```

`site-config/etc/raven-demo.conf` would replace the example configuration, while
unchanged entries from the example overlay remain in effect.
