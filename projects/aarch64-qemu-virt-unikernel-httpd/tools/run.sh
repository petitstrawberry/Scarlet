#!/bin/sh
# Boot the image on QEMU virt with a network device and the files of rootfs/
# as its initramfs, fetch pages from the server and exit with the status the
# application exited with, read from the console. QEMU passes the FDT in x0
# only to a Linux arm64 Image, so the ELF is converted to one first.
#
# SCARLET_QEMU_ACCEL overrides the accelerator: hvf, kvm or tcg.
# SCARLET_HTTPD_PORT is the host port forwarded to the server (default 8080).
# SCARLET_HTTPD_SERVE=1 leaves the server running instead of testing it.
set -eu
PROJECT="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE=debug
[ "${SCARLET_RELEASE:-0}" = 1 ] && PROFILE=release
IMAGE="${1:-$PROJECT/bsp/target/aarch64-unknown-none-elf-linux-boot/$PROFILE/scarlet}"
PORT="${SCARLET_HTTPD_PORT:-8080}"
WORK="$(mktemp -d)"
trap 'kill "${QEMU:-}" 2>/dev/null || true; rm -rf "$WORK"' EXIT
llvm-objcopy -O binary "$IMAGE" "$WORK/Image"
(cd "$PROJECT/rootfs" && find . | LC_ALL=C sort | cpio -o -H newc --quiet) > "$WORK/initramfs"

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

# QEMU's user network: the guest is 10.0.2.15 behind the gateway 10.0.2.2.
qemu() {
  qemu-system-aarch64 \
    -machine virt,gic-version=3 -accel "$ACCEL" -cpu "$CPU" -m 1G -smp 1 -nographic \
    -global virtio-mmio.force-legacy=false \
    -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:$PORT-:80" \
    -device virtio-net-device,netdev=net0 -device virtio-rng-device \
    -kernel "$WORK/Image" -initrd "$WORK/initramfs" \
    -append "ip=10.0.2.15 mask=255.255.255.0 gw=10.0.2.2 -- 80 /www" "$@"
}
if [ "${SCARLET_HTTPD_SERVE:-0}" = 1 ]; then
  echo "serving on http://127.0.0.1:$PORT/ (Ctrl-A X stops QEMU)" >&2
  qemu
  exit
fi

qemu </dev/null >"$WORK/log" 2>&1 &
QEMU=$!
fetch() {
  curl --silent --show-error --fail --max-time 10 "http://127.0.0.1:$PORT$1"
}
failed=0
check() {
  if [ "$2" = "$3" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1"
    failed=1
  fi
}
# The server answers once the image has booted.
tries=0
until fetch /hello.txt >"$WORK/hello" 2>/dev/null; do
  tries=$((tries + 1))
  if [ "$tries" -ge "${SCARLET_UNIKERNEL_TIMEOUT:-30}" ] || ! kill -0 "$QEMU" 2>/dev/null; then
    cat "$WORK/log"
    echo "the server did not answer" >&2
    exit 1
  fi
  sleep 1
done
check "a file from the initramfs" "$(cat "$WORK/hello")" "$(cat "$PROJECT/rootfs/www/hello.txt")"
check "the index page" "$(fetch /)" "$(cat "$PROJECT/rootfs/www/index.html")"
check "a missing file" "$(curl --silent --output /dev/null --write-out '%{http_code}' \
  --max-time 10 "http://127.0.0.1:$PORT/missing")" 404
check "a file the server wrote" "$(fetch /log | grep -c 'GET /hello.txt')" 1
fetch /quit >/dev/null || failed=1
wait "$QEMU" || true
QEMU=
cat "$WORK/log"
status="$(sed -n 's/^\[unikernel\] Linux exit_group status \([0-9]*\).*/\1/p' "$WORK/log" | tail -n 1)"
if [ -z "$status" ]; then
  echo "the application did not exit" >&2
  exit 1
fi
[ "$failed" = 0 ] || exit 1
exit "$status"
