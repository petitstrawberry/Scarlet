use super::{Firmware, FirmwareAction};
use crate::riscv64::timer::TimerState;
use alloc::sync::Arc;
use scarlet_std::hypervisor::{Vcpu, arch::reg};
use scarlet_std::sync::Mutex;

// TODO: SBI v2.0/v3.0 Required Extensions Implementation Status
//
// Extension  | Status      | Notes
// -----------|-------------|----------------------------------
// BASE       | ✅ Done     | All functions implemented
// TIMER      | ⚠️ Stub     | TODO: Program guest timer interrupt via vstimecmp
// IPI        | ⚠️ Stub     | TODO: Inject VS-mode software interrupt via hvip
// RFENCE     | ⚠️ Stub     | TODO: Execute actual fence instructions on target harts
// HSM        | ⚠️ Partial  | TODO: HART_START, HART_SUSPEND need multi-vcpu support
// SRST       | ✅ Done     | Shutdown/reboot works
// DBCN       | ✅ Partial  | WRITE_BYTE and WRITE implemented, READ not implemented
// PMU        | ❌ Missing  | Optional - performance counters
// STA        | ❌ Missing  | Optional - steal time accounting
// CPPC       | ❌ Missing  | Optional - collaborative processor performance

pub mod eid {
    pub const LEGACY_PUTCHAR: u64 = 0x01;
    pub const LEGACY_GETCHAR: u64 = 0x02;
    pub const BASE: u64 = 0x10;
    pub const TIMER: u64 = 0x54494D45;
    pub const IPI: u64 = 0x735049;
    pub const RFENCE: u64 = 0x52464E43;
    pub const HSM: u64 = 0x48534D;
    pub const SRST: u64 = 0x53525354;
    pub const DBCN: u64 = 0x4442434E;
}

mod fid {
    pub mod base {
        pub const GET_SPEC_VERSION: u64 = 0;
        pub const GET_IMPL_ID: u64 = 1;
        pub const GET_IMPL_VERSION: u64 = 2;
        pub const PROBE_EXTENSION: u64 = 3;
        pub const GET_MVENDORID: u64 = 4;
        pub const GET_MARCHID: u64 = 5;
        pub const GET_MIMPID: u64 = 6;
    }

    pub mod timer {
        pub const SET_TIMER: u64 = 0;
    }

    pub mod ipi {
        pub const SEND_IPI: u64 = 0;
    }

    pub mod rfence {
        pub const REMOTE_FENCE_I: u64 = 0;
        pub const REMOTE_SFENCE_VMA: u64 = 1;
        pub const REMOTE_SFENCE_VMA_ASID: u64 = 2;
        pub const REMOTE_HFENCE_GVMA_VMID: u64 = 3;
        pub const REMOTE_HFENCE_GVMA: u64 = 4;
        pub const REMOTE_HFENCE_VVMA_ASID: u64 = 5;
        pub const REMOTE_HFENCE_VVMA: u64 = 6;
    }

    pub mod hsm {
        pub const HART_START: u64 = 0;
        pub const HART_STOP: u64 = 1;
        pub const HART_GET_STATUS: u64 = 2;
        pub const HART_SUSPEND: u64 = 3;
    }

    pub mod srst {
        pub const SYSTEM_RESET: u64 = 0;
    }

    pub mod dbcn {
        pub const WRITE: u64 = 0;
        pub const READ: u64 = 1;
        pub const WRITE_BYTE: u64 = 2;
    }
}

mod error {
    pub const SUCCESS: i64 = 0;
    pub const FAILED: i64 = -1;
    pub const NOT_SUPPORTED: i64 = -2;
    pub const INVALID_PARAM: i64 = -3;
    pub const DENIED: i64 = -4;
    pub const INVALID_ADDRESS: i64 = -5;
}

mod hsm_state {
    pub const STARTED: u64 = 0;
    pub const STOPPED: u64 = 1;
    pub const START_PENDING: u64 = 2;
    pub const STOP_PENDING: u64 = 3;
}

pub struct SbiFirmware {
    timer_state: Option<Arc<Mutex<TimerState>>>,
    guest_mem_base: u64,
    guest_mem_host_addr: u64,
    guest_mem_size: u64,
}

impl SbiFirmware {
    pub fn new() -> Self {
        Self {
            timer_state: None,
            guest_mem_base: 0,
            guest_mem_host_addr: 0,
            guest_mem_size: 0,
        }
    }

    pub fn set_timer_state(&mut self, state: Arc<Mutex<TimerState>>) {
        self.timer_state = Some(state);
    }

    pub fn set_guest_memory(&mut self, guest_base: u64, host_addr: u64, size: u64) {
        self.guest_mem_base = guest_base;
        self.guest_mem_host_addr = host_addr;
        self.guest_mem_size = size;
    }
}

