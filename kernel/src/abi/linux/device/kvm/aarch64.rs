//! AArch64 KVM register conversion and arch-specific hooks

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::arch::hv::Vcpu;
use crate::arch::hv::psci;
use crate::arch::hv::reg_index::reg;
use crate::hypervisor::VcpuObject;
use crate::hypervisor::types::{FirmwareCall, VmExit};

use super::{
    EINVAL, Errno, IoctlResult, KVM_EXIT_SHUTDOWN, KVM_EXIT_SYSTEM_EVENT, KVM_MP_STATE_RUNNABLE,
    KVM_MP_STATE_STOPPED, KvmCreatedDevice, KvmDeviceAttr, KvmRun, UserRecord, read_user,
    write_user,
};
use crate::abi::linux::generic::{LinuxAbi, errno};
use crate::hypervisor::VmRef;

// ---------------------------------------------------------------------------
// KvmRegs / KvmOneReg (C-compatible layouts)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmRegs {
    pub regs: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub pstate: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmOneReg {
    pub id: u64,
    pub addr: u64,
}

// ---------------------------------------------------------------------------
// KVM register ID decoding constants
// ---------------------------------------------------------------------------

const KVM_REG_ARCH_MASK: u64 = 0xff00_0000_0000_0000;
const KVM_REG_ARM64: u64 = 0x6000_0000_0000_0000;
const KVM_REG_SIZE_MASK: u64 = 0x00f0_0000_0000_0000;
const KVM_REG_SIZE_U64: u64 = 0x0030_0000_0000_0000;
const KVM_REG_SIZE_U32: u64 = 0x0020_0000_0000_0000;

const KVM_REG_ARM_COPROC_MASK: u64 = 0x0000_0000_0fff_0000;
const KVM_REG_ARM_COPROC_SHIFT: u64 = 16;

const KVM_REG_ARM_CORE: u64 = 0x0010 << KVM_REG_ARM_COPROC_SHIFT;
const KVM_REG_ARM64_SYSREG: u64 = 0x0013 << KVM_REG_ARM_COPROC_SHIFT;
const KVM_REG_ARM_FW: u64 = 0x0014 << KVM_REG_ARM_COPROC_SHIFT;

const KVM_REG_SIZE_U128: u64 = 0x0040_0000_0000_0000;

const PSCI_FN_SYSTEM_OFF: u64 = 0x84000008;
const PSCI_FN_SYSTEM_RESET: u64 = 0x84000009;

const KVM_REG_ARM_PSCI_VERSION: u64 = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_FW;
const KVM_REG_ARM_SMCCC_ARCH_WORKAROUND_1: u64 =
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_FW | 1;
const KVM_REG_ARM_SMCCC_ARCH_WORKAROUND_1_NOT_REQUIRED: u64 = 2;

const ENOENT: Errno = Errno(errno::ENOENT);
const ENXIO: Errno = Errno(errno::ENXIO);
const EBUSY: Errno = Errno(errno::EBUSY);

pub const MAX_VCPUS: usize = 128;

fn arch_vcpu(vcpu: &dyn VcpuObject) -> Result<&Vcpu, Errno> {
    vcpu.as_arch().ok_or(EINVAL)
}

// ---------------------------------------------------------------------------
// KVM register read/write (bulk)
// ---------------------------------------------------------------------------

// Indexes of 32-bit words in `struct kvm_regs`.
const KVM_CORE_REGS_X30: u64 = 60;
const KVM_CORE_REGS_SP: u64 = 62;
const KVM_CORE_REGS_PC: u64 = 64;
const KVM_CORE_REGS_PSTATE: u64 = 66;
const KVM_CORE_SP_EL1: u64 = 68;
const KVM_CORE_ELR_EL1: u64 = 70;
const KVM_CORE_SPSR_EL1: u64 = 72;
const KVM_CORE_SPSR_FIQ: u64 = 80;
const KVM_CORE_V0: u64 = 84;
const KVM_CORE_V31: u64 = 208;
const KVM_CORE_FPSR: u64 = 212;
const KVM_CORE_FPCR: u64 = 213;

/// The registers that a core register ID stands for.
enum CoreRegister {
    One(usize),
    /// The lower half of a vector register, whose upper half follows.
    Vector(usize),
    /// A banked SPSR of AArch32, which guests cannot run in.
    Unused,
}

const fn encode_sysreg(op0: u64, op1: u64, crn: u64, crm: u64, op2: u64) -> u64 {
    sysreg_id((op0 << 14) | (op1 << 11) | (crn << 7) | (crm << 3) | op2)
}

const fn sysreg_id(encoding: u64) -> u64 {
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM64_SYSREG | encoding
}

