# The kernel's Linux entries in C

- `scarlet_unikernel_linux.h` declares the entries the kernel generates from its
  system call table. The musl build reads it too.
- `hello.c` is a program without a C library: it writes one line and exits. The
  QEMU virt hello-nolibc projects
  ([RISC-V](../../../../projects/riscv64-qemu-virt-unikernel-hello-nolibc/README.md),
  [AArch64](../../../../projects/aarch64-qemu-virt-unikernel-hello-nolibc/README.md))
  link it.
- `entries.c` checks memory, waiting, event and identity entries by calling them
  directly. The program in `../musl/checks.c` runs it after its own checks.

The QEMU virt hello projects
([RISC-V](../../../../projects/riscv64-qemu-virt-unikernel-hello/README.md),
[AArch64](../../../../projects/aarch64-qemu-virt-unikernel-hello/README.md))
build, link and boot `entries.c` when `HELLO_CHECKS` is set.