impl Firmware for SbiFirmware {
    fn handle(&mut self, vcpu: &Vcpu) -> FirmwareAction {
        let extension = vcpu.get_reg(reg::A7).unwrap_or(0);
        let function = vcpu.get_reg(reg::A6).unwrap_or(0);
        let a0 = vcpu.get_reg(reg::A0).unwrap_or(0);
        let a1 = vcpu.get_reg(reg::A1).unwrap_or(0);
        let a2 = vcpu.get_reg(reg::A2).unwrap_or(0);

        let ((error, value), action) = match extension {
            eid::BASE => self.handle_base(function, a0),
            eid::LEGACY_PUTCHAR => self.handle_legacy_putchar(a0),
            eid::LEGACY_GETCHAR => ((error::FAILED, 0), FirmwareAction::Continue),
            eid::TIMER => self.handle_timer(function, a0, vcpu),
            eid::IPI => self.handle_ipi(function),
            eid::RFENCE => self.handle_rfence(function),
            eid::HSM => self.handle_hsm(function, a0, a1, a2),
            eid::SRST => self.handle_srst(function, a0, a1),
            eid::DBCN => self.handle_dbcn(function, a0, a1, a2),
            _ => ((error::NOT_SUPPORTED, 0), FirmwareAction::Continue),
        };

        match extension {
            eid::LEGACY_PUTCHAR => {
                // Legacy SBI putchar has no structured (a0=error, a1=value) return.
                // Preserve argument registers to avoid breaking guests that keep
                // temporary values in caller-saved registers around ecall.
            }
            eid::LEGACY_GETCHAR => {
                // Legacy SBI getchar returns value in a0.
                let _ = vcpu.set_reg(reg::A0, value);
            }
            _ => {
                // SBI v0.2+ convention: a0=error, a1=value
                let _ = vcpu.set_reg(reg::A0, error as u64);
                let _ = vcpu.set_reg(reg::A1, value);
            }
        }
        action
    }
}

impl SbiFirmware {
    fn handle_base(&mut self, function: u64, a0: u64) -> ((i64, u64), FirmwareAction) {
        let ret = match function {
            fid::base::GET_SPEC_VERSION => (error::SUCCESS, (2 << 24)),
            fid::base::GET_IMPL_ID => (error::SUCCESS, 4),
            fid::base::GET_IMPL_VERSION => (error::SUCCESS, 0),
            fid::base::PROBE_EXTENSION => self.probe_extension(a0),
            fid::base::GET_MVENDORID => (error::SUCCESS, 0),
            fid::base::GET_MARCHID => (error::SUCCESS, 0),
            fid::base::GET_MIMPID => (error::SUCCESS, 0),
            _ => (error::NOT_SUPPORTED, 0),
        };
        (ret, FirmwareAction::Continue)
    }

    fn probe_extension(&self, ext_id: u64) -> (i64, u64) {
        let supported = matches!(
            ext_id,
            eid::BASE | eid::TIMER | eid::IPI | eid::RFENCE | eid::HSM | eid::SRST | eid::DBCN
        );
        (error::SUCCESS, if supported { 1 } else { 0 })
    }

    fn handle_legacy_putchar(&mut self, a0: u64) -> ((i64, u64), FirmwareAction) {
        let ch = a0 as u8 as char;
        scarlet_std::print!("{}", ch);
        ((error::SUCCESS, 0), FirmwareAction::Continue)
    }

    fn handle_timer(
        &mut self,
        function: u64,
        a0: u64,
        vcpu: &Vcpu,
    ) -> ((i64, u64), FirmwareAction) {
        match function {
            fid::timer::SET_TIMER => {
                // The timer thread interrupts under this lock: not between the
                // two for the old time, which would look like the new one.
                let mut timer = self.timer_state.as_ref().map(|state| state.lock());
                let _ = vcpu.clear_interrupt(crate::riscv64::timer::TIMER_IRQ_TYPE);
                if let Some(timer) = timer.as_mut() {
                    timer.set_timer(a0);
                }
                ((error::SUCCESS, 0), FirmwareAction::Continue)
            }
            _ => ((error::NOT_SUPPORTED, 0), FirmwareAction::Continue),
        }
    }

    fn handle_ipi(&mut self, function: u64) -> ((i64, u64), FirmwareAction) {
        // TODO(IPI): Inject VS-mode software interrupt
        // - Parse hart_mask from a0, hart_mask_base from a1
        // - Set VSSIP in hvip for target harts
        match function {
            fid::ipi::SEND_IPI => ((error::SUCCESS, 0), FirmwareAction::Continue),
            _ => ((error::NOT_SUPPORTED, 0), FirmwareAction::Continue),
        }
    }

