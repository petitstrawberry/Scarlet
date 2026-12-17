#!/bin/sh
# Boot the image on QEMU virt and exit with the status the application exited
# with. OpenSBI does not forward it to QEMU, so it is read from the console.
#
# SCARLET_UNIKERNEL_CMDLINE is the boot command line, which gives the program
# its environment and, after "--", its arguments.
set -eu
PROJECT="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE=debug
[ "${SCARLET_RELEASE:-0}" = 1 ] && PROFILE=release
IMAGE="${1:-$PROJECT/bsp/target/riscv64gc-unknown-none-elf-linux-boot/$PROFILE/scarlet}"
LOG="$(mktemp)"
INPUT="$(mktemp)"
trap 'rm -f "$LOG" "$INPUT"' EXIT
# What is typed at the console: the checks read a line from standard input.
printf '\nscarlet\n' > "$INPUT"

# A passing run takes about a second; only a hang reaches the limit.
timeout "${SCARLET_UNIKERNEL_TIMEOUT:-5}" qemu-system-riscv64 \
  -machine virt -m 1G -smp 1 -nographic -bios default \
  -kernel "$IMAGE" -append "${SCARLET_UNIKERNEL_CMDLINE:-}" <"$INPUT" | tee "$LOG" || true
status="$(sed -n 's/^\[unikernel\] Linux exit_group status \([0-9]*\).*/\1/p' "$LOG" | tail -n 1)"
if [ -z "$status" ]; then
  echo "the application did not exit" >&2
  exit 1
fi
exit "$status"
