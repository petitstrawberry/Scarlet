# AArch64 Scarlet hosted Scarlet, minimum project

This BSP boots Scarlet as a program on AArch64 Scarlet. The host kernel runs
its user tasks in [guest address spaces](../../docs/architecture/user-mode-kernel.md#scarlet-as-the-host),
so it needs no virtualization hardware, and the hosted kernel can run this
program again. It has a writable ext2 root and a console on its standard input
and output.

From the repository's [Nix development environment](../../docs/development/README.md#development-environment):

```sh
cargo scarlet build --project projects/aarch64-user-scarlet-minimum --release --locked
nix build .#scarlet-image-aarch64-user-linux-minimum
```

The first command makes the program,
`bsp/target/aarch64-unknown-scarlet/release/scarlet.stripped`. The second makes
the initramfs and the root filesystem, which are those of the
[Linux project](../aarch64-user-linux-minimum/README.md). Put the three files
into the root filesystem of the host, for example with a
[local overlay](../../docs/development/qemu.md), the root filesystem at a
writable path. The host kernel must be built from a tree that has guest address
spaces.

```text
scarlet [--cpus N] [--memory MIB] INITRAMFS ROOTFS [COMMAND [ARGUMENT...]]
```

The default is 256 MiB of memory. Without a command it starts the login service
on the console; press **Ctrl-]** followed by **q** to stop it. With one it runs
the command, powers off, and exits with the command's status. To nest, the root
filesystem of the outer instance contains the same three files, and its memory
must hold the inner instance's:

```sh
scarlet --memory 512 /boot/initramfs.cpio /boot/root.ext2 \
    /bin/scarlet --memory 128 /boot/initramfs.cpio /boot/root.ext2 /bin/hello
```

`guest-space-test` from `user/std-bin` checks the guest address spaces of the
kernel it runs on, whether that kernel is hosted or not.
