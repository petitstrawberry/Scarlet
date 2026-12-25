# AArch64 Scarlet hosted Scarlet, desktop project

This BSP boots Scarlet as a program on AArch64 Scarlet, like the
[minimum project](../aarch64-user-scarlet-minimum/README.md) whose code it
runs, and shows the hosted system's display in a window of the host's desktop.
The hosted kernel can run this program again.

From the repository's [Nix development environment](../../docs/development/README.md#development-environment):

```sh
cargo scarlet build --project projects/aarch64-user-scarlet-desktop --release --locked
nix build .#scarlet-image-aarch64-user-scarlet-desktop
```

The first command makes the program,
`bsp/target/aarch64-unknown-scarlet/release/scarlet.stripped`. The second makes
the initramfs and a root filesystem with the desktop, without the Debian
userspace of the full project.

## Try it on the full project

Put the three files into a [local overlay](../../docs/development/qemu.md) and
make a disk of the full project with it. The host kernel must be built from a
tree that has address spaces, so take both from the same checkout:

```sh
project=aarch64-user-scarlet-desktop
overlay=local/scarlet-on-scarlet
mkdir -p $overlay/bin $overlay/boot
install -m 755 projects/$project/bsp/target/aarch64-unknown-scarlet/release/scarlet.stripped $overlay/bin/scarlet
install -m 644 result/initramfs-aarch64-user-linux-minimum.cpio $overlay/boot/initramfs.cpio
install -m 666 result/rootfs-$project.ext2 $overlay/boot/root.ext2

nix run .#new-rootfs-aarch64-full -- --overlay $overlay scarlet-on-scarlet.qcow2
nix run .#run-aarch64-linuxboot-full -- scarlet-on-scarlet.qcow2
```

The hosted system writes to its root filesystem. Files of an overlay belong to
root, so mode 666 lets the user of the desktop start it. In a terminal of the
host's desktop:

```sh
/bin/scarlet --cpus 3 --memory 1000 /boot/initramfs.cpio /boot/root.ext2
```

## Options

```text
scarlet [--cpus N] [--memory MIB] [--size WIDTHxHEIGHT] INITRAMFS ROOTFS [COMMAND [ARGUMENT...]]
```

Start it from a session of the host's desktop. Pointer, wheel and key events
over the window go to the hosted system, and its console is on standard input
and output as in the minimum project. `--size` is the display's initial size in
the host display's own pixels; resizing the window changes the display mode.
Closing the window stops the hosted system. One shared memory object of the
host holds the memory, so `--memory` can be at most 1024.

The display is drawn by the CPU at every level: the hosted system has no GPU.
