#!/bin/bash
# Boot the x86-64 desktop images on QEMU's Q35 machine.
#
# usage: run.sh [--debug] [KERNEL]
#
# KERNEL only names the symbols for GDB: the boot image holds the kernel that
# runs. `nix run .#run-x86_64-limine-desktop` gives this script its images;
# alone it boots the whole disk in .scarlet/images. The variables it reads are
# in docs/development/qemu.md.

set -o pipefail

DEBUG_MODE=${SCARLET_DEBUG_MODE:-false}
KERNEL=""
while [[ $# -gt 0 ]]; do
    case $1 in
        --debug)
            DEBUG_MODE=true
            shift
            ;;
        *)
            KERNEL="$1"
            shift
            ;;
    esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
PROJECT_DIR="${SCARLET_QEMU_PROJECT_DIR:-$(cd "$SCRIPT_DIR/.." && pwd)}"
BOOT_IMAGE="${SCARLET_QEMU_BOOT_IMAGE:-$PROJECT_DIR/.scarlet/images/limine-x86_64-desktop.img}"
BOOT_OPTIONS="format=${SCARLET_QEMU_BOOT_IMAGE_FORMAT:-raw}"
if [ "${SCARLET_QEMU_BOOT_IMAGE_READONLY:-0}" = 1 ]; then
    BOOT_OPTIONS+=",readonly=on"
fi
# A root filesystem on its own disk. Without one, it is on the boot disk.
ROOTFS_IMAGE="${SCARLET_QEMU_ROOTFS_IMAGE:-}"

for image in "$BOOT_IMAGE" ${ROOTFS_IMAGE:+"$ROOTFS_IMAGE"}; do
    if [ ! -f "$image" ]; then
        echo "Error: image not found: $image" >&2
        exit 1
    fi
done

enabled() {
    [ "$1" = 1 ] || [ "$1" = true ]
}

find_firmware() {
    local candidate
    for candidate in "$@"; do
        if [ -f "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    return 1
}

EFI_CODE="$(find_firmware "${SCARLET_EFI_CODE_X86_64:-}" /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd)" || {
    echo "Error: x86_64 EFI firmware code image not found." >&2
    exit 1
}
EFI_VARS_TEMPLATE="$(find_firmware "${SCARLET_EFI_VARS_X86_64:-}" /usr/share/OVMF/OVMF_VARS_4M.fd /usr/share/OVMF/OVMF_VARS.fd)" || {
    echo "Error: x86_64 EFI vars template not found." >&2
    exit 1
}
mkdir -p "$PROJECT_DIR/.scarlet" || exit 1
EFI_VARS="$(mktemp "$PROJECT_DIR/.scarlet/OVMF_VARS.run.XXXXXX")" || exit 1
trap 'rm -f "$EFI_VARS"' EXIT
cp "$EFI_VARS_TEMPLATE" "$EFI_VARS" && chmod u+w "$EFI_VARS" || exit 1

source "$ROOT/tools/qemu-display.sh" || exit 1
QEMU_DISPLAY="$(scarlet_qemu_display qemu-system-x86_64)" || exit 1
QEMU_GPU="$(scarlet_qemu_gpu "$QEMU_DISPLAY")" || exit 1

ACCEL="${SCARLET_QEMU_ACCEL:-tcg}"
CPU=max
case "${ACCEL%%,*}" in
    kvm | hvf) CPU=host ;;
esac

QEMU_ARGS=()
if [ "$DEBUG_MODE" = true ]; then
    echo "Connect with: gdb ${KERNEL:-KERNEL} -ex 'target remote :12345'"
    QEMU_ARGS+=(-gdb tcp::12345 -S)
fi
if [ -n "${SCARLET_QEMU_QMP:-}" ]; then
    QEMU_ARGS+=(-qmp "unix:${SCARLET_QEMU_QMP},server=on,wait=off")
fi
if [ "${SCARLET_QEMU_SNAPSHOT:-0}" = 1 ]; then
    QEMU_ARGS+=(-snapshot)
fi

# Scarlet numbers the disks by PCI slot. The root filesystem's comes first.
if [ -n "$ROOTFS_IMAGE" ]; then
    QEMU_ARGS+=(
        -drive "id=rootfs,file=$ROOTFS_IMAGE,format=${SCARLET_QEMU_ROOTFS_IMAGE_FORMAT:-raw},if=none"
        -device virtio-blk-pci,drive=rootfs,addr=0x3
    )
fi
QEMU_ARGS+=(
    -drive "id=boot,file=$BOOT_IMAGE,$BOOT_OPTIONS,if=none"
    -device virtio-blk-pci,drive=boot,addr=0x4,bootindex=0
)

if [ "$QEMU_GPU" != none ]; then
    QEMU_ARGS+=(-device "$QEMU_GPU")
fi
# Q35 has no virtio-mmio slots, so the keyboard and mouse are on USB.
if enabled "${SCARLET_QEMU_INPUT:-1}"; then
    QEMU_ARGS+=(-device qemu-xhci,id=xhci -device usb-kbd,bus=xhci.0 -device usb-mouse,bus=xhci.0)
fi
if enabled "${SCARLET_QEMU_NET:-1}"; then
    NETDEV="user,id=net0"
    IFS=',' read -ra RULES <<< "${SCARLET_QEMU_HOSTFWD:-tcp:127.0.0.1:2222-:22,tcp:127.0.0.1:8080-:8080}"
    for rule in "${RULES[@]}"; do
        if [ -n "$rule" ]; then
            NETDEV+=",hostfwd=$rule"
        fi
    done
    QEMU_ARGS+=(-netdev "$NETDEV" -device virtio-net-pci,netdev=net0)
else
    QEMU_ARGS+=(-nic none)
fi
if enabled "${SCARLET_QEMU_AUDIO:-0}"; then
    QEMU_ARGS+=(
        -audiodev "${SCARLET_QEMU_AUDIO_DRIVER:-coreaudio},id=audio0"
        -device virtio-sound-pci,audiodev=audio0
    )
fi

qemu-system-x86_64 \
    -machine "${SCARLET_QEMU_MACHINE_X86_64:-q35}" \
    -accel "$ACCEL" \
    -cpu "${SCARLET_QEMU_CPU_X86_64:-$CPU}" \
    -smp "${SCARLET_QEMU_SMP:-4}" \
    -m "${SCARLET_QEMU_MEMORY:-8G}" \
    -vga none \
    -display "$QEMU_DISPLAY" \
    -serial "${SCARLET_QEMU_SERIAL:-mon:stdio}" \
    --no-reboot \
    -drive if=pflash,format=raw,unit=0,file="$EFI_CODE",readonly=on \
    -drive if=pflash,format=raw,unit=1,file="$EFI_VARS" \
    -device virtio-rng-pci \
    "${QEMU_ARGS[@]}"