const SYSREG_MPIDR_EL1: u64 = encode_sysreg(3, 0, 0, 0, 5);
/// ID_PFR0_EL1 to the last ID register before those of the memory system.
const FEATURE_REGISTERS: core::ops::RangeInclusive<u64> =
    encode_sysreg(3, 0, 0, 1, 0)..=encode_sysreg(3, 0, 0, 7, 7);

/// The system registers a VMM can save and restore.
const SYSREGS: [(u64, usize); 24] = [
    (encode_sysreg(2, 0, 0, 2, 2), reg::MDSCR_EL1),
    (encode_sysreg(3, 0, 1, 0, 0), reg::SCTLR_EL1),
    (encode_sysreg(3, 0, 1, 0, 2), reg::CPACR_EL1),
    (encode_sysreg(3, 0, 2, 0, 0), reg::TTBR0_EL1),
    (encode_sysreg(3, 0, 2, 0, 1), reg::TTBR1_EL1),
    (encode_sysreg(3, 0, 2, 0, 2), reg::TCR_EL1),
    (encode_sysreg(3, 0, 5, 2, 0), reg::ESR_EL1),
    (encode_sysreg(3, 0, 6, 0, 0), reg::FAR_EL1),
    (encode_sysreg(3, 0, 7, 4, 0), reg::PAR_EL1),
    (encode_sysreg(3, 0, 10, 2, 0), reg::MAIR_EL1),
    (encode_sysreg(3, 0, 10, 3, 0), reg::AMAIR_EL1),
    (encode_sysreg(3, 0, 12, 0, 0), reg::VBAR_EL1),
    (encode_sysreg(3, 0, 13, 0, 1), reg::CONTEXTIDR_EL1),
    (encode_sysreg(3, 0, 13, 0, 4), reg::TPIDR_EL1),
    (encode_sysreg(3, 0, 14, 1, 0), reg::CNTKCTL_EL1),
    (encode_sysreg(3, 2, 0, 0, 0), reg::CSSELR_EL1),
    (encode_sysreg(3, 3, 13, 0, 2), reg::TPIDR_EL0),
    (encode_sysreg(3, 3, 13, 0, 3), reg::TPIDRRO_EL0),
    // The timer. The ABI has the encodings of the count and the compare value
    // the wrong way around.
    (encode_sysreg(3, 3, 14, 3, 1), reg::CNTV_CTL_EL0),
    (encode_sysreg(3, 3, 14, 0, 2), reg::CNTV_CVAL_EL0),
    (encode_sysreg(3, 3, 14, 3, 2), reg::CNTVCT_EL0),
    // Core registers for KVM, but some VMMs use their names.
    (encode_sysreg(3, 0, 4, 0, 0), reg::SPSR_EL1),
    (encode_sysreg(3, 0, 4, 0, 1), reg::ELR_EL1),
    (encode_sysreg(3, 4, 4, 1, 0), reg::SP_EL1),
];
/// How many of them KVM_GET_REG_LIST reports.
const LISTED_SYSREGS: usize = SYSREGS.len() - 3;

// ---------------------------------------------------------------------------
// Public register API (used by shared KVM ioctl dispatch)
// ---------------------------------------------------------------------------

pub fn read_regs_to_kvm(vcpu: &dyn VcpuObject) -> KvmRegs {
    let mut regs = [0u64; 31];
    for (i, slot) in regs.iter_mut().enumerate() {
        *slot = vcpu.get_reg(i).unwrap_or(0);
    }

    let sp = vcpu.get_reg(reg::SP).unwrap_or(0);
    let pc = vcpu.get_reg(reg::PC).unwrap_or(0);
    let pstate = vcpu.get_reg(reg::PSTATE).unwrap_or(0);

    KvmRegs {
        regs,
        sp,
        pc,
        pstate,
    }
}

pub fn write_kvm_to_regs(vcpu: &dyn VcpuObject, kvm_regs: &KvmRegs) {
    for (i, value) in kvm_regs.regs.iter().enumerate() {
        let _ = vcpu.set_reg(i, *value);
    }
    let _ = vcpu.set_reg(reg::SP, kvm_regs.sp);
    let _ = vcpu.set_reg(reg::PC, kvm_regs.pc);
    let _ = vcpu.set_reg(reg::PSTATE, kvm_regs.pstate);
}

/// Whether a load can target this register. 31 is XZR there.
pub fn is_general_register(index: usize) -> bool {
    index <= reg::X30
}

/// The kind of register an ID is for, and the ID without its size.
fn split_one_reg_id(id: u64) -> Result<(u64, u64), Errno> {
    if id & KVM_REG_ARCH_MASK != KVM_REG_ARM64 {
        return Err(EINVAL);
    }
    Ok((id & KVM_REG_ARM_COPROC_MASK, id & 0xffff))
}

