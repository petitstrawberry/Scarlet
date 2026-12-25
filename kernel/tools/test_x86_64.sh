#!/bin/bash
# Run the kernel tests on QEMU's Q35 machine. Cargo passes the test kernel.

set -o pipefail

DEBUG_MODE=false
KERNEL_BINARY=""

while [[ $# -gt 0 ]]; do
    case $1 in
        --debug)
            DEBUG_MODE=true
            shift
            ;;
        *)
            KERNEL_BINARY="$1"
            shift
            ;;
    esac
done

if [ -z "$KERNEL_BINARY" ]; then
    echo "Error: no test kernel given"
    exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
KERNEL_DIR="$(dirname "$SCRIPT_DIR")"
PROJECT_ROOT="$(dirname "$KERNEL_DIR")"
TEST_DIR="$KERNEL_DIR/.test"
BOOT_IMAGE="$TEST_DIR/limine-x86_64-boot.img"

mkdir -p "$TEST_DIR"

echo "Test runner starting (x86_64)..."
"$KERNEL_DIR/tools/create-fat32-image.sh" || exit 1
"$KERNEL_DIR/tools/create-ext2-image.sh" || exit 1

INITRAMFS="$TEST_DIR/initramfs-test-x86_64.cpio"
echo "test" > "$TEST_DIR/test-marker"
(cd "$TEST_DIR" && echo "test-marker" | cpio -o -H newc > "$INITRAMFS" 2>/dev/null) || exit 1
"$SCRIPT_DIR/create-limine-image-x86_64.sh" "$KERNEL_BINARY" "$INITRAMFS" "$BOOT_IMAGE" || exit 1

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

EFI_VARS_RUNTIME="$(mktemp "$TEST_DIR/OVMF_VARS.run.XXXXXX.fd")"
TEMP_OUTPUT=$(mktemp)
trap 'rm -f "$EFI_VARS_RUNTIME" "$TEMP_OUTPUT"' EXIT
cp "$EFI_VARS_TEMPLATE" "$EFI_VARS_RUNTIME" && chmod u+w "$EFI_VARS_RUNTIME" || exit 1

QEMU_ARGS=()
if [ "$DEBUG_MODE" = true ]; then
    echo "DEBUG MODE: Starting qemu-system-x86_64 with gdb server..."
    echo "Connect with: gdb $KERNEL_BINARY -ex 'target remote :12345'"
    QEMU_ARGS+=(-gdb tcp::12345 -S)
fi
if [ -n "${SCARLET_QEMU_DEBUG_FLAGS:-}" ]; then
    QEMU_DEBUG_LOG="${SCARLET_QEMU_DEBUG_LOG:-$PROJECT_ROOT/qemu-debug-x86_64.log}"
    echo "QEMU debug logging enabled (-d $SCARLET_QEMU_DEBUG_FLAGS): $QEMU_DEBUG_LOG"
    QEMU_ARGS+=(-d "$SCARLET_QEMU_DEBUG_FLAGS" -D "$QEMU_DEBUG_LOG")
fi

# The kernel ends QEMU through isa-debug-exit, whose exit code is never 0: the
# output decides.
qemu-system-x86_64 \
    -machine q35 \
    -cpu max \
    -m 2G \
    -nographic \
    -serial mon:stdio \
    --no-reboot \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    -drive if=pflash,format=raw,unit=0,file="$EFI_CODE",readonly=on \
    -drive if=pflash,format=raw,unit=1,file="$EFI_VARS_RUNTIME" \
    -drive id=boot,file="$BOOT_IMAGE",format=raw,if=none \
    -device virtio-blk-pci,drive=boot,bootindex=0 \
    -drive id=x0,file="$KERNEL_DIR/fat32-test.img",format=raw,if=none \
    -device virtio-blk-pci,drive=x0 \
    -drive id=x1,file="$KERNEL_DIR/ext2-test.img",format=raw,if=none \
    -device virtio-blk-pci,drive=x1 \
    -display none \
    -device virtio-gpu-pci \
    -device virtio-rng-pci,max-bytes=64,period=1 \
    -netdev user,id=net0 \
    -netdev hubport,id=net1,hubid=0 \
    -netdev hubport,id=net2,hubid=0 \
    -device virtio-net-pci,netdev=net0,mac=52:54:00:12:34:56 \
    -device virtio-net-pci,netdev=net1,mac=52:54:00:12:34:57 \
    -device virtio-net-pci,netdev=net2,mac=52:54:00:12:34:58 \
    "${QEMU_ARGS[@]}" | tee "$TEMP_OUTPUT"

QEMU_EXIT_CODE=${PIPESTATUS[0]}

if [ "$DEBUG_MODE" = true ]; then
    echo "Debug session ended"
    exit 0
fi

if grep -q "\[Test Runner\] Test failed" "$TEMP_OUTPUT"; then
    echo "Test failure detected in output"
    exit 1
elif grep -q "\[Test Runner\] All .* tests passed" "$TEMP_OUTPUT"; then
    # The large-file test leaves a sparse file over 4 GiB in this image.
    echo "Checking the ext2 image after the tests..."
    if ! e2fsck -fn "$KERNEL_DIR/ext2-test.img"; then
        echo "Error: the tests left errors in the ext2 image"
        exit 1
    fi
    echo "All tests passed"
    exit 0
else
    echo "Could not determine test result, QEMU exit code: $QEMU_EXIT_CODE"
    exit 1
fi
