# RISC-V 64 QEMU virt unikernel

A C program on musl, linked with the Scarlet kernel into one image for QEMU
`virt`. The BSP is the application: `bsp/src/main.rs` sets up the board and
enters [musl](../../user/lib/scarlet-unikernel-shim/musl/README.md). The program
(`musl/hello.c`) prints one line and exits with status 0.

Set `HELLO_CHECKS=1` for the build to link a program that checks the libc API
(`musl/checks.c`) and then the kernel's entries directly (`c/entries.c`)
instead. Its exit status is the number of failed checks.

The kernel provides only the Linux boot entry (`_sbi_start`). This project owns
the board:

- `bsp/lds/riscv64_qemu_virt.ld` links the image at its physical load address
  `0x84000000`, above OpenSBI.
- `scarlet_unikernel_platform_init` registers SBI TIME and SBI IPI (QEMU's
  ACLINT belongs to OpenSBI) and the PLIC at `0x0c00_0000`.
- The console is the SBI debug console.

The C program and musl call the kernel's Linux entries by name, so only the
calls they make are linked. A trapping system call panics.

## Components

Components are kernel features. Neither is named in `scarlet.toml`:

- `unikernel-scheduler`: more than one task. Without it the application is the
  only execution context and interrupts stay masked. A call that waits stops the
  CPU until an interrupt is pending and services it; otherwise pending
  interrupts are serviced at the next system call. `cargo scarlet` turns it on
  when the program links `pthread_create`.
- `unikernel-terminal`: terminal ioctls, controlling terminals and job control.
  It turns the scheduler on. Without it no object is a terminal, so terminal
  ioctls return `-ENOTTY`.

To build a variant, turn a feature on in `scarlet.local.toml`:

```toml
[bsp.kernel.features]
unikernel-terminal = true
```

`unikernel-scheduler = false` keeps the scheduler off even if the program links
`pthread_create`, which then fails with `EAGAIN`.

Set `HELLO_THREADS=1` for the build to include the thread checks
(`musl/threads.c`) with the other checks, and with them the scheduler.

## Build and run

From the dev shell (`nix develop`):

```sh
cargo scarlet build --project projects/riscv64-qemu-virt-unikernel-hello --release
cargo scarlet run --project projects/riscv64-qemu-virt-unikernel-hello --release
```

`tools/run.sh` boots the image and exits with the application's status, read
from the console: QEMU itself exits with 0 under OpenSBI even for a failure.

No entropy source is selected, so `getrandom` returns values that are not
suitable for cryptography.
