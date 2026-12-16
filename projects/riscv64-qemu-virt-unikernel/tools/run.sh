#!/bin/sh
set -eu
IMAGE="${1:?usage: run.sh <image.elf>}"
exec qemu-system-riscv64 \
  -machine virt -m 1G -smp 1 -nographic \
  -bios default \
  -kernel "$IMAGE"
