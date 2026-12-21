# AArch64 full, booted as a Linux Image

The full AArch64 project of [aarch64-limine-full](../aarch64-limine-full),
with the same kernel features, modules and root filesystem, booted by QEMU
through the Linux arm64 Image protocol instead of UEFI and Limine.

The kernel is entered at EL2, so the hypervisor is enabled:

- with VHE, the kernel runs at EL2, as with Limine;
- without VHE, it runs at EL1 and leaves a small monitor at EL2, which
  switches to guests and back. This is how guests run in nested
  virtualization on macOS (Hypervisor.framework), where Limine cannot enter
  at EL2.

Guests need a GICv3. The kernel is built without LSE atomics, so that it also
runs on ARMv8.0 CPUs such as Cortex-A72.

## Build and run

In `nix develop`:

```sh
cargo scarlet build --release --project projects/aarch64-linuxboot-full
cargo scarlet run --release --project projects/aarch64-linuxboot-full
```

Nix builds the initramfs and the root filesystem; copy them to
`.scarlet/images`, or name them with the variables below:

```sh
nix build .#scarlet-image-aarch64-linuxboot-full
```

A disk made for aarch64-limine-full holds the same root filesystem and can be
used instead:

```sh
SCARLET_QEMU_ROOTFS_IMAGE=aarch64-limine-full.qcow2 \
SCARLET_QEMU_ROOTFS_IMAGE_FORMAT=qcow2 \
    cargo scarlet run --release --project projects/aarch64-linuxboot-full
```

| Variable | Default |
| --- | --- |
| `SCARLET_QEMU_ACCEL` | `hvf` on a Mac that has it, else `tcg` |
| `SCARLET_QEMU_CPU_AARCH64` | `host` with `hvf`, else `max` (VHE); `cortex-a72` has no VHE |
| `SCARLET_QEMU_VIRTUALIZATION` | `1`; under `hvf` this needs an Apple M3 or later and macOS 15 |
| `SCARLET_QEMU_SMP` / `SCARLET_QEMU_MEMORY` | `4` / `8G` |
| `SCARLET_QEMU_INITRAMFS` | `.scarlet/images/initramfs-aarch64-linuxboot-full.cpio` |
| `SCARLET_QEMU_ROOTFS_IMAGE` | `.scarlet/images/rootfs-aarch64-linuxboot-full.ext2` |
| `SCARLET_QEMU_DISPLAY` / `SCARLET_QEMU_GPU` | as for aarch64-limine-full |
| `SCARLET_QEMU_NET` / `SCARLET_QEMU_INPUT` / `SCARLET_QEMU_AUDIO` | on (audio on macOS only) |
| `SCARLET_CMDLINE` | `console=ttyAMA0`, and `root=/dev/vblk0 rootfstype=ext2 rootwait` with a root filesystem |

Further arguments go to QEMU. The runner of aarch64-limine-full also offers
eMMC, USB storage, USB networking and hardware video decoding; this one does
not yet.
