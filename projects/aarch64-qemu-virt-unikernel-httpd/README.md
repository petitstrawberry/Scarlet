# AArch64 QEMU virt unikernel with an HTTP server

An HTTP server on musl, linked with the Scarlet kernel into one image for QEMU
`virt`. The program
([`net/httpd.c`](../../user/lib/scarlet-unikernel-shim/net/httpd.c)) serves the
files of a directory, appends each request to `/log` and exits when it is asked
for `/quit`.

The image uses three of the kernel's
[unikernel components](../../docs/kernel/unikernel.md):

- Files. The runner packs `rootfs/` into an initramfs, which the kernel unpacks
  into the root file system in memory. `/log` is written there at run time.
- The network. `cargo scarlet` selects both components because the program
  links `open` and `socket`; `scarlet.toml` names neither.
- Devices. `scarlet_unikernel_platform_init` in `bsp/src/main.rs` registers the
  virtio-net and virtio-rng drivers and the PL031 clock, and no others.

The scheduler stays off: the server handles one connection at a time, and the
network stack's receive work runs when the server waits.

The boot command line configures the interface and passes the program its
arguments: `ip=10.0.2.15 mask=255.255.255.0 gw=10.0.2.2 -- 80 /www`.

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
`127.0.0.1:8080` to the server, fetches a file, the index, a missing page and
the log with `curl`, then asks the server to quit. It exits with the
application's status, or 1 if a fetch gave the wrong answer. It needs `cpio`
and `curl` on the host.

- `SCARLET_HTTPD_PORT` chooses another host port.
- `SCARLET_HTTPD_SERVE=1` leaves the server running for a browser instead.
