# Offline C link-check (stand-in for musl)

These files are a freestanding C runtime used only because the musl source
and cross-toolchain are absent in this environment; no external toolchain
binaries were fetched.

- `scarlet_unikernel_linux.h`: declarations for the macro-generated C symbols.
- `minicrt.c`: `mini_crt_start()` invokes the same startup syscall family musl
  uses (`set_tid_address`, `set_robust_list`, `rt_sigaction`,
  `rt_sigprocmask`, `ioctl`, `getrandom`, `brk` query), provides `printf` via
  `writev`, and an `mmap`-backed bump `malloc`.
- `hello.c`: calls `printf` and `malloc`.

Compile for RISC-V (from the repository root):

```sh
clang --target=riscv64-unknown-none-elf -march=rv64imac -mabi=lp64 \
  -mcmodel=medany -ffreestanding -fno-stack-protector -fno-pic -O2 \
  -c user/lib/scarlet-unikernel-shim/c/minicrt.c -o minicrt.o
clang --target=riscv64-unknown-none-elf -march=rv64imac -mabi=lp64 \
  -mcmodel=medany -ffreestanding -fno-stack-protector -fno-pic -O2 \
  -c user/lib/scarlet-unikernel-shim/c/hello.c -o hello.o
```

The probe links those objects with the Scarlet unikernel kernel and calls
`mini_crt_start` from `scarlet_unikernel_main`.
