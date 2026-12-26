# AArch64 Scarlet hosted Scarlet, desktop project

This BSP boots Scarlet as a program on AArch64 Scarlet, like the
[minimum project](../aarch64-user-scarlet-minimum/README.md) whose code it
runs, and shows the hosted system's display in a window of the host's desktop.
The hosted kernel can run this program again.

## Try it

The program boots any initramfs and any ext2 root filesystem that Scarlet can
boot. This puts it, with those of the
[full project](../aarch64-linuxboot-full/README.md), on a disk of the full
project. From the repository root:

```sh
nix build .#scarlet-kernel-aarch64-user-scarlet-desktop -o local/scarlet
nix build .#scarlet-initramfs-aarch64-full -o local/initramfs
nix build .#scarlet-rootfs-aarch64-full -o local/rootfs-full

mkdir -p local/nested/bin local/nested/boot
cp local/scarlet/bin/scarlet local/nested/bin/scarlet
cp local/initramfs/.scarlet/images/initramfs-aarch64-full.cpio local/nested/boot/initramfs.cpio
cp local/rootfs-full/.scarlet/images/rootfs-aarch64-full.ext2 local/nested/boot/root.ext2
chmod 666 local/nested/boot/root.ext2

nix run .#new-rootfs-aarch64-full -- --overlay local/nested nested.qcow2
nix run .#run-aarch64-linuxboot-full -- nested.qcow2
```

Files of an overlay belong to root, and the program writes to its root
filesystem, so the `chmod` lets the user of the desktop start it. In a terminal
of the desktop:

```sh
/bin/scarlet --cpus 3 --memory 1000 /boot/initramfs.cpio /boot/root.ext2
```

A window opens and asks for a new password for the hosted system's root, whose
desktop follows.

## Build

`nix build .#scarlet-kernel-aarch64-user-scarlet-desktop` writes the program to
`result/bin/scarlet`. To build it yourself, in the
[Nix development environment](../../docs/development/README.md#development-environment):

```sh
cargo scarlet build --project projects/aarch64-user-scarlet-desktop --release --locked
```

That program is `bsp/target/aarch64-unknown-scarlet/release/scarlet.stripped`.
The host kernel must be built from a tree that has address spaces.

## Options

```text
scarlet [--cpus N] [--memory MIB] [--size WIDTHxHEIGHT] INITRAMFS ROOTFS [COMMAND [ARGUMENT...]]
```

Start it from a session of the host's desktop. Pointer, wheel and key events
over the window go to the hosted system, and its console is on standard input
and output as in the minimum project. `--size` is the display's initial size in
the host display's own pixels; resizing the window changes the display mode.
Closing the window stops the hosted system. One shared memory object of the
host holds the memory; where the host is itself a hosted system, `--memory` can
be at most 1024.

If the host's window server draws with a GPU, the hosted system has a GPU too:
its SGFX commands run on the host's SGFX, and the GPU draws the window. The root
filesystem needs the driver for it, `/lib/sgfx/libsgfx_hosted.so` with its
manifest, which that of the full project has. Without a GPU in the host, the CPU
draws the display.
