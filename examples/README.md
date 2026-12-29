<!-- SPDX-License-Identifier: BSD-3-Clause -->
# Put a Rust application on a Pi 4 image

Run these five steps from the SDK checkout. Keep the release image and its
sidecars together. The [example program](demo-app/src/main.rs) reads the
configuration and message supplied in [overlay](overlay).

## 1. Set up the SDK

```sh
make setup
```

Enter the path to your trusted RavenBSD toolchain `.tgz` when prompted.

## 2. Install the commands

```sh
make install
```

The installer checks both commands and prints their paths on success.

## 3. Build the application

```sh
raven-sdk build examples/demo-app
```

## 4. Add the executable to the overlay

```sh
cp examples/demo-app/target/aarch64-unknown-ravenbsd/release/raven-demo examples/overlay/usr/bin/
```

Add your own files under `etc`, `usr/lib` or `usr/share` in the overlay.

## 5. Save a copy and flash it

```sh
raven-flash /path/to/ravenbsd-rpi4-0.1-release.img --overlay examples/overlay
```

Preview the changes, set a new output path such as `demo.img`, and save the
verified image. The original image and sidecars stay unchanged. The verified
copy is selected automatically in the **Flash** pane and already includes the
overlay. On a later launch, look for the `Customised` entry in the image browser. Select the
SD card and press the displayed Flash action once; a fresh warning with the
exact path is shown and the privileged helper independently observes that
activation. **Writing erases that card.** Wait for read-back verification before
removing it. Boot the Pi and run `/usr/bin/raven-demo`.
