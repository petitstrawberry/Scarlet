# AArch64 QEMU virt unikernel with an HTTP server

An HTTP server on musl, linked with the Scarlet kernel into one image for QEMU
`virt`. The program
([`net/httpd.c`](../../user/lib/scarlet-unikernel-shim/net/httpd.c)) serves the
files of a directory, appends each request to `/log` and exits when it is asked
for `/quit`.

The image uses three of the kernel's
[unikernel components](../../docs/kernel/unikernel.md):

- Files. The runner packs `rootfs/` into an initramfs, which the kernel unpacks
  into the root file system in memory, and `disk/` into an ext2 image, which
  the boot command line mounts at `/www/disk` (`mount=vblk0:ext2:/www/disk`).
  The server keeps its log on the disk. Which file system a disk holds is not
  something the program shows, so `scarlet.toml` names `unikernel-ext2`.
- The network. `cargo scarlet` selects it because the program links `socket`.
- Devices. `scarlet_unikernel_platform_init` in `bsp/src/main.rs` registers the
  virtio-net, virtio-rng and virtio-blk drivers and the PL031 clock, and no
  others. The disk is `vblk0`.

The scheduler stays off: the server handles one connection at a time, and the
network stack's receive work runs when the server waits.

The boot command line configures the interface, mounts the disk and passes the
program its arguments (port, directory, log file):
`ip=10.0.2.15 mask=255.255.255.0 gw=10.0.2.2 mount=vblk0:ext2:/www/disk -- 80 /www /www/disk/requests.log`.

The rest of the board setup, the linker script and the accelerator choice are
those of
[aarch64-qemu-virt-unikernel-hello](../aarch64-qemu-virt-unikernel-hello/README.md).

## Build and run

From the dev shell (`nix develop`):

```sh
cargo scarlet build --project projects/aarch64-qemu-virt-unikernel-httpd --release
cargo scarlet run --project projects/aarch64-qemu-virt-unikernel-httpd --release
```

`tools/run.sh` boots the image with QEMU's user network, forwards
`127.0.0.1:8080` to the server, fetches a file, the index, a missing page, the
log and a file from the disk with `curl`, then asks the server to quit and
reads the log back from the disk image. It exits with the application's
status, or 1 if a check failed. It needs `cpio`, `curl` and e2fsprogs
(`mke2fs`, `debugfs`) on the host.

- `SCARLET_HTTPD_PORT` chooses another host port.
- `SCARLET_HTTPD_DHCP=1` boots with `ip=dhcp`, and the kernel asks QEMU's DHCP
  server for the address.
- `SCARLET_HTTPD_SERVE=1` leaves the server running for a browser instead.
