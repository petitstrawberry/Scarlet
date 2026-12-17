# C support for Scarlet unikernels

Unikernel images are built from source, and a C application connects to the
kernel through musl. A program can also call the kernel's entries without a C
library. Running unmodified binaries is a separate feature.

- [`musl/`](musl/README.md) builds musl so that its system calls become calls of
  `scarlet_unikernel_linux_*` by name, and starts a musl program.
- [`sqlite/`](sqlite/README.md) builds SQLite for databases in memory and has a
  program that queries one.
- `net/httpd.c` is a small HTTP server over the socket and file calls, the
  program of the
  [httpd project](../../../projects/aarch64-qemu-virt-unikernel-httpd/README.md).
- [`c/`](c/README.md) has the C declarations of those entries, a program that
  checks them directly and one that runs without a C library.
