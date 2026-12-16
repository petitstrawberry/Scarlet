# RISC-V 64 QEMU virt unikernel without a C library

A C program without a C library, linked with the Scarlet kernel into one image
for QEMU `virt`. The program
([`c/hello.c`](../../user/lib/scarlet-unikernel-shim/c/hello.c)) calls the
kernel's `write` and `exit_group` entries and nothing else, so the image shows
what the kernel alone needs. The release profile is built for size.

The board setup, the linker script and the runner are those of
[riscv64-qemu-virt-unikernel-hello](../riscv64-qemu-virt-unikernel-hello/README.md), which links the same kind of image with musl.

## Build and run

From the dev shell (`nix develop`):

```sh
cargo scarlet build --project projects/riscv64-qemu-virt-unikernel-hello-nolibc --release
cargo scarlet run --project projects/riscv64-qemu-virt-unikernel-hello-nolibc --release
```

`cargo scarlet build` leaves the image without its ELF symbols next to the
executable, as `scarlet.stripped`.
