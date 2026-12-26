#!/bin/bash
# Make a CD image that boots a kernel through Limine on x86-64 BIOS firmware.
#
# usage: create-limine-iso.sh KERNEL INITRAMFS OUTPUT [COMMAND_LINE]
#
# SCARLET_LIMINE_BIOS_X86_64 names a directory with Limine's limine-bios.sys
# and limine-bios-cd.bin. `nix develop` sets it.

set -euo pipefail

if [ $# -lt 3 ]; then
    sed -n '4p' "$0" | cut -c3- >&2
    exit 2
fi
KERNEL="$1"
INITRAMFS="$2"
OUTPUT="$3"
CMDLINE="${4:-}"

LOADER="${SCARLET_LIMINE_BIOS_X86_64:-}"
if [ ! -f "$LOADER/limine-bios.sys" ] || [ ! -f "$LOADER/limine-bios-cd.bin" ]; then
    echo "Error: set SCARLET_LIMINE_BIOS_X86_64 to the directory of Limine's BIOS files, or use nix develop" >&2
    exit 1
fi

ROOT="$(mktemp -d)"
trap 'rm -rf "$ROOT"' EXIT
mkdir "$ROOT/boot"
cp "$LOADER/limine-bios.sys" "$LOADER/limine-bios-cd.bin" "$ROOT/boot/"
# xorriso writes the boot information table into the loader.
chmod u+w "$ROOT/boot/limine-bios-cd.bin"
cp "$KERNEL" "$ROOT/boot/kernel"
cp "$INITRAMFS" "$ROOT/boot/initramfs-x86_64.cpio"
cat > "$ROOT/boot/limine.conf" <<CONFIG
timeout: 0
serial: yes

/Scarlet
    protocol: limine
    path: boot():/boot/kernel
    module_path: boot():/boot/initramfs-x86_64.cpio
    cmdline: $CMDLINE
CONFIG

rm -f "$OUTPUT"
xorriso -report_about WARNING -as mkisofs -quiet -R -J \
    -b boot/limine-bios-cd.bin -no-emul-boot -boot-load-size 4 -boot-info-table \
    "$ROOT" -o "$OUTPUT"
