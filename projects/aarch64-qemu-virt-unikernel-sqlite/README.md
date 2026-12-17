# AArch64 QEMU virt unikernel with SQLite

SQLite and a C program on musl, linked with the Scarlet kernel into one image
for QEMU `virt`. The program
([`sqlite/demo.c`](../../user/lib/scarlet-unikernel-shim/sqlite/demo.c)) builds
two tables in a database in memory and checks queries against them: an indexed
aggregate, a join with grouping, a recursive query, updates and a constraint.
Its exit status is the number of failed checks.

There is no file system in the image. [SQLite](../../user/lib/scarlet-unikernel-shim/sqlite/README.md)
is built without its operating system layer and the program supplies one in
which opening a file fails, so only `:memory:` databases work.

The board setup, the linker script and the runner are those of
[aarch64-qemu-virt-unikernel-hello](../aarch64-qemu-virt-unikernel-hello/README.md).
The scheduler stays off: SQLite is built for one thread. The release profile is
built for size.

The linker script reserves 1 MiB for the program's stack (`.application_stack`).
Nothing guards the stack, so a statement that nests deeper than that would
overwrite what lies below.

## Build and run

From the dev shell (`nix develop`), which provides the SQLite source as
`SCARLET_SQLITE_TARBALL`:

```sh
cargo scarlet build --project projects/aarch64-qemu-virt-unikernel-sqlite --release
cargo scarlet run --project projects/aarch64-qemu-virt-unikernel-sqlite --release
```
