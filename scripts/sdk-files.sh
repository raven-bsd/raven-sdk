#!/usr/bin/env bash
# SPDX-License-Identifier: BSD-3-Clause
# Only manage fixed command names and directories allocated by setup.sh.
set -euo pipefail
action=${1:?expected install or uninstall}
bindir=${2:?missing binary directory}
stage=${3:-}
preview=${4:-0}
fail() { printf '%s: %s\n' "$action" "$*" >&2; exit 1; }
[[ $action == install || $action == uninstall ]] || fail 'unknown operation'
[[ $preview == 0 || $preview == 1 ]] || fail 'DRY_RUN must be 0 or 1'
bin=$(realpath -m -- "$stage$bindir")
if [[ -n $stage ]]; then
    base=$(realpath -m -- "$stage")
    [[ $base != / && $bin == "$base/"* ]] || fail 'BINDIR escapes DESTDIR'
fi
[[ $bin != / ]] || fail 'refusing the filesystem root'
receipt=$bin/.raven-sdk.sha256
names=(raven-sdk raven-flash)
sources=(scripts/raven-sdk target/release/raven-flash)
if [[ -e $receipt || -L $receipt ]]; then
    [[ -f $receipt && ! -L $receipt ]] || fail "invalid receipt: $receipt"
    mapfile -t lines < "$receipt"
    [[ ${#lines[@]} == 2 && ${lines[0]} =~ ^[0-9a-f]{64}'  raven-sdk'$ &&
       ${lines[1]} =~ ^[0-9a-f]{64}'  raven-flash'$ ]] || fail "invalid receipt: $receipt"
fi

# Check both destinations before changing either. Before receipts existed,
# only adopt an executable identical to the one in this checkout.
for i in "${!names[@]}"; do
    file=$bin/${names[i]}
    [[ -e $file || -L $file ]] || continue
    [[ -f $file && ! -L $file ]] || fail "refusing unexpected file: $file"
    [[ ! $file -ef ${sources[i]} ]] || fail "destination is the SDK source: $file"
    if ! cmp -s -- "${sources[i]}" "$file"; then
        hash=$(sha256sum < "$file")
        [[ -f $receipt && ${lines[i]:-} == "${hash%% *}  ${names[i]}" ]] ||
            fail "unrecognised or locally modified command: $file"
    fi
done

if [[ $action == install ]]; then
    install -d -- "$bin"
    for i in "${!names[@]}"; do
        install -C -m 0755 -- "${sources[i]}" "$bin/${names[i]}"
    done
    hashes=$(cd "$bin" && sha256sum -- "${names[@]}")
    if [[ ! -f $receipt || $(<"$receipt") != "$hashes" ]]; then
        tmp=$(mktemp "$bin/.raven-sdk.sha256.XXXXXX")
        printf '%s\n' "$hashes" > "$tmp"
        mv -T -- "$tmp" "$receipt"
    fi
    exit 0
fi

paths=()
for file in "$bin/raven-sdk" "$bin/raven-flash" "$receipt"; do
    if [[ -f $file ]]; then paths+=("$file"); fi
done
home=
trees=()
if [[ -z $stage && -d ${SDK_HOME:?missing SDK_HOME} ]]; then
    [[ ! -L $SDK_HOME ]] || fail 'SDK_HOME must not be a symlink'
    home=$(realpath -- "$SDK_HOME")
    [[ $home != / && $home != "$(realpath -- "$HOME")" ]] || fail 'unsafe SDK_HOME'
    shopt -s nullglob
    for dir in "$home"/{toolchain,check}.*; do
        name=${dir##*/}
        [[ $name =~ ^(check|toolchain)\.[[:alnum:]]{6}$ ]] || continue
        kind=${name%%.*}
        [[ -d $dir && ! -L $dir ]] || continue
        marker=$dir/.raven-sdk-owned
        if [[ -f $marker && ! -L $marker && $(<"$marker") == "raven-sdk:$kind" ]]; then
            trees+=("$dir")
        elif [[ $kind == toolchain && -f $dir/.archive && -f $dir/.digest &&
                ( -f $dir/.files || ( -f $dir/etc/ravenbsd.toml && -f $dir/bin/cargo ) ) ]]; then
            # The first archive-based setup predates the .files inventory.
            trees+=("$dir")
        elif [[ $kind == check && -f $dir/Cargo.toml ]] &&
            grep -Fxq 'name="sdk-probe"' "$dir/Cargo.toml"; then
            trees+=("$dir")
        fi
    done
    for link in "$home/current" "$home"/toolchain.??????.active; do
        [[ -L $link ]] || continue
        target=$(readlink -- "$link")
        if [[ ${target%/*} == "$home" && ${target##*/} =~ ^toolchain\.[[:alnum:]]{6}$ ]]; then
            paths+=("$link")
        fi
    done
fi

remove() {
    local path=$1
    shift
    if [[ $preview == 1 ]]; then
        printf 'Would remove %s\n' "$path"
    else
        rm "$@" -- "$path"
        printf 'Removed %s\n' "$path"
    fi
}
for file in "${paths[@]}"; do remove "$file" -f; done
for tree in "${trees[@]}"; do remove "$tree" -rf --one-file-system; done
# Never recursively delete SDK_HOME: it can contain downloads or user files.
if [[ -n $home && $preview == 0 && ${#trees[@]} -gt 0 ]]; then
    shopt -s dotglob
    remaining=("$home"/*)
    if [[ ${#remaining[@]} == 0 ]]; then rmdir -- "$home"; fi
fi
