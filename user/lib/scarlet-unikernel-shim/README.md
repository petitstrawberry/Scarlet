# scarlet-unikernel-shim

Minimal static-link support for Scarlet unikernel applications using the
Linux-compatible direct-call ABI.

## Rust shim

`src/lib.rs` provides function-level C ABI symbols (`read`, `write`,
`clock_gettime`, `_exit`, `exit`, `exit_group`, `__errno_location`) that call
the macro-generated `scarlet_unikernel_linux_*` symbols directly. It is not a
complete libc and has no `_start`, allocator, stdio buffering, or TLS.

## musl syscall seam (design decision)

The intended libc integration is a source-level syscall seam replacement in
musl, following the Unikraft syscall-shim approach
(<https://unikraft.org/docs/internals/syscall-shim>), not link-time symbol
interposition.

Reasons:

- GLIBC/Debian userspace already runs on Scarlet's Linux ABI; choosing musl is
  about making the syscall seam directly replaceable, not about handler
  coverage.
- In static musl, the syscall seam lives in internal headers/helpers
  (`src/internal/syscall.h` and per-architecture `syscall_arch.h`). The
  architecture `__syscall0..6` entries use inline assembly (`ecall`/`svc`) or
  internal hidden helpers, so there is no public interposable `__syscall`
  symbol in `libc.a` for `--wrap`/symbol replacement to catch.
- A musl source build can replace that seam with calls to
  `scarlet_unikernel_linux_*` (typed direct entries) for selected syscalls, or
  first route through `scarlet_unikernel_linux_syscall(number, ...)` while
  bootstrapping. The generated per-syscall C symbols and their argument order
  are declared in `c/scarlet_unikernel_linux.h`.

The actual musl source and cross-toolchain are not present in this
environment, and no external toolchain binaries were fetched, so the
repository also contains a freestanding C alternative used to validate the
same link shape: `c/minicrt.c` and `c/hello.c` implement startup syscall
calls, a tiny `printf`, and an `mmap`-backed `malloc` directly against the
generated C symbols. This is a stand-in for musl, not musl itself.
