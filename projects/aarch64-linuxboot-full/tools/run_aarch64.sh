#!/usr/bin/env bash
# Boot the kernel ELF as a Linux arm64 Image on QEMU virt, with EL2.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="${SCARLET_QEMU_PROJECT_DIR:-$(cd "$SCRIPT_DIR/.." && pwd)}"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
TARGET_DIR="$PROJECT_DIR/bsp/target/aarch64-linuxboot-full-none-elf"

KERNEL_PATH=""
DEBUG_MODE=${SCARLET_DEBUG_MODE:-false}
QEMU_EXTRA_ARGS=()
while [[ $# -gt 0 ]]; do
    case $1 in
        --debug)
            DEBUG_MODE=true
            ;;
        *)
            if [[ -z $KERNEL_PATH && $1 != -* ]]; then
                KERNEL_PATH=$1
            else
                QEMU_EXTRA_ARGS+=("$1")
            fi
            ;;
    esac
    shift
done
# SCARLET_QEMU_KERNEL_IMAGE is an Image made already, as
# `nix run .#run-aarch64-linuxboot-full` passes; otherwise the kernel ELF is
# converted beside itself.
IMAGE="${SCARLET_QEMU_KERNEL_IMAGE:-}"
if [[ -n $IMAGE ]]; then
    if [[ ! -f $IMAGE ]]; then
        echo "Error: no kernel Image at $IMAGE" >&2
        exit 1
    fi
    [[ -z $KERNEL_PATH ]] || QEMU_EXTRA_ARGS=("$KERNEL_PATH" "${QEMU_EXTRA_ARGS[@]+"${QEMU_EXTRA_ARGS[@]}"}")
else
    if [[ -z $KERNEL_PATH ]]; then
        KERNEL_PATH="$TARGET_DIR/release/scarlet"
        [[ -f $KERNEL_PATH ]] || KERNEL_PATH="$TARGET_DIR/debug/scarlet"
    fi
    if [[ ! -f $KERNEL_PATH ]]; then
        echo "Error: kernel not found at $KERNEL_PATH" >&2
        exit 1
    fi
    # .ksym is allocatable but has no address, so it must not reach the Image.
    IMAGE="$KERNEL_PATH.Image"
    llvm-objcopy --remove-section=.ksym -O binary "$KERNEL_PATH" "$IMAGE"
fi

# HVF where the Mac has it, else TCG. Without VHE (HVF, cortex-a72) the
# kernel runs at EL1 and keeps a monitor at EL2.
QEMU_ACCEL_DEFAULT=tcg
if [[ $(uname -s) == Darwin && $(uname -m) == arm64 \
    && $(sysctl -n kern.hv_support 2>/dev/null) == 1 ]]; then
    QEMU_ACCEL_DEFAULT=hvf
fi
QEMU_ACCEL="${SCARLET_QEMU_ACCEL:-$QEMU_ACCEL_DEFAULT}"
case "${QEMU_ACCEL%%,*}" in
    hvf | kvm) QEMU_CPU="${SCARLET_QEMU_CPU_AARCH64:-host}" ;;
    *) QEMU_CPU="${SCARLET_QEMU_CPU_AARCH64:-max}" ;;
esac
QEMU_MACHINE="${SCARLET_QEMU_MACHINE_AARCH64:-virt,gic-version=3,acpi=off}"
case ",$QEMU_MACHINE," in
    *,virtualization=*) ;;
    *)
        # Under HVF this needs an Apple M3 or later and macOS 15.
        if [[ ${SCARLET_QEMU_VIRTUALIZATION:-1} == 1 || ${SCARLET_QEMU_VIRTUALIZATION:-} == true ]]; then
            QEMU_MACHINE="$QEMU_MACHINE,virtualization=on"
        fi
        ;;
esac

