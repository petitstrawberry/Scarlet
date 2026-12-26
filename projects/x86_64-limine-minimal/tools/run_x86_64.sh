#!/bin/bash
# Boot the kernel with the user programs on QEMU's Q35 machine, or in Bochs.
#
# usage: run_x86_64.sh [--debug | --bochs] [KERNEL]
#
# KERNEL defaults to what `cargo scarlet` built: with SCARLET_RELEASE=1 the
# release profile, otherwise the debug profile.
#
# Environment: SCARLET_QEMU_SMP, SCARLET_QEMU_MEMORY, SCARLET_QEMU_ACCEL,
# SCARLET_QEMU_CMDLINE, SCARLET_QEMU_SERIAL and, for more QEMU arguments
# separated by spaces, SCARLET_QEMU_EXTRA_ARGS. With --bochs, SCARLET_BOCHS_SMP,
# SCARLET_BOCHS_MEMORY (MiB), SCARLET_BOCHS_CPU and SCARLET_BOCHS_CMDLINE.

set -o pipefail

DEBUG_MODE=${SCARLET_DEBUG_MODE:-false}
BOCHS=false
KERNEL=""
while [[ $# -gt 0 ]]; do
    case $1 in
        --debug)
            DEBUG_MODE=true
            shift
            ;;
        --bochs)
            BOCHS=true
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
BOCHS_PID=""
cleanup() {
    if [ -n "$BOCHS_PID" ]; then
        kill -9 "$BOCHS_PID" 2>/dev/null
        wait "$BOCHS_PID" 2>/dev/null
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT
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

# Bochs has BIOS firmware, and VMX in its CPU models.
run_bochs() {
    local share iso="$WORK/boot.iso" tty="$WORK/com1" log="$PROJECT_DIR/.scarlet/bochs.log"
    share="$(dirname "$(dirname "$(realpath "$(command -v bochs)")")")/share/bochs"
    if [ ! -f "$share/BIOS-bochs-latest" ]; then
        echo "Error: Bochs not found. Use nix develop"
        return 1
    fi
    "$PROJECT_DIR/tools/create-limine-iso.sh" "$KERNEL" "$INITRAMFS" "$iso" \
        "${SCARLET_BOCHS_CMDLINE:-console=ttyS0 init.exec=/bin/sh}" || return 1

    cat > "$WORK/bochsrc" <<CONFIG
display_library: nogui
romimage: file=$share/BIOS-bochs-latest
vgaromimage: file=$share/VGABIOS-lgpl-latest.bin
cpu: model=${SCARLET_BOCHS_CPU:-corei7_skylake_x}, count=${SCARLET_BOCHS_SMP:-2}, ips=100000000, reset_on_triple_fault=0
memory: guest=${SCARLET_BOCHS_MEMORY:-1024}, host=${SCARLET_BOCHS_MEMORY:-1024}
ata0-master: type=cdrom, path=$iso, status=inserted
boot: cdrom
com1: enabled=1, mode=term, dev=$tty
log: $log
CONFIG
    # Bochs stops in its debugger first.
    echo c > "$WORK/debugger"

    # socat gives Bochs a terminal for COM1 and joins it to this one.
    local terminal=STDIO
    if [ -t 0 ]; then
        terminal=STDIO,rawer,escape=0x01
        echo "Press Ctrl-A to leave Bochs. Its log is $log"
    fi
    (
        while [ ! -e "$tty" ]; do sleep 0.1; done
        exec bochs -q -f "$WORK/bochsrc" -rc "$WORK/debugger" > "$WORK/bochs.out" 2>&1 < /dev/null
    ) &
    BOCHS_PID=$!
    socat "$terminal" "PTY,link=$tty,rawer"
}

if [ "$BOCHS" = true ]; then
    run_bochs
    exit
fi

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
