#!/bin/sh
# SPDX-License-Identifier: BSD-3-Clause
# Read-only post-install checks. Staged packages do not belong on the host PATH.
set -eu
bindir=${1:?missing binary directory}
stage=${2:-}
failed=0
for name in raven-sdk raven-flash; do
    expected=$stage$bindir/$name
    if [ ! -f "$expected" ] || [ ! -x "$expected" ]; then
        printf 'install: missing or non-executable: %s\n' "$expected" >&2
        failed=1
        continue
    fi
    [ -z "$stage" ] || continue
    found=$(command -v "$name" || :)
    if [ -z "$found" ]; then
        printf 'install: %s exists but is not on PATH\n' "$expected" >&2
        failed=1
    elif [ ! "$found" -ef "$expected" ]; then
        printf 'install: %s resolves to %s; expected %s\n' "$name" "$found" "$expected" >&2
        failed=1
    elif ! "$expected" --help >/dev/null; then
        printf 'install: %s failed to start\n' "$expected" >&2
        failed=1
    fi
done
[ "$failed" -eq 0 ] || exit 1
if [ -n "$stage" ]; then
    printf 'Staged raven-sdk and raven-flash in %s\n' "$stage$bindir"
else
    printf '✓ %-12s %s\n' raven-sdk "$bindir/raven-sdk" raven-flash "$bindir/raven-flash"
fi