source "$PROJECT_ROOT/tools/qemu-display.sh"
QEMU_DISPLAY="$(scarlet_qemu_display qemu-system-aarch64)"
QEMU_GPU="$(scarlet_qemu_gpu "$QEMU_DISPLAY")"
QEMU_ARGS=(
    -machine "$QEMU_MACHINE" -cpu "$QEMU_CPU" -accel "$QEMU_ACCEL"
    -smp "${SCARLET_QEMU_SMP:-4}" -m "${SCARLET_QEMU_MEMORY:-8G}"
    -serial "${SCARLET_QEMU_SERIAL:-mon:stdio}" -display "$QEMU_DISPLAY"
    --no-reboot -global virtio-mmio.force-legacy=false
    -kernel "$IMAGE"
    -device virtio-rng-device,bus=virtio-mmio-bus.6
)
if [[ $QEMU_GPU != none ]]; then
    QEMU_ARGS+=(-device "$QEMU_GPU")
fi

INITRAMFS="${SCARLET_QEMU_INITRAMFS:-$PROJECT_DIR/.scarlet/images/initramfs-aarch64-full.cpio}"
if [[ -f $INITRAMFS ]]; then
    QEMU_ARGS+=(-initrd "$INITRAMFS")
else
    echo "Note: no initramfs at $INITRAMFS"
fi

# The root filesystem on the first virtio-mmio disk, vblk0: the project's
# image, or a disk such as one from `nix run .#new-rootfs-aarch64-full`
# (SCARLET_QEMU_ROOTFS_IMAGE_FORMAT=qcow2).
CMDLINE="console=ttyAMA0"
ROOTFS_IMAGE="${SCARLET_QEMU_ROOTFS_IMAGE:-$PROJECT_DIR/.scarlet/images/rootfs-aarch64-full.ext2}"
if [[ -f $ROOTFS_IMAGE ]]; then
    QEMU_ARGS+=(
        -drive "id=rootfs,file=$ROOTFS_IMAGE,format=${SCARLET_QEMU_ROOTFS_IMAGE_FORMAT:-raw},if=none"
        -device virtio-blk-device,drive=rootfs,bus=virtio-mmio-bus.1
    )
    CMDLINE="$CMDLINE root=/dev/vblk0 rootfstype=ext2 rootwait"
else
    echo "Note: no root filesystem at $ROOTFS_IMAGE; booting the initramfs only"
fi
QEMU_ARGS+=(-append "${SCARLET_CMDLINE:-$CMDLINE}")

if [[ ${SCARLET_QEMU_NET:-1} == 1 || ${SCARLET_QEMU_NET:-} == true ]]; then
    NETDEV="user,id=net0"
    HOSTFWD="${SCARLET_QEMU_HOSTFWD:-tcp::8080-:8080,udp::8080-:8080,udp::1234-:1234,tcp::5900-:5900,tcp:127.0.0.1:2222-:22}"
    IFS=',' read -ra RULES <<< "$HOSTFWD"
    for rule in "${RULES[@]}"; do
        [[ -n $rule ]] && NETDEV="$NETDEV,hostfwd=$rule"
    done
    QEMU_ARGS+=(-netdev "$NETDEV" -device virtio-net-pci,netdev=net0,bus=pcie.0)
else
    QEMU_ARGS+=(-nic none)
fi
if [[ ${SCARLET_QEMU_INPUT:-1} == 1 || ${SCARLET_QEMU_INPUT:-} == true ]]; then
    QEMU_ARGS+=(
        -device virtio-keyboard-device,bus=virtio-mmio-bus.4
        -device virtio-mouse-device,bus=virtio-mmio-bus.5
    )
fi
QEMU_AUDIO_DEFAULT=0
[[ $(uname -s) == Darwin ]] && QEMU_AUDIO_DEFAULT=1
if [[ ${SCARLET_QEMU_AUDIO:-$QEMU_AUDIO_DEFAULT} == 1 ]]; then
    QEMU_ARGS+=(
        -audiodev "${SCARLET_QEMU_AUDIO_DRIVER:-coreaudio},id=audio0"
        -device virtio-sound-pci,audiodev=audio0,bus=pcie.0
    )
fi
if [[ $DEBUG_MODE == true ]]; then
    QEMU_ARGS+=(-gdb tcp::12345 -S)
fi

exec "${SCARLET_QEMU_BINARY:-qemu-system-aarch64}" "${QEMU_ARGS[@]}" \
    "${QEMU_EXTRA_ARGS[@]+"${QEMU_EXTRA_ARGS[@]}"}"
