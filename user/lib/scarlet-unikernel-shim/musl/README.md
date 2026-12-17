# musl for Scarlet unikernels

Builds musl 1.2.5 so that each libc function calls the kernel entries it needs
by name. An image then contains only the system call handlers behind the libc
functions the application links.

- `build.sh <riscv64|aarch64> <out>` unpacks `SCARLET_MUSL_TARBALL` (set by the
  dev shell), applies the changes below and leaves `<out>/lib/libc.a` and
  `<out>/include`.
- `syscall_arch.awk` generates musl's `syscall_arch.h` from
  `../c/scarlet_unikernel_linux.h`. musl writes `__syscall(SYS_write, ...)`; the
  generated macros turn that into a call of `scarlet_unikernel_linux_write`.
  `syscall_numbers.awk` first makes every number a single token.
- `unikernel.patch` makes cancellation points ordinary calls and drops the
  startup check meant for set-user-ID programs.
- `start.c` enters `__libc_start_main` with the arguments, auxiliary vector and
  thread-local template that an ELF loader would have provided. The arguments
  and environment come from the boot command line: `NAME=value` words before
  `--` are the environment, the words after it are `argv[1..]`.
- `hello.c` is the program of the QEMU virt hello projects. `checks.c` replaces
  it in a build with `HELLO_CHECKS` and checks the libc API; `threads.c`,
  `files.c` and `sockets.c` hold its optional thread, file and socket checks.

Numbers exist only while musl is compiled. A call whose number is not a
constant does not compile, so nothing in the image looks a handler up by
number.

## What an application cannot use

These fail to link:

- `syscall()`, `pthread_cancel()` and the `setuid()` family, which pass the
  number at run time. Their sources are removed.
- Any function that needs a call the kernel has no entry for. The undefined
  symbol `scarlet_unikernel_linux_<name>` says which; `alarm`, for example,
  needs `setitimer`. Adding the entry to the kernel's table and to
  `scarlet_unikernel_linux.h` is enough to provide it.

- `clone()`, `posix_spawn()` and what uses them. Their `__clone` returns twice,
  which a function call cannot do, so the build removes it.

musl's `vfork` and signal return are assembly with a trapping instruction. A
system call exception panics. Signal handlers do not use the signal return:
the kernel calls the handler of a signal the program sends itself as a
function (see [Signals](../../../../docs/kernel/unikernel.md#signals)).

## Files and sockets

The calls that take a path and the socket calls have entries, but their
handlers need a kernel [component](../../../../docs/kernel/unikernel.md).
`cargo scarlet` selects the file component for an image that links `openat`
the network component for one that links `socket` and AF_UNIX sockets for one
that links `socketpair`; without the component the call fails with `ENOSYS`.

## Threads

`pthread_create` calls `scarlet_unikernel_linux_clone_thread`, which starts a
function on a new thread instead of returning twice. A detached thread ends in
`scarlet_unikernel_linux_exit_unmap`, which releases the stack the thread is
running on. `cargo scarlet` selects the kernel's `unikernel-scheduler` component
for an image that links the first of these.

The kernel's handlers run on the calling thread's stack, and the kernel backs
the whole stack with memory when the thread starts. A stack smaller than 68 KiB
is enlarged to that; one the application supplies itself must have at least
64 KiB below the thread's start arguments, or `pthread_create` returns `EAGAIN`.

## Floating point

The kernel is soft-float, so musl is too. musl supports that on RISC-V. On
AArch64 the build removes the floating-point and NEON assembly in favour of the
generic C versions, and `setjmp` does not save `d8`-`d15`.

## Linker script

The BSP's linker script provides `__TLS_START`, `__TLS_DATA_END`, `__TLS_END`,
the constructor and destructor arrays, and a `.got` section inside the kernel
image range. musl reaches weak symbols through the GOT, and a GOT placed after
`__KERNEL_SPACE_END` is not mapped.
