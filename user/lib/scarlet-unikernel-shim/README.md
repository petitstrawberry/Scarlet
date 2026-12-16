# C support for Scarlet unikernels

Unikernel images are built from source, and a C application connects to the
kernel through musl. Running unmodified binaries is a separate feature (see
`UNIKERNEL_STD.md` section 11.5).

- [`musl/`](musl/README.md) builds musl so that its system calls become calls of
  `scarlet_unikernel_linux_*` by name, and starts a musl program.
- [`c/`](c/README.md) has the C declarations of those entries and a program that
  checks them directly.
