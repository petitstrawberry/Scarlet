//! The Supervisor Binary Interface of a guest, for VMMs that leave it to the
//! kernel.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::nacl;
use super::reg_index::reg;
use super::vm::{Boot, Vcpu};
use crate::hypervisor::types::{FirmwareCall, InterruptType};
use crate::hypervisor::vcpu::VcpuObject;

pub(crate) mod extension {
    pub const CONSOLE_PUTCHAR: u64 = 0x01;
    pub const CONSOLE_GETCHAR: u64 = 0x02;
    pub const BASE: u64 = 0x10;
    pub const TIME: u64 = 0x5449_4D45;
    pub const IPI: u64 = 0x0073_5049;
    pub const RFENCE: u64 = 0x5246_4E43;
    pub const HSM: u64 = 0x0048_534D;
    pub const SRST: u64 = 0x5352_5354;
    pub const DBCN: u64 = 0x4442_434E;
    pub const SUSP: u64 = 0x5355_5350;
}

const SBI_2_0: u64 = 2 << 24;

/// The error that a call returns in a0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub(crate) enum SbiError {
    NotSupported = -2,
    InvalidParameter = -3,
    InvalidAddress = -5,
    AlreadyAvailable = -6,
    NoSharedMemory = -9,
}

/// What a call leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// The guest continues, with an error or a value.
    Return(Result<u64, SbiError>),
    /// The guest continues once an interrupt is pending.
    Suspend,
    /// The hart is stopped now.
    Off,
    SystemOff,
    SystemReset,
    /// The VMM has to handle the call.
    Forward,
}

/// Handle the call that `vcpu` has exited for. `is_enabled` tells which extensions
/// the VMM lets the guest use.
pub(crate) fn handle(vcpu: &Vcpu, is_enabled: impl Fn(u64) -> bool) -> FirmwareCall {
    let argument = |index| vcpu.get_reg(index).unwrap_or(0);
    let outcome = call(
        vcpu,
        argument(reg::A7),
        argument(reg::A6),
        [reg::A0, reg::A1].map(argument),
        is_enabled,
    );
    let (value, result) = match outcome {
        Outcome::Return(value) => (value, FirmwareCall::Done),
        Outcome::Suspend => (Ok(0), FirmwareCall::Suspend),
        // The hart waits at its next entry.
        Outcome::Off => return FirmwareCall::Done,
        Outcome::SystemOff => return FirmwareCall::SystemOff,
        Outcome::SystemReset => return FirmwareCall::SystemReset,
        Outcome::Forward => return FirmwareCall::Forward,
    };
    let (error, value) = match value {
        Ok(value) => (0, value),
        Err(error) => (error as i64 as u64, 0),
    };
    let _ = vcpu.set_reg(reg::A0, error);
    let _ = vcpu.set_reg(reg::A1, value);
    result
}

fn call(
    vcpu: &Vcpu,
    extension: u64,
    function: u64,
    arguments: [u64; 2],
    is_enabled: impl Fn(u64) -> bool,
) -> Outcome {
    if extension != extension::BASE && !is_enabled(extension) {
        return Outcome::Return(Err(SbiError::NotSupported));
    }
    let is_hypervisor = vcpu.has_hypervisor_extension();
    match extension {
        extension::BASE => Outcome::Return(match function {
            0 => Ok(SBI_2_0),
            // No registered implementation, and machine IDs that tell nothing.
            1 | 2 | 4..=6 => Ok(0),
            3 => {
                let queried = arguments[0];
                let is_available = match queried {
                    extension::BASE => true,
                    // The guest gets here only for this question: `trap` handles
                    // the calls.
                    nacl::NACL => vcpu.has_hypervisor_extension(),
                    _ => is_enabled(queried),
                };
                Ok(is_available.into())
            }
            _ => Err(SbiError::NotSupported),
        }),
        extension::TIME if function == 0 => {
            let _ = vcpu.set_virtual_timer_next_event(arguments[0]);
            Outcome::Return(Ok(0))
        }
        extension::IPI if function == 0 => Outcome::Return(harts(vcpu, arguments).map(|harts| {
            for hart in harts {
                hart.inject_interrupt(InterruptType::Software);
            }
            0
        })),
        // FENCE.I and SFENCE.VMA, for some or all addresses, and HFENCE.VVMA.
        extension::RFENCE if function <= 2 || is_hypervisor && matches!(function, 5 | 6) => {
            Outcome::Return(harts(vcpu, arguments).map(|harts| {
                super::vm::fence_harts(&harts);
                0
            }))
        }
        // HFENCE.GVMA, with and without a VMID.
        extension::RFENCE if is_hypervisor && matches!(function, 3 | 4) => {
            let argument = |index| vcpu.get_reg(index).unwrap_or(0);
            let [start, size, vmid] = [reg::A2, reg::A3, reg::A4].map(argument);
            let range = if size == u64::MAX || start == 0 && size == 0 {
                (0, u64::MAX)
            } else {
                (start, start.saturating_add(size))
            };
            Outcome::Return(harts(vcpu, arguments).map(|harts| {
                let vmid = (function == 3).then_some(vmid);
                vcpu.vm().fence_shadows(&harts, vmid, range);
                0
            }))
        }
        extension::HSM => hart_state(vcpu, function, arguments),
        extension::SRST if function == 0 => {
            const SHUTDOWN: u64 = 0;
            const COLD_REBOOT: u64 = 1;
            const WARM_REBOOT: u64 = 2;
            let outcome = match arguments[0] {
                SHUTDOWN => Outcome::SystemOff,
                COLD_REBOOT | WARM_REBOOT => Outcome::SystemReset,
                _ => return Outcome::Return(Err(SbiError::InvalidParameter)),
            };
            // The VMM decides what happens to the VM; no hart may run on.
            vcpu.vm().power_off_all();
            outcome
        }
        extension::CONSOLE_PUTCHAR
        | extension::CONSOLE_GETCHAR
        | extension::DBCN
        | extension::SUSP => Outcome::Forward,
        _ => Outcome::Return(Err(SbiError::NotSupported)),
    }
}

