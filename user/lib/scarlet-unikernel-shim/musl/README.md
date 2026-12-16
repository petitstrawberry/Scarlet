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
  thread-local template that an ELF loader would have provided.
- `hello.c` is the program of the QEMU virt hello projects.

Numbers exist only while musl is compiled. A call whose number is not a
constant does not compile, so nothing in the image looks a handler up by
number.

## What an application cannot use

These fail to link:

- `syscall()`, `pthread_cancel()` and the `setuid()` family, which pass the
  number at run time. Their sources are removed.
- Any function that needs a call the kernel has no entry for. The undefined
  symbol `scarlet_unikernel_linux_<name>` says which; `fopen`, for example,
  needs `openat`. Adding the entry to the kernel's table and to
  `scarlet_unikernel_linux.h` is enough to provide it.

musl's thread exit, `clone`, `vfork` and signal return are assembly with a
trapping instruction. A system call exception panics.

## Floating point

The kernel is soft-float, so musl is too. musl supports that on RISC-V. On
AArch64 the build removes the floating-point and NEON assembly in favour of the
generic C versions, and `setjmp` does not save `d8`-`d15`.

## Linker script

The BSP's linker script provides `__TLS_START`, `__TLS_DATA_END`, `__TLS_END`,
the constructor and destructor arrays, and a `.got` section inside the kernel
image range. musl reaches weak symbols through the GOT, and a GOT placed after
`__KERNEL_SPACE_END` is not mapped.
