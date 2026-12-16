# SQLite for Scarlet unikernels

Compiles the SQLite amalgamation for an image without a file system, where
every database is in memory.

- `build.sh <riscv64|aarch64> <musl out> <out>` unpacks `SCARLET_SQLITE_TARBALL`
  (set by the dev shell) and leaves `<out>/sqlite3.o` and `<out>/include`. It
  builds SQLite without its operating system layer, for one thread, and without
  the features that need files, a dynamic loader or the time zone database; the
  script lists the options. Each function is in its own section, so the link
  keeps only what the application reaches.
- `os.c` is the operating system layer SQLite asks for: random bytes, the time
  and sleeping from musl, and an `xOpen` that fails.
- `demo.c` is the program of the
  [AArch64 QEMU virt SQLite project](../../../../projects/aarch64-qemu-virt-unikernel-sqlite/README.md).
  It builds two tables in memory and checks queries against them.
