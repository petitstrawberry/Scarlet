# AArch64 full, booted as a Linux Image

The full AArch64 project of [aarch64-limine-full](../aarch64-limine-full),
with the same kernel features, modules, initramfs and root filesystem,
booted by QEMU through the Linux arm64 Image protocol instead of UEFI and
Limine.

The kernel is entered at EL2, so the hypervisor is enabled:

- with VHE, the kernel runs at EL2, as with Limine;
- without VHE, it runs at EL1 and leaves a small monitor at EL2, which
  switches to guests and back. This is how guests run in nested
  virtualization on macOS (Hypervisor.framework), where Limine cannot enter
  at EL2.

Guests need a GICv3. The kernel is built without LSE atomics, so that it also
runs on ARMv8.0 CPUs such as Cortex-A72.

## Build and run

From the repository root, with a root filesystem disk shared with
aarch64-limine-full:

```sh
nix run .#new-rootfs-aarch64-full          # once: ./rootfs-aarch64-full.qcow2
nix run .#run-aarch64-linuxboot-full       # boot with that disk
nix run .#run-aarch64-linuxboot-full -- work.qcow2
```

`run-aarch64-linuxboot-full [DISK] [runner args...]` builds the kernel Image
(`.#scarlet-kernel-aarch64-linuxboot-full`) and the initramfs
(`.#scarlet-initramfs-aarch64-full`) and boots them with DISK as the root
filesystem. It builds nothing that goes on the disk, so the disk keeps the
guest's writes. Further arguments go to [tools/run_aarch64.sh](tools/run_aarch64.sh),
and the variables below apply.

To build the kernel yourself, in `nix develop`:

```sh
cargo scarlet build --release --project projects/aarch64-linuxboot-full
cargo scarlet run --release --project projects/aarch64-linuxboot-full
```

Its initramfs and root filesystem are those of aarch64-limine-full
(`initramfs-aarch64-full.cpio` and `rootfs-aarch64-full.ext2`). Nix builds
them; copy them to `.scarlet/images`, or name them with the variables below:

```sh
nix build .#scarlet-image-aarch64-linuxboot-full
```

The initramfs is required: the kernel starts its `/init`, which mounts the
root filesystem. A root filesystem disk from `nix run .#new-rootfs-aarch64-full`
can be used in place of the ext2 image, and keeps the guest's writes:

```sh
SCARLET_QEMU_INITRAMFS=$PWD/result/.scarlet/images/initramfs-aarch64-full.cpio \
SCARLET_QEMU_ROOTFS_IMAGE=$PWD/rootfs-aarch64-full.qcow2 \
SCARLET_QEMU_ROOTFS_IMAGE_FORMAT=qcow2 \
    cargo scarlet run --release --project projects/aarch64-linuxboot-full
```

| Variable | Default |
| --- | --- |
| `SCARLET_QEMU_ACCEL` | `hvf` on a Mac that has it, else `tcg` |
| `SCARLET_QEMU_CPU_AARCH64` | `host` with `hvf`, else `max` (VHE); `cortex-a72` has no VHE |
| `SCARLET_QEMU_VIRTUALIZATION` | `1`; under `hvf` this needs an Apple M3 or later and macOS 15 |
| `SCARLET_QEMU_SMP` / `SCARLET_QEMU_MEMORY` | `4` / `8G` |
| `SCARLET_QEMU_KERNEL_IMAGE` | none: the kernel ELF given, or the BSP's build, converted beside it |
| `SCARLET_QEMU_INITRAMFS` | `.scarlet/images/initramfs-aarch64-full.cpio` |
| `SCARLET_QEMU_ROOTFS_IMAGE` | `.scarlet/images/rootfs-aarch64-full.ext2` |
| `SCARLET_QEMU_DISPLAY` / `SCARLET_QEMU_GPU` | as for aarch64-limine-full |
| `SCARLET_QEMU_NET` / `SCARLET_QEMU_INPUT` / `SCARLET_QEMU_AUDIO` | on (audio on macOS only) |
| `SCARLET_CMDLINE` | `console=ttyAMA0`, and `root=/dev/vblk0 rootfstype=ext2 rootwait` with a root filesystem |

Further arguments go to QEMU. The runner of aarch64-limine-full also offers
eMMC, USB storage, USB networking and hardware video decoding; this one does
not yet.
