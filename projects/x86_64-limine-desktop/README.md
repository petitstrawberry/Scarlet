# x86-64 Limine desktop (Nix-built)

The Scarlet desktop on QEMU's Q35 machine, booted through UEFI and Limine: the
SGFX, base and CLI bundles in the initramfs, and the `desktop` bundle on an
ext2 root. [images.nix](images.nix) describes the images; the kernel is built
from this tree by scarlet-sdk's `lib.mkKernel`.

```sh
nix run .#new-rootfs-x86_64-desktop   # once: ./rootfs-x86_64-desktop.qcow2
nix run .#run-x86_64-limine-desktop   # boot with that disk
```

The first login asks for a new password for `root`. The keyboard and mouse are
USB devices. With a display that has GL, the GPU is `virtio-gpu-gl-pci` and the
desktop is drawn through SGFX's virgl driver; otherwise the CPU draws it.
[The QEMU guide](../../docs/development/qemu.md) lists the runner's variables.

```sh
nix build .#scarlet-image-x86_64-limine-desktop   # every image
nix build .#scarlet-boot-x86_64-limine-desktop    # the boot partition the run uses
nix build .#scarlet-rootfs-x86_64-desktop         # the root filesystem a new disk copies
```

## Not on x86-64

- Linux programs, and so the Buildroot bundles: the kernel has no
  [Linux ABI for x86-64](../../docs/architecture/multi-architecture.md#what-x86-64-lacks).
  That is why this project is not named `-full`.
- The scarlet-ui widget factory, Carmine, Vellum, Boxcraft, Cadence and Myrica,
  which are published for AArch64 only, and Kureha Code, which is published for
  AArch64 and RISC-V 64.
- The Vulkan loader, which has no x86-64 build.
- The native Rust toolchain.

Each application comes back when its project publishes an x86-64 build and the
`s.only` around its layer in [the desktop bundle](../../bundles/desktop/bundle.nix)
is widened.
