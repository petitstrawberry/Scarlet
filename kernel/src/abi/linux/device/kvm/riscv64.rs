//! RISC-V KVM register conversion

extern crate alloc;

use crate::sync::{IrqRwSpinLock, Once};
use alloc::vec::Vec;

use super::{
    EINVAL, Errno, IoctlResult, KVM_EXIT_SYSTEM_EVENT, KVM_MP_STATE_RUNNABLE, KVM_MP_STATE_STOPPED,
    KvmCreatedDevice, KvmDeviceAttr, KvmRun,
};
use crate::abi::linux::generic::{LinuxAbi, errno};
use crate::arch::hv::Vcpu;
use crate::arch::hv::reg_index::reg;
use crate::arch::hv::sbi::{self, extension};
use crate::arch::hv::trap::time_frequency_hz;
use crate::hypervisor::types::FirmwareCall;
use crate::hypervisor::{VcpuObject, VmRef};

pub fn irqfd_route_to_vcpu_irq(route: u32) -> u32 {
    route
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmRegs {
    pub pc: u64,
    pub ra: u64,
    pub sp: u64,
    pub gp: u64,
    pub tp: u64,
    pub t0: u64,
    pub t1: u64,
    pub t2: u64,
    pub s0: u64,
    pub s1: u64,
    pub a0: u64,
    pub a1: u64,
    pub a2: u64,
    pub a3: u64,
    pub a4: u64,
    pub a5: u64,
    pub a6: u64,
    pub a7: u64,
    pub s2: u64,
    pub s3: u64,
    pub s4: u64,
    pub s5: u64,
    pub s6: u64,
    pub s7: u64,
    pub s8: u64,
    pub s9: u64,
    pub s10: u64,
    pub s11: u64,
    pub t3: u64,
    pub t4: u64,
    pub t5: u64,
    pub t6: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KvmOneReg {
    pub id: u64,
    pub addr: u64,
}

const ENOENT: Errno = Errno(errno::ENOENT);

/// A guest names harts by their distance from the first in a 64-bit mask, and
/// Linux as a guest supports at most this many by default.
pub const MAX_VCPUS: usize = 64;

fn arch_vcpu(vcpu: &dyn VcpuObject) -> Result<&Vcpu, Errno> {
    vcpu.as_arch().ok_or(EINVAL)
}

const KVM_REG_ARCH_MASK: u64 = 0xff00_0000_0000_0000;
const KVM_REG_RISCV: u64 = 0x8000_0000_0000_0000;
const KVM_REG_SIZE_MASK: u64 = 0x00f0_0000_0000_0000;
const KVM_REG_SIZE_U32: u64 = 0x0020_0000_0000_0000;
const KVM_REG_SIZE_U64: u64 = 0x0030_0000_0000_0000;

const KVM_REG_RISCV_TYPE_MASK: u64 = 0x0000_0000_ff00_0000;
const KVM_REG_RISCV_TYPE_SHIFT: u64 = 24;
const KVM_REG_RISCV_SUBTYPE_MASK: u64 = 0x0000_0000_00ff_0000;

const KVM_REG_RISCV_CONFIG: u64 = 0x01 << KVM_REG_RISCV_TYPE_SHIFT;
const KVM_REG_RISCV_CORE: u64 = 0x02 << KVM_REG_RISCV_TYPE_SHIFT;
const KVM_REG_RISCV_CSR: u64 = 0x03 << KVM_REG_RISCV_TYPE_SHIFT;
const KVM_REG_RISCV_TIMER: u64 = 0x04 << KVM_REG_RISCV_TYPE_SHIFT;
const KVM_REG_RISCV_FP_F: u64 = 0x05 << KVM_REG_RISCV_TYPE_SHIFT;
const KVM_REG_RISCV_FP_D: u64 = 0x06 << KVM_REG_RISCV_TYPE_SHIFT;
const KVM_REG_RISCV_ISA_EXT: u64 = 0x07 << KVM_REG_RISCV_TYPE_SHIFT;
const KVM_REG_RISCV_SBI_EXT: u64 = 0x08 << KVM_REG_RISCV_TYPE_SHIFT;

const KVM_REG_RISCV_ISA_SINGLE: u64 = 0x0 << 16;
const KVM_REG_RISCV_ISA_MULTI_EN: u64 = 0x1 << 16;
const KVM_REG_RISCV_ISA_MULTI_DIS: u64 = 0x2 << 16;
const KVM_REG_RISCV_SBI_SINGLE: u64 = 0x0 << 16;
const KVM_REG_RISCV_SBI_MULTI_EN: u64 = 0x1 << 16;
const KVM_REG_RISCV_SBI_MULTI_DIS: u64 = 0x2 << 16;

const KVM_REG_RISCV_CONFIG_ISA: u64 = 0;
const KVM_REG_RISCV_CONFIG_MVENDORID: u64 = 2;
const KVM_REG_RISCV_CONFIG_MARCHID: u64 = 3;
const KVM_REG_RISCV_CONFIG_MIMPID: u64 = 4;
const KVM_REG_RISCV_CONFIG_SATP_MODE: u64 = 6;

/// The index of fcsr among the registers of either FP extension.
const KVM_REG_RISCV_FP_FCSR: u64 = 32;

const KVM_REG_RISCV_CORE_MODE: u64 = 32;

const KVM_REG_RISCV_TIMER_FREQUENCY: u64 = 0;
const KVM_REG_RISCV_TIMER_TIME: u64 = 1;
const KVM_REG_RISCV_TIMER_COMPARE: u64 = 2;
const KVM_REG_RISCV_TIMER_STATE: u64 = 3;

const KVM_RISCV_MODE_U: u64 = 0;
const KVM_RISCV_MODE_S: u64 = 1;
const KVM_RISCV_TIMER_STATE_OFF: u64 = 0;
const KVM_RISCV_TIMER_STATE_ON: u64 = 1;

const KVM_RISCV_ISA_EXT_A: usize = 0;
const KVM_RISCV_ISA_EXT_C: usize = 1;
const KVM_RISCV_ISA_EXT_D: usize = 2;
const KVM_RISCV_ISA_EXT_F: usize = 3;
const KVM_RISCV_ISA_EXT_H: usize = 4;
const KVM_RISCV_ISA_EXT_I: usize = 5;
const KVM_RISCV_ISA_EXT_M: usize = 6;

const KVM_RISCV_SBI_EXT_V01: usize = 0;
const KVM_RISCV_SBI_EXT_TIME: usize = 1;
const KVM_RISCV_SBI_EXT_IPI: usize = 2;
const KVM_RISCV_SBI_EXT_RFENCE: usize = 3;
const KVM_RISCV_SBI_EXT_SRST: usize = 4;
const KVM_RISCV_SBI_EXT_HSM: usize = 5;
const KVM_RISCV_SBI_EXT_DBCN: usize = 9;
const KVM_RISCV_SBI_EXT_SUSP: usize = 11;

/// RV64 with A, C, D, F, I and M, supervisor and user mode, as in `misa`.
const DEFAULT_ISA: u64 = 0x14112d | ISA_H;
const ISA_H: u64 = 1 << 7;
const DEFAULT_SATP_MODE: u64 = 8;

#[derive(Clone, Copy)]
struct KvmRiscvConfigState {
    isa: u64,
    mvendorid: u64,
    marchid: u64,
    mimpid: u64,
    satp_mode: u64,
}

#[derive(Clone, Copy)]
struct KvmRiscvVcpuState {
    config: KvmRiscvConfigState,
    isa_ext: [u64; 2],
    sbi_ext: u64,
}

struct KvmRiscvVcpuStateEntry {
    vcpu_key: usize,
    state: KvmRiscvVcpuState,
}

static KVM_RISCV_VCPU_STATES: Once<IrqRwSpinLock<Vec<KvmRiscvVcpuStateEntry>>> = Once::new();

const PTRACE_REG_INDEX: [usize; 32] = [
    reg::PC,
    reg::RA,
    reg::SP,
    reg::GP,
    reg::TP,
    reg::T0,
    reg::T1,
    reg::T2,
    reg::S0,
    reg::S1,
    reg::A0,
    reg::A1,
    reg::A2,
    reg::A3,
    reg::A4,
    reg::A5,
    reg::A6,
    reg::A7,
    reg::S2,
    reg::S3,
    reg::S4,
    reg::S5,
    reg::S6,
    reg::S7,
    reg::S8,
    reg::S9,
    reg::S10,
    reg::S11,
    reg::T3,
    reg::T4,
    reg::T5,
    reg::T6,
];

fn get_vcpu_states() -> &'static IrqRwSpinLock<Vec<KvmRiscvVcpuStateEntry>> {
    KVM_RISCV_VCPU_STATES.call_once(|| IrqRwSpinLock::new(Vec::new()))
}

/// The ISA extensions that guests have. Only the hypervisor extension can really
/// be taken away.
const SUPPORTED_ISA: [u64; 2] = [
    1 << KVM_RISCV_ISA_EXT_A
        | 1 << KVM_RISCV_ISA_EXT_C
        | 1 << KVM_RISCV_ISA_EXT_D
        | 1 << KVM_RISCV_ISA_EXT_F
        | 1 << KVM_RISCV_ISA_EXT_H
        | 1 << KVM_RISCV_ISA_EXT_I
        | 1 << KVM_RISCV_ISA_EXT_M,
    0,
];

/// The SBI extensions that SHV handles or passes on.
const SUPPORTED_SBI: u64 = DEFAULT_SBI | OPTIONAL_SBI;
const DEFAULT_SBI: u64 = 1 << KVM_RISCV_SBI_EXT_V01
    | 1 << KVM_RISCV_SBI_EXT_TIME
    | 1 << KVM_RISCV_SBI_EXT_IPI
    | 1 << KVM_RISCV_SBI_EXT_RFENCE
    | 1 << KVM_RISCV_SBI_EXT_SRST
    | 1 << KVM_RISCV_SBI_EXT_HSM;
/// A VMM has to enable these, to tell that it handles them.
const OPTIONAL_SBI: u64 = 1 << KVM_RISCV_SBI_EXT_DBCN | 1 << KVM_RISCV_SBI_EXT_SUSP;

fn default_vcpu_state() -> KvmRiscvVcpuState {
    KvmRiscvVcpuState {
        config: KvmRiscvConfigState {
            isa: DEFAULT_ISA,
            mvendorid: 0,
            marchid: 0,
            mimpid: 0,
            satp_mode: DEFAULT_SATP_MODE,
        },
        isa_ext: SUPPORTED_ISA,
        sbi_ext: DEFAULT_SBI,
    }
}

fn with_vcpu_state<R>(vcpu: &dyn VcpuObject, f: impl FnOnce(&mut KvmRiscvVcpuState) -> R) -> R {
    let mut states = get_vcpu_states().write();
    let key = super::vcpu_key(vcpu);
    if let Some(entry) = states.iter_mut().find(|entry| entry.vcpu_key == key) {
        return f(&mut entry.state);
    }

    states.push(KvmRiscvVcpuStateEntry {
        vcpu_key: key,
        state: default_vcpu_state(),
    });

    if let Some(entry) = states.last_mut() {
        f(&mut entry.state)
    } else {
        f(&mut default_vcpu_state())
    }
}

fn set_bitmap_bit(bitmap: &mut [u64; 2], index: usize, enabled: bool) {
    let word = index / 64;
    let bit = index % 64;
    if word >= bitmap.len() {
        return;
    }

    if enabled {
        bitmap[word] |= 1u64 << bit;
    } else {
        bitmap[word] &= !(1u64 << bit);
    }
}

fn get_bitmap_bit(bitmap: &[u64; 2], index: usize) -> u64 {
    let word = index / 64;
    let bit = index % 64;
    if word >= bitmap.len() {
        return 0;
    }
    ((bitmap[word] >> bit) & 1) as u64
}

fn get_bitmap_word(bitmap: &[u64; 2], word: usize) -> u64 {
    bitmap.get(word).copied().unwrap_or(0)
}

fn set_bitmap_word(bitmap: &mut [u64; 2], word: usize, value: u64, enable: bool) {
    if let Some(slot) = bitmap.get_mut(word) {
        if enable {
            *slot |= value;
        } else {
            *slot &= !value;
        }
    }
}

fn set_u64_bit(bitmap: &mut u64, index: usize, enabled: bool) {
    if index >= 64 {
        return;
    }

    if enabled {
        *bitmap |= 1u64 << index;
    } else {
        *bitmap &= !(1u64 << index);
    }
}

fn get_u64_bit(bitmap: u64, index: usize) -> u64 {
    if index >= 64 {
        return 0;
    }
    ((bitmap >> index) & 1) as u64
}

fn kvm_reg_type(id: u64) -> u64 {
    id & KVM_REG_RISCV_TYPE_MASK
}

fn kvm_reg_subtype(id: u64) -> u64 {
    id & KVM_REG_RISCV_SUBTYPE_MASK
}

fn kvm_reg_index(id: u64) -> u64 {
    id & 0x0000_ffff
}

fn kvm_reg_offset(id: u64) -> u64 {
    id & 0x00ff_ffff
}

/// The type of register that an ID is for. All registers are 64 bits wide but for
/// those of F, and fcsr.
fn one_reg_type(id: u64) -> Result<u64, Errno> {
    let reg_type = kvm_reg_type(id);
    let is_narrow = reg_type == KVM_REG_RISCV_FP_F
        || reg_type == KVM_REG_RISCV_FP_D && kvm_reg_offset(id) == KVM_REG_RISCV_FP_FCSR;
    let size = if is_narrow {
        KVM_REG_SIZE_U32
    } else {
        KVM_REG_SIZE_U64
    };
    if id & KVM_REG_ARCH_MASK != KVM_REG_RISCV || id & KVM_REG_SIZE_MASK != size {
        return Err(EINVAL);
    }
    Ok(reg_type)
}

/// The general CSRs, by their number in the ABI.
const CSRS: [usize; 11] = [
    reg::SSTATUS,
    reg::SIE,
    reg::STVEC,
    reg::SSCRATCH,
    reg::SEPC,
    reg::SCAUSE,
    reg::STVAL,
    reg::SIP,
    reg::SATP,
    reg::SCOUNTEREN,
    reg::SENVCFG,
];

/// Where a vCPU keeps a register, for those it has.
fn vcpu_register(reg_type: u64, id: u64) -> Option<usize> {
    let offset = kvm_reg_offset(id);
    let index = usize::try_from(offset).ok()?;
    match reg_type {
        KVM_REG_RISCV_CORE => PTRACE_REG_INDEX.get(index).copied(),
        KVM_REG_RISCV_CSR => CSRS.get(index).copied(),
        KVM_REG_RISCV_FP_F | KVM_REG_RISCV_FP_D if offset == KVM_REG_RISCV_FP_FCSR => {
            Some(reg::FCSR)
        }
        KVM_REG_RISCV_FP_F | KVM_REG_RISCV_FP_D if index < reg::FREG_COUNT => {
            Some(reg::FREG_BASE + index)
        }
        _ => None,
    }
}

/// The part of the configuration that an offset names.
fn config_field(config: &mut KvmRiscvConfigState, offset: u64) -> Option<&mut u64> {
    Some(match offset {
        KVM_REG_RISCV_CONFIG_ISA => &mut config.isa,
        KVM_REG_RISCV_CONFIG_MVENDORID => &mut config.mvendorid,
        KVM_REG_RISCV_CONFIG_MARCHID => &mut config.marchid,
        KVM_REG_RISCV_CONFIG_MIMPID => &mut config.mimpid,
        KVM_REG_RISCV_CONFIG_SATP_MODE => &mut config.satp_mode,
        // A guest has no cache block operations whose size this could be.
        _ => return None,
    })
}

pub fn get_one_reg(vcpu: &dyn VcpuObject, id: u64) -> Result<u128, Errno> {
    let reg_type = one_reg_type(id)?;
    if let Some(index) = vcpu_register(reg_type, id) {
        return Ok(vcpu.get_reg(index).map_err(|_| ENOENT)?.into());
    }

    let index = kvm_reg_index(id) as usize;
    let value = match (reg_type, kvm_reg_subtype(id)) {
        (KVM_REG_RISCV_CONFIG, _) => with_vcpu_state(vcpu, |state| {
            config_field(&mut state.config, kvm_reg_offset(id)).map(|field| *field)
        })
        .ok_or(ENOENT)?,
        (KVM_REG_RISCV_CORE, _) if kvm_reg_offset(id) == KVM_REG_RISCV_CORE_MODE => {
            u64::from(arch_vcpu(vcpu)?.is_supervisor())
        }
        (KVM_REG_RISCV_TIMER, _) => {
            let (time, compare) = arch_vcpu(vcpu)?.time();
            match kvm_reg_offset(id) {
                KVM_REG_RISCV_TIMER_FREQUENCY => time_frequency_hz(),
                KVM_REG_RISCV_TIMER_TIME => time,
                KVM_REG_RISCV_TIMER_COMPARE => compare.unwrap_or(u64::MAX),
                KVM_REG_RISCV_TIMER_STATE => {
                    compare.map_or(KVM_RISCV_TIMER_STATE_OFF, |_| KVM_RISCV_TIMER_STATE_ON)
                }
                _ => return Err(ENOENT),
            }
        }
        (KVM_REG_RISCV_ISA_EXT, subtype) => {
            let isa_ext = with_vcpu_state(vcpu, |state| state.isa_ext);
            match subtype {
                KVM_REG_RISCV_ISA_SINGLE if get_bitmap_bit(&SUPPORTED_ISA, index) != 0 => {
                    get_bitmap_bit(&isa_ext, index)
                }
                KVM_REG_RISCV_ISA_MULTI_EN if index < 2 => get_bitmap_word(&isa_ext, index),
                KVM_REG_RISCV_ISA_MULTI_DIS if index < 2 => !get_bitmap_word(&isa_ext, index),
                _ => return Err(ENOENT),
            }
        }
        (KVM_REG_RISCV_SBI_EXT, subtype) => {
            let sbi_ext = with_vcpu_state(vcpu, |state| state.sbi_ext);
            match subtype {
                KVM_REG_RISCV_SBI_SINGLE if get_u64_bit(SUPPORTED_SBI, index) != 0 => {
                    get_u64_bit(sbi_ext, index)
                }
                KVM_REG_RISCV_SBI_MULTI_EN if index == 0 => sbi_ext,
                KVM_REG_RISCV_SBI_MULTI_DIS if index == 0 => !sbi_ext,
                _ => return Err(ENOENT),
            }
        }
        _ => return Err(ENOENT),
    };
    Ok(value.into())
}

/// Give the guest the hypervisor extension, or take it away, as the VMM set the
/// two registers that tell of it.
fn apply_hypervisor_extension(vcpu: &dyn VcpuObject) -> Result<(), Errno> {
    let enabled = with_vcpu_state(vcpu, |state| {
        state.config.isa & ISA_H != 0 && get_bitmap_bit(&state.isa_ext, KVM_RISCV_ISA_EXT_H) != 0
    });
    let hart = arch_vcpu(vcpu)?;
    if hart.has_hypervisor_extension() != enabled {
        hart.set_hypervisor_extension(enabled);
    }
    Ok(())
}

pub fn set_one_reg(vcpu: &dyn VcpuObject, id: u64, value: u128) -> Result<(), Errno> {
    let reg_type = one_reg_type(id)?;
    let value = value as u64;
    if let Some(index) = vcpu_register(reg_type, id) {
        return vcpu.set_reg(index, value).map_err(|_| ENOENT);
    }

    let index = kvm_reg_index(id) as usize;
    match (reg_type, kvm_reg_subtype(id)) {
        (KVM_REG_RISCV_CONFIG, _) => with_vcpu_state(vcpu, |state| {
            let offset = kvm_reg_offset(id);
            let field = config_field(&mut state.config, offset).ok_or(ENOENT)?;
            if offset == KVM_REG_RISCV_CONFIG_SATP_MODE && *field != value
                || offset == KVM_REG_RISCV_CONFIG_ISA && value & !DEFAULT_ISA != 0
            {
                return Err(EINVAL);
            }
            *field = value;
            Ok(())
        })
        .and_then(|()| apply_hypervisor_extension(vcpu)),
        (KVM_REG_RISCV_CORE, _) if kvm_reg_offset(id) == KVM_REG_RISCV_CORE_MODE => {
            if !matches!(value, KVM_RISCV_MODE_U | KVM_RISCV_MODE_S) {
                return Err(EINVAL);
            }
            arch_vcpu(vcpu)?.set_supervisor(value == KVM_RISCV_MODE_S);
            Ok(())
        }
        (KVM_REG_RISCV_TIMER, _) => {
            let hart = arch_vcpu(vcpu)?;
            match kvm_reg_offset(id) {
                KVM_REG_RISCV_TIMER_FREQUENCY if value == time_frequency_hz() => {}
                KVM_REG_RISCV_TIMER_FREQUENCY => return Err(EINVAL),
                KVM_REG_RISCV_TIMER_TIME => hart.vm().set_time(value),
                KVM_REG_RISCV_TIMER_COMPARE => {
                    vcpu.set_virtual_timer_next_event(value)
                        .map_err(|_| EINVAL)?;
                }
                // Setting the compare value has turned it on.
                KVM_REG_RISCV_TIMER_STATE if value == KVM_RISCV_TIMER_STATE_ON => {}
                KVM_REG_RISCV_TIMER_STATE => {
                    vcpu.set_virtual_timer_next_event(u64::MAX)
                        .map_err(|_| EINVAL)?;
                }
                _ => return Err(ENOENT),
            }
            Ok(())
        }
        (KVM_REG_RISCV_ISA_EXT, subtype) => with_vcpu_state(vcpu, |state| {
            let supported = get_bitmap_word(&SUPPORTED_ISA, index);
            match subtype {
                KVM_REG_RISCV_ISA_SINGLE if get_bitmap_bit(&SUPPORTED_ISA, index) != 0 => {
                    set_bitmap_bit(&mut state.isa_ext, index, value != 0);
                }
                KVM_REG_RISCV_ISA_MULTI_EN if index < 2 && value & !supported != 0 => {
                    return Err(EINVAL);
                }
                KVM_REG_RISCV_ISA_MULTI_EN if index < 2 => {
                    set_bitmap_word(&mut state.isa_ext, index, value, true);
                }
                KVM_REG_RISCV_ISA_MULTI_DIS if index < 2 => {
                    set_bitmap_word(&mut state.isa_ext, index, value, false);
                }
                _ => return Err(ENOENT),
            }
            Ok(())
        })
        .and_then(|()| apply_hypervisor_extension(vcpu)),
        (KVM_REG_RISCV_SBI_EXT, subtype) => with_vcpu_state(vcpu, |state| {
            match subtype {
                KVM_REG_RISCV_SBI_SINGLE if get_u64_bit(SUPPORTED_SBI, index) != 0 => {
                    set_u64_bit(&mut state.sbi_ext, index, value != 0);
                }
                KVM_REG_RISCV_SBI_MULTI_EN if index == 0 => {
                    state.sbi_ext |= value & SUPPORTED_SBI;
                }
                KVM_REG_RISCV_SBI_MULTI_DIS if index == 0 => state.sbi_ext &= !value,
                _ => return Err(ENOENT),
            }
            Ok(())
        }),
        _ => Err(ENOENT),
    }
}

/// The registers that make up the state of a vCPU.
pub fn register_ids(vcpu: &dyn VcpuObject) -> Result<Vec<u64>, Errno> {
    arch_vcpu(vcpu)?;
    let id = |reg_type: u64, offset: u64| KVM_REG_RISCV | KVM_REG_SIZE_U64 | reg_type | offset;
    let narrow = |reg_type: u64, offset: u64| KVM_REG_RISCV | KVM_REG_SIZE_U32 | reg_type | offset;
    let config = [
        KVM_REG_RISCV_CONFIG_ISA,
        KVM_REG_RISCV_CONFIG_MVENDORID,
        KVM_REG_RISCV_CONFIG_MARCHID,
        KVM_REG_RISCV_CONFIG_MIMPID,
        KVM_REG_RISCV_CONFIG_SATP_MODE,
    ];
    let mut ids: Vec<u64> = config.map(|offset| id(KVM_REG_RISCV_CONFIG, offset)).into();
    ids.extend((0..=KVM_REG_RISCV_CORE_MODE).map(|offset| id(KVM_REG_RISCV_CORE, offset)));
    ids.extend((0..CSRS.len() as u64).map(|offset| id(KVM_REG_RISCV_CSR, offset)));
    ids.extend(
        (KVM_REG_RISCV_TIMER_FREQUENCY..=KVM_REG_RISCV_TIMER_STATE)
            .map(|offset| id(KVM_REG_RISCV_TIMER, offset)),
    );
    ids.extend((0..=KVM_REG_RISCV_FP_FCSR).map(|offset| narrow(KVM_REG_RISCV_FP_F, offset)));
    ids.extend((0..KVM_REG_RISCV_FP_FCSR).map(|offset| id(KVM_REG_RISCV_FP_D, offset)));
    ids.push(narrow(KVM_REG_RISCV_FP_D, KVM_REG_RISCV_FP_FCSR));
    ids.extend(
        (0..128)
            .filter(|index| get_bitmap_bit(&SUPPORTED_ISA, *index) != 0)
            .map(|index| id(KVM_REG_RISCV_ISA_EXT, index as u64)),
    );
    ids.extend(
        (0..64)
            .filter(|index| get_u64_bit(SUPPORTED_SBI, *index) != 0)
            .map(|index| id(KVM_REG_RISCV_SBI_EXT, index as u64)),
    );
    Ok(ids)
}

pub fn read_regs_to_kvm(vcpu: &dyn VcpuObject) -> KvmRegs {
    let mut buf = [0u64; 32];
    for (slot, &idx) in PTRACE_REG_INDEX.iter().enumerate() {
        buf[slot] = vcpu.get_reg(idx).unwrap_or(0);
    }
    unsafe { core::mem::transmute(buf) }
}

pub fn write_kvm_to_regs(vcpu: &dyn VcpuObject, kvm_regs: &KvmRegs) {
    let buf: &[u64; 32] = unsafe { core::mem::transmute(kvm_regs) };
    for (&idx, &val) in PTRACE_REG_INDEX.iter().zip(buf.iter()) {
        let _ = vcpu.set_reg(idx, val);
    }
}

/// Whether a load can target this register. x0 stays zero.
pub fn is_general_register(index: usize) -> bool {
    index != reg::ZERO && index <= reg::T6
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

/// The first hart starts the others.
pub fn prepare_vcpu(vm: &VmRef, vcpu: &dyn VcpuObject) {
    if vm.vcpu_count() > 1
        && let Some(vcpu) = vcpu.as_arch()
    {
        vcpu.set_on(false);
    }
}

// ---------------------------------------------------------------------------
// Arch hook types (matching aarch64.rs interface)
// ---------------------------------------------------------------------------

/// The number by which VMMs enable an SBI extension.
fn sbi_extension_index(extension: u64) -> Option<usize> {
    Some(match extension {
        extension::CONSOLE_PUTCHAR | extension::CONSOLE_GETCHAR => KVM_RISCV_SBI_EXT_V01,
        extension::TIME => KVM_RISCV_SBI_EXT_TIME,
        extension::IPI => KVM_RISCV_SBI_EXT_IPI,
        extension::RFENCE => KVM_RISCV_SBI_EXT_RFENCE,
        extension::SRST => KVM_RISCV_SBI_EXT_SRST,
        extension::HSM => KVM_RISCV_SBI_EXT_HSM,
        extension::DBCN => KVM_RISCV_SBI_EXT_DBCN,
        extension::SUSP => KVM_RISCV_SBI_EXT_SUSP,
        _ => return None,
    })
}

/// Handle the SBI call that the guest has exited for.
pub fn handle_firmware_call_in_kernel(vcpu: &dyn VcpuObject) -> FirmwareCall {
    let enabled = with_vcpu_state(vcpu, |state| state.sbi_ext);
    vcpu.as_arch().map_or(FirmwareCall::Forward, |hart| {
        sbi::handle(hart, |extension| {
            sbi_extension_index(extension).is_some_and(|index| get_u64_bit(enabled, index) != 0)
        })
    })
}

pub fn write_firmware_exit(
    kvm_run: &mut KvmRun,
    _exit: &crate::hypervisor::types::VmExit,
    vcpu: &dyn VcpuObject,
) {
    use super::KVM_EXIT_RISCV_SBI;

    let register = |index| vcpu.get_reg(index).unwrap_or(0);
    let extension_id = register(reg::A7);
    if extension_id == extension::SRST {
        const SHUTDOWN: u64 = 0;
        const KVM_SYSTEM_EVENT_SHUTDOWN: u32 = 1;
        const KVM_SYSTEM_EVENT_RESET: u32 = 2;
        kvm_run.exit_reason = KVM_EXIT_SYSTEM_EVENT;
        // SAFETY: all fields of the union are integers.
        let event = unsafe { &mut kvm_run.exit_data.system_event };
        event.event_type = if register(reg::A0) == SHUTDOWN {
            KVM_SYSTEM_EVENT_SHUTDOWN
        } else {
            KVM_SYSTEM_EVENT_RESET
        };
        // The reason that the guest gives.
        event.ndata = 1;
        event.data = [0; 16];
        event.data[0] = register(reg::A1);
    } else {
        kvm_run.exit_reason = KVM_EXIT_RISCV_SBI;
        // SAFETY: as above.
        let sbi = unsafe { &mut kvm_run.exit_data.riscv_sbi };
        sbi.args = [reg::A0, reg::A1, reg::A2, reg::A3, reg::A4, reg::A5].map(register);
        // What the guest gets from a VMM that does not know the call.
        sbi.ret = [sbi::SbiError::NotSupported as i64 as u64, 0];
        sbi.extension_id = extension_id;
        sbi.function_id = register(reg::A6);
    }
}

pub fn complete_firmware_call(vcpu: &dyn VcpuObject, run: &KvmRun) {
    if run.exit_reason == super::KVM_EXIT_RISCV_SBI {
        // SAFETY: all fields of the union are integers.
        let [error, value] = unsafe { run.exit_data.riscv_sbi.ret };
        let _ = vcpu.set_reg(reg::A0, error);
        let _ = vcpu.set_reg(reg::A1, value);
    }
}

pub fn free_vcpu_state(vcpu: &dyn VcpuObject) {
    let key = super::vcpu_key(vcpu);
    get_vcpu_states()
        .write()
        .retain(|entry| entry.vcpu_key != key);
}

/// There is no interrupt controller in the kernel, which other capabilities would
/// promise.
pub fn check_extension(_cap: usize) -> Option<usize> {
    None
}

pub fn validate_vm_type(vm_type: usize) -> Result<(), Errno> {
    if vm_type == 0 { Ok(()) } else { Err(EINVAL) }
}

pub fn validate_device_type(_device_type: u32) -> Result<(), Errno> {
    Err(Errno(errno::ENODEV))
}

pub fn create_irqchip() -> Result<(), Errno> {
    Err(Errno(errno::ENXIO))
}

/// Handle KVM_IRQ_LINE, which is for an interrupt controller in the kernel.
pub fn set_irq_line(_vm: &VmRef, _irq: u32, _level: bool) -> Result<(), Errno> {
    Err(Errno(errno::ENXIO))
}

#[derive(Default)]
pub struct DeviceState;

pub fn set_device_attr(_device: &KvmCreatedDevice, _attr: &KvmDeviceAttr) -> Result<(), Errno> {
    Err(Errno(errno::ENXIO))
}

pub fn get_device_attr(_device: &KvmCreatedDevice, _attr: &KvmDeviceAttr) -> Result<(), Errno> {
    Err(Errno(errno::ENXIO))
}

pub fn has_device_attr(_device: &KvmCreatedDevice, _attr: &KvmDeviceAttr) -> Result<(), Errno> {
    Err(Errno(errno::ENXIO))
}

pub fn handle_vm_ioctl(
    _request: u32,
    _arg: usize,
    _vm: &VmRef,
    _abi: &mut LinuxAbi,
) -> IoctlResult {
    Ok(None)
}

pub fn handle_vcpu_ioctl(_request: u32, _arg: usize, _vcpu: &dyn VcpuObject) -> IoctlResult {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::manager::VirtualMemoryManager;
    use alloc::sync::Arc;

    fn vcpu() -> Arc<Vcpu> {
        let vm = crate::arch::hv::Vm::new(1, VirtualMemoryManager::new()).unwrap();
        Arc::new(vm).add_vcpu(0).unwrap()
    }

    #[test_case]
    fn every_listed_register_accepts_its_own_value() {
        let vcpu = vcpu();
        for id in register_ids(vcpu.as_ref()).unwrap() {
            let value = get_one_reg(vcpu.as_ref(), id);
            let value = value.unwrap_or_else(|error| panic!("get {:#x}: {:?}", id, error));
            assert_eq!(set_one_reg(vcpu.as_ref(), id, value), Ok(()), "{:#x}", id);
        }
        free_vcpu_state(vcpu.as_ref());
    }

    #[test_case]
    fn a_vmm_can_take_the_hypervisor_extension_away() {
        let vcpu = vcpu();
        let hart = vcpu.as_arch().unwrap();
        let id = |reg_type, index| KVM_REG_RISCV | KVM_REG_SIZE_U64 | reg_type | index;
        let extension = id(KVM_REG_RISCV_ISA_EXT, KVM_RISCV_ISA_EXT_H as u64);
        let isa = id(KVM_REG_RISCV_CONFIG, KVM_REG_RISCV_CONFIG_ISA);
        assert!(hart.has_hypervisor_extension());
        set_one_reg(vcpu.as_ref(), extension, 0).unwrap();
        assert!(!hart.has_hypervisor_extension());
        set_one_reg(vcpu.as_ref(), extension, 1).unwrap();
        assert!(hart.has_hypervisor_extension());
        set_one_reg(vcpu.as_ref(), isa, (DEFAULT_ISA & !ISA_H).into()).unwrap();
        assert!(!hart.has_hypervisor_extension());
        free_vcpu_state(vcpu.as_ref());
    }

    #[test_case]
    fn the_clock_belongs_to_the_vm() {
        let vcpu = vcpu();
        let id = |offset| KVM_REG_RISCV | KVM_REG_SIZE_U64 | KVM_REG_RISCV_TIMER | offset;
        let time = 1 << 60;
        set_one_reg(vcpu.as_ref(), id(KVM_REG_RISCV_TIMER_TIME), time).unwrap();
        assert!(get_one_reg(vcpu.as_ref(), id(KVM_REG_RISCV_TIMER_TIME)).unwrap() >= time);
        let compare = id(KVM_REG_RISCV_TIMER_COMPARE);
        set_one_reg(vcpu.as_ref(), compare, time << 1).unwrap();
        assert_eq!(get_one_reg(vcpu.as_ref(), compare), Ok(time << 1));
        // One in the past, by the guest's clock.
        set_one_reg(vcpu.as_ref(), compare, time).unwrap();
        assert_eq!(vcpu.get_reg(reg::SIP), Ok(1 << 5));
    }
}
