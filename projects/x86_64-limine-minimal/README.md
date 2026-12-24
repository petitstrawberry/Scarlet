# x86-64 minimal

This project boots Scarlet on QEMU's Q35 machine through UEFI and Limine, with
four CPUs and a shell on the serial port. It is the x86-64 port's first system
and has no disk, desktop or services.

From the repository root, in the Nix development shell:

```sh
cargo make run-x86_64
```

This builds the console programs of `user/bin`, builds the kernel, puts both in
a boot image and starts QEMU. Press Ctrl-A, then X to leave QEMU.

`cargo make debug-x86_64` starts QEMU paused with a GDB server on port 12345.

## Runner settings

| Variable | Default | Effect |
| --- | --- | --- |
| `SCARLET_QEMU_SMP` | `4` | Number of CPUs |
| `SCARLET_QEMU_MEMORY` | `2G` | Memory size |
| `SCARLET_QEMU_ACCEL` | `tcg` | QEMU accelerator. With `kvm`, the guest gets the host's CPU model |
| `SCARLET_QEMU_CMDLINE` | `console=ttyS0 init.exec=/bin/sh` | Kernel command line |
| `SCARLET_QEMU_SERIAL` | `mon:stdio` | Where the serial port goes |
| `SCARLET_QEMU_EXTRA_ARGS` | none | More QEMU arguments, separated by spaces |

## Limits

- `cargo make run-x86_64` includes only the `no_std` programs of `user/bin`.
  `/bin/stemd`, `ls` and the other programs that use Rust's `std` need a Rust
  toolchain with the `x86_64-unknown-scarlet` target, which the Nix development
  shell does not have yet. With one active, build them and start QEMU with:

  ```sh
  cargo make build-userbin-std-release-x86_64
  cargo scarlet run --project projects/x86_64-limine-minimal --release
  ```

  With them, `SCARLET_QEMU_CMDLINE='console=ttyS0 init.exec=/bin/stemd'` starts
  the services and a login prompt instead of a shell.
- PCI devices use the interrupt pins of QEMU's Q35 machine, from a table in the
  kernel. On other machines PCI devices get no interrupts.
- See [what x86-64 lacks](../../docs/architecture/multi-architecture.md#what-x86-64-lacks)
  for the kernel's limits.
