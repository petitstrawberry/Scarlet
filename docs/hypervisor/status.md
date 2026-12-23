# SHV Implementation Status

This document tracks the implementation status of the Scarlet Hypervisor (SHV).

## Architecture Support

| Feature | RISC-V 64-bit | AArch64 |
|---------|---------------|---------|
| Basic VM creation | ✅ Implemented | ✅ Implemented |
| vCPU creation | ✅ Implemented | ✅ Implemented |
| Stage-2 MMU | ✅ Implemented | ✅ Implemented |
| Guest entry/exit | ✅ Implemented | ✅ Implemented |
| Trap handling | ✅ Implemented | ✅ Implemented |
| CSR/sysreg management | ✅ Implemented | ✅ Implemented |
| Timer virtualization | ✅ Implemented | ✅ Implemented |
| SMP (multi-vCPU) | ✅ Implemented | ✅ Implemented |
| Interrupt injection | ✅ Implemented | ✅ Implemented |
| In-kernel interrupt controller | ❌ PLIC in the VMM | ✅ GICv3, without an ITS |
| Native IRQ events / IRQFD disconnect | ✅ Implemented | ✅ Implemented |
| IRQFD resample | ❌ No guest completion path | ⚠️ Implemented; guest integration pending |
| Linux `/dev/kvm` compatibility | ✅ Implemented | ✅ Implemented |

## RISC-V 64-bit (H-extension)

### Core Features

| Feature | Status | Notes |
|---------|--------|-------|
| VM creation (`sys_shv_vm_create`) | ✅ | |
| vCPU creation (`sys_shv_vcpu_create`) | ✅ | |
| vCPU run (`sys_shv_vcpu_run`) | ✅ | |
| Handle-based API | ✅ | Via `HandleControl` |
| Stage-2 page tables | ✅ | Sv48 supported |
| Guest memory slots | ✅ | |
| CSR save/restore | ✅ | VS-mode CSRs |

### Trap Handling

| Feature | Status | Notes |
|---------|--------|-------|
| Guest page faults | ✅ | Auto-maps RAM, exits on MMIO |
| MMIO read/write | ✅ | Decodes load/store instructions |
| ECALL from VS-mode | ✅ | SBI firmware calls |
| Virtual instruction (WFI) | ✅ | |
| Timer interrupts | ✅ | Kernel-handled |
| External interrupts | ✅ | The VMM's controller sets the line of each vCPU |
| Software interrupts | ✅ | Between vCPUs through SBI IPI |
| Illegal instructions | ✅ | Taken by the guest itself |
| Breakpoint | ✅ | |

### SBI Firmware

The kernel handles these calls for KVM guests, and for native VMMs that set
`FAST_PATH_FIRMWARE`. Those marked VMM reach the VMM.

| Feature | Status | Notes |
|---------|--------|-------|
| DBCN (Debug Console) | ✅ | VMM; U-SHV and QEMU implement it |
| Legacy console | ✅ | VMM |
| TIME | ✅ | |
| Base | ✅ | |
| HSM | ✅ | Start, stop, status and retentive suspend |
| IPI | ✅ | |
| RFENCE | ✅ | |
| SRST | ✅ | The VMM shuts down or resets |

### Device Emulation (U-SHV)

| Device | Status | Notes |
|--------|--------|-------|
| UART (NS16550A) | ✅ | |
| PLIC | ✅ | Interrupt controller |
| VirtIO block | ✅ | `-d`, virtio-mmio |
| VirtIO console | ✅ | `--console virtio` |
| VirtIO entropy | ✅ | Always present |
| VirtIO net | ❌ | Planned |

### Linux KVM Compatibility

| Feature | Status | Notes |
|---------|--------|-------|
| `/dev/kvm` device | ✅ | Linux ABI ioctl dispatch maps to SHV |
| VM/vCPU lifecycle ioctls | ✅ | `KVM_CREATE_VM`, `KVM_CREATE_VCPU`, `KVM_RUN` |
| User memory regions | ✅ | `KVM_SET_USER_MEMORY_REGION` |
| Register access | ✅ | RISC-V one-reg/core/timer/SBI registers |
| MP state | ✅ | `KVM_GET_MP_STATE`, `KVM_SET_MP_STATE` |
| IRQ line / interrupt ioctls | ⚠️ Partial | `KVM_INTERRUPT`; no in-kernel AIA |
| QEMU `-accel kvm` | ✅ | `virt` machine, 1 and 2 vCPUs, Linux guest |

### Missing Features

| Feature | Priority | Notes |
|---------|----------|-------|
| VirtIO net | Medium | For guest networking |
| In-kernel AIA | Low | |
| Device passthrough | Low | Requires IOMMU |
| IOMMU | Low | |
| Guest debug (GDB stub) | Low | |
| Snapshot/restore | Low | |
| Live migration | Low | |
| Nested virtualization | Very Low | |

## AArch64

**Status: Implemented, active bring-up**

The AArch64 hypervisor path is implemented under `kernel/src/arch/aarch64/hv/`.
It runs SMP guests with an emulated GICv3.

### Core Features

