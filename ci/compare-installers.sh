#!/bin/sh
# Compare unsigned installers built on separate machines with the same toolchain.
set -eu

first=$1
second=$2
suffix=$3
case "$suffix" in
    dmg|msi) ;;
    *) printf 'Expected the dmg or msi suffix\n' >&2; exit 1 ;;
esac

find_installer() {
    path=$1
    set -- "$path"/*."$suffix"
    if [ "$#" -ne 1 ] || [ ! -f "$1" ]; then
        printf 'Expected one .%s installer in %s\n' "$suffix" "$path" >&2
        return 1
    fi
    printf '%s\n' "$1"
}

left=$(find_installer "$first")
right=$(find_installer "$second")
if [ "${left##*/}" != "${right##*/}" ]; then
    printf 'Installer filenames differ: %s vs %s\n' "$left" "$right" >&2
    exit 1
fi
(cd "$first" && sha256sum --strict --check SHA256SUMS)
(cd "$second" && sha256sum --strict --check SHA256SUMS)
if ! cmp "$left" "$right"; then
    sha256sum "$left" "$right" >&2
    exit 1
fi
(cd "$first" && printf 'Byte-identical unsigned installer: ' && sha256sum "${left##*/}")
