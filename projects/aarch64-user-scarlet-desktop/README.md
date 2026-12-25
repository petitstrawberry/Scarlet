# AArch64 Scarlet hosted Scarlet, desktop project

This BSP boots Scarlet as a program on AArch64 Scarlet, like the
[minimum project](../aarch64-user-scarlet-minimum/README.md) whose code it
runs, and shows the hosted system's display in a window of the host's desktop.
The hosted kernel can run this program again.

## Try it

From the repository root, with nothing but Nix:

```sh
nix run .#new-rootfs-aarch64-scarlet-on-scarlet    # once: ./rootfs-aarch64-scarlet-on-scarlet.qcow2
nix run .#run-aarch64-linuxboot-full -- rootfs-aarch64-scarlet-on-scarlet.qcow2
```

The first command writes a disk of the
[full project](../aarch64-linuxboot-full/README.md) that also holds this program
and a copy of the project's own initramfs and root filesystem. The second boots
that disk. In a terminal of its desktop:

```sh
/bin/scarlet --cpus 3 --memory 1000 /boot/initramfs.cpio /boot/root.ext2
```

A window opens and asks for a new password for the hosted system's root, whose
desktop follows.

The program has no images of its own: it boots any initramfs and any ext2 root
filesystem that Scarlet can boot. The user who starts it needs write access to
the root filesystem.

## Build

`nix build .#scarlet-kernel-aarch64-user-scarlet-desktop` writes the program to
`result/bin/scarlet`. To build it yourself, in the
[Nix development environment](../../docs/development/README.md#development-environment):

```sh
cargo scarlet build --project projects/aarch64-user-scarlet-desktop --release --locked
```

That program is `bsp/target/aarch64-unknown-scarlet/release/scarlet.stripped`.
To use other files, put them into a
[local overlay](../../docs/development/qemu.md) for `new-rootfs-aarch64-full`.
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
host holds the memory, so `--memory` can be at most 1024.

The display is drawn by the CPU at every level: the hosted system has no GPU.