| Feature | Status | Notes |
|---------|--------|-------|
| VM creation (`sys_shv_vm_create`) | ✅ | |
| vCPU creation (`sys_shv_vcpu_create`) | ✅ | |
| vCPU run (`sys_shv_vcpu_run`) | ✅ | |
| Handle-based API | ✅ | Via `HandleControl` |
| Stage-2 page tables | ✅ | 4 KiB granule, 40-bit IPA configuration |
| Guest memory slots | ✅ | |
| VTTBR_EL2 / VTCR_EL2 setup | ✅ | Per-CPU VTCR setup and per-VM VTTBR root |
| Guest EL1 sysreg state | ✅ | `GuestSystemRegs` and KVM one-reg conversion |
| Guest entry/exit | ✅ | EL2/VHE world switch path, or an EL2 monitor without VHE |
| Host EL2 context save/restore | ✅ | |
| Linux KVM API compatibility | ✅ | `/dev/kvm` ioctl path, AArch64 one-reg/core/sysreg handling |

### Trap Handling

| Feature | Status | Notes |
|---------|--------|-------|
| Guest page faults | ✅ | Auto-maps RAM, exits on MMIO |
| MMIO read/write | ✅ | Decodes trapped data aborts |
| WFI/WFE | ✅ | |
| HVC/SMC firmware calls | ✅ | PSCI, with CPU_ON and CPU_OFF, and SMCCC, in the kernel for KVM guests and for native VMMs that set `FAST_PATH_FIRMWARE` |
| System register traps | ✅ | Timer and selected ID/cache/sysreg emulation |
| Breakpoint / illegal instruction | ✅ | Exits to userspace |
| Host interrupts while guest is running | ✅ | Exit path exists |

### Timer and Interrupts

| Feature | Status | Notes |
|---------|--------|-------|
| Virtual timer state | ✅ | CNTV registers and virtual counter offset |
| Guest timer PPI | ✅ | PPI 27 path |
| VGICv3 list registers | ✅ | Probed and saved/restored |
| GIC distributor and redistributor MMIO | ✅ | One redistributor for each vCPU, no ITS |
| SGIs | ✅ | Through `ICC_SGI1R_EL1` |
| External interrupt injection | ✅ | SPIs follow the guest's routing; no MSIs |

### Linux KVM Compatibility

| Feature | Status | Notes |
|---------|--------|-------|
| `/dev/kvm` device | ✅ | Linux ABI ioctl dispatch maps to SHV |
| VM/vCPU lifecycle ioctls | ✅ | `KVM_CREATE_VM`, `KVM_CREATE_VCPU`, `KVM_RUN` |
| User memory regions | ✅ | `KVM_SET_USER_MEMORY_REGION` |
| AArch64 register API | ✅ | Core registers, one-reg sysregs, PSCI firmware registers |
| ARM vCPU init ioctls | ✅ | `KVM_ARM_PREFERRED_TARGET`, `KVM_ARM_VCPU_INIT`, finalize path |
| VGIC device ioctls | ⚠️ Partial | vGICv3 as QEMU and kvmtool use it; no working ITS |
| QEMU `-accel kvm` | ✅ | `virt` machine with GICv3, 1 and 2 vCPUs, Linux guest |
| kvmtool | ✅ | 1 and 2 vCPUs, Linux guest |
| Firecracker-class VMM workloads | ✅ | Current compatibility target; full Linux KVM API parity is not claimed |

### Device Emulation (U-SHV)

| Device | Status | Notes |
|--------|--------|-------|
| UART (NS16550A) | ✅ | |
| GICv3 | ✅ | In the kernel |
| VirtIO block | ✅ | `-d`, virtio-mmio |
| VirtIO console | ✅ | `--console virtio` |
| VirtIO entropy | ✅ | Always present |
| VirtIO net | ❌ | Planned |

### Missing / Rough Areas

| Feature | Priority | Notes |
|---------|----------|-------|
| ITS and MSIs | Medium | |
| VirtIO net | Medium | For guest networking |
| Device passthrough | Low | Requires IOMMU |
| Guest debug (GDB stub) | Low | |
| Snapshot/restore | Low | |
| Live migration | Low | |
| Nested virtualization | Very Low | |

## API Stability

The [virtual interrupt event API](irq-events.md) defines Scarlet-native trigger
and resample counters, with Linux `KVM_IRQFD` layered on the same implementation.
A binding names vCPU 0 only; on AArch64 the guest's GIC routing then decides which
vCPU takes the interrupt.

`scarlet_abi::hypervisor` documents the VM controls that a VMM uses to leave
firmware calls to the kernel (`VM_SET_FAST_PATH`), to create a GICv3
(`VM_CREATE_INTERRUPT_CONTROLLER`), to set an interrupt line (`VM_SET_IRQ_LINE`)
and to learn the timer frequency (`VM_GET_TIMER_FREQUENCY`).

The hypervisor API is **experimental** and subject to change. Breaking changes may occur without notice until the API stabilizes.

## Testing

Guest test programs are available in `guest_tests/`:

| Test | Description |
|------|-------------|
| `hello` | Minimal bare-metal hello world |
| `timer_test` | Timer interrupt test |
| `uart_test` | UART MMIO test |
| `sbi_dbcn_test` | SBI debug console test |
| `smp_test` | Hart start and stop, IPIs and remote fences; run it with `ushv -s 4` |

## Contributing

When implementing new hypervisor features:

1. Update this status document
2. Add tests in `guest_tests/`
3. Document public APIs
4. Follow the existing code patterns in `kernel/src/arch/riscv64/hv/`
