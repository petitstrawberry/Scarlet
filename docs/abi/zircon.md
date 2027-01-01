# Zircon ABI

The Zircon ABI (`abi-zircon`, ABI name `fuchsia-aarch64`) runs Fuchsia programs
on Scarlet for AArch64, with Fuchsia's own `ld.so.1` and libraries. It is not
part of hosted kernels, which see only system calls in code they load from
files.

## Running a program

Put the program and what it links to into the ABI's root,
`/systems/fuchsia-aarch64`. The dynamic linker and the libraries go to `/lib`
there:

```text
/systems/fuchsia-aarch64/lib/ld.so.1
/systems/fuchsia-aarch64/lib/libfdio.so
/systems/fuchsia-aarch64/bin/hello
```

Both files are in the Fuchsia IDK, `ld.so.1` in
`arch/arm64/sysroot/dist/lib` and `libfdio.so` in `arch/arm64/dist`. A Rust
program for the target `aarch64-unknown-fuchsia` needs nothing else.

```sh
abi-run fuchsia-aarch64 /bin/hello
```

A program whose interpreter is exactly `ld.so.1` is detected as this ABI. One
without an interpreter carries no mark, so it always needs the name.

## Source layout

`kernel/src/abi/zircon/generic` is the ABI on every architecture. What it has to
know about one is in a directory of its own, so far only `aarch64`: the ABI's
name, the machine in ELF files, where user addresses start, the code of a vDSO
entry, where a call's arguments are, the registers a thread starts with, and what
`zx_system_get_features` says of the CPU.

## Entering the kernel

Zircon's system call numbers are private to its kernel and vDSO; a program only
relies on the symbols of `libzircon.so`. Scarlet therefore generates a vDSO of
its own, and gives each call a number of its own. The tables in
`kernel/src/abi/zircon/generic/syscall.rs` are the only definition of a call: its name,
its number (the position) and its handler. The vDSO exports every call as
`zx_name` and `_zx_name`. It also exports the calls that are missing, because
the dynamic linker has to resolve them; they print their name and return
`ZX_ERR_NOT_SUPPORTED`.

The kernel accepts a call only from that call's own `svc` in the vDSO, which a
process cannot unmap or replace. Any other `svc` ends the process with -1028
(`ZX_TASK_RETCODE_EXCEPTION_KILL`), which is what Zircon does when nothing
handles the exception. Scarlet's native calls have numbers in a range of their
own and are not affected by this check, as in every other ABI.

## Starting a program

The kernel does what a program launcher does on Fuchsia. It maps the dynamic
linker (or the program, if it names none), the vDSO and a stack, and puts the
start messages into a channel, whose other end is the first thread's first
argument. The standard streams that the process inherits from Scarlet become
sockets; without them, output goes to the debug log. The dynamic linker's loader
service is the kernel too: it answers with files from `/lib`.

## Objects

Channels, VMOs, VMARs, events, ports, threads and the rest live in
`kernel/src/abi/zircon/generic` and belong to this ABI alone, as do handles and their
rights. Scarlet Native programs cannot hold them.

- A VMO gets a page when the page is first written or mapped in. Its pages stay
  until the VMO goes, also after `ZX_VMO_OP_DECOMMIT`, which only clears them.
- A child made with `ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE` copies a page when
  it first maps or writes the page. `ZX_VMO_CHILD_SNAPSHOT` copies at once.
- Shrinking a VMO does not take pages away from where they are mapped.
- The files of programs and libraries are read into new VMOs each time, so
  processes do not share their code.
- VMARs keep the tree of regions; the VM manager keeps the mappings.
- Moving futex waiters to another futex wakes them instead, and futex owners do
  not inherit priority.

## State

| Part | State |
| --- | --- |
| C and Rust programs, threads, locks, clocks, standard output | Works. |
| Channels with `zx_channel_call`, events, ports, timers | Works. Ports take no interrupts. |
| Files | Missing. A process has no namespace. |
| Sockets of one's own, streams, FIFOs | Missing. |
| VMO slices and references | Missing. |
| Starting processes, jobs, exceptions, debugging | Missing. A fault ends the process as in Scarlet Native. |
| Reading a standard stream | Blocks where a socket returns `ZX_ERR_SHOULD_WAIT`. |
