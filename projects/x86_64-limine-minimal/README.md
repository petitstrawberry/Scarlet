# x86-64 minimal

This project boots Scarlet on QEMU's Q35 machine through UEFI and Limine, with
four CPUs and a shell on the serial port. It is the x86-64 port's first system
and has no disk or desktop.

From the repository root, in the Nix development shell:

```sh
cargo make run-x86_64
```

This builds the programs of `user/bin` and `user/std-bin`, builds the kernel,
puts them in a boot image and starts QEMU. Press Ctrl-A, then X to leave QEMU.

`cargo make debug-x86_64` starts QEMU paused with a GDB server on port 12345.

## Running in Bochs

QEMU has no VMX unless it runs on KVM. Bochs emulates it on any host:

```sh
cargo make run-x86_64-bochs
```

This starts Bochs with two CPUs and the same shell on the serial port. Press
Ctrl-A to leave it. Once the user programs are built, this rebuilds only the
kernel:

```sh
cargo scarlet run --project projects/x86_64-limine-minimal --release -- --bochs
```

| Variable | Default | Effect |
| --- | --- | --- |
| `SCARLET_BOCHS_SMP` | `2` | Number of CPUs |
| `SCARLET_BOCHS_MEMORY` | `1024` | Memory size in MiB |
| `SCARLET_BOCHS_CPU` | `corei7_skylake_x` | CPU model |
| `SCARLET_BOCHS_CMDLINE` | `console=ttyS0 init.exec=/bin/sh` | Kernel command line |

## Runner settings

| Variable | Default | Effect |
| --- | --- | --- |
| `SCARLET_QEMU_SMP` | `4` | Number of CPUs |
| `SCARLET_QEMU_MEMORY` | `2G` | Memory size |
| `SCARLET_QEMU_ACCEL` | `tcg` | QEMU accelerator. With `kvm`, the guest gets the host's CPU model |
| `SCARLET_QEMU_CMDLINE` | `console=ttyS0 init.exec=/bin/sh` | Kernel command line |
| `SCARLET_QEMU_SERIAL` | `mon:stdio` | Where the serial port goes |
| `SCARLET_QEMU_EXTRA_ARGS` | none | More QEMU arguments, separated by spaces |

With `SCARLET_QEMU_CMDLINE='console=ttyS0 init.exec=/bin/stemd'`, the system
starts the services and a login prompt instead of a shell.

## Limits

- PCI devices use the interrupt pins of QEMU's Q35 machine, from a table in the
  kernel. On other machines PCI devices get no interrupts.
- See [what x86-64 lacks](../../docs/architecture/multi-architecture.md#what-x86-64-lacks)
  for the kernel's limits.
