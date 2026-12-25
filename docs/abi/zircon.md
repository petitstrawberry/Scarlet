# Zircon ABI

The Zircon ABI (`abi-zircon`, ABI name `fuchsia-aarch64`) runs Fuchsia programs
on Scarlet for AArch64. It is at an early stage. It is not part of hosted
kernels, which see only system calls in code they load from files.

## Source layout

`kernel/src/abi/zircon/generic` is the ABI on every architecture. What it has to
know about one is in a directory of its own, so far only `aarch64`: the ABI's
name, the machine in ELF files, where user addresses start, the code of a vDSO
entry, where a call's arguments are, and the registers a thread starts with.

## Entering the kernel

Zircon's system call numbers are private to its kernel and vDSO; a program only
relies on the symbols of `libzircon.so`. Scarlet therefore generates a vDSO of
its own, and gives each call a number of its own. The table in
`kernel/src/abi/zircon/generic/syscall.rs` is the only definition of a call: its name,
its number (the position) and its handler. The vDSO exports every call as
`zx_name` and `_zx_name`.

The kernel accepts a call only from that call's own `svc` in the vDSO. Any other
`svc` ends the process with -1028 (`ZX_TASK_RETCODE_EXCEPTION_KILL`), which is
what Zircon does when nothing handles the exception. Scarlet's native calls have
numbers in a range of their own and are not affected by this check, as in every
other ABI.

## Starting a program

A process starts with the bootstrap handle in `x0`, the vDSO's address in `x1`,
the stack pointer in `sp`, and every other register zero. Programs must be
position independent.

A program whose interpreter is exactly `ld.so.1` is detected as this ABI. One
without an interpreter carries no mark, so name the ABI:

```sh
abi-run fuchsia-aarch64 /bin/program
```

## State

| Part | State |
| --- | --- |
| vDSO, `zx_debug_write`, `zx_process_exit` | Works. |
| Bootstrap channel, handles, VMOs, VMARs | Missing; the bootstrap handle is `ZX_HANDLE_INVALID`. |
| `ld.so.1` | Detected, then refused. |
