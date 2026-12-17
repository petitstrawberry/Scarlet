# Unikernel components

A unikernel image is the kernel linked with one application. The application
calls the Linux handlers by name (`scarlet_unikernel_linux_<name>`), and the
linker drops every handler nothing calls. What a handler needs behind it, such
as a file system or the network stack, is a component: a kernel feature that is
off unless the image selects it. The projects that build such images are in
[uni-scarlet](https://github.com/petitstrawberry/uni-scarlet).

## Components

| Feature | Provides | Selected when the image links |
| --- | --- | --- |
| `unikernel-scheduler` | More than one task, preemption, blocking by switching tasks | `clone_thread` (`pthread_create`) |
| `unikernel-terminal` | Terminal ioctls, controlling terminals, job control; turns the scheduler on | by name only |
| `unikernel-fs` | A root file system in memory, the boot initramfs, and the calls that take a path | `openat` (`open`, `fopen`) |
| `unikernel-procfs` | The synthesized files of `/proc` and `/sys`; turns the file component on | by name only |
| `unikernel-ext2`, `unikernel-fat32` | That file system on a block device; turns the file component on | by name only |
| `unikernel-network` | The Internet protocols (TCP, UDP, ICMP over IPv4) and the socket calls | `socket` |
| `unikernel-local-sockets` | AF_UNIX sockets and socket pairs; turns the network component on | `socketpair` |

`cargo scarlet` builds an image, looks for the symbols in the third column and
builds it again with the features they name
(`[package.metadata.scarlet.link-features]` in
[kernel/Cargo.toml](../../kernel/Cargo.toml)). A project can also name a feature,
or turn one off, in `scarlet.toml` or `scarlet.local.toml`:

```toml
[bsp.kernel.features]
unikernel-procfs = true
```

A call whose component is off returns `-ENOSYS`, and `socket(AF_UNIX)` without
the local socket component returns `-EAFNOSUPPORT`. A program that uses named
local sockets but never `socketpair` names that component itself.

A unikernel is an end host: the network component has no packet forwarding or
address translation.

Without the scheduler the application is the only execution context. Interrupts
stay masked and are serviced when a call waits and at each system call; the
network stack's receive work runs there too, so sockets work in both modes.

## Devices

The kernel discovers no devices in a unikernel. The BSP's
`scarlet_unikernel_platform_init` registers the interrupt and timer controllers
and the drivers it wants, then asks the kernel to match them against the FDT:

```rust
use scarlet::drivers::virtio::device::{
    VIRTIO_MMIO_NET, VIRTIO_MMIO_RNG, register_mmio_driver_with,
};

register_mmio_driver_with(&[VIRTIO_MMIO_NET, VIRTIO_MMIO_RNG]);
scarlet::drivers::rtc::pl031::register_pl031_rtc();
scarlet::unikernel::probe_devices();
```

Only the drivers named there are linked. `VIRTIO_MMIO_BLOCK`, `_NET`, `_GPU`,
`_INPUT`, `_RNG` and `_SOUND` exist; `_NET` does nothing without the network
component. A virtio-rng device becomes the source of `getrandom`, and an RTC
sets the wall clock.

## Boot command line

The bootloader's command line (`-append` in QEMU) is split at spaces, with no
quoting:

- `mount=<device>:<type>:<path>` mounts a file system on a block device (see
  [Files](#files)).
- `ip=<address> mask=<mask> gw=<gateway>` configure the first network
  interface. `ip=dhcp` asks a DHCP server for them once, before the
  application starts; the lease is not renewed. The messages are built and
  read by `user/lib/scarlet-dhcp`, which the full system's `netcfgd` uses too.
- With musl, `NAME=value` words before `--` become the environment and the words
  after `--` become `argv[1..]`.
- `scarlet_unikernel_cmdline(buffer, size)` copies the whole line for a program
  without a C library.

## Files

With the file component the root is a tmpfs. An initramfs the bootloader passes
(`-initrd`, a `newc` cpio archive) is unpacked into it before the application
starts; device nodes in the archive are skipped. `mount` can add further tmpfs
mounts. `scarlet::unikernel::fs::unpack_cpio` unpacks an archive the BSP
embedded itself.

A file system on a block device is the one component the application cannot
select: nothing in its code says what a disk holds. The project names it
(`unikernel-ext2 = true`), and the boot command line mounts it once the BSP has
probed the devices:

```
mount=vblk0:ext2:/data
```

Block devices are named `vblk0`, `vblk1`, ... in the order they are found. A type
the image does not link fails to mount with a message on the console, and the
application starts anyway. A BSP that decides for itself calls
`scarlet::unikernel::mount_block_device("vblk0", "ext2", "/data")`.

Standard input, output and error are the boot console. Reading returns a line
at a time.

## Signals

Nothing returns to user mode, so the kernel never builds a signal frame. A
signal a thread sends itself (`raise`, `abort`, `kill(getpid(), ...)`) is acted
on before the call returns: its handler is called as a function, with a null
context argument, or the default action ends the application with status
128 plus the signal number. A blocked signal waits until the mask unblocks it.
A signal for another thread fails with `ENOSYS`, and a timer's signal stays
pending.

## Compared with other unikernels

An image can do what a typical library operating system such as Unikraft offers
a C program built from source: libc, threads, a RAM file system filled from an
initrd, ext2 on virtio-blk, TCP/IP sockets over virtio-net with DHCP, entropy, a wall clock, arguments and
environment from the command line. Not available:

- More than one CPU. The application runs on the boot CPU.
- File systems shared with the host (9p, virtiofs).
- IPv6 sockets.
- Signals that interrupt a thread: one from a timer, or for another thread.
- `fork`, `exec` and loading programs at run time. Running unmodified binaries
  is what the full kernel is for.
