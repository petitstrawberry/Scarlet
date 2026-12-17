#!/bin/sh
# Boot the image on QEMU virt and exit with the status the application exited
# with, read from the console. QEMU passes the FDT in x0 only to a Linux arm64
# Image, so the ELF is converted to one first.
#
# SCARLET_QEMU_ACCEL overrides the accelerator: hvf, kvm or tcg.
# SCARLET_UNIKERNEL_CMDLINE is the boot command line, which gives the program
# its environment and, after "--", its arguments.
set -eu
PROJECT="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE=debug
[ "${SCARLET_RELEASE:-0}" = 1 ] && PROFILE=release
IMAGE="${1:-$PROJECT/bsp/target/aarch64-unknown-none-elf-linux-boot/$PROFILE/scarlet}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
llvm-objcopy -O binary "$IMAGE" "$WORK/Image"
# What is typed at the console: the checks read a line from standard input.
printf '\nscarlet\n' > "$WORK/input"

# Run on the host's CPU where that is possible: the host must be AArch64 and
# allow virtual machines, and QEMU must support its interface.
default_accel() {
  case "$(uname -s)/$(uname -m)" in
    Darwin/arm64) [ "$(sysctl -n kern.hv_support 2>/dev/null)" = 1 ] && candidate=hvf ;;
    Linux/aarch64) [ -r /dev/kvm ] && [ -w /dev/kvm ] && candidate=kvm ;;
  esac
  if [ -n "${candidate:-}" ] && qemu-system-aarch64 -accel help | grep -qx "$candidate"; then
    echo "$candidate"
  else
    echo tcg
  fi
}
ACCEL="${SCARLET_QEMU_ACCEL:-$(default_accel)}"
case "$ACCEL" in
  hvf* | kvm*) CPU=host ;;
  *) CPU=max ;;
esac
echo "running with $ACCEL" >&2

# A passing run takes about a second; only a hang reaches the limit.
timeout "${SCARLET_UNIKERNEL_TIMEOUT:-5}" qemu-system-aarch64 \
  -machine virt,gic-version=3 -accel "$ACCEL" -cpu "$CPU" -m 1G -smp 1 -nographic \
  -kernel "$WORK/Image" -append "${SCARLET_UNIKERNEL_CMDLINE:-}" <"$WORK/input" | tee "$WORK/log" || true
status="$(sed -n 's/^\[unikernel\] Linux exit_group status \([0-9]*\).*/\1/p' "$WORK/log" | tail -n 1)"
if [ -z "$status" ]; then
  echo "the application did not exit" >&2
  exit 1
fi
exit "$status"