pub fn get_one_reg(vcpu: &dyn VcpuObject, id: u64) -> Result<u128, Errno> {
    let get = |index| vcpu.get_reg(index).map_err(|_| ENOENT);
    let value = match split_one_reg_id(id)? {
        (KVM_REG_ARM_CORE, index) => match core_register(id, index)? {
            CoreRegister::One(index) => get(index)?,
            CoreRegister::Vector(low) => {
                return Ok(u128::from(get(low + 1)?) << 64 | u128::from(get(low)?));
            }
            CoreRegister::Unused => 0,
        },
        (KVM_REG_ARM64_SYSREG, encoding) => {
            if let Some((_, index)) = SYSREGS.iter().find(|(known, _)| *known == id) {
                get(*index)?
            } else if FEATURE_REGISTERS.contains(&id) {
                let vcpu = arch_vcpu(vcpu)?;
                vcpu.feature_register(encoding as u32).ok_or(ENOENT)?
            } else if id == SYSREG_MPIDR_EL1 {
                arch_vcpu(vcpu)?.mpidr()
            } else {
                return Err(ENOENT);
            }
        }
        (KVM_REG_ARM_FW, _) => match id {
            KVM_REG_ARM_PSCI_VERSION => arch_vcpu(vcpu)?.vm().psci_version().into(),
            KVM_REG_ARM_SMCCC_ARCH_WORKAROUND_1 => KVM_REG_ARM_SMCCC_ARCH_WORKAROUND_1_NOT_REQUIRED,
            _ => return Err(ENOENT),
        },
        _ => return Err(ENOENT),
    };
    Ok(value.into())
}

pub fn set_one_reg(vcpu: &dyn VcpuObject, id: u64, value: u128) -> Result<(), Errno> {
    let set = |index, value| vcpu.set_reg(index, value).map_err(|_| ENOENT);
    let low = value as u64;
    // Registers that describe the vCPU can only be set to what they are.
    let unchanged = |matches: bool| matches.then_some(()).ok_or(EINVAL);
    match split_one_reg_id(id)? {
        (KVM_REG_ARM_CORE, index) => match core_register(id, index)? {
            CoreRegister::One(index) => set(index, low),
            CoreRegister::Vector(index) => {
                set(index, low)?;
                set(index + 1, (value >> 64) as u64)
            }
            CoreRegister::Unused => Ok(()),
        },
        (KVM_REG_ARM64_SYSREG, encoding) => {
            if let Some((_, index)) = SYSREGS.iter().find(|(known, _)| *known == id) {
                set(*index, low)
            } else if FEATURE_REGISTERS.contains(&id) {
                unchanged(Vcpu::accepts_feature_register(encoding as u32, low))
            } else if id == SYSREG_MPIDR_EL1 {
                unchanged(arch_vcpu(vcpu)?.mpidr() == low)
            } else {
                Err(ENOENT)
            }
        }
        (KVM_REG_ARM_FW, _) => match id {
            KVM_REG_ARM_PSCI_VERSION => {
                let version = u32::try_from(low).ok().filter(|v| psci::is_version(*v));
                let version = version.ok_or(EINVAL)?;
                arch_vcpu(vcpu)?.vm().set_psci_version(version);
                Ok(())
            }
            KVM_REG_ARM_SMCCC_ARCH_WORKAROUND_1 => Ok(()),
            _ => Err(ENOENT),
        },
        _ => Err(ENOENT),
    }
}

fn core_register(id: u64, index: u64) -> Result<CoreRegister, Errno> {
    let (register, size) = match index {
        0..=KVM_CORE_REGS_X30 if index % 2 == 0 => {
            (CoreRegister::One(index as usize / 2), KVM_REG_SIZE_U64)
        }
        KVM_CORE_REGS_SP => (CoreRegister::One(reg::SP_EL0), KVM_REG_SIZE_U64),
        KVM_CORE_REGS_PC => (CoreRegister::One(reg::PC), KVM_REG_SIZE_U64),
        KVM_CORE_REGS_PSTATE => (CoreRegister::One(reg::PSTATE), KVM_REG_SIZE_U64),
        KVM_CORE_SP_EL1 => (CoreRegister::One(reg::SP_EL1), KVM_REG_SIZE_U64),
        KVM_CORE_ELR_EL1 => (CoreRegister::One(reg::ELR_EL1), KVM_REG_SIZE_U64),
        KVM_CORE_SPSR_EL1 => (CoreRegister::One(reg::SPSR_EL1), KVM_REG_SIZE_U64),
        KVM_CORE_SPSR_EL1..=KVM_CORE_SPSR_FIQ if index % 2 == 0 => {
            (CoreRegister::Unused, KVM_REG_SIZE_U64)
        }
        KVM_CORE_V0..=KVM_CORE_V31 if index % 4 == 0 => {
            let low = reg::V0 + (index - KVM_CORE_V0) as usize / 2;
            (CoreRegister::Vector(low), KVM_REG_SIZE_U128)
        }
        KVM_CORE_FPSR => (CoreRegister::One(reg::FPSR), KVM_REG_SIZE_U32),
        KVM_CORE_FPCR => (CoreRegister::One(reg::FPCR), KVM_REG_SIZE_U32),
        _ => return Err(ENOENT),
    };
    if id & KVM_REG_SIZE_MASK == size {
        Ok(register)
    } else {
        Err(EINVAL)
    }
}

