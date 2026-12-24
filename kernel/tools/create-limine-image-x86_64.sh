#!/bin/bash
# Make a disk image that boots a kernel through Limine on x86-64 UEFI firmware.
#
# usage: create-limine-image-x86_64.sh KERNEL INITRAMFS OUTPUT [COMMAND_LINE]
#
# SCARLET_LIMINE_EFI_X86_64 names Limine's BOOTX64.EFI. `nix develop` sets it.

set -euo pipefail

if [ $# -lt 3 ]; then
    sed -n '4p' "$0" | cut -c3- >&2
    exit 2
fi
KERNEL="$1"
INITRAMFS="$2"
OUTPUT="$3"
CMDLINE="${4:-}"

LOADER="${SCARLET_LIMINE_EFI_X86_64:-}"
if [ ! -f "$LOADER" ]; then
    echo "Error: set SCARLET_LIMINE_EFI_X86_64 to Limine's BOOTX64.EFI, or use nix develop" >&2
    exit 1
fi

CONFIG="$(mktemp)"
trap 'rm -f "$CONFIG"' EXIT
cat > "$CONFIG" <<CONFIG
timeout: 0
serial: yes

/Scarlet
    protocol: limine
    path: boot():/boot/kernel
    module_path: boot():/boot/initramfs-x86_64.cpio
    cmdline: $CMDLINE
CONFIG

# The files, and room for the FAT itself.
KIB=$(du -kLc "$KERNEL" "$INITRAMFS" "$LOADER" | tail -n 1 | cut -f 1)
rm -f "$OUTPUT"
truncate -s "$((KIB / 1024 + KIB / 10240 + 64))M" "$OUTPUT"
mformat -i "$OUTPUT" -F ::
mmd -i "$OUTPUT" ::/EFI ::/EFI/BOOT ::/boot
mcopy -i "$OUTPUT" "$LOADER" ::/EFI/BOOT/BOOTX64.EFI
mcopy -i "$OUTPUT" "$CONFIG" ::/EFI/BOOT/limine.conf
mcopy -i "$OUTPUT" "$KERNEL" ::/boot/kernel
mcopy -i "$OUTPUT" "$INITRAMFS" ::/boot/initramfs-x86_64.cpio
