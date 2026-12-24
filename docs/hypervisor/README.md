# Scarlet Hypervisor (SHV)

A Type-2 hypervisor built into Scarlet OS.

## Overview

SHV (Scarlet Hypervisor) is a Type-2 (hosted) hypervisor for running guest
operating systems. It provides Scarlet-native hypervisor objects and a Linux
`/dev/kvm` compatibility layer used by KVM-oriented VMMs.

### Architecture

```
┌─────────────────────────────────────────────────────────┐
│                    User Space                            │
│  ┌─────────────────────────────────────────────────────┐│
│  │                    U-SHV                            ││
│  │  (Userspace VMM)                                    ││
│  │  - Device emulation (UART, PLIC, virtio)            ││
│  │  - Guest management                                 ││
│  │  - MMIO handling                                    ││
│  │  - SBI consoles, shutdown and reset                 ││
│  │  - KVM-oriented VMMs through Linux /dev/kvm          ││
│  └─────────────────────────────────────────────────────┘│
└─────────────────────────────────────────────────────────┘
                          │ syscalls
                          ▼
┌─────────────────────────────────────────────────────────┐
│                    Kernel Space                          │
│  ┌─────────────────────────────────────────────────────┐│
│  │                    SHV                              ││
│  │  (Kernel Hypervisor)                                ││
│  │  - VM-entry / VM-exit                               ││
│  │  - Stage-2 MMU management                           ││
│  │  - vCPU state management                            ││
│  │  - Timer handling                                   ││
│  │  - PSCI and SBI, inter-processor interrupts         ││
│  │  - GICv3 emulation (AArch64)                        ││
│  └─────────────────────────────────────────────────────┘│
└─────────────────────────────────────────────────────────┘
```

## Supported Architectures

| Architecture | Status | Notes |
|--------------|--------|-------|
| RISC-V 64-bit (H-extension) | Implemented | SHV and Linux `/dev/kvm` paths, primary development target |
| AArch64 | Implemented | EL2 with VHE, or EL1 with an EL2 monitor on CPUs without it; Stage-2 translation, guest entry/exit, trap handling, timer support, GICv3 emulation, PSCI, and Linux `/dev/kvm` compatibility |

## Quick Start

### Running a Guest with U-SHV

```bash
# Run a guest: a Linux Image, an ELF file, or a raw binary
ushv /path/to/guest.bin

# Linux with two vCPUs, 512 MiB of memory, an initramfs and a disk
ushv -s 2 -m 512 -i /path/to/initramfs.cpio -d /path/to/disk.img /path/to/Image

# A read-only disk, more kernel parameters, and the terminal on virtio-console
ushv -d /path/to/root.img,ro -a "root=/dev/vda" --console virtio /path/to/Image

# A network device behind the TAP link tap0
ushv -n tap0 -i /path/to/initramfs.cpio /path/to/Image
```

The guest gets the terminal: `Ctrl-A x` ends the guest, and `Ctrl-A Ctrl-A`
sends one `Ctrl-A`. `ushv -h` lists all options. A raw binary runs at
`0x84000000` on RISC-V, as do the programs in `guest_tests/`. A guest that resets
the system ends `ushv`, as one that shuts it down does.

### Networking

A guest's network device is one end of a TAP link; the other end is an ordinary
interface of Scarlet. Without a persistent link of the given name, `ushv` creates
one that goes away with it. To give a guest an address and, through NAT, the
network behind `veth0`, prepare a link that stays:

```bash
netcfg --add-tap tap0
netcfg --iface tap0 --ip 10.0.5.1/24
netcfg --forwarding on
netcfg --iface veth0 --masquerade 10.0.5.0/24
```

The guest then uses, for example, `10.0.5.2/24` with the gateway `10.0.5.1`.
Nothing on the link hands out addresses. VMMs in a Linux userland attach to the
same links through `/dev/net/tun`, such as QEMU with
`-netdev tap,id=n,ifname=tap0,script=no,downscript=no`. QEMU's
`-netdev user` needs no link at all. See
[TAP links](../network/management.md#tap-links) for the interface.

### Linux VMMs

Linux ABI guests can also use Scarlet's `/dev/kvm` compatibility layer. That
path maps KVM ioctls onto SHV and is intended for KVM-oriented VMMs such as
QEMU, kvmtool and Firecracker-class microVM workloads.

```bash
# In a Linux userland on Scarlet, AArch64
qemu-system-aarch64 -machine virt,gic-version=3 -cpu host -accel kvm -smp 2 -m 256 \
    -nographic -kernel Image -initrd initramfs.cpio.gz -append "console=ttyAMA0"

# RISC-V
qemu-system-riscv64 -machine virt -cpu host -accel kvm -smp 2 -m 256 \
    -nographic -kernel Image -initrd initramfs.cpio.gz -append "console=ttyS0"
```

With `-device virtio-gpu-gl-pci -display gtk,gl=on`, the guest's GL can reach
Scarlet's GPU: start QEMU with `scarlet-qemu-gl` from the Linux graphics runtime,
which runs virglrenderer on Mesa Zink and the SGFX Vulkan driver. Guests get
GL 2.1.

### Programmatic Usage

```rust
use scarlet_std::hypervisor::{Vm, Vcpu, VcpuExitReason};

// Create a VM
let vm = Vm::create()?;

// Add memory region
vm.add_memory_region(0, 0x80000000, 128 * 1024 * 1024, host_addr)?;

// Create a vCPU
let vcpu = vm.create_vcpu(0)?;

// Load guest code (omitted)

// Run the vCPU
loop {
    let exit = vcpu.run()?;
    
    match exit.reason {
        VcpuExitReason::MmioRead | VcpuExitReason::MmioWrite => {
            // Handle MMIO
        }
        VcpuExitReason::Shutdown | VcpuExitReason::Hlt => break,
        _ => {}
    }
}
```

## Documentation

- [Type-2 Hypervisor Design](type2-design.md) - Architecture design
- [Implementation Status](status.md) - Current implementation status
- [Virtual Interrupt Events](irq-events.md) - Native counters, resampling, and KVM IRQFD

## Code Locations

| Component | Path | Description |
|-----------|------|-------------|
| Kernel SHV | `kernel/src/hypervisor/` | Kernel-side hypervisor |
| RISC-V H-ext | `kernel/src/arch/riscv64/hv/` | RISC-V specific implementation |
| AArch64 virt | `kernel/src/arch/aarch64/hv/` | AArch64 specific implementation |
| U-SHV | `user/bin/src/ushv/` | Userspace VMM |
| User API | `user/lib/std/src/hypervisor/` | Userspace API |
| Guest Tests | `guest_tests/` | Test guest programs |

## Feature Flag

Enable the `hypervisor` feature to include the hypervisor:

```toml
[features]
hypervisor = []
```

## Limitations

Current implementation has the following limitations:

- One queue pair for each network device in U-SHV, and no offloads towards the guest
- No MSIs or GSI routing
- No device passthrough
- No IOMMU support
- Nested virtualization only on RISC-V
- No live migration

See [Implementation Status](status.md) for details.
