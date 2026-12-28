#!/bin/sh
# SPDX-License-Identifier: BSD-3-Clause
set -eu
fail() { echo "setup: $*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }
[ "$(uname -sm)" = 'Linux x86_64' ] || fail 'Requires x86_64 GNU/Linux.'

host_ready() {
    have tar && have gzip && have sha256sum && have readelf && have cc &&
        printf 'int main(void){return 0;}\n' | cc -x c - -lblkid -o /dev/null 2>/dev/null
}
if ! host_ready; then
    if have apt-get; then
        set -- apt-get install build-essential libblkid-dev tar gzip binutils coreutils
    elif have dnf; then
        set -- dnf install gcc glibc-devel libblkid-devel tar gzip binutils coreutils
    else
        fail 'Install cc, libc and libblkid development files, tar, gzip, binutils and coreutils.'
    fi
    [ -t 0 ] || fail "Missing prerequisites. Run: sudo $*"
    printf 'Install missing host prerequisites with %s? [y/N] ' "$*"
    read -r answer
    case $answer in y|Y|yes) ;; *) fail "Run: sudo $*" ;; esac
    if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi
    host_ready || fail 'Host compiler cannot link with -lblkid.'
fi

umask 077
mkdir -p "$SDK_HOME"
home=$(realpath "$SDK_HOME")
current=$home/current
verify() (
    prefix=$1
    [ -x "$prefix/bin/cargo" ] && [ -x "$prefix/bin/rustc" ] || exit 1
    probe=$(mktemp -d "$home/check.XXXXXX") || exit 1
    printf 'raven-sdk:check\n' > "$probe/.raven-sdk-owned" || exit 1
    cd "$probe" || exit 1
    mkdir src || exit 1
    printf '[package]\nname="sdk-probe"\nversion="0.1.0"\nedition="2024"\n[workspace]\n' > Cargo.toml || exit 1
    printf 'fn main() { println!("RavenBSD"); }\n' > src/main.rs || exit 1
    for arch in aarch64 x86_64; do
        target=$arch-unknown-ravenbsd
        usr=$prefix/lib/rustlib/$target/sysroot/usr
        for file in include/stdio.h lib/libc.so.1 lib/Scrt1.o libexec/ld-elf.so.1; do
            [ -s "$usr/$file" ] || exit 1
        done
        env -i HOME="$probe" PATH=/usr/bin:/bin LC_ALL=C "$prefix/bin/cargo" \
            build --quiet --offline --release --target "$target" || exit 1
        case $arch in
            aarch64) machine=AArch64 ;;
            x86_64) machine='Advanced Micro Devices X86-64' ;;
        esac
        LC_ALL=C readelf -Whld "target/$target/release/sdk-probe" > "$arch.elf" || exit 1
        grep -Eq "Machine: +$machine$" "$arch.elf" &&
        grep -Fq 'Requesting program interpreter: /usr/libexec/ld-elf.so.1]' "$arch.elf" &&
            grep -Eq 'NEEDED.*\[libc\.so\.1\]' "$arch.elf" &&
            grep -Eq 'FLAGS_1.*PIE' "$arch.elf" || exit 1
        if grep -q TEXTREL "$arch.elf"; then exit 1; fi
    done
)
ready() {
    # Reuse an installation only while all files still match the tested tree.
    for tool in bin/cargo bin/rustc libexec/cargo \
        lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld \
        lib/rustlib/aarch64-unknown-ravenbsd/bin/raven-ld \
        lib/rustlib/x86_64-unknown-ravenbsd/bin/raven-ld; do
        [ -x "$current/$tool" ] || return 1
    done
    (cd "$current" && sha256sum --quiet -c .files)
}
archive=${TOOLCHAIN:-}
if [ -z "$archive" ] && [ -f "$current/.files" ] && ready; then
    echo "SDK ready: $current"
    exit 0
fi
if [ -z "$archive" ] && [ -r "$current/.archive" ]; then
    archive=$(cat "$current/.archive")
    [ -f "$archive" ] || archive=
fi
if [ -z "$archive" ]; then
    set -- ./raven-toolchain-*.tgz
    if [ "$#" = 1 ] && [ -f "$1" ]; then
        archive=$1
    else
        [ -t 0 ] || fail 'Run make setup TOOLCHAIN=/path/to/raven-toolchain.tgz'
        printf 'Path to trusted RavenBSD toolchain (.tgz): '
        IFS= read -r archive
        case $archive in '~/'*) archive=$HOME/${archive#*/} ;; esac
    fi
fi
[ -f "$archive" ] || fail "Archive not found: $archive"
archive=$(realpath "$archive")
digest=$(sha256sum < "$archive")
if [ -n "${TOOLCHAIN:-}" ] && [ -f "$current/.files" ] && [ "$(cat "$current/.digest")" = "$digest" ] && ready; then
    echo "SDK ready: $current"
    exit 0
fi
prefix=$(mktemp -d "$home/toolchain.XXXXXX")
printf 'raven-sdk:toolchain\n' > "$prefix/.raven-sdk-owned"
tar --no-same-owner -xzf "$archive" -C "$prefix" || fail 'Cannot extract toolchain.'
verify "$prefix" || fail 'Archive must include working RavenBSD Cargo, both application sysroots and linker drivers.'
printf '%s\n' "$archive" > "$prefix/.archive"
printf '%s\n' "$digest" > "$prefix/.digest"
(cd "$prefix" && find . -type f ! -name .files -exec sha256sum -- {} + > .files)
ln -s "$prefix" "$prefix.active"
mv -T "$prefix.active" "$current"
echo "SDK ready: $current"