/// The registers that make up the state of a vCPU.
pub fn register_ids(vcpu: &dyn VcpuObject) -> Result<Vec<u64>, Errno> {
    arch_vcpu(vcpu)?;
    let core = |index: u64, size: u64| KVM_REG_ARM64 | KVM_REG_ARM_CORE | size | index;
    let mut ids: Vec<u64> = (0..=KVM_CORE_SPSR_FIQ)
        .step_by(2)
        .map(|index| core(index, KVM_REG_SIZE_U64))
        .collect();
    let vectors = (KVM_CORE_V0..=KVM_CORE_V31).step_by(4);
    ids.extend(vectors.map(|index| core(index, KVM_REG_SIZE_U128)));
    ids.extend([KVM_CORE_FPSR, KVM_CORE_FPCR].map(|index| core(index, KVM_REG_SIZE_U32)));
    ids.extend([
        KVM_REG_ARM_PSCI_VERSION,
        KVM_REG_ARM_SMCCC_ARCH_WORKAROUND_1,
        SYSREG_MPIDR_EL1,
    ]);
    ids.extend(FEATURE_REGISTERS);
    ids.extend(SYSREGS[..LISTED_SYSREGS].iter().map(|(id, _)| *id));
    Ok(ids)
}

pub fn mp_state(vcpu: &dyn VcpuObject) -> u32 {
    if vcpu.as_arch().is_none_or(Vcpu::is_on) {
        KVM_MP_STATE_RUNNABLE
    } else {
        KVM_MP_STATE_STOPPED
    }
}

pub fn set_mp_state(vcpu: &dyn VcpuObject, state: u32) -> Result<(), Errno> {
    let on = match state {
        KVM_MP_STATE_RUNNABLE => true,
        KVM_MP_STATE_STOPPED => false,
        _ => return Err(EINVAL),
    };
    arch_vcpu(vcpu)?.set_on(on);
    Ok(())
}

// ---------------------------------------------------------------------------
// Arch hook: in-kernel firmware call handling (PSCI)
// ---------------------------------------------------------------------------

/// Handle the PSCI call that the guest has exited for.
pub fn handle_firmware_call_in_kernel(vcpu: &dyn VcpuObject) -> FirmwareCall {
    vcpu.as_arch().map_or(FirmwareCall::Forward, psci::handle)
}

// ---------------------------------------------------------------------------
// Arch hook: write firmware exit into kvm_run
// ---------------------------------------------------------------------------

/// No firmware call needs the VMM to finish it.
pub fn complete_firmware_call(_vcpu: &dyn VcpuObject, _run: &KvmRun) {}

/// VMMs say which vCPUs are on when they initialize them.
pub fn prepare_vcpu(_vm: &VmRef, _vcpu: &dyn VcpuObject) {}