    fn handle_rfence(&mut self, function: u64) -> ((i64, u64), FirmwareAction) {
        // TODO(RFENCE): Execute actual fence operations
        // - Parse hart_mask, start_addr, size, asid/vmid from args
        // - Execute FENCE.I, SFENCE.VMA, HFENCE.GVMA, HFENCE.VVMA
        match function {
            fid::rfence::REMOTE_FENCE_I
            | fid::rfence::REMOTE_SFENCE_VMA
            | fid::rfence::REMOTE_SFENCE_VMA_ASID
            | fid::rfence::REMOTE_HFENCE_GVMA_VMID
            | fid::rfence::REMOTE_HFENCE_GVMA
            | fid::rfence::REMOTE_HFENCE_VVMA_ASID
            | fid::rfence::REMOTE_HFENCE_VVMA => ((error::SUCCESS, 0), FirmwareAction::Continue),
            _ => ((error::NOT_SUPPORTED, 0), FirmwareAction::Continue),
        }
    }

    fn handle_hsm(
        &mut self,
        function: u64,
        a0: u64,
        _a1: u64,
        _a2: u64,
    ) -> ((i64, u64), FirmwareAction) {
        // TODO(HSM): Full hart state management
        // - HART_START: Create/start new vcpu thread (need multi-vcpu support)
        // - HART_STOP: Stop current vcpu
        // - HART_SUSPEND: Platform-specific suspend states
        match function {
            fid::hsm::HART_START => {
                if a0 == 0 {
                    ((error::INVALID_PARAM, 0), FirmwareAction::Continue)
                } else {
                    ((error::NOT_SUPPORTED, 0), FirmwareAction::Continue)
                }
            }
            fid::hsm::HART_STOP => ((error::SUCCESS, 0), FirmwareAction::Continue),
            fid::hsm::HART_GET_STATUS => (
                (error::SUCCESS, hsm_state::STARTED),
                FirmwareAction::Continue,
            ),
            fid::hsm::HART_SUSPEND => ((error::NOT_SUPPORTED, 0), FirmwareAction::Continue),
            _ => ((error::NOT_SUPPORTED, 0), FirmwareAction::Continue),
        }
    }

    fn handle_srst(
        &mut self,
        function: u64,
        reset_type: u64,
        _reset_reason: u64,
    ) -> ((i64, u64), FirmwareAction) {
        match function {
            fid::srst::SYSTEM_RESET => match reset_type {
                0..=2 => ((error::SUCCESS, 0), FirmwareAction::Shutdown),
                _ => ((error::NOT_SUPPORTED, 0), FirmwareAction::Continue),
            },
            _ => ((error::NOT_SUPPORTED, 0), FirmwareAction::Continue),
        }
    }

    fn handle_dbcn(
        &mut self,
        function: u64,
        a0: u64,
        a1: u64,
        a2: u64,
    ) -> ((i64, u64), FirmwareAction) {
        match function {
            fid::dbcn::WRITE_BYTE => {
                let ch = a0 as u8 as char;
                scarlet_std::print!("{}", ch);
                ((error::SUCCESS, 0), FirmwareAction::Continue)
            }
            fid::dbcn::WRITE => {
                let num_bytes = a0 as usize;
                let guest_addr = (a1 | (a2 << 32)) & 0xffffffff;

                if self.guest_mem_host_addr == 0 || self.guest_mem_size == 0 {
                    return ((error::NOT_SUPPORTED, 0), FirmwareAction::Continue);
                }

                if guest_addr < self.guest_mem_base {
                    return ((error::INVALID_ADDRESS, 0), FirmwareAction::Continue);
                }

                let offset = guest_addr - self.guest_mem_base;
                if offset >= self.guest_mem_size {
                    return ((error::INVALID_ADDRESS, 0), FirmwareAction::Continue);
                }

                let available = (self.guest_mem_size - offset) as usize;
                let to_write = num_bytes.min(available);

                let host_addr = self.guest_mem_host_addr + offset;

                let mut written = 0usize;
                for i in 0..to_write {
                    unsafe {
                        let byte = core::ptr::read_volatile((host_addr + i as u64) as *const u8);
                        scarlet_std::print!("{}", byte as char);
                        written += 1;
                    }
                }

                ((error::SUCCESS, written as u64), FirmwareAction::Continue)
            }
            fid::dbcn::READ => ((error::NOT_SUPPORTED, 0), FirmwareAction::Continue),
            _ => ((error::NOT_SUPPORTED, 0), FirmwareAction::Continue),
        }
    }
}

impl Default for SbiFirmware {
    fn default() -> Self {
        Self::new()
    }
}
