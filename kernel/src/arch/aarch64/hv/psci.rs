//! The power management firmware of a guest (Arm DEN 0022, PSCI) and what the
//! SMC Calling Convention (Arm DEN 0028) requires next to it, for VMMs that
//! leave both to the kernel.

use super::reg_index::reg;
use super::vm::{Boot, Vcpu};
use crate::hypervisor::types::FirmwareCall;
use crate::hypervisor::vcpu::VcpuObject;

const PSCI_VERSION: u32 = 0x8400_0000;
const PSCI_CPU_SUSPEND: u32 = 0x8400_0001;
const PSCI_CPU_OFF: u32 = 0x8400_0002;
const PSCI_CPU_ON: u32 = 0x8400_0003;
const PSCI_AFFINITY_INFO: u32 = 0x8400_0004;
const PSCI_MIGRATE_INFO_TYPE: u32 = 0x8400_0006;
const PSCI_SYSTEM_OFF: u32 = 0x8400_0008;
const PSCI_SYSTEM_RESET: u32 = 0x8400_0009;
const PSCI_FEATURES: u32 = 0x8400_000a;
const SMCCC_VERSION: u32 = 0x8000_0000;
/// Set in the ID of a call that passes 64-bit arguments.
const SMC64: u32 = 1 << 30;

const PSCI_1_0: u32 = 1 << 16;
const SMCCC_1_1: u64 = 0x1_0001;

const SUCCESS: u64 = 0;
const NOT_SUPPORTED: u64 = -1i64 as u64;
const INVALID_PARAMETERS: u64 = -2i64 as u64;
const ALREADY_ON: u64 = -4i64 as u64;
const MIGRATE_NOT_REQUIRED: u64 = 2;

/// What a firmware call leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// The guest continues with this value in x0.
    Return(u64),
    /// As above, once an interrupt is pending.
    Suspend(u64),
    /// The vCPU is off now.
    Off,
    SystemOff,
    SystemReset,
}

/// The versions a VMM can select.
pub(crate) fn is_version(version: u32) -> bool {
    matches!(version, 0x2 | PSCI_1_0 | 0x1_0001)
}

/// Whether PSCI of this version has the function.
fn is_supported(version: u32, function: u32) -> bool {
    match function & !SMC64 {
        PSCI_CPU_SUSPEND | PSCI_CPU_ON | PSCI_AFFINITY_INFO => true,
        // The rest has no 64-bit form.
        _ if function & SMC64 != 0 => false,
        PSCI_VERSION
        | PSCI_CPU_OFF
        | PSCI_MIGRATE_INFO_TYPE
        | PSCI_SYSTEM_OFF
        | PSCI_SYSTEM_RESET => true,
        PSCI_FEATURES => version >= PSCI_1_0,
        _ => false,
    }
}

/// Handle the firmware call that `vcpu` has exited for.
pub(crate) fn handle(vcpu: &Vcpu) -> FirmwareCall {
    let argument = |index| vcpu.get_reg(index).unwrap_or(0);
    let arguments = [reg::X1, reg::X2, reg::X3].map(argument);
    let (value, result) = match call(vcpu, argument(reg::X0) as u32, arguments) {
        Outcome::Return(value) => (value, FirmwareCall::Done),
        Outcome::Suspend(value) => (value, FirmwareCall::Suspend),
        // The vCPU waits at its next entry.
        Outcome::Off => return FirmwareCall::Done,
        Outcome::SystemOff => return FirmwareCall::SystemOff,
        Outcome::SystemReset => return FirmwareCall::SystemReset,
    };
    let _ = vcpu.set_reg(reg::X0, value);
    result
}

fn call(vcpu: &Vcpu, function: u32, arguments: [u64; 3]) -> Outcome {
    let vm = vcpu.vm();
    let version = vm.psci_version();
    if function == SMCCC_VERSION && version >= PSCI_1_0 {
        return Outcome::Return(SMCCC_1_1);
    }
    if !is_supported(version, function) {
        return Outcome::Return(NOT_SUPPORTED);
    }
    let [first, second, third] = if function & SMC64 != 0 {
        arguments
    } else {
        arguments.map(|argument| argument & 0xffff_ffff)
    };
    match function & !SMC64 {
        PSCI_VERSION => Outcome::Return(version.into()),
        // No power state loses anything.
        PSCI_CPU_SUSPEND => Outcome::Suspend(SUCCESS),
        PSCI_CPU_OFF => {
            vcpu.power_off();
            Outcome::Off
        }
        PSCI_CPU_ON => {
            let boot = Boot {
                pc: second,
                context: third,
            };
            Outcome::Return(match vm.vcpu_by_affinity(first) {
                Some(target) if target.power_on(boot) => SUCCESS,
                Some(_) => ALREADY_ON,
                None => INVALID_PARAMETERS,
            })
        }
        PSCI_AFFINITY_INFO => {
            // The lowest affinity level to match, up to a cluster of clusters.
            const LEVELS: [u64; 4] = [0xff_00ff_ffff, 0xff_00ff_ff00, 0xff_00ff_0000, 0xff << 32];
            const OFF: u64 = 1;
            let Some(mask) = LEVELS.get(second as usize) else {
                return Outcome::Return(INVALID_PARAMETERS);
            };
            Outcome::Return(match vm.is_any_on(first & mask, *mask) {
                Some(true) => SUCCESS,
                Some(false) => OFF,
                None => INVALID_PARAMETERS,
            })
        }
        PSCI_MIGRATE_INFO_TYPE => Outcome::Return(MIGRATE_NOT_REQUIRED),
        PSCI_FEATURES => {
            let known = first as u32 == SMCCC_VERSION || is_supported(version, first as u32);
            Outcome::Return(if known { SUCCESS } else { NOT_SUPPORTED })
        }
        off_or_reset => {
            // The VMM decides what happens to the VM; no vCPU may run on.
            vm.power_off_all();
            if off_or_reset == PSCI_SYSTEM_OFF {
                Outcome::SystemOff
            } else {
                Outcome::SystemReset
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn functions_depend_on_the_version_and_the_calling_convention() {
        assert!(is_supported(0x2, PSCI_CPU_ON | SMC64));
        assert!(!is_supported(0x2, PSCI_SYSTEM_OFF | SMC64));
        assert!(!is_supported(0x2, PSCI_FEATURES));
        assert!(is_supported(PSCI_1_0, PSCI_FEATURES));
        assert!(!is_supported(PSCI_1_0, 0x8400_0050));
        assert!(is_version(0x1_0001) && !is_version(0x1_0004));
    }
}
