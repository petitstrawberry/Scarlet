# AArch64 Scarlet hosted Scarlet, desktop project

This BSP boots Scarlet as a program on AArch64 Scarlet, like the
[minimum project](../aarch64-user-scarlet-minimum/README.md) whose code it
runs, and shows the hosted system's display in a window of the host's desktop.
The hosted kernel can run this program again.

From the repository's [Nix development environment](../../docs/development/README.md#development-environment):

```sh
cargo scarlet build --project projects/aarch64-user-scarlet-desktop --release --locked
```

The program is `bsp/target/aarch64-unknown-scarlet/release/scarlet.stripped`.
It needs an initramfs and an ext2 root filesystem with the desktop, at a
writable path of the host. This project does not build them.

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
