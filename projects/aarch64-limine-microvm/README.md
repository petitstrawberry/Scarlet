# AArch64 Limine MicroVM

This project boots Scarlet with the built-in AArch64 hypervisor enabled, then
starts Firecracker from the Scarlet userspace root filesystem.

Nix builds the kernel and the images; [images.nix](images.nix) describes the
images:

- the initramfs: the SGFX and base bundles, with `microvm-init` as `/init`;
- the root filesystem: the same, the Buildroot Linux userspace, Firecracker
  (the upstream static v1.15.1 release, fetched by Nix) at
  `/systems/linux-aarch64/usr/bin/firecracker`, and the Firecracker
  configuration under [rootfs/systems](rootfs/systems);
- the Limine boot image, with the kernel command line taking the root
  filesystem from `/dev/vblk0`.

## Build and run

From the repository root:

```sh
nix run .#new-disk-aarch64-limine-microvm   # once: ./aarch64-limine-microvm.qcow2
nix run .#run-aarch64-limine-microvm
```

`new-disk` writes a qcow2 copy of the Nix-built root filesystem; the disk
does not refer back to the store and keeps its changes. `run` boots the
Nix-built kernel and initramfs from a read-only boot image with that disk as
the root filesystem. Both accept another disk path as their first argument,
and `run` passes further arguments to [tools/run_aarch64.sh](tools/run_aarch64.sh).

The outputs can also be built on their own:

```sh
nix build .#scarlet-kernel-aarch64-limine-microvm
nix build .#scarlet-boot-aarch64-limine-microvm     # Limine boot image
nix build .#scarlet-rootfs-aarch64-limine-microvm   # root filesystem
```

`microvm-init` mounts the root filesystem, reports each step on the console
(`init.console=` selects it), and starts Firecracker in the Linux AArch64
Environment. It checks for the guest kernel and initramfs
(`/usr/bin/guest-Image`, `/usr/bin/guest-initramfs.cpio.gz`) and the
Firecracker configuration first, and names any that is missing.

The runner defaults to TCG with one CPU and 8 GiB of memory; set
`SCARLET_QEMU_ACCEL`, `SCARLET_QEMU_SMP` and `SCARLET_QEMU_MEMORY` to change
them. Without `nix run`, it boots `.scarlet/images/limine-aarch64-microvm.img`
and `.scarlet/images/rootfs-aarch64-microvm.ext2` from this project, or the
images that `SCARLET_QEMU_BOOT_IMAGE` and `SCARLET_QEMU_ROOTFS_IMAGE` name.
