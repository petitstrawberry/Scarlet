# AArch64 QEMU virt unikernel

A C program on musl, linked with the Scarlet kernel into one image for QEMU
`virt`. The BSP is the application: `bsp/src/main.rs` sets up the board and
enters [musl](../../user/lib/scarlet-unikernel-shim/musl/README.md). The program
(`musl/hello.c`) prints one line and exits with status 0.

Set `HELLO_CHECKS=1` for the build to link a program that checks the libc API
(`musl/checks.c`) and then the kernel's entries directly (`c/entries.c`)
instead. Its exit status is the number of failed checks.

The kernel provides only the Linux arm64 boot entry (`_head`, the Image
header). This project owns the board:

- `bsp/lds/aarch64_qemu_virt.ld` links the image at `0x40200000`, the RAM base
  plus the Image header's `text_offset`.
- `scarlet_unikernel_platform_init` registers the generic timer and the GICv3
  at `0x0800_0000`/`0x080a_0000` (`-machine virt,gic-version=3`).
- The console is the PL011 the kernel finds in the FDT.

The C program and musl call the kernel's Linux entries by name, so only the
calls they make are linked. A trapping system call panics.

## Components

Components are kernel features, described in
[Unikernel components](../../docs/kernel/unikernel.md). None is named in
`scarlet.toml`; `cargo scarlet` turns one on when the program links what it
provides:

- `unikernel-scheduler`: more than one task. Without it the application is the
  only execution context and interrupts stay masked. A call that waits stops the
  CPU until an interrupt is pending and services it; otherwise pending
  interrupts are serviced at the next system call. Selected by `pthread_create`.
- `unikernel-fs`: a root file system in memory and the calls that take a path.
  Selected by `open`.
- `unikernel-network`: the network stack and sockets. Selected by `socket`.
  This project registers no network device, so only the loopback interface
  exists.
- `unikernel-local-sockets`: AF_UNIX sockets. Selected by `socketpair`.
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

With `HELLO_CHECKS=1`, each of these adds checks and the component they use:

| Variable | Checks | Component |
| --- | --- | --- |
| `HELLO_THREADS=1` | `musl/threads.c` | scheduler |
| `HELLO_FILES=1` | `musl/files.c` | files |
| `HELLO_SOCKETS=1` | `musl/sockets.c`: TCP and UDP over loopback, a socket pair | network, local sockets |

`SCARLET_UNIKERNEL_CMDLINE` is passed to the image as its boot command line.

## Build and run

From the dev shell (`nix develop`):

```sh
cargo scarlet build --project projects/aarch64-qemu-virt-unikernel-hello --release
cargo scarlet run --project projects/aarch64-qemu-virt-unikernel-hello --release
```

QEMU passes the FDT in `x0` only to a Linux Image, so `tools/run.sh` converts
the ELF to a flat Image first. It boots the image and exits with the
application's status, read from the console.

It uses HVF on an Apple Silicon Mac and KVM on an AArch64 Linux host that gives
access to `/dev/kvm`, and TCG elsewhere. `SCARLET_QEMU_ACCEL` (`hvf`, `kvm` or
`tcg`) overrides the choice; an accelerator that fails is not retried with
another. The board's GICv3 rules out KVM on a host whose interrupt controller is
a GICv2, such as a Raspberry Pi 4: set `SCARLET_QEMU_ACCEL=tcg` there.

No entropy source is selected, so `getrandom` returns values that are not
suitable for cryptography.