/// The running harts that a mask and its first hart ID select.
fn harts(vcpu: &Vcpu, [mask, base]: [u64; 2]) -> Result<Vec<Arc<Vcpu>>, SbiError> {
    const ALL: u64 = u64::MAX;
    let mut harts = vcpu.vm().live_vcpus();
    if base != ALL {
        let mut remaining = mask;
        harts.retain(|hart| {
            let bit = u64::from(hart.id())
                .checked_sub(base)
                .and_then(|shift| 1u64.checked_shl(shift.try_into().ok()?))
                .unwrap_or(0);
            let selected = mask & bit != 0;
            remaining &= !bit;
            selected
        });
        if remaining != 0 {
            return Err(SbiError::InvalidParameter);
        }
    }
    harts.retain(|hart| hart.is_on());
    Ok(harts)
}

fn hart_state(vcpu: &Vcpu, function: u64, [first, second]: [u64; 2]) -> Outcome {
    const STARTED: u64 = 0;
    const STOPPED: u64 = 1;
    const RETENTIVE_SUSPEND: u64 = 0;
    let target = || {
        u32::try_from(first)
            .ok()
            .and_then(|id| vcpu.vm().find_vcpu(id))
            .ok_or(SbiError::InvalidParameter)
    };
    match function {
        // The third argument is what the hart gets in a1.
        0 => {
            let boot = Boot {
                pc: second,
                opaque: vcpu.get_reg(reg::A2).unwrap_or(0),
            };
            Outcome::Return(target().and_then(|hart| {
                hart.power_on(boot)
                    .then_some(0)
                    .ok_or(SbiError::AlreadyAvailable)
            }))
        }
        1 => {
            vcpu.set_on(false);
            Outcome::Off
        }
        2 => Outcome::Return(target().map(|hart| if hart.is_on() { STARTED } else { STOPPED })),
        3 if first & 0xffff_ffff == RETENTIVE_SUSPEND => Outcome::Suspend,
        _ => Outcome::Return(Err(SbiError::NotSupported)),
    }
}

#[cfg(test)]
mod tests {
    use super::super::vm::Vm;
    use super::*;
    use crate::vm::manager::VirtualMemoryManager;

    fn harts() -> [Arc<Vcpu>; 3] {
        let vm = Arc::new(Vm::new(1, VirtualMemoryManager::new()).unwrap());
        [0, 1, 2].map(|id| {
            let hart = vm.add_vcpu(id).unwrap();
            hart.set_on(id == 0);
            hart
        })
    }

    fn make(vcpu: &Vcpu, extension: u64, function: u64, arguments: [u64; 2]) -> Outcome {
        call(vcpu, extension, function, arguments, |queried| {
            queried != extension::DBCN
        })
    }

    #[test_case]
    fn harts_start_and_stop() {
        let harts = harts();
        let hsm = |hart: usize, function, arguments| {
            make(&harts[hart], extension::HSM, function, arguments)
        };
        assert_eq!(hsm(0, 2, [1, 0]), Outcome::Return(Ok(1)));
        assert_eq!(hsm(0, 0, [1, 0x8020_0000]), Outcome::Return(Ok(0)));
        assert_eq!(hsm(0, 2, [1, 0]), Outcome::Return(Ok(0)));
        assert_eq!(
            hsm(0, 0, [1, 0x8020_0000]),
            Outcome::Return(Err(SbiError::AlreadyAvailable))
        );
        assert_eq!(
            hsm(0, 0, [9, 0]),
            Outcome::Return(Err(SbiError::InvalidParameter))
        );
        assert_eq!(hsm(1, 1, [0, 0]), Outcome::Off);
        assert!(!harts[1].is_on());
    }

    #[test_case]
    fn interrupts_reach_the_selected_running_harts() {
        let harts = harts();
        harts[1].set_on(true);
        let send = |arguments| make(&harts[0], extension::IPI, 0, arguments);
        let pending = || {
            harts
                .each_ref()
                .map(|hart| hart.get_reg(reg::SIP).unwrap() & 1 << 1 != 0)
        };
        assert_eq!(send([0b1, 1]), Outcome::Return(Ok(0)));
        assert_eq!(pending(), [false, true, false]);
        assert_eq!(send([0, u64::MAX]), Outcome::Return(Ok(0)));
        assert_eq!(pending(), [true, true, false]);
        assert_eq!(
            send([0b10, 2]),
            Outcome::Return(Err(SbiError::InvalidParameter))
        );
    }

    #[test_case]
    fn disabled_extensions_are_not_there() {
        let harts = harts();
        let probe = |id| make(&harts[0], extension::BASE, 3, [id, 0]);
        assert_eq!(probe(extension::HSM), Outcome::Return(Ok(1)));
        assert_eq!(probe(extension::DBCN), Outcome::Return(Ok(0)));
        assert_eq!(
            make(&harts[0], extension::DBCN, 0, [0, 0]),
            Outcome::Return(Err(SbiError::NotSupported))
        );
        assert_eq!(
            make(&harts[0], extension::SRST, 0, [0, 0]),
            Outcome::SystemOff
        );
        assert!(!harts[0].is_on());
    }
}
