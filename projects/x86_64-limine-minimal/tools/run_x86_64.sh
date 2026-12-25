#!/bin/bash
# Boot the kernel with the user programs on QEMU's Q35 machine.
#
# usage: run_x86_64.sh [--debug] [KERNEL]
#
# KERNEL defaults to what `cargo scarlet` built: with SCARLET_RELEASE=1 the
# release profile, otherwise the debug profile.
#
# Environment: SCARLET_QEMU_SMP, SCARLET_QEMU_MEMORY, SCARLET_QEMU_ACCEL,
# SCARLET_QEMU_CMDLINE, SCARLET_QEMU_SERIAL and, for more QEMU arguments
# separated by spaces, SCARLET_QEMU_EXTRA_ARGS.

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

PROJECT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ROOT="$(cd "$PROJECT_DIR/../.." && pwd)"
PROGRAMS="$ROOT/user/bin/dist/x86_64"
PROFILE=debug
if [ "${SCARLET_RELEASE:-0}" = 1 ]; then
    PROFILE=release
fi
KERNEL="${KERNEL:-$PROJECT_DIR/bsp/target/x86_64-unknown-none-elf/$PROFILE/scarlet}"
CMDLINE="${SCARLET_QEMU_CMDLINE:-console=ttyS0 init.exec=/bin/sh}"

if [ ! -f "$KERNEL" ]; then
    echo "Error: kernel not found: $KERNEL"
    exit 1
fi
if [ ! -x "$PROGRAMS/init" ]; then
    echo "Error: no programs in $PROGRAMS. Run cargo make build-userbin-std-release-x86_64"
    exit 1
fi

# Each run has its own images, so that several can run at once.
mkdir -p "$PROJECT_DIR/.scarlet"
WORK="$(mktemp -d "$PROJECT_DIR/.scarlet/run.XXXXXX")" || exit 1
trap 'rm -rf "$WORK"' EXIT
STAGING="$WORK/initramfs"
INITRAMFS="$WORK/initramfs.cpio"
BOOT_IMAGE="$WORK/boot.img"
EFI_VARS_RUNTIME="$WORK/OVMF_VARS.fd"

mkdir -p "$STAGING/bin"
cp -R "$ROOT/bundles/base/fs/." "$STAGING" || exit 1
for program in "$PROGRAMS"/*; do
    if [ -x "$program" ]; then
        cp "$program" "$STAGING/bin/" || exit 1
    fi
done
mv "$STAGING/bin/init" "$STAGING/init" || exit 1
(cd "$STAGING" && find . | cpio -o -H newc > "$INITRAMFS" 2>/dev/null) || exit 1
"$ROOT/kernel/tools/create-limine-image-x86_64.sh" "$KERNEL" "$INITRAMFS" "$BOOT_IMAGE" "$CMDLINE" || exit 1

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
    echo "Error: x86_64 EFI firmware code image not found."
    exit 1
}
EFI_VARS_TEMPLATE="$(find_firmware "${SCARLET_EFI_VARS_X86_64:-}" /usr/share/OVMF/OVMF_VARS_4M.fd /usr/share/OVMF/OVMF_VARS.fd)" || {
    echo "Error: x86_64 EFI vars template not found."
    exit 1
}
cp "$EFI_VARS_TEMPLATE" "$EFI_VARS_RUNTIME" && chmod u+w "$EFI_VARS_RUNTIME" || exit 1

ACCEL="${SCARLET_QEMU_ACCEL:-tcg}"
CPU=max
if [ "${ACCEL%%,*}" = kvm ]; then
    CPU=host
fi
QEMU_ARGS=()
if [ "$DEBUG_MODE" = true ]; then
    echo "Connect with: gdb $KERNEL -ex 'target remote :12345'"
    QEMU_ARGS+=(-gdb tcp::12345 -S)
fi
read -ra EXTRA_ARGS <<< "${SCARLET_QEMU_EXTRA_ARGS:-}"

qemu-system-x86_64 \
    -machine q35 \
    -accel "$ACCEL" \
    -cpu "$CPU" \
    -smp "${SCARLET_QEMU_SMP:-4}" \
    -m "${SCARLET_QEMU_MEMORY:-2G}" \
    -display none \
    -serial "${SCARLET_QEMU_SERIAL:-mon:stdio}" \
    --no-reboot \
    -drive if=pflash,format=raw,unit=0,file="$EFI_CODE",readonly=on \
    -drive if=pflash,format=raw,unit=1,file="$EFI_VARS_RUNTIME" \
    -drive id=boot,file="$BOOT_IMAGE",format=raw,if=none \
    -device virtio-blk-pci,drive=boot,bootindex=0 \
    -netdev user,id=net0 \
    -device virtio-net-pci,netdev=net0 \
    -device virtio-rng-pci \
    "${QEMU_ARGS[@]}" "${EXTRA_ARGS[@]}"