/// Write architecture-specific exit data for firmware calls.
/// On AArch64, PSCI SYSTEM_OFF/RESET maps to KVM_EXIT_SYSTEM_EVENT.
pub fn write_firmware_exit(kvm_run: &mut KvmRun, exit: &VmExit, vcpu: &dyn VcpuObject) {
    if let VmExit::FirmwareCall { epc: _ } = exit {
        let function_id = vcpu.get_reg(reg::X0).unwrap_or(0) & 0xffff_ffff;
        match function_id {
            PSCI_FN_SYSTEM_OFF => {
                kvm_run.exit_reason = KVM_EXIT_SYSTEM_EVENT;
                let sys_event = unsafe { &mut kvm_run.exit_data.system_event };
                // Linux UAPI: KVM_SYSTEM_EVENT_SHUTDOWN = 1.
                sys_event.event_type = 1;
                sys_event.ndata = 0;
                sys_event.data = [0u64; 16];
            }
            PSCI_FN_SYSTEM_RESET => {
                kvm_run.exit_reason = KVM_EXIT_SYSTEM_EVENT;
                let sys_event = unsafe { &mut kvm_run.exit_data.system_event };
                // Linux UAPI: KVM_SYSTEM_EVENT_RESET = 2.
                sys_event.event_type = 2;
                sys_event.ndata = 0;
                sys_event.data = [0u64; 16];
            }
            _ => {
                // Unknown firmware call — treat as shutdown
                kvm_run.exit_reason = KVM_EXIT_SHUTDOWN;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Arch hook: KVM_CHECK_EXTENSION (AArch64-specific caps)
// ---------------------------------------------------------------------------

/// Stage-2 tables cover this many bits of guest physical addresses.
const IPA_BITS: usize = 40;

/// Handle AArch64-specific KVM capability queries.
/// Returns `Some(value)` if recognized, `None` if not an AArch64 cap.
pub fn check_extension(cap: usize) -> Option<usize> {
    const KVM_CAP_IRQCHIP: usize = 0;
    const KVM_CAP_DEVICE_CTRL: usize = 89;
    const KVM_CAP_ARM_VM_IPA_SIZE: usize = 165;
    const KVM_CAP_ARM_PSCI: usize = 87;
    const KVM_CAP_ARM_PSCI_0_2: usize = 102;
    const KVM_CAP_ARM_IRQ_LINE_LAYOUT_2: usize = 174;

    match cap {
        KVM_CAP_ARM_VM_IPA_SIZE => Some(IPA_BITS),
        KVM_CAP_IRQCHIP | KVM_CAP_DEVICE_CTRL | KVM_CAP_ARM_IRQ_LINE_LAYOUT_2 => Some(1),
        KVM_CAP_ARM_PSCI => Some(1),
        KVM_CAP_ARM_PSCI_0_2 => Some(1),
        _ => None,
    }
}

/// The type of a VM is the size of its guest physical addresses, or 0 for the
/// default.
pub fn validate_vm_type(vm_type: usize) -> Result<(), Errno> {
    if vm_type == 0 || (32..=IPA_BITS).contains(&vm_type) {
        Ok(())
    } else {
        Err(EINVAL)
    }
}

pub fn validate_device_type(device_type: u32) -> Result<(), Errno> {
    match device_type {
        KVM_DEV_TYPE_ARM_VGIC_V3 | KVM_DEV_TYPE_ARM_VGIC_ITS => Ok(()),
        _ => Err(Errno(errno::ENODEV)),
    }
}

/// This asks for a GICv2, which guests cannot have.
pub fn create_irqchip() -> Result<(), Errno> {
    Err(Errno(errno::ENODEV))
}

/// Handle KVM_IRQ_LINE.
pub fn set_irq_line(vm: &VmRef, irq: u32, level: bool) -> Result<(), Errno> {
    const TYPE_SPI: u32 = 1;
    const TYPE_PPI: u32 = 2;
    let vcpu = (irq >> 16 & 0xff) + (irq >> 28) * 256;
    let number = irq & 0xffff;
    // Without a GIC in the kernel there is no other line than these either.
    let vcpu = match (irq >> 24) & 0xf {
        TYPE_SPI if number >= 32 => 0,
        TYPE_PPI if (16..32).contains(&number) => vcpu,
        _ => return Err(EINVAL),
    };
    if vm.set_irq_line(vcpu, number, level) {
        Ok(())
    } else {
        Err(EINVAL)
    }
}

/// What a device keeps until it is initialized.
#[derive(Default)]
pub struct DeviceState {
    /// The number of interrupts, or 0 for the default.
    irqs: AtomicU32,
}

const DEFAULT_IRQS: u32 = 256;
const GIC_PAGE_SIZE: u64 = 0x1_0000;

/// A 32-bit piece of the GIC's state that a VMM can save and restore.
enum GicState {
    Distributor(u64),
    Redistributor(Arc<Vcpu>, u64),
    /// The lines of 32 interrupts.
    Lines(Arc<Vcpu>, usize),
}

impl GicState {
    /// `None` if the attribute is for something else.
    fn find(vm: &VmRef, attr: &KvmDeviceAttr) -> Option<Result<Self, Errno>> {
        let offset = attr.attr & 0xffff_ffff;
        // The affinity fields, side by side.
        let vcpu = || vm.vcpu_by_affinity(attr.attr >> 32).ok_or(EINVAL);
        let register = |size: u64| {
            if offset % 4 == 0 && offset < size {
                Ok(offset)
            } else {
                Err(ENXIO)
            }
        };
        Some(match attr.group {
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS => register(GIC_PAGE_SIZE).map(Self::Distributor),
            KVM_DEV_ARM_VGIC_GRP_REDIST_REGS => register(2 * GIC_PAGE_SIZE)
                .and_then(|offset| Ok(Self::Redistributor(vcpu()?, offset))),
            KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO => {
                let first = (offset & 0x3ff) as usize;
                let line_level = offset >> 10 == 0;
                if line_level && first % 32 == 0 {
                    vcpu().map(|vcpu| Self::Lines(vcpu, first))
                } else {
                    Err(EINVAL)
                }
            }
            _ => return None,
        })
    }

    fn read(&self, vm: &VmRef) -> u32 {
        match self {
            Self::Distributor(offset) => vm.gic_register(None, *offset),
            Self::Redistributor(vcpu, offset) => vm.gic_register(Some(vcpu), *offset),
            Self::Lines(vcpu, first) => vm.gic_lines(vcpu, *first),
        }
    }

    fn write(&self, vm: &VmRef, value: u32) {
        match self {
            Self::Distributor(offset) => vm.set_gic_register(None, *offset, value),
            Self::Redistributor(vcpu, offset) => vm.set_gic_register(Some(vcpu), *offset, value),
            Self::Lines(vcpu, first) => vm.set_gic_lines(vcpu, *first, value),
        }
    }
}

/// The (CRn, CRm, op2) of the `ICC_*_EL1` register an attribute is for.
fn cpu_interface_register(attr: u64) -> Result<(u32, u32, u32), Errno> {
    let encoding = (attr & 0xffff) as u32;
    if encoding >> 11 != 0b11000 {
        return Err(EINVAL);
    }
    Ok((encoding >> 7 & 0xf, encoding >> 3 & 0xf, encoding & 0x7))
}

pub fn set_device_attr(device: &KvmCreatedDevice, attr: &KvmDeviceAttr) -> Result<(), Errno> {
    has_device_attr(device, attr)?;
    let vm = &device.vm;
    let user = attr.addr as usize;
    if device.device_type == KVM_DEV_TYPE_ARM_VGIC_ITS {
        // SHV has no LPIs, so a guest finds no ITS where the VMM puts it.
        if attr.group == KVM_DEV_ARM_VGIC_GRP_ADDR {
            read_user::<u64>(user)?;
        }
        return Ok(());
    }
    if let Some(state) = GicState::find(vm, attr) {
        let value = read_user(user)?;
        initialized(vm)?;
        state?.write(vm, value);
        return Ok(());
    }
    match attr.group {
        KVM_DEV_ARM_VGIC_GRP_ADDR => {
            let address: u64 = read_user(user)?;
            if address % GIC_PAGE_SIZE != 0 {
                return Err(EINVAL);
            }
            if address >> IPA_BITS != 0 {
                return Err(Errno(errno::E2BIG));
            }
            let (distributor, redistributors) = vm.gic_bases();
            let is_distributor = attr.attr == KVM_VGIC_V3_ADDR_TYPE_DIST;
            let current = if is_distributor {
                distributor
            } else {
                redistributors
            };
            if current.is_some() {
                return Err(Errno(errno::EEXIST));
            }
            if is_distributor {
                vm.set_gic_distributor(address);
            } else {
                vm.set_gic_redistributors(address);
            }
            Ok(())
        }
        KVM_DEV_ARM_VGIC_GRP_NR_IRQS => {
            let irqs: u32 = read_user(user)?;
            if !(64..=1024).contains(&irqs) || irqs % 32 != 0 {
                return Err(EINVAL);
            }
            if vm.has_gic() || device.state.irqs.load(Ordering::Relaxed) != 0 {
                return Err(EBUSY);
            }
            device.state.irqs.store(irqs, Ordering::Relaxed);
            Ok(())
        }
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS => {
            let value = read_user(user)?;
            initialized(vm)?;
            let register = cpu_interface_register(attr.attr)?;
            let vcpu = vm.vcpu_by_affinity(attr.attr >> 32).ok_or(EINVAL)?;
            vcpu.set_gic_register(register, value).ok_or(EINVAL)
        }
        // There are no pending tables without LPIs.
        KVM_DEV_ARM_VGIC_GRP_CTRL if attr.attr != KVM_DEV_ARM_VGIC_CTRL_INIT => initialized(vm),
        KVM_DEV_ARM_VGIC_GRP_CTRL if vm.has_gic() => Ok(()),
        KVM_DEV_ARM_VGIC_GRP_CTRL => {
            let irqs = device.irqs();
            vm.init_gic(irqs as usize).map_err(|_| EINVAL)
        }
        _ => Err(ENXIO),
    }
}

pub fn get_device_attr(device: &KvmCreatedDevice, attr: &KvmDeviceAttr) -> Result<(), Errno> {
    has_device_attr(device, attr)?;
    let vm = &device.vm;
    let user = attr.addr as usize;
    if device.device_type == KVM_DEV_TYPE_ARM_VGIC_ITS {
        return Err(ENXIO);
    }
    if let Some(state) = GicState::find(vm, attr) {
        initialized(vm)?;
        return write_user(user, &state?.read(vm));
    }
    match attr.group {
        KVM_DEV_ARM_VGIC_GRP_ADDR => {
            let (distributor, redistributors) = vm.gic_bases();
            let address = if attr.attr == KVM_VGIC_V3_ADDR_TYPE_DIST {
                distributor
            } else {
                redistributors
            };
            write_user(user, &address.unwrap_or(u64::MAX))
        }
        KVM_DEV_ARM_VGIC_GRP_NR_IRQS => write_user(user, &device.irqs()),
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS => {
            initialized(vm)?;
            let register = cpu_interface_register(attr.attr)?;
            let vcpu = vm.vcpu_by_affinity(attr.attr >> 32).ok_or(EINVAL)?;
            write_user(user, &vcpu.gic_register(register).ok_or(EINVAL)?)
        }
        _ => Err(ENXIO),
    }
}

fn initialized(vm: &VmRef) -> Result<(), Errno> {
    if vm.has_gic() { Ok(()) } else { Err(EBUSY) }
}

impl KvmCreatedDevice {
    fn irqs(&self) -> u32 {
        match self.state.irqs.load(Ordering::Relaxed) {
            0 => DEFAULT_IRQS,
            irqs => irqs,
        }
    }
}

pub fn has_device_attr(device: &KvmCreatedDevice, attr: &KvmDeviceAttr) -> Result<(), Errno> {
    let known = if device.device_type == KVM_DEV_TYPE_ARM_VGIC_ITS {
        matches!(
            (attr.group, attr.attr),
            (KVM_DEV_ARM_VGIC_GRP_ADDR, KVM_VGIC_ITS_ADDR_TYPE)
                | (KVM_DEV_ARM_VGIC_GRP_CTRL, KVM_DEV_ARM_VGIC_CTRL_INIT)
        )
    } else {
        match attr.group {
            KVM_DEV_ARM_VGIC_GRP_ADDR => matches!(
                attr.attr,
                KVM_VGIC_V3_ADDR_TYPE_DIST | KVM_VGIC_V3_ADDR_TYPE_REDIST
            ),
            KVM_DEV_ARM_VGIC_GRP_CTRL => matches!(
                attr.attr,
                KVM_DEV_ARM_VGIC_CTRL_INIT | KVM_DEV_ARM_VGIC_SAVE_PENDING_TABLES
            ),
            KVM_DEV_ARM_VGIC_GRP_DIST_REGS
            | KVM_DEV_ARM_VGIC_GRP_REDIST_REGS
            | KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS
            | KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO
            | KVM_DEV_ARM_VGIC_GRP_NR_IRQS => true,
            _ => false,
        }
    };
    if known { Ok(()) } else { Err(ENXIO) }
}

// ---------------------------------------------------------------------------
// AArch64-specific ioctl numbers
// ---------------------------------------------------------------------------

const KVMIO: u32 = 0xAE;

const fn io_none(ty: u32, nr: u32) -> u32 {
    (ty << 8) | nr
}
const fn io_write(ty: u32, nr: u32, size: u32) -> u32 {
    (1 << 30) | (size << 16) | (ty << 8) | nr
}
const fn io_read(ty: u32, nr: u32, size: u32) -> u32 {
    (2 << 30) | (size << 16) | (ty << 8) | nr
}

const KVM_ARM_PREFERRED_TARGET: u32 = io_read(KVMIO, 0xAF, 32);
const KVM_ARM_VCPU_INIT: u32 = io_write(KVMIO, 0xAE, 32);
const KVM_ARM_VCPU_FINALIZE: u32 = io_write(KVMIO, 0xC2, core::mem::size_of::<i32>() as u32);

const KVM_ARM_TARGET_GENERIC_V8: u32 = 5;
const KVM_DEV_TYPE_ARM_VGIC_V3: u32 = 7;
const KVM_DEV_TYPE_ARM_VGIC_ITS: u32 = 8;
const KVM_DEV_ARM_VGIC_GRP_ADDR: u32 = 0;
const KVM_DEV_ARM_VGIC_GRP_DIST_REGS: u32 = 1;
const KVM_DEV_ARM_VGIC_GRP_NR_IRQS: u32 = 3;
const KVM_DEV_ARM_VGIC_GRP_CTRL: u32 = 4;
const KVM_DEV_ARM_VGIC_GRP_REDIST_REGS: u32 = 5;
const KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS: u32 = 6;
const KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO: u32 = 7;
const KVM_VGIC_V3_ADDR_TYPE_DIST: u64 = 2;
const KVM_VGIC_V3_ADDR_TYPE_REDIST: u64 = 3;
const KVM_VGIC_ITS_ADDR_TYPE: u64 = 4;
const KVM_DEV_ARM_VGIC_CTRL_INIT: u64 = 0;
const KVM_DEV_ARM_VGIC_SAVE_PENDING_TABLES: u64 = 3;

const KVM_ARM_VCPU_POWER_OFF: u32 = 1 << 0;
const KVM_ARM_VCPU_PSCI_0_2: u32 = 1 << 2;

// ---------------------------------------------------------------------------
// AArch64-specific C-compatible struct layouts
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmVcpuInit {
    pub target: u32,
    pub features: [u32; 7],
}

// SAFETY: a C record of integers without gaps.
unsafe impl UserRecord for KvmVcpuInit {}

pub fn free_vcpu_state(_vcpu: &dyn VcpuObject) {}

// ---------------------------------------------------------------------------
// Arch hook: ARM-specific VM-level ioctl dispatch
// ---------------------------------------------------------------------------

pub fn handle_vm_ioctl(request: u32, arg: usize, _vm: &VmRef, _abi: &mut LinuxAbi) -> IoctlResult {
    match request {
        KVM_ARM_PREFERRED_TARGET => {
            let init = KvmVcpuInit {
                target: KVM_ARM_TARGET_GENERIC_V8,
                features: [0; 7],
            };
            write_user(arg, &init)?;
            Ok(Some(0))
        }
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Arch hook: ARM-specific vCPU-level ioctl dispatch
// ---------------------------------------------------------------------------

pub fn handle_vcpu_ioctl(request: u32, arg: usize, vcpu: &dyn VcpuObject) -> IoctlResult {
    match request {
        KVM_ARM_VCPU_INIT => {
            let init: KvmVcpuInit = read_user(arg)?;
            const SUPPORTED: u32 = KVM_ARM_VCPU_POWER_OFF | KVM_ARM_VCPU_PSCI_0_2;
            if init.features[0] & !SUPPORTED != 0 || init.features[1..] != [0; 6] {
                return Err(ENOENT);
            }
            arch_vcpu(vcpu)?.reset(init.features[0] & KVM_ARM_VCPU_POWER_OFF == 0);
            Ok(Some(0))
        }

        KVM_ARM_VCPU_FINALIZE => Ok(Some(0)),

        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{Task, TaskType};

    fn vcpu() -> Arc<Vcpu> {
        let task = Task::new("kvm-registers".into(), 1, TaskType::Kernel);
        let vm = Arc::new(crate::arch::hv::Vm::new(0, task.vm_manager.clone()).unwrap());
        Vcpu::new(0, &vm).unwrap()
    }

    #[test_case]
    fn every_listed_register_accepts_its_own_value() {
        let vcpu = vcpu();
        for id in register_ids(vcpu.as_ref()).unwrap() {
            let value = get_one_reg(vcpu.as_ref(), id);
            let value = value.unwrap_or_else(|error| panic!("get {:#x}: {:?}", id, error));
            assert_eq!(set_one_reg(vcpu.as_ref(), id, value), Ok(()), "{:#x}", id);
        }
    }

    #[test_case]
    fn register_errors_tell_unknown_from_invalid() {
        let vcpu = vcpu();
        let vcpu = vcpu.as_ref();
        let core = KVM_REG_ARM64 | KVM_REG_ARM_CORE;
        assert_eq!(get_one_reg(vcpu, encode_sysreg(3, 0, 1, 2, 0)), Err(ENOENT));
        assert_eq!(get_one_reg(vcpu, core | KVM_REG_SIZE_U32), Err(EINVAL));
        assert_eq!(get_one_reg(vcpu, core | KVM_REG_SIZE_U64 | 1), Err(ENOENT));
        assert_eq!(set_one_reg(vcpu, SYSREG_MPIDR_EL1, 7), Err(EINVAL));
        assert_eq!(set_one_reg(vcpu, KVM_REG_ARM_PSCI_VERSION, 7), Err(EINVAL));

        // V1, and SP, which is that of EL0.
        let v1 = core | KVM_REG_SIZE_U128 | (KVM_CORE_V0 + 4);
        let value = 0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00;
        set_one_reg(vcpu, v1, value).unwrap();
        assert_eq!(get_one_reg(vcpu, v1), Ok(value));
        assert_eq!(vcpu.get_reg(reg::V0 + 3), Ok((value >> 64) as u64));
        let sp = core | KVM_REG_SIZE_U64 | KVM_CORE_REGS_SP;
        set_one_reg(vcpu, sp, 0x1000).unwrap();
        assert_eq!(vcpu.get_reg(reg::SP_EL0), Ok(0x1000));
        assert_eq!(vcpu.get_reg(reg::SP_EL1), Ok(0));
    }

    #[test_case]
    fn irq_lines_need_a_known_interrupt() {
        let vcpu = vcpu();
        let vm = vcpu.vm();
        assert_eq!(set_irq_line(vm, 1 << 24 | 40, true), Ok(()));
        assert_eq!(set_irq_line(vm, 2 << 24 | 20, true), Ok(()));
        // No such vCPU, a PPI as an SPI, and an SPI that does not exist.
        assert_eq!(set_irq_line(vm, 2 << 24 | 1 << 16 | 20, true), Err(EINVAL));
        assert_eq!(set_irq_line(vm, 1 << 24 | 20, true), Err(EINVAL));
        assert_eq!(set_irq_line(vm, 1 << 24 | 1000, true), Err(EINVAL));
    }
}
