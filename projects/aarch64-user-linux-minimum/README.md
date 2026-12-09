# AArch64 Linux hosted Scarlet, minimum project

This BSP boots Scarlet as a host process on AArch64 Linux with 4096-byte pages.
It uses the shared hosted runtime to execute existing guest ELFs in AArch64
address-space workers. The project provides a writable ext2 root and a host
terminal connected to Scarlet's TTY for boot and ELF execution validation.

On the AArch64 Linux host, from the repository's [Nix development environment](../../docs/development/README.md#development-environment):

```sh
getconf PAGE_SIZE  # 4096
cargo scarlet build --project projects/aarch64-user-linux-minimum --release --locked
SCARLET_RELEASE=1 projects/aarch64-user-linux-minimum/tools/run_linux.sh
```

`cargo scarlet build` compiles the BSP, a Linux program, in place. The
runner passes it the project's images, which it builds from the repository
flake (`scarlet-image-aarch64-user-linux-minimum`, described in
[images.nix](images.nix)). The newc initramfs boots the regular Scarlet
`/init` built without the UI suite. The ext2 root uses the `base` and
`cli-utils` bundles. The guest writes to its root, so the runner boots a copy
at `.scarlet/images/rootfs-aarch64-user-linux-minimum.ext2`, made on the first
run and kept afterwards; delete it to start from a fresh root. `SCARLET_KERNEL`
and `SCARLET_IMAGES` name an already built kernel and image directory instead.
`/init` mounts `/dev/hostroot` and starts the base distribution's `stemd`,
which starts the login service on `/dev/tty0`.

Log in as `root` with an empty password at the local terminal, then run
`/bin/hello`. It is the base bundle's existing AArch64 Scarlet ELF and uses the
installed `/bin/scarlet-ld` interpreter. Expect `Hello, world!` and
`file = scarlet rust std` before the shell prompt returns. Press **Ctrl-]** followed
by **q** to stop the host instance and restore the terminal settings.

To run the automated version of the same test, after the release build:

```sh
python3 projects/aarch64-user-linux-minimum/tools/smoke_elf.py
```

The smoke test opens a PTY and starts the runner, which reuses the writable
root left by earlier boots.
